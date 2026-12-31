//! Archive queries and local evaluations. The HTTP payloads live here so a CLI
//! can talk to a newer archive without changing the ingest protocol.
mod runner;

use std::io::{self, Write};
use std::path::Path;

use clap::{Args, Subcommand, ValueEnum};
use reqwest::{Client, RequestBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tapekeep_schema::{E_INVALID_INPUT, PROTOCOL_HEADER, PROTOCOL_VERSION};
use url::Url;

use crate::tables::{clean, pad, width};
use crate::{
    CliError, check_http_response, load_redactor_with_mode, map_anyhow_error, note_print,
    send_error,
};

type Result<T> = std::result::Result<T, CliError>;

#[derive(Subcommand)]
pub(crate) enum Commands {
    /// Query the archive's read-only SQL views
    Sql {
        sql: String,
        #[arg(long, value_enum, default_value = "table")]
        format: Format,
        #[arg(long, default_value_t = 200)]
        limit: u32,
    },
    /// Inspect signal rules, recent hits and dry-run matches
    Signals {
        #[command(subcommand)]
        action: Option<Signals>,
    },
    /// Record a score for a session or a span
    Score(Score),
    /// Manage evaluation datasets and promote archived traces
    Dataset {
        #[command(subcommand)]
        action: Option<Dataset>,
    },
    /// Run a local evaluator or compare two archived runs
    Eval {
        #[command(subcommand)]
        action: Eval,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum Format {
    Table,
    Json,
    Csv,
}

#[derive(Subcommand)]
pub(crate) enum Signals {
    /// List signal rules and hit counts
    List,
    /// Show recent matches
    Hits {
        #[arg(long)]
        signal: Option<String>,
        #[arg(long)]
        session: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    /// Test a rule without recording hits
    Test { id_or_name: String },
}

#[derive(Args, Serialize)]
pub(crate) struct Score {
    session_uid: String,
    #[arg(long = "span")]
    event_uid: Option<String>,
    #[arg(long)]
    name: String,
    #[arg(long = "value", allow_negative_numbers = true, value_parser = finite)]
    value_num: Option<f64>,
    #[arg(long)]
    label: Option<String>,
    #[arg(long)]
    comment: Option<String>,
}

#[derive(Subcommand)]
pub(crate) enum Dataset {
    /// List datasets and their latest pass rates
    List,
    /// Create an empty dataset
    Create {
        name: String,
        #[arg(long)]
        description: Option<String>,
    },
    /// Promote an archived trace or span into a case
    Add {
        dataset: String,
        #[arg(long)]
        from_trace: String,
        #[arg(long)]
        span: Option<String>,
        #[arg(long)]
        title: Option<String>,
    },
    /// Show cases in a dataset
    Items { dataset: String },
}

#[derive(Subcommand)]
pub(crate) enum Eval {
    /// Run a trusted shell command once for each case and save the results
    Run(Run),
    /// Compare two saved runs
    Compare {
        baseline_run_uid: String,
        candidate_run_uid: String,
    },
}

#[derive(Args)]
pub(crate) struct Run {
    dataset: String,
    /// Local shell command that reads one case as JSON on stdin
    #[arg(long)]
    cmd: String,
    #[arg(long)]
    name: Option<String>,
    #[arg(long)]
    baseline: Option<String>,
    #[arg(long)]
    model: Option<String>,
    #[arg(long)]
    git_sha: Option<String>,
    /// Fail CI after saving the run if its pass rate is below this fraction
    #[arg(long, value_parser = threshold)]
    fail_below: Option<f64>,
    /// Wall time allowed for each case
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..))]
    timeout_secs: u64,
}

fn finite(value: &str) -> std::result::Result<f64, &'static str> {
    value
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .ok_or("expected a finite number")
}

fn threshold(value: &str) -> std::result::Result<f64, &'static str> {
    let n = finite(value)?;
    if (0.0..=1.0).contains(&n) {
        Ok(n)
    } else {
        Err("expected a fraction between 0 and 1")
    }
}

#[derive(Deserialize)]
struct SqlResult {
    columns: Vec<String>,
    rows: Vec<Vec<Value>>,
    truncated: bool,
}

#[derive(Deserialize, Serialize)]
struct Case {
    item_uid: String,
    title: String,
    #[serde(alias = "input_json")]
    input: Value,
    #[serde(alias = "expected_json", default)]
    expected: Value,
    #[serde(alias = "metadata_json", default)]
    metadata: Value,
}

#[derive(Serialize)]
struct CaseResult {
    item_uid: String,
    output_json: Value,
    passed: bool,
    score_num: f64,
    latency_ms: u64,
    cost_usd: Option<f64>,
    error_text: Option<String>,
}

