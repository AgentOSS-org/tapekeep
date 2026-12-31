//! Archive queries and local evaluations. The HTTP payloads live here so a CLI
//! can talk to a newer archive without changing the ingest protocol.
mod rule;
mod runner;

use std::collections::HashSet;
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

use clap::{Args, Subcommand, ValueEnum};
use reqwest::{Client, RequestBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tapekeep_schema::observability::{
    BackfillRequest, BackfillResult, DEFAULT_BACKFILL_SESSIONS, MAX_BACKFILL_SESSIONS,
};
use tapekeep_schema::{E_AUTH_REQUIRED, E_INVALID_INPUT, PROTOCOL_HEADER, PROTOCOL_VERSION};
use url::Url;

use rule::{Rule, bounded, nonempty, raw_rule};

use crate::first_run::grouped;
use crate::tables::{clean, pad, width};
use crate::{
    CliError, ClientConfig, check_http_response, load_redactor_with_mode, map_anyhow_error,
    note_print, read_token, send_error,
};

type Result<T> = std::result::Result<T, CliError>;

const BACKFILL_LIMIT: Duration = Duration::from_secs(15 * 60);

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
    /// Check sessions, propose signal rules and review proposals
    #[command(help_template = SIGNALS_HELP)]
    Signals {
        #[command(subcommand)]
        action: Option<Box<Signals>>,
    },
    /// Record a score for a session or a span
    Score(Box<Score>),
    /// Manage evaluation datasets and promote archived traces
    Dataset {
        #[command(subcommand)]
        action: Option<Box<Dataset>>,
    },
    /// Run a local evaluator or compare two archived runs
    Eval {
        #[command(subcommand)]
        action: Box<Eval>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum Format {
    Table,
    Json,
    Csv,
}

const SIGNALS_HELP: &str = "\
{about}

Usage: tapekeep signals [COMMAND] [--json]

Inspect sessions
  list       List rules and hit counts (default)
  hits       Show recent matches
  test       Try a saved rule without recording hits
  backfill   Evaluate past sessions and estimate missing costs

Try and review rules
  preview    Try an unsaved rule without recording hits
  propose    Submit a rule for review
  proposals  List proposals (pending by default)
  approve    Create a signal from a proposal (owner or admin)
  dismiss    Close a proposal without creating a signal (owner or admin)

Run `tapekeep signals <command> --help` for options.";

macro_rules! rule_help {
    ($usage:literal) => {
        concat!(
            "{about}\n\n",
            $usage,
            "\n
Choose --rule-json <JSON> or --kind <KIND> with the flags below
  event_match       --event-kind <K> (repeatable)  --tool <REGEX>
                    --tool-status error|ok --pattern <REGEX> --min-matches <N>
  trace_metric      --metric <NAME> --op <OP> --value <VALUE>
                    --repo-pattern <REGEX>  --harness <NAME>
  retry_loop        --min-consecutive <N>
  cache_thrash      --min-input-tokens <N>  --max-cache-ratio <0..1>
  secret_in_prompt  --min-redactions <N>
  scope_drift       --paths <REGEX>
  latency_spike     --max-ttft-ms <N>  --max-duration-ms <N>

Example rule  --kind trace_metric --metric cost_usd --op gt --value 2.5"
        )
    };
}

const PREVIEW_HELP: &str = rule_help!(
    "Usage: tapekeep signals preview <RULE> [--limit <1..200>] [--json]
The archive checks up to 200 recent sessions you can see by default."
);
const PROPOSE_HELP: &str = rule_help!(
    "Usage: tapekeep signals propose --name <SLUG> --rationale <TEXT> <RULE>
       [--description <TEXT>] [--severity high|medium|info] [--json]
       [--sample <UID>...] (up to 10 example sessions)"
);

#[derive(Args, Serialize)]
pub(crate) struct Approval {
    #[serde(skip)]
    proposal_id: String,
    #[arg(long, value_name = "SLUG", value_parser = nonempty)]
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[arg(long, value_name = "TEXT")]
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[arg(long, value_parser = ["high", "medium", "info"])]
    #[serde(skip_serializing_if = "Option::is_none")]
    severity: Option<String>,
    #[arg(long, value_name = "JSON", value_parser = raw_rule)]
    #[serde(skip_serializing_if = "Option::is_none")]
    rule_json: Option<Value>,
    #[arg(long = "disabled", action = clap::ArgAction::SetFalse)]
    #[serde(skip_serializing_if = "use_default_state")]
    enabled: bool,
    #[command(flatten)]
    #[serde(flatten)]
    note: ReviewNote,
}

// The server chooses the initial state unless --disabled was given.
fn use_default_state(enabled: &bool) -> bool {
    *enabled
}

#[derive(Args, Serialize)]
pub(crate) struct ReviewNote {
    #[arg(long = "note", value_name = "TEXT")]
    #[serde(skip_serializing_if = "Option::is_none")]
    review_note: Option<String>,
}

#[derive(Args)]
pub(crate) struct PreviewArgs {
    #[command(flatten)]
    rule: Rule,
    #[arg(long, default_value_t = 200, value_parser = clap::value_parser!(u32).range(1..=200))]
    limit: u32,
}

#[derive(Args)]
pub(crate) struct ProposeArgs {
    #[command(flatten)]
    rule: Rule,
    #[arg(long, value_name = "SLUG", value_parser = nonempty)]
    name: String,
    #[arg(long, value_parser = bounded::<1000>)]
    rationale: String,
    #[arg(long, default_value = "")]
    description: String,
    #[arg(long, default_value = "medium", value_parser = ["high", "medium", "info"])]
    severity: String,
    #[arg(long, value_name = "UID", num_args = 1.., value_parser = nonempty)]
    sample: Vec<String>,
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
    /// Try an unsaved rule without saving hits or changing the archive
    #[command(help_template = PREVIEW_HELP)]
    Preview(Box<PreviewArgs>),
    /// Submit a signal for owner or admin review
    #[command(help_template = PROPOSE_HELP)]
    Propose(Box<ProposeArgs>),
    /// List proposals and their preview counts (requires read access)
    #[command(help_template = "{about}

Usage: tapekeep signals proposals [--json]
  --status pending|approved|dismissed|all  (default pending)
  --limit <1..200>                        (default 50)")]
    Proposals {
        #[arg(long, default_value = "pending", value_parser = ["pending", "approved", "dismissed", "all"])]
        status: String,
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..=200))]
        limit: u32,
    },
    /// Create a signal from a pending proposal (owner or admin)
    #[command(help_template = "{about}