#[derive(Serialize)]
struct Submission<'a> {
    dataset: &'a str,
    name: &'a str,
    git_sha: Option<&'a str>,
    model: Option<&'a str>,
    baseline_run_uid: Option<&'a str>,
    results: Vec<CaseResult>,
}

#[derive(Deserialize)]
struct RunSummary {
    run_uid: String,
    pass_rate: f64,
    p95_ms: Option<i64>,
    total_cost_usd: Option<f64>,
}

#[derive(Deserialize)]
struct Comparison {
    baseline: RunSummary,
    candidate: RunSummary,
    pass_rate_delta: f64,
    p95_ms_delta: Option<i64>,
    cost_usd_delta: Option<f64>,
    cases: Vec<Value>,
}

pub(crate) struct Api {
    http: Client,
    base: Url,
    token: String,
    json: bool,
}

impl Api {
    pub fn new(http: Client, url: &str, token: String, json: bool) -> Result<Self> {
        let base = Url::parse(url).map_err(map_anyhow_error)?;
        Ok(Self {
            http,
            base,
            token,
            json,
        })
    }

    fn url(&self, path: &[&str]) -> Result<Url> {
        let mut url = self.base.clone();
        if path.iter().any(|s| matches!(*s, "" | "." | "..")) {
            return Err(invalid("Supply a nonempty name or ID."));
        }
        url.path_segments_mut()
            .map_err(|_| invalid("Invalid archive URL."))?
            .pop_if_empty()
            .push("v1")
            .extend(path);
        Ok(url)
    }

    async fn send(&self, request: RequestBuilder) -> Result<Value> {
        let response = request
            .bearer_auth(&self.token)
            .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
            .send()
            .await
            .map_err(|e| send_error(&e))?;
        check_http_response(response)
            .await?
            .json()
            .await
            .map_err(map_anyhow_error)
    }

    async fn get(&self, path: &[&str]) -> Result<Value> {
        self.send(self.http.get(self.url(path)?)).await
    }

    async fn post(&self, path: &[&str], body: &impl Serialize) -> Result<Value> {
        self.send(self.http.post(self.url(path)?).json(body)).await
    }

    fn show(&self, body: &Value, fields: &[&str]) {
        if self.json {
            println!("{body:#}");
        } else {
            let records = body
                .as_array()
                .map_or(std::slice::from_ref(body), Vec::as_slice);
            let rows = records
                .iter()
                .map(|row| fields.iter().map(|key| cell(&row[key])).collect());
            table(fields, rows);
        }
    }

    async fn sql(&self, sql: &str, format: Format, limit: u32) -> Result<()> {
        let body = self
            .post(&["sql"], &json!({ "sql": sql, "limit": limit }))
            .await?;
        if self.json || matches!(format, Format::Json) {
            println!("{body:#}");
            return Ok(());
        }
        let result: SqlResult = serde_json::from_value(body).map_err(map_anyhow_error)?;
        let rows = result
            .rows
            .iter()
            .map(|r| r.iter().map(cell).collect::<Vec<_>>());
        if matches!(format, Format::Csv) {
            for row in std::iter::once(result.columns).chain(rows) {
                let line = row.iter().map(|s| csv(s)).collect::<Vec<_>>().join(",");
                print!("{line}\r\n");
            }
        } else {
            table(&result.columns, rows);
        }
        if result.truncated {
            eprintln!("tapekeep: results truncated. Increase --limit or narrow the query.");
        }
        Ok(())
    }

    async fn signals(&self, action: Signals) -> Result<()> {
        match action {
            Signals::List => self.show(
                &self.get(&["signals"]).await?,
                &[
                    "signal_id",
                    "name",
                    "mode",
                    "severity",
                    "enabled",
                    "hits_24h",
                    "hits_7d",
                    "description",
                ],
            ),
            Signals::Hits {
                signal,
                session,
                limit,
            } => {
                let mut url = self.url(&["signals", "hits"])?;
                if let Some(name) = signal {
                    url.query_pairs_mut().append_pair("signal", &name);
                }
                if let Some(uid) = session {
                    url.query_pairs_mut().append_pair("session", &uid);
                }
                url.query_pairs_mut()
                    .append_pair("limit", &limit.to_string());
                self.show(
                    &self.send(self.http.get(url)).await?,
                    &[
                        "created_at",
                        "signal_name",
                        "severity",
                        "session_uid",
                        "event_uid",
                        "reason",
                    ],
                );
            }
            Signals::Test { id_or_name } => {
                let body = self
                    .post(&["signals", &id_or_name, "test"], &json!({}))
                    .await?;
                if self.json {
                    println!("{body:#}");
                } else {
                    let matched = &body["matched_count"];
                    let noun = if matched == 1 { "match" } else { "matches" };
                    println!(
                        "{matched} {noun} in {} sessions scanned",
                        body["sessions_scanned"]
                    );
                    self.show(&body["matches"], &["session_uid", "title", "reason"]);
                }
            }
        }
        Ok(())
    }

    async fn items(&self, dataset: &str, limit: usize) -> Result<Value> {
        let mut url = self.url(&["datasets", dataset, "items"])?;
        url.query_pairs_mut()
            .append_pair("limit", &limit.to_string());
        self.send(self.http.get(url)).await
    }

    async fn dataset(&self, action: Dataset) -> Result<()> {
        match action {
            Dataset::List => self.show(
                &self.get(&["datasets"]).await?,
                &[
                    "dataset_id",
                    "name",
                    "item_count",
                    "run_count",
                    "latest_pass_rate",
                    "description",
                ],
            ),
            Dataset::Create { name, description } => {
                let body = self
                    .post(
                        &["datasets"],
                        &json!({ "name": name, "description": description }),
                    )
                    .await?;
                self.show(&body, &["dataset_id", "name", "description"]);
            }
            Dataset::Add {
                dataset,
                from_trace,
                span,
                title,
            } => {
                let item = json!({ "source_session_uid": from_trace, "source_event_uid": span, "title": title });
                let body = self.post(&["datasets", &dataset, "items"], &item).await?;
                self.show(&body, ITEM_FIELDS);
            }
            Dataset::Items { dataset } => {
                self.show(&self.items(&dataset, ITEM_PAGE).await?, ITEM_FIELDS)
            }
        }
        Ok(())
    }

    async fn compare(&self, baseline: &str, candidate: &str) -> Result<Value> {
        let mut url = self.url(&["evals", "compare"])?;
        url.query_pairs_mut()
            .append_pair("baseline", baseline)
            .append_pair("candidate", candidate);
        self.send(self.http.get(url)).await
    }

    async fn cases(&self, dataset: &str) -> Result<Vec<Case>> {
        let fetch = async |limit| -> Result<Vec<Case>> {
            serde_json::from_value(self.items(dataset, limit).await?).map_err(map_anyhow_error)
        };
        let mut cases = fetch(ITEM_PAGE).await?;
        if cases.is_empty() {
            return Err(invalid("The dataset has no cases to run."));
        }
        // A full page could be a prefix. Never pass CI on a partial dataset.
        if cases.len() >= ITEM_PAGE {
            let datasets = self.get(&["datasets"]).await?;
            let total = datasets
                .as_array()
                .into_iter()
                .flatten()
                .find(|row| row["dataset_id"] == dataset || row["name"] == dataset)
                .and_then(|row| row["item_count"].as_u64())
                .and_then(|count| usize::try_from(count).ok())
                .ok_or_else(|| invalid("Could not verify the number of cases in the dataset."))?;
            if total > cases.len() {
                cases = fetch(total).await?;
            }
            if total != cases.len() {
                return Err(invalid(
                    "The archive returned a partial dataset. Split the dataset or retry.",
                ));
            }
        }
        Ok(cases)
    }

    async fn run(&self, run: Run, config_dir: &Path, state_dir: &Path) -> Result<()> {
        if run.cmd.trim().is_empty() {
            return Err(invalid("Supply a nonempty command with --cmd."));
        }
        let items = self.cases(&run.dataset).await?;
        let redactor = load_redactor_with_mode(config_dir, state_dir, true)?;
        let mut results = Vec::with_capacity(items.len());
        for case in items {
            results.push(
                runner::evaluate(&run, case, &redactor)
                    .await
                    .map_err(map_anyhow_error)?,
            );
        }
        let submission = Submission {
            dataset: &run.dataset,
            name: run.name.as_deref().unwrap_or(&run.dataset),
            model: run.model.as_deref(),
            git_sha: run.git_sha.as_deref(),
            baseline_run_uid: run.baseline.as_deref(),
            results,
        };
        let mut detail = self.post(&["evals", "runs"], &submission).await?;
        let summary: RunSummary =
            serde_json::from_value(detail["run"].clone()).map_err(map_anyhow_error)?;
        if !self.json {
            self.show(
                &detail["run"],
                &[
                    "run_uid",
                    "name",
                    "passed_cases",
                    "total_cases",
                    "pass_rate",
                    "p95_ms",
                    "total_cost_usd",
                ],
            );
        }
        if let Some(baseline) = &run.baseline {
            let comparison = self.compare(baseline, &summary.run_uid).await?;
            if self.json {
                detail["comparison"] = comparison;
            } else {
                show_comparison(comparison)?;
            }
        }
        if self.json {
            println!("{detail:#}");
        }
        if let Some(min) = run.fail_below
            && summary.pass_rate < min
        {
            return Err(CliError::new(
                "E_EVAL_THRESHOLD",
                format!(
                    "Pass rate {:.2}% is below {:.2}%.",
                    summary.pass_rate * 100.0,
                    min * 100.0
                ),
                format!("Review saved run {}.", summary.run_uid),
            ));
        }
        Ok(())
    }
}