Usage: tapekeep signals approve <PROPOSAL_ID> [--note <TEXT>] [--json]

Optional changes before approval
  --name <SLUG>  --description <TEXT>  --severity high|medium|info
  --rule-json <JSON>  Replace the proposed rule
  --disabled          Create the signal turned off")]
    Approve(Box<Approval>),
    /// Close a pending proposal without creating a signal (owner or admin)
    #[command(
        help_template = "{about}\n\nUsage: tapekeep signals dismiss <PROPOSAL_ID> [--note <TEXT>] [--json]"
    )]
    Dismiss {
        proposal_id: String,
        #[command(flatten)]
        note: ReviewNote,
    },
    /// Evaluate past sessions with your rules and estimate their missing costs
    Backfill {
        /// Evaluate only this rule, which must be turned on
        #[arg(long, value_name = "ID_OR_NAME")]
        rule: Option<String>,
        /// Evaluate at most this many of the newest sessions
        #[arg(long, default_value_t = DEFAULT_BACKFILL_SESSIONS,
            value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_BACKFILL_SESSIONS)))]
        limit: u32,
        /// Leave sessions without a reported cost as they are
        #[arg(long)]
        no_costs: bool,
    },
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
    Run(Box<Run>),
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
    /// Read cases and comparisons with this token, submit results with --token
    #[arg(long, env = "TAPEKEEP_READ_TOKEN", hide_env_values = true)]
    read_token: Option<String>,
    /// Wall time allowed for each case
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..))]
    timeout_secs: u64,
}