const ITEM_PAGE: usize = 200;
const ITEM_FIELDS: &[&str] = &[
    "item_uid",
    "source_session_uid",
    "source_event_uid",
    "title",
];

impl Commands {
    pub async fn execute(self, api: &Api, config_dir: &Path, state_dir: &Path) -> Result<()> {
        match self {
            Self::Sql { sql, format, limit } => api.sql(&sql, format, limit).await,
            Self::Signals { action } => api.signals(action.unwrap_or(Signals::List)).await,
            Self::Score(mut score) => {
                let redactor = load_redactor_with_mode(config_dir, state_dir, true)?;
                let scrub = |text: String| redactor.scrub_text(&text, false).text;
                score.label = score.label.map(scrub);
                score.comment = score.comment.map(scrub);
                let mut body = serde_json::to_value(score).map_err(map_anyhow_error)?;
                body["source"] = "human".into();
                api.show(
                    &api.post(&["scores"], &body).await?,
                    &[
                        "score_uid",
                        "session_uid",
                        "event_uid",
                        "name",
                        "value_num",
                        "label",
                        "comment",
                    ],
                );
                Ok(())
            }
            Self::Dataset { action } => api.dataset(action.unwrap_or(Dataset::List)).await,
            Self::Eval {
                action: Eval::Run(run),
            } => api.run(run, config_dir, state_dir).await,
            Self::Eval {
                action:
                    Eval::Compare {
                        baseline_run_uid,
                        candidate_run_uid,
                    },
            } => {
                let diff = api.compare(&baseline_run_uid, &candidate_run_uid).await?;
                if api.json {
                    println!("{diff:#}");
                    Ok(())
                } else {
                    show_comparison(diff)
                }
            }
        }
    }
}

fn invalid(message: &str) -> CliError {
    CliError::new(E_INVALID_INPUT, message, "Check the arguments with --help.")
}

fn cell(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn csv(s: &str) -> String {
    if s.contains([',', '"', '\r', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_owned()
    }
}

fn table(headers: &[impl AsRef<str>], rows: impl IntoIterator<Item = Vec<String>>) {
    let names = headers
        .iter()
        .map(|s| clean(s.as_ref()))
        .collect::<Vec<_>>();
    let mut widths = names.iter().map(|s| width(s)).collect::<Vec<_>>();
    let rows: Vec<_> = rows
        .into_iter()
        .map(|row| {
            row.iter()
                .zip(&mut widths)
                .map(|(text, max)| {
                    let text = clean(text);
                    *max = (*max).max(width(&text));
                    text
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let rule = widths.iter().map(|n| "-".repeat(*n)).collect::<Vec<_>>();
    for row in [names, rule].into_iter().chain(rows) {
        let line = row
            .iter()
            .zip(&widths)
            .map(|(s, w)| pad(s, *w))
            .collect::<Vec<_>>()
            .join("  ");
        println!("{}", line.trim_end());
    }
}

fn show_comparison(body: Value) -> Result<()> {
    let diff: Comparison = serde_json::from_value(body).map_err(map_anyhow_error)?;
    let (a, b) = (&diff.baseline, &diff.candidate);
    let rate = |r: &RunSummary| format!("{:.2}%", r.pass_rate * 100.0);
    let latency = |r: &RunSummary| {
        r.p95_ms
            .map(|n| n.to_string())
            .unwrap_or_else(|| "-".into())
    };
    let cost = |r: &RunSummary| {
        r.total_cost_usd
            .map(|n| format!("{n:.6}"))
            .unwrap_or_else(|| "-".into())
    };
    let ms = diff
        .p95_ms_delta
        .map(|n| format!("{n:+}"))
        .unwrap_or_else(|| "-".into());
    let usd = diff
        .cost_usd_delta
        .map(|n| format!("{n:+.6}"))
        .unwrap_or_else(|| "-".into());
    table(
        &["Metric", "Baseline", "Candidate", "Delta"],
        [
            vec![
                "Run".into(),
                a.run_uid.clone(),
                b.run_uid.clone(),
                String::new(),
            ],
            vec![
                "Pass rate".into(),
                rate(a),
                rate(b),
                format!("{:+.2} pp", diff.pass_rate_delta * 100.0),
            ],
            vec!["P95 (ms)".into(), latency(a), latency(b), ms],
            vec!["Cost (USD)".into(), cost(a), cost(b), usd],
        ],
    );
    let count = |status| diff.cases.iter().filter(|c| c["status"] == status).count();
    println!(
        "{} improved, {} regressed",
        count("improved"),
        count("regressed")
    );
    Ok(())
}