fn backfilled(done: &BackfillResult, with_costs: bool) -> String {
    let count = |n: i64, what: &str| {
        let s = if n == 1 { "" } else { "s" };
        format!("{} {what}{s}", grouped(&n.to_string()))
    };
    let costs = if with_costs {
        format!(
            ", {} estimated (API list prices as of {})",
            count(done.costs_estimated, "trace cost"),
            clean(&done.prices_as_of),
        )
    } else {
        String::new()
    };
    format!(
        "Scanned {} across {}: {}{costs}.",
        count(done.sessions_scanned, "trace"),
        count(done.rules_evaluated, "rule"),
        count(done.hits_added, "new signal hit"),
    )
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

const REVIEW_HINT: &str =
    "Needs an owner or admin token. Set TAPEKEEP_TOKEN to an admin token and retry.";

enum Access {
    Read,
    SignalDraft,
    ProposalList,
    Review,
    Write,
}

pub(crate) struct Api {
    http: Client,
    base: Url,
    cfg: ClientConfig,
    token: Option<String>,
    read_override: Option<String>,
    json: bool,
}

impl Api {
    pub fn new(
        http: Client,
        url: &str,
        cfg: ClientConfig,
        token: Option<String>,
        read_override: Option<String>,
        json: bool,
    ) -> Result<Self> {
        let base = Url::parse(url).map_err(map_anyhow_error)?;
        Ok(Self {
            http,
            base,
            cfg,
            token,
            read_override,
            json,
        })
    }

    fn write_token(&self) -> Result<&str> {
        self.token.as_deref()
            .or_else(|| self.cfg.token.as_deref().filter(|t| !t.trim().is_empty()))
            .or_else(|| self.cfg.read_token.as_deref().filter(|t| t.starts_with("tk_adm_")))
            .ok_or_else(|| CliError::new(E_AUTH_REQUIRED, "An ingest token is required to save changes.",
                "Pass --token or save an ingest token with tapekeep login --token <tk_ing_...>."))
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

    async fn read(&self, request: RequestBuilder) -> Result<Value> {
        self.send(request, Access::Read).await
    }

    async fn send(&self, request: RequestBuilder, access: Access) -> Result<Value> {
        let token = match access {
            Access::Read => {
                let explicit = self.read_override.as_deref().or(self.token.as_deref());
                read_token(&self.cfg, explicit)?
            }
            Access::SignalDraft | Access::ProposalList => {
                // An ingest token can submit rules, but cannot read the inbox.
                let explicit = self
                    .read_override
                    .as_deref()
                    .or(self.token.as_deref())
                    .or(self
                        .cfg
                        .read_token
                        .as_deref()
                        .filter(|t| !t.trim().is_empty()))
                    .or(self.cfg.token.as_deref().filter(|t| !t.trim().is_empty()));
                let token = read_token(&self.cfg, explicit)?;
                if matches!(access, Access::ProposalList) && token.starts_with("tk_ing_") {
                    return Err(CliError::new(
                        E_AUTH_REQUIRED,
                        "An ingest token cannot list signal proposals.",
                        "Set TAPEKEEP_READ_TOKEN to a read token and run `tapekeep signals proposals` again.",
                    ));
                }
                token
            }
            Access::Review => self
                .token
                .as_deref()
                // Login keeps an existing ingest token when it saves an admin token.
                .or(self
                    .cfg
                    .read_token
                    .as_deref()
                    .filter(|t| t.starts_with("tk_adm_")))
                .or(self.cfg.token.as_deref().filter(|t| !t.trim().is_empty()))
                .ok_or_else(|| {
                    CliError::new(
                        E_AUTH_REQUIRED,
                        "No token for reviewing proposals.",
                        REVIEW_HINT,
                    )
                })?,
            Access::Write => self.write_token()?,
        };
        let response = request
            .bearer_auth(token)
            .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
            .send()
            .await
            .map_err(|e| send_error(&e))?;
        if matches!(access, Access::Write) && response.status() == reqwest::StatusCode::UNAUTHORIZED
        {
            return Err(crate::token_refused(
                "run `tapekeep login --token <new-ingest-token>`",
            ));
        }
        let review_denied =
            matches!(access, Access::Review) && matches!(response.status().as_u16(), 401 | 403);
        let body: Value = check_http_response(response)
            .await
            .map_err(|mut err| {
                if review_denied {
                    err.hint = REVIEW_HINT.to_owned();
                }
                err
            })?
            .json()
            .await
            .map_err(map_anyhow_error)?;
        if !self.json
            && matches!(access, Access::SignalDraft)
            && token.starts_with("tk_ing_")
            && (body["sessions_scanned"] == 0 || body["preview_scanned_count"] == 0)
        {
            eprintln!(
                "The ingest token cannot read sessions. Set TAPEKEEP_READ_TOKEN to a read token to preview matches."
            );
        }
        Ok(body)
    }

    async fn get(&self, path: &[&str]) -> Result<Value> {
        self.read(self.http.get(self.url(path)?)).await
    }

    async fn post(&self, path: &[&str], body: &impl Serialize) -> Result<Value> {
        self.send(self.http.post(self.url(path)?).json(body), Access::Write)
            .await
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
        let query = self
            .http
            .post(self.url(&["sql"])?)
            .json(&json!({ "sql": sql, "limit": limit }));
        let body = self.read(query).await?;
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

    fn show_matches(&self, body: &Value, fields: &[&str]) {
        if self.json {
            println!("{body:#}");
            return;
        }
        let matched = &body["matched_count"];
        let noun = if matched == 1 { "match" } else { "matches" };
        println!(
            "{matched} {noun} in {} sessions scanned",
            body["sessions_scanned"]
        );
        self.show(&body["matches"], fields);
    }

    async fn review(&self, id: &str, action: &str, changes: &impl Serialize) -> Result<()> {
        let url = self.url(&["signals", "proposals", id, action])?;
        let body = self
            .send(self.http.post(url).json(changes), Access::Review)
            .await?;
        if self.json {
            println!("{body:#}");
        } else if action == "approve" {
            let signal = &body["signal"];
            let state = if signal["enabled"] == true {
                "enabled"
            } else {
                "disabled"
            };
            println!(
                "Approved {}. Created {} ({}, {state}).",
                clean(id),
                clean(&cell(&signal["name"])),
                clean(&cell(&signal["signal_id"]))
            );
        } else {
            println!(
                "Dismissed {} ({}).",
                clean(id),
                clean(&cell(&body["proposal"]["name"]))
            );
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
                    &self.read(self.http.get(url)).await?,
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
                let test = self
                    .http
                    .post(self.url(&["signals", &id_or_name, "test"])?)
                    .json(&json!({}));
                let body = self.read(test).await?;
                self.show_matches(&body, &["session_uid", "title", "reason"]);
            }
            Signals::Preview(args) => {
                let PreviewArgs { rule, limit } = *args;
                let preview = self
                    .http
                    .post(self.url(&["signals", "preview"])?)
                    .json(&json!({"mode":"deterministic","rule_json":rule,"limit":limit}));
                let body = self.send(preview, Access::SignalDraft).await?;
                self.show_matches(&body, &["session_uid", "event_uid", "title", "reason"]);
            }
            Signals::Propose(args) => {
                let ProposeArgs {
                    rule,
                    name,
                    rationale,
                    description,
                    severity,
                    sample,
                } = *args;
                if sample.len() > 10 {
                    return Err(invalid("Supply at most 10 session UIDs with --sample."));
                }
                let proposal = self
                    .http
                    .post(self.url(&["signals", "proposals"])?)
                    .json(&json!({
                        "name": name, "mode": "deterministic", "rule_json": rule,
                        "rationale": rationale, "description": description, "severity": severity,
                        "sample_session_uids": sample, "proposed_by_source": "cli"
                    }));
                let body = self.send(proposal, Access::SignalDraft).await?;
                if self.json {
                    println!("{body:#}");
                } else {
                    println!(
                        "Proposed {} ({}). Matched {} of {} sessions.",
                        clean(&cell(&body["name"])),
                        clean(&cell(&body["proposal_id"])),
                        body["preview_matched_count"],
                        body["preview_scanned_count"]
                    );
                    println!(
                        "Pending owner or admin approval. Check with `tapekeep signals proposals`."
                    );
                }
            }
            Signals::Proposals { status, limit } => {
                let mut url = self.url(&["signals", "proposals"])?;
                url.query_pairs_mut()
                    .append_pair("status", &status)
                    .append_pair("limit", &limit.to_string());
                let body = self.send(self.http.get(url), Access::ProposalList).await?;
                if self.json {
                    println!("{body:#}");
                } else {
                    show_proposals(&body)?;
                }
            }
            Signals::Approve(changes) => {
                self.review(&changes.proposal_id, "approve", changes.as_ref())
                    .await?
            }
            Signals::Dismiss { proposal_id, note } => {
                self.review(&proposal_id, "dismiss", &note).await?
            }
            Signals::Backfill {
                rule,
                limit,
                no_costs,
            } => {
                let backfill = self
                    .http
                    .post(self.url(&["signals", "backfill"])?)
                    .timeout(BACKFILL_LIMIT)
                    .json(&BackfillRequest {
                        rule_id: rule,
                        limit: Some(limit.into()),
                        include_costs: Some(!no_costs),
                    });
                let body = self.read(backfill).await?;
                if self.json {
                    println!("{body:#}");
                } else {
                    let done = serde_json::from_value(body).map_err(map_anyhow_error)?;
                    println!("{}", backfilled(&done, !no_costs));
                }
            }
        }
        Ok(())
    }

    async fn items(&self, dataset: &str, for_run: bool) -> Result<Value> {
        let mut items = Vec::new();
        let mut seen = HashSet::new();
        let mut after: Option<String> = None;
        loop {
            let mut url = self.url(&["datasets", dataset, "items"])?;
            url.query_pairs_mut()
                .append_pair("limit", &ITEM_PAGE.to_string());
            if let Some(cursor) = &after {
                url.query_pairs_mut().append_pair("after", cursor);
            }
            let Value::Array(page) = self.read(self.http.get(url)).await? else {
                return Err(invalid(
                    "The archive did not return a list of dataset items.",
                ));
            };
            if for_run && items.len() + page.len() > MAX_CASES {
                return Err(invalid(
                    "A run can contain at most 5,000 cases. Split this dataset.",
                ));
            }
            let full = page.len() >= ITEM_PAGE;
            for item in page {
                let id = item["item_uid"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| invalid("The archive returned a case without an item UID."))?;
                if !seen.insert(id.to_owned()) {
                    return Err(invalid(
                        "The archive repeated a dataset item. Retry with a stable dataset.",
                    ));
                }
                items.push(item);
            }
            if !full {
                return Ok(Value::Array(items));
            }
            after = items
                .last()
                .and_then(|item| item["item_uid"].as_str())
                .map(str::to_owned);
        }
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
                self.show(&self.items(&dataset, false).await?, ITEM_FIELDS)
            }
        }
        Ok(())
    }

    async fn compare(&self, baseline: &str, candidate: &str) -> Result<Value> {
        let mut url = self.url(&["evals", "compare"])?;
        url.query_pairs_mut()
            .append_pair("baseline", baseline)
            .append_pair("candidate", candidate);
        self.read(self.http.get(url)).await
    }

    async fn run(&self, run: Run, config_dir: &Path, state_dir: &Path) -> Result<()> {
        if run.cmd.trim().is_empty() {
            return Err(invalid("Supply a nonempty command with --cmd."));
        }
        // Fail before launching the evaluator if we cannot submit the run.
        self.write_token()?;
        let items: Vec<Case> = serde_json::from_value(self.items(&run.dataset, true).await?)
            .map_err(map_anyhow_error)?;
        if items.is_empty() {
            return Err(invalid("The dataset has no cases to run."));
        }
        let redactor = load_redactor_with_mode(config_dir, state_dir, true)?;
        let mut results = Vec::with_capacity(items.len());
        let mut result_bytes = 0;
        for case in items {
            let result = runner::evaluate(&run, case, &redactor)
                .await
                .map_err(map_anyhow_error)?;
            // Stop retaining output as soon as a single atomic POST cannot fit.
            result_bytes += serde_json::to_vec(&result).map_err(map_anyhow_error)?.len();
            check_run_size(result_bytes)?;
            results.push(result);
        }
        let submission = Submission {
            dataset: &run.dataset,
            name: run.name.as_deref().unwrap_or(&run.dataset),
            model: run.model.as_deref(),
            git_sha: run.git_sha.as_deref(),
            baseline_run_uid: run.baseline.as_deref(),
            results,
        };
        let payload = serde_json::to_vec(&submission).map_err(map_anyhow_error)?;
        check_run_size(payload.len())?;
        let request = self
            .http
            .post(self.url(&["evals", "runs"])?)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(payload);
        let mut detail = self.send(request, Access::Write).await?;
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
const MAX_CASES: usize = 5_000;
const MAX_RUN_BYTES: usize = 16 * 1024 * 1024;
const ITEM_FIELDS: &[&str] = &[
    "item_uid",
    "source_session_uid",
    "source_event_uid",
    "title",
];

impl Commands {
    pub fn read_override(&self) -> Option<String> {
        let token = match self {
            Self::Signals { action: Some(act) }
                if matches!(
                    act.as_ref(),
                    Signals::Preview(_) | Signals::Propose(_) | Signals::Proposals { .. }
                ) =>
            {
                std::env::var("TAPEKEEP_READ_TOKEN").ok()
            }
            Self::Eval { action } => match action.as_ref() {
                Eval::Run(run) => run.read_token.clone(),
                Eval::Compare { .. } => None,
            },
            _ => None,
        };
        token.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty())
    }

    pub async fn execute(self, api: &Api, config_dir: &Path, state_dir: &Path) -> Result<()> {
        match self {
            Self::Sql { sql, format, limit } => api.sql(&sql, format, limit).await,
            Self::Signals { action } => api.signals(action.map_or(Signals::List, |a| *a)).await,
            Self::Score(mut score) => {
                let redactor = load_redactor_with_mode(config_dir, state_dir, true)?;
                let scrub = |text: String| redactor.scrub_text(&text, false).text;
                score.label = score.label.map(scrub);
                score.comment = score.comment.map(scrub);
                let mut body = serde_json::to_value(score.as_ref()).map_err(map_anyhow_error)?;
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
            Self::Dataset { action } => api.dataset(action.map_or(Dataset::List, |a| *a)).await,
            Self::Eval { action } => match *action {
                Eval::Run(run) => api.run(*run, config_dir, state_dir).await,
                Eval::Compare {
                    baseline_run_uid,
                    candidate_run_uid,
                } => {
                    let diff = api.compare(&baseline_run_uid, &candidate_run_uid).await?;
                    if api.json {
                        println!("{diff:#}");
                        Ok(())
                    } else {
                        show_comparison(diff)
                    }
                }
            },
        }
    }
}

fn check_run_size(bytes: usize) -> Result<()> {
    if bytes > MAX_RUN_BYTES {
        return Err(invalid(
            "Eval results exceed 16 MiB. Reduce evaluator output or split the dataset.",
        ));
    }
    Ok(())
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

fn show_proposals(body: &Value) -> Result<()> {
    let proposals = body["proposals"]
        .as_array()
        .ok_or_else(|| invalid("The archive did not return a list of proposals."))?;
    if proposals.is_empty() {
        println!("No proposals found.");
    }
    for proposal in proposals {
        let field = |name: &str| clean(&cell(&proposal[name]));
        println!(
            "{}  {}  {}  {}",
            field("proposal_id"),
            field("name"),
            field("severity"),
            field("status")
        );
        println!(
            "  {} via {} · matched {} of {} sessions",
            field("proposed_by_actor"),
            field("proposed_by_source"),
            field("preview_matched_count"),
            field("preview_scanned_count")
        );
        println!("  {}", field("rationale"));
        println!("  {}", crate::for_reader(&cell(&proposal["rule_json"])));
    }
    Ok(())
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
