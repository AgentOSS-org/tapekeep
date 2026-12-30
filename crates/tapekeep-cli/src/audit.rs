use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use tapekeep_harnesses::safe_fs::{is_left_out, rule_file_and_folder};
use tapekeep_harnesses::{
    AdapterTier, DiscoveredSource, DiscoveryConfig, adapter_for, discover_all,
};
use tapekeep_redact::{REDACTOR_VERSION, Redactor, TraceIgnore};
use tapekeep_schema::{EventRecord, HarnessKind, ToolStatus, UsageRecord, token_count};

use crate::prices::{self, LeftOut, PRICES_AS_OF, Request};
use crate::tables::{clean, for_reader};

#[derive(Debug, Clone, Serialize)]
pub struct AuditReport {
    pub redactor_version: String,
    pub ruleset_sha256: String,
    pub sources_scanned: usize,
    pub left_out: LeftOutSummary,
    pub total_sessions: usize,
    pub total_events: usize,
    pub total_bytes_on_disk: u64,
    pub total_input_tokens: i64,
    pub total_output_tokens: i64,
    pub total_cache_read_tokens: i64,
    pub total_cache_write_tokens: i64,
    pub total_reasoning_tokens: i64,
    pub cache_hit_ratio_pct: f64,
    pub est_api_equiv_usd: f64,
    pub est_cache_savings_usd: f64,
    pub prices_as_of: &'static str,
    pub not_priced: Vec<NotPriced>,
    pub expiring_claude_sessions: ExpiringAuditSummary,
    pub secret_exposure_total: u64,
    pub secret_exposure_files: usize,
    pub secrets_by_rule: BTreeMap<String, u64>,
    pub by_harness: Vec<HarnessAuditSummary>,
    pub by_model: Vec<ModelAuditSummary>,
    pub top_failures: Vec<FailureAuditItem>,
    pub unsupported_notes: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct LeftOutSummary {
    pub sessions_by_traceignore: usize,
    pub sessions_with_unclear_folder: usize,
    pub files_by_traceignore: usize,
}

impl LeftOutSummary {
    fn describe(&self) -> Option<String> {
        let parts = [
            (self.sessions_by_traceignore, "session", "by .traceignore"),
            (
                self.files_by_traceignore,
                "whole log file",
                "by .traceignore",
            ),
            (
                self.sessions_with_unclear_folder,
                "session",
                "whose folder is unknown or closed",
            ),
        ];
        let parts = parts.into_iter().filter(|(n, _, _)| *n > 0);
        let parts: Vec<_> = parts
            .map(|(n, what, why)| format!("{} {why}", count_of(n, what)))
            .collect();
        (!parts.is_empty()).then(|| {
            format!(
                "Left Out          : {} (not counted here)\n",
                parts.join(", ")
            )
        })
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ExpiringAuditSummary {
    pub retention_days: u64,
    pub window_days: u64,
    pub files_at_risk: usize,
    pub bytes_at_risk: u64,
    pub tokens_at_risk: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct HarnessAuditSummary {
    pub harness: String,
    pub sources: usize,
    pub sessions: usize,
    pub events: usize,
    pub bytes_on_disk: u64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub tool_errors: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelAuditSummary {
    pub model: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_hit_ratio_pct: f64,
    pub est_api_equiv_usd: Option<f64>,
    pub est_cache_savings_usd: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct NotPriced {
    pub reason: &'static str,
    pub detail: String,
    pub tokens: i64,
    pub models: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FailureAuditItem {
    pub harness: String,
    pub tool_name: String,
    pub error_fingerprint: String,
    pub sample_summary: String,
    pub occurrences: usize,
}

pub fn run_local_audit(
    dcfg: &DiscoveryConfig,
    redactor: &Redactor,
    global_ignore: &TraceIgnore,
    expiring_within_days: u64,
    claude_retention_days: Option<u64>,
) -> AuditReport {
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    run_local_audit_at(
        dcfg,
        redactor,
        global_ignore,
        expiring_within_days,
        claude_retention_days,
        now_secs,
    )
}

#[derive(Default)]
struct HarnessAcc {
    sources: usize,
    sessions: HashSet<String>,
    events: usize,
    bytes: u64,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_tokens: i64,
    tool_errors: usize,
}

struct UsageEntry {
    dedup_key: String,
    model: String,
    at: DateTime<Utc>,
    tokens: Tokens,
    write_5m: i64,
    write_1h: i64,
    is_fast: bool,
    is_us_only: bool,
    may_be_several: bool,
    has_special_tier: bool,
    hides_cached_part: bool,
    thinking: Thinking,
}

type Tokens = [i64; 5];

#[derive(Clone, Copy, PartialEq)]
enum Thinking {
    InOutput,
    Apart,
    Unclear,
}

impl UsageEntry {
    fn new(harness: HarnessKind, ev: &EventRecord, u: &UsageRecord) -> Self {
        let model = ev.model.as_deref().filter(|s| !s.is_empty());
        let raw: Value = match harness {
            HarnessKind::ClaudeCode | HarnessKind::Copilot => {
                serde_json::from_str(&ev.raw_verbatim_json).unwrap_or_default()
            }
            _ => Value::Null,
        };
        let logged = &raw["message"]["usage"];
        let writes = &logged["cache_creation"];
        let has_calls_apart = match harness {
            HarnessKind::Goose => !u.dedup_key.contains(":totals:"),
            HarnessKind::Copilot => raw["type"] == "session.usage_record",
            HarnessKind::Aider | HarnessKind::Grok => false,
            _ => true,
        };
        Self {
            dedup_key: u.dedup_key.clone(),
            model: model.unwrap_or("unknown").to_string(),
            at: ev.occurred_at,
            tokens: [
                u.input_tokens,
                u.output_tokens,
                u.cache_read_tokens,
                u.cache_write_tokens,
                u.reasoning_tokens,
            ],
            write_5m: token_count(writes["ephemeral_5m_input_tokens"].as_i64()),
            write_1h: token_count(writes["ephemeral_1h_input_tokens"].as_i64()),
            is_fast: logged["speed"] == "fast",
            is_us_only: logged["inference_geo"] == "us",
            may_be_several: !has_calls_apart,
            has_special_tier: logged["service_tier"]
                .as_str()
                .is_some_and(|tier| !matches!(tier, "" | "standard")),
            hides_cached_part: harness == HarnessKind::Cursor
                || (harness == HarnessKind::Copilot
                    && !matches!(
                        raw["type"].as_str(),
                        Some("session.usage_record" | "session.shutdown")
                    )),
            thinking: match harness {
                HarnessKind::GeminiCli | HarnessKind::OpenCode => Thinking::Apart,
                HarnessKind::Codex => Thinking::InOutput,
                _ => Thinking::Unclear,
            },
        }
    }

    fn keep_highest(&mut self, later: &Self) {
        for (mine, theirs) in self.tokens.iter_mut().zip(later.tokens) {
            *mine = (*mine).max(theirs);
        }
        self.write_5m = self.write_5m.max(later.write_5m);
        self.write_1h = self.write_1h.max(later.write_1h);
    }

    fn price(&self, bill: &mut Bill) {
        let [input, output, cache_read, cache_write, thinking] = self.tokens.map(|n| n.max(0));
        let all = input + output + cache_read + cache_write + thinking;
        if all == 0 {
            return;
        }
        let (write_5m, write_1h) = (self.write_5m.max(0), self.write_1h.max(0));
        let request = Request {
            at: self.at,
            input,
            output: match self.thinking {
                Thinking::Apart => output + thinking,
                Thinking::InOutput | Thinking::Unclear => output,
            },
            cache_read,
            write_5m,
            write_1h,
            write_unknown: (cache_write - write_5m - write_1h).max(0),
            is_fast: self.is_fast,
            is_us_only: self.is_us_only,
            may_be_several: self.may_be_several,
        };
        let cost = match prices::cost_of(&self.model, &request) {
            Err(why) => return bill.leave_out(why, &self.model, all),
            Ok(_) if self.has_special_tier => {
                return bill.leave_out(LeftOut::ServiceTier, &self.model, all);
            }
            Ok(_) if self.hides_cached_part => {
                return bill.leave_out(LeftOut::CachedPart, &self.model, all);
            }
            Ok(cost) => cost,
        };
        if request.write_unknown > 0 {
            bill.leave_out(LeftOut::CacheWrite, &self.model, request.write_unknown);
        }
        if self.thinking == Thinking::Unclear && thinking > 0 {
            bill.leave_out(LeftOut::Thinking, &self.model, thinking);
        }
        let sum = bill.by_model.entry(self.model.clone()).or_default();
        sum.0 += cost.usd;
        sum.1 += cost.cache_saved_usd;
    }
}

#[derive(Default)]
struct Bill {
    by_model: BTreeMap<String, (f64, f64)>,
    left_out: BTreeMap<LeftOut, BTreeMap<String, i64>>,
}

impl Bill {
    fn leave_out(&mut self, why: LeftOut, model: &str, tokens: i64) {
        let models = self.left_out.entry(why).or_default();
        *models.entry(model.to_string()).or_default() += tokens;
    }

    fn not_priced(self) -> Vec<NotPriced> {
        let named = |(why, by_model): (LeftOut, BTreeMap<String, i64>)| {
            let mut models: Vec<_> = by_model.into_iter().collect();
            models.sort_by_key(|(_, tokens)| std::cmp::Reverse(*tokens));
            NotPriced {
                reason: why.id(),
                detail: why.to_string(),
                tokens: models.iter().map(|(_, tokens)| tokens).sum(),
                models: models.into_iter().map(|(model, _)| model).collect(),
            }
        };
        self.left_out.into_iter().map(named).collect()
    }
}

pub(crate) struct Expiry {
    pub now_secs: u64,
    pub within_days: u64,
    pub retention_days: Option<u64>,
}

impl Expiry {
    pub fn is_near(&self, src: &DiscoveredSource) -> Option<bool> {
        if src.harness != HarnessKind::ClaudeCode {
            return Some(false);
        }
        let projects = src.path.ancestors().find(|p| p.ends_with("projects"));
        let days = match (self.retention_days, projects.and_then(Path::parent)) {
            (Some(days), _) => days,
            (None, folder) => days_that_claude_keeps(folder?)?,
        };
        let limit = days.saturating_sub(self.within_days).saturating_mul(86_400);
        let modified = std::fs::metadata(&src.path).ok()?.modified().ok()?;
        let modified = modified.duration_since(UNIX_EPOCH).ok()?.as_secs();
        Some(self.now_secs.saturating_sub(modified) >= limit)
    }
}

const DAYS_THAT_CLAUDE_KEEPS: u64 = 30;

#[cfg(target_os = "macos")]
const CLAUDE_SETTINGS_OF_THE_COMPANY: &str =
    "/Library/Application Support/ClaudeCode/managed-settings.json";
#[cfg(windows)]
const CLAUDE_SETTINGS_OF_THE_COMPANY: &str = "C:/Program Files/ClaudeCode/managed-settings.json";
#[cfg(not(any(target_os = "macos", windows)))]
const CLAUDE_SETTINGS_OF_THE_COMPANY: &str = "/etc/claude-code/managed-settings.json";

fn days_that_claude_keeps(folder: &Path) -> Option<u64> {
    let own = folder.join("settings.json");
    days_in_settings(&[Path::new(CLAUDE_SETTINGS_OF_THE_COMPANY), &own])
}

// why: settings that cannot be read may name another number, and then nobody knows it
fn days_in_settings(files: &[&Path]) -> Option<u64> {
    for file in files {
        let text = match std::fs::read_to_string(file) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        let settings: Value = serde_json::from_str(&text).ok()?;
        match &settings["cleanupPeriodDays"] {
            Value::Null => {}
            // why: Claude Code refuses 0 and then deletes nothing
            days => return days.as_u64().filter(|days| *days > 0),
        }
    }
    Some(DAYS_THAT_CLAUDE_KEEPS)
}

#[derive(Default)]
pub(crate) struct Requests {
    all: Vec<UsageEntry>,
    by_key: HashMap<String, usize>,
}

impl Requests {
    pub fn add_event(&mut self, harness: HarnessKind, ev: &EventRecord) {
        if let Some(u) = &ev.usage {
            self.add(UsageEntry::new(harness, ev, u));
        }
    }

    // why: Claude Code logs one message several times while its counts grow
    fn add(&mut self, u: UsageEntry) -> Tokens {
        let mut seen = Tokens::default();
        if let Some(&at) = self.by_key.get(&u.dedup_key) {
            seen = self.all[at].tokens;
            self.all[at].keep_highest(&u);
        } else {
            self.by_key.insert(u.dedup_key.clone(), self.all.len());
            self.all.push(u);
        }
        seen
    }

    fn bill(&self) -> Bill {
        let mut bill = Bill::default();
        for request in &self.all {
            request.price(&mut bill);
        }
        bill
    }

    pub fn cache_saved_usd(&self) -> f64 {
        round_cents(self.bill().by_model.values().map(|(_, saved)| saved).sum())
    }
}

const MARK: &str = "[REDACTED:";

fn marks_in<'a>(text: &'a str, marks: &mut HashSet<&'a str>) {
    let mut rest = text;
    while let Some(at) = rest.find(MARK) {
        rest = &rest[at + MARK.len()..];
        let Some(end) = rest.find(']') else { return };
        let mark = &rest[..end];
        let is_tag = |tag: &str| tag.len() == 8 && tag.bytes().all(|b| b.is_ascii_hexdigit());
        if mark.rsplit_once(':').is_some_and(|(_, tag)| is_tag(tag)) {
            marks.insert(mark);
        }
    }
}

// why: a mark that the log holds itself is no secret that stood there, but the readers have put their own into the text
pub(crate) fn marks_before(events: &[EventRecord]) -> HashSet<String> {
    let mut marks = HashSet::new();
    for ev in events {
        marks_in(&ev.raw_verbatim_json, &mut marks);
    }
    marks.into_iter().map(str::to_string).collect()
}

// why: a key stands in the text and in the raw line of a message, often in several messages, and it is one key to change
pub(crate) fn secrets_masked_in(
    events: &[EventRecord],
    before: &HashSet<String>,
) -> HashSet<String> {
    let mut marks = HashSet::new();
    if events.iter().any(|ev| ev.redaction_count > 0) {
        for ev in events {
            marks_in(&ev.text_body, &mut marks);
            marks_in(&ev.raw_verbatim_json, &mut marks);
        }
    }
    let new = marks.into_iter().filter(|mark| !before.contains(*mark));
    new.map(str::to_string).collect()
}

// why: one masked value can match several rules but counts only once
fn counts_by_rule(marks: &HashSet<String>) -> BTreeMap<String, u64> {
    let mut by_tag: BTreeMap<&str, &str> = BTreeMap::new();
    for (rule, tag) in marks.iter().filter_map(|mark| mark.rsplit_once(':')) {
        by_tag
            .entry(tag)
            .and_modify(|old| *old = (*old).min(rule))
            .or_insert(rule);
    }
    let mut counts = BTreeMap::new();
    for rule in by_tag.values() {
        *counts.entry((*rule).to_string()).or_default() += 1;
    }
    counts
}

pub(crate) fn is_password_or_key(mark: &str) -> bool {
    let rule = mark.split(':').next().unwrap_or_default();
    matches!(
        rule,
        "pem_private_key"
            | "pgp_private_key"
            | "anthropic_key"
            | "openai_key"
            | "aws_access_key"
            | "github_token"
            | "gitlab_token"
            | "stripe_key"
            | "slack_token"
            | "hf_token"
            | "tapekeep_token"
            | "jwt"
            | "copilot_token"
            | "auth_header"
            | "bearer_token"
            | "api_key_header"
            | "url_credentials"
            | "vendor_token"
            | "cursor_key"
            | "tool_key"
            | "cli_key"
            | "shell_secret"
            | "env_lookup"
            | "cli_password"
            | "env_secret"
            | "env_token"
            | "jwk_private"
            | "jwk_private_d"
            | "sign_in_token"
    )
}

struct SourceAuditResult {
    harness: String,
    bytes: u64,
    is_claude_expiring: bool,
    sessions: HashSet<String>,
    ruled_out: HashSet<String>,
    unclear: HashSet<String>,
    events: usize,
    tool_errors: usize,
    file_had_secret: bool,
    secrets: HashSet<String>,
    usage_entries: Vec<UsageEntry>,
    failures: BTreeMap<(String, String, String), (usize, String)>,
}

fn scan_single_source(
    src: &DiscoveredSource,
    redactor: &Redactor,
    expiry: &Expiry,
) -> Option<SourceAuditResult> {
    let adapter = adapter_for(src.harness)?;
    let harness = src.harness.as_str().to_string();

    let is_claude_expiring = expiry.is_near(src).unwrap_or(false);

    let mut sessions = HashSet::new();
    let mut ruled_out = HashSet::new();
    let mut unclear = HashSet::new();
    let mut events = 0usize;
    let mut tool_errors = 0usize;
    let mut secrets = HashSet::new();
    let mut usage_entries = Vec::new();
    let mut failures: BTreeMap<(String, String, String), (usize, String)> = BTreeMap::new();

    let mut position = None;
    loop {
        let mut out = match adapter.poll_incremental("audit", src, position.as_ref()) {
            Ok(out) => out,
            Err(_) if position.is_some() => break,
            Err(_) => return None,
        };
        for s in &out.sessions {
            let slug = s.repo_slug.as_deref();
            if rule_file_and_folder(slug).is_some() {
                ruled_out.insert(s.session_uid.clone());
            } else if is_left_out(slug) {
                unclear.insert(s.session_uid.clone());
            }
        }
        out.hold_back(src, None);
        sessions.extend(out.sessions.iter().map(|s| s.session_uid.clone()));
        let marks = marks_before(&out.events);
        for ev in &mut out.events {
            events += 1;
            sessions.insert(ev.session_uid.clone());

            // why: a failed scrub must never put raw data in the report
            if redactor.scrub_event(ev, false).is_err() {
                return None;
            }

            if let Some(u) = &ev.usage {
                usage_entries.push(UsageEntry::new(src.harness, ev, u));
            }

            if let Some(tc) = &ev.tool_call
                && matches!(
                    tc.status,
                    ToolStatus::Error | ToolStatus::Timeout | ToolStatus::Denied
                )
            {
                tool_errors += 1;
                let fp = tc
                    .error_fingerprint
                    .clone()
                    .unwrap_or_else(|| "unknown".into());
                let sample = tc
                    .error_summary
                    .clone()
                    .unwrap_or_else(|| ev.text_body.chars().take(120).collect());
                let key = (harness.clone(), tc.tool_name.clone(), fp);
                let f_entry = failures.entry(key).or_insert((0, sample));
                f_entry.0 += 1;
            }
        }
        secrets.extend(secrets_masked_in(&out.events, &marks));
        if !out.more {
            break;
        }
        position = out.next_checkpoint;
    }

    Some(SourceAuditResult {
        harness,
        bytes: src.size_bytes,
        is_claude_expiring,
        sessions,
        ruled_out,
        unclear,
        events,
        tool_errors,
        file_had_secret: !secrets.is_empty(),
        secrets,
        usage_entries,
        failures,
    })
}

pub fn run_local_audit_at(
    dcfg: &DiscoveryConfig,
    redactor: &Redactor,
    global_ignore: &TraceIgnore,
    expiring_within_days: u64,
    claude_retention_days: Option<u64>,
    now_epoch_secs: u64,
) -> AuditReport {
    let report = discover_all(dcfg);
    let expiry = Expiry {
        now_secs: now_epoch_secs,
        within_days: expiring_within_days,
        retention_days: claude_retention_days,
    };
    let claude_dir = dcfg.claude_config_dir.clone();
    let claude_dir = claude_dir.unwrap_or_else(|| dcfg.home_dir.join(".claude"));
    let retention_days = claude_retention_days.or_else(|| days_that_claude_keeps(&claude_dir));

    let mut unsupported_notes: Vec<_> = report
        .closed
        .iter()
        .map(|c| {
            format!(
                "{}: Tapekeep may not open {}",
                c.harness.as_str(),
                c.path.display()
            )
        })
        .collect();
    let mut eligible: Vec<DiscoveredSource> = Vec::new();
    let mut files_by_traceignore = 0usize;
    for src in report.sources {
        if src.tier == AdapterTier::Tier3UnsupportedPassive {
            unsupported_notes.push(format!("{}: {}", src.harness.as_str(), src.note));
            continue;
        }
        if global_ignore.is_ignored(&src.path.to_string_lossy()) {
            files_by_traceignore += 1;
            continue;
        }
        eligible.push(src);
    }

    // why: process largest files first so dynamic work-stealing avoids tail stragglers across cores
    let mut indexed: Vec<(usize, DiscoveredSource)> = eligible.into_iter().enumerate().collect();
    indexed.sort_by_key(|(_, s)| std::cmp::Reverse(s.size_bytes));
    let total_eligible = indexed.len();
    let show_progress = std::io::stderr().is_terminal() && total_eligible > 4;

    let worker_count = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
        .clamp(1, 8)
        .min(total_eligible.max(1));

    let next_idx = AtomicUsize::new(0);
    let done_count = AtomicUsize::new(0);
    let indexed_ref = &indexed;
    let expiry_ref = &expiry;
    let mut per_source: Vec<(usize, SourceAuditResult)> = Vec::with_capacity(total_eligible);

    if worker_count <= 1 {
        for (orig_idx, src) in indexed_ref {
            if let Some(res) = scan_single_source(src, redactor, &expiry) {
                per_source.push((*orig_idx, res));
            }
        }
    } else {
        let mut batches: Vec<Vec<(usize, SourceAuditResult)>> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(worker_count);
            for _ in 0..worker_count {
                let next_ref = &next_idx;
                let done_ref = &done_count;
                handles.push(scope.spawn(move || {
                    let mut local = Vec::new();
                    loop {
                        let i = next_ref.fetch_add(1, Ordering::Relaxed);
                        if i >= indexed_ref.len() {
                            break;
                        }
                        let (orig_idx, ref src) = indexed_ref[i];
                        if let Some(res) = scan_single_source(src, redactor, expiry_ref) {
                            local.push((orig_idx, res));
                        }
                        let done = done_ref.fetch_add(1, Ordering::Relaxed) + 1;
                        if show_progress && (done.is_multiple_of(8) || done == total_eligible) {
                            let _ = write!(
                                std::io::stderr(),
                                "\rScanning local traces: {done}/{total_eligible} files..."
                            );
                            let _ = std::io::stderr().flush();
                        }
                    }
                    local
                }));
            }
            handles.into_iter().filter_map(|h| h.join().ok()).collect()
        });
        if show_progress {
            let _ = write!(std::io::stderr(), "\r{}\r", " ".repeat(56));
            let _ = std::io::stderr().flush();
        }
        for batch in batches.drain(..) {
            per_source.extend(batch);
        }
    }
    per_source.sort_by_key(|(orig_idx, _)| *orig_idx);

    let mut sources_scanned = 0usize;
    let mut total_bytes_on_disk = 0u64;
    let mut all_sessions: HashSet<String> = HashSet::new();
    let mut requests = Requests::default();
    let mut total_events = 0usize;
    let mut total_input = 0i64;
    let mut total_output = 0i64;
    let mut total_cache_read = 0i64;
    let mut total_cache_write = 0i64;
    let mut total_reasoning = 0i64;
    let mut secrets = HashSet::new();
    let mut secret_exposure_files = 0usize;
    let mut expiring = ExpiringAuditSummary {
        retention_days: retention_days.unwrap_or(DAYS_THAT_CLAUDE_KEEPS),
        window_days: expiring_within_days,
        ..ExpiringAuditSummary::default()
    };
    let mut harness_acc: BTreeMap<String, HarnessAcc> = BTreeMap::new();
    let mut model_acc: BTreeMap<String, (i64, i64, i64, i64)> = BTreeMap::new();
    let mut failure_acc: BTreeMap<(String, String, String), (usize, String)> = BTreeMap::new();

    let mut ruled_out: HashSet<String> = HashSet::new();
    let mut unclear: HashSet<String> = HashSet::new();

    for (_, res) in per_source {
        let is_left_out = !res.ruled_out.is_empty() || !res.unclear.is_empty();
        ruled_out.extend(res.ruled_out);
        unclear.extend(res.unclear);
        // why: a log of which nothing is counted must not add its size or say that it expires
        if is_left_out && res.events == 0 {
            continue;
        }
        sources_scanned += 1;
        total_bytes_on_disk += res.bytes;
        total_events += res.events;

        let h_entry = harness_acc.entry(res.harness.clone()).or_default();
        h_entry.sources += 1;
        h_entry.bytes += res.bytes;
        h_entry.events += res.events;
        h_entry.tool_errors += res.tool_errors;
        for sid in res.sessions {
            all_sessions.insert(sid.clone());
            h_entry.sessions.insert(sid);
        }

        if res.file_had_secret {
            secret_exposure_files += 1;
        }
        secrets.extend(res.secrets);

        let mut file_tokens = 0i64;
        for u in res.usage_entries {
            let (model, tokens) = (u.model.clone(), u.tokens);
            let seen = requests.add(u);
            let [input, output, cache_read, cache_write, reasoning] =
                std::array::from_fn(|i| (tokens[i] - seen[i]).max(0));

            total_input += input;
            total_output += output;
            total_cache_read += cache_read;
            total_cache_write += cache_write;
            total_reasoning += reasoning;
            h_entry.input_tokens += input;
            h_entry.output_tokens += output;
            h_entry.cache_read_tokens += cache_read;
            file_tokens += input + output + cache_read;

            let m_entry = model_acc.entry(model).or_insert((0, 0, 0, 0));
            m_entry.0 += input;
            m_entry.1 += output;
            m_entry.2 += cache_read;
            m_entry.3 += cache_write;
        }

        for (k, (cnt, sample)) in res.failures {
            let f_entry = failure_acc.entry(k).or_insert((0, sample));
            f_entry.0 += cnt;
        }

        if res.is_claude_expiring {
            expiring.files_at_risk += 1;
            expiring.bytes_at_risk += res.bytes;
            expiring.tokens_at_risk += file_tokens;
        }
    }

    let total_prompt_tokens = total_input + total_cache_read + total_cache_write;
    let cache_hit_ratio_pct = if total_prompt_tokens > 0 {
        (total_cache_read as f64 / total_prompt_tokens as f64) * 100.0
    } else {
        0.0
    };

    let mut by_harness: Vec<HarnessAuditSummary> = harness_acc
        .into_iter()
        .map(|(h, acc)| HarnessAuditSummary {
            harness: h,
            sources: acc.sources,
            sessions: acc.sessions.len(),
            events: acc.events,
            bytes_on_disk: acc.bytes,
            input_tokens: acc.input_tokens,
            output_tokens: acc.output_tokens,
            cache_read_tokens: acc.cache_read_tokens,
            tool_errors: acc.tool_errors,
        })
        .collect();
    by_harness.sort_by_key(|a| std::cmp::Reverse(a.events));

    let bill = requests.bill();
    let total_est_api_usd = bill.by_model.values().map(|(usd, _)| usd).sum();
    let total_est_cache_savings_usd = bill.by_model.values().map(|(_, saved)| saved).sum();
    let mut by_model: Vec<ModelAuditSummary> = model_acc
        .into_iter()
        .map(|(m, (inp, outp, cr, cw))| {
            let denom = inp + cr + cw;
            let pct = if denom > 0 {
                (cr as f64 / denom as f64) * 100.0
            } else {
                0.0
            };
            let cost = bill.by_model.get(&m);
            ModelAuditSummary {
                model: m,
                input_tokens: inp,
                output_tokens: outp,
                cache_read_tokens: cr,
                cache_hit_ratio_pct: (pct * 10.0).round() / 10.0,
                est_api_equiv_usd: cost.map(|(usd, _)| round_cents(*usd)),
                est_cache_savings_usd: cost.map(|(_, saved)| round_cents(*saved)),
            }
        })
        .collect();
    by_model.sort_by(|a, b| {
        (b.input_tokens + b.output_tokens + b.cache_read_tokens)
            .cmp(&(a.input_tokens + a.output_tokens + a.cache_read_tokens))
    });

    let mut top_failures: Vec<FailureAuditItem> = failure_acc
        .into_iter()
        .map(|((h, t, fp), (occ, sample))| FailureAuditItem {
            harness: h,
            tool_name: t,
            error_fingerprint: fp,
            sample_summary: sample,
            occurrences: occ,
        })
        .collect();
    top_failures.sort_by_key(|a| std::cmp::Reverse(a.occurrences));
    top_failures.truncate(5);

    let secrets_by_rule = counts_by_rule(&secrets);
    let secret_exposure_total = secrets_by_rule.values().copied().sum();

    AuditReport {
        redactor_version: REDACTOR_VERSION.to_string(),
        ruleset_sha256: redactor.ruleset_sha256().to_string(),
        sources_scanned,
        left_out: LeftOutSummary {
            sessions_by_traceignore: ruled_out.len(),
            sessions_with_unclear_folder: unclear.difference(&ruled_out).count(),
            files_by_traceignore,
        },
        total_sessions: all_sessions.len(),
        total_events,
        total_bytes_on_disk,
        total_input_tokens: total_input,
        total_output_tokens: total_output,
        total_cache_read_tokens: total_cache_read,
        total_cache_write_tokens: total_cache_write,
        total_reasoning_tokens: total_reasoning,
        cache_hit_ratio_pct: (cache_hit_ratio_pct * 10.0).round() / 10.0,
        est_api_equiv_usd: round_cents(total_est_api_usd),
        est_cache_savings_usd: round_cents(total_est_cache_savings_usd),
        prices_as_of: PRICES_AS_OF,
        not_priced: bill.not_priced(),
        expiring_claude_sessions: expiring,
        secret_exposure_total,
        secret_exposure_files,
        secrets_by_rule,
        by_harness,
        by_model,
        top_failures,
        unsupported_notes,
    }
}

pub fn format_audit_report(r: &AuditReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Tapekeep Local Trace Audit (redactor v{}, ruleset {}...)\n",
        r.redactor_version,
        &r.ruleset_sha256[..12.min(r.ruleset_sha256.len())]
    ));
    out.push_str("100% local read-only scan · 0 bytes uploaded · 0 files modified\n");
    out.push_str(&format!("{}\n", "=".repeat(78)));

    if r.sources_scanned == 0 {
        if let Some(left_out) = r.left_out.describe() {
            out.push_str("No local sessions to report on.\n");
            out.push_str(&left_out);
            return out;
        }
        out.push_str("No local coding-harness session files found.\n");
        out.push_str("Tip: run `tapekeep harnesses` to view standard paths or `tapekeep harnesses add` to add custom folders.\n");
        return out;
    }

    if r.expiring_claude_sessions.files_at_risk > 0 {
        out.push_str(&format!(
            "EXPIRING SOON: {} Claude Code session file(s) ({}, {} tokens) are within {}d of the {}d cleanupPeriodDays sweep.\n",
            r.expiring_claude_sessions.files_at_risk,
            fmt_bytes(r.expiring_claude_sessions.bytes_at_risk),
            fmt_num(r.expiring_claude_sessions.tokens_at_risk),
            r.expiring_claude_sessions.window_days,
            r.expiring_claude_sessions.retention_days,
        ));
        out.push_str(&format!("{}\n", "-".repeat(78)));
    }

    out.push_str(&format!(
        "Archive Footprint : {} sessions · {} events · {} across {} source(s)\n",
        r.total_sessions,
        r.total_events,
        fmt_bytes(r.total_bytes_on_disk),
        r.sources_scanned
    ));
    if let Some(left_out) = r.left_out.describe() {
        out.push_str(&left_out);
    }
    out.push_str(&format!(
        "Token Forensics   : {} in · {} out · {} cache-read ({:.1}% prompt cache hit)\n",
        fmt_num(r.total_input_tokens),
        fmt_num(r.total_output_tokens),
        fmt_num(r.total_cache_read_tokens),
        r.cache_hit_ratio_pct
    ));
    if r.est_api_equiv_usd > 0.0 || r.est_cache_savings_usd > 0.0 {
        out.push_str(&format!(
            "Est. API Equiv*   : ${:.2} at list prices of {} (prompt cache saved ~${:.2})\n",
            r.est_api_equiv_usd, r.prices_as_of, r.est_cache_savings_usd
        ));
    }
    for n in &r.not_priced {
        out.push_str(&format!("  Not counted     : {}\n", not_priced_line(n)));
    }
    out.push_str(&format!(
        "Redaction Matches : {} distinct match(es) across {} local file(s) (scrubbed on spool)\n",
        r.secret_exposure_total, r.secret_exposure_files
    ));

    if !r.secrets_by_rule.is_empty() {
        let mut pairs: Vec<(&String, &u64)> = r.secrets_by_rule.iter().collect();
        pairs.sort_by(|a, b| b.1.cmp(a.1));
        let summary: Vec<String> = pairs
            .into_iter()
            .take(6)
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        out.push_str(&format!("  Matched rules   : {}\n", summary.join(", ")));
    }

    out.push_str(&format!(
        "\n{:<14} {:>8} {:>9} {:>10} {:>10} {:>10} {:>7}\n",
        "HARNESS", "SESSIONS", "EVENTS", "DISK", "IN TOK", "OUT TOK", "ERRORS"
    ));
    out.push_str(&format!("{}\n", "-".repeat(78)));
    for h in &r.by_harness {
        out.push_str(&format!(
            "{:<14} {:>8} {:>9} {:>10} {:>10} {:>10} {:>7}\n",
            h.harness,
            h.sessions,
            h.events,
            fmt_bytes(h.bytes_on_disk),
            fmt_num(h.input_tokens),
            fmt_num(h.output_tokens),
            h.tool_errors
        ));
    }

    if !r.by_model.is_empty() {
        out.push_str(&format!(
            "\n{:<32} {:>10} {:>10} {:>12} {:>10}\n",
            "MODEL", "IN TOK", "OUT TOK", "CACHE READ", "CACHE HIT"
        ));
        out.push_str(&format!("{}\n", "-".repeat(78)));
        for m in r.by_model.iter().take(6) {
            out.push_str(&format!(
                "{:<32} {:>10} {:>10} {:>12} {:>9.1}%\n",
                truncate_label(&m.model, 32),
                fmt_num(m.input_tokens),
                fmt_num(m.output_tokens),
                fmt_num(m.cache_read_tokens),
                m.cache_hit_ratio_pct
            ));
        }
    }

    if !r.top_failures.is_empty() {
        out.push_str("\nTop Recurring Tool Failures (scrubbed):\n");
        for f in &r.top_failures {
            out.push_str(&format!(
                "  [{:>3}x] {:<12} {:<16} {}\n",
                f.occurrences,
                f.harness,
                truncate_label(&f.tool_name, 16),
                truncate_label(&f.sample_summary, 42)
            ));
        }
    }

    if !r.unsupported_notes.is_empty() {
        out.push_str("\nNot In This Report:\n");
        for n in &r.unsupported_notes {
            out.push_str(&format!("  - {n}\n"));
        }
    }

    if r.est_api_equiv_usd > 0.0 || r.est_cache_savings_usd > 0.0 {
        out.push_str(
            "\n* What the same tokens cost on the makers' APIs at standard rates, not your invoice.\n",
        );
        out.push_str(
            "  Not included: batch discounts, cache storage, tool fees, regional prices (except Anthropic's US-only).\n",
        );
    }
    out.push_str(&format!(
        "\nNext step: run `{}` for a solo local vault at http://127.0.0.1:7620/sessions,\n",
        crate::local_server::UP
    ));
    out.push_str("`tapekeep connect` for a shared team server, or `tapekeep audit --share` for a shareable card.\n");
    // why: tool names, errors and paths come from the logs
    for_reader(&out)
}

pub fn format_audit_share_card(r: &AuditReport) -> String {
    let inner = 62usize;
    let border = format!("+{}+\n", "-".repeat(inner));
    let row = |s: &str| -> String {
        let spaced: String = s
            .chars()
            .map(|c| {
                if c == '\n' || c == '\r' || c == '\t' {
                    ' '
                } else {
                    c
                }
            })
            .collect();
        let clean = for_reader(&spaced);
        let max_w = inner - 4;
        let mut trunc: String = clean.chars().take(max_w).collect();
        if clean.chars().count() > max_w && max_w > 1 {
            trunc.pop();
            trunc.push('…');
        }
        let pad = max_w.saturating_sub(trunc.chars().count());
        format!("|  {trunc}{}  |\n", " ".repeat(pad))
    };

    let mut out = String::new();
    out.push_str(&border);
    out.push_str(&row(
        "TAPEKEEP LOCAL AUDIT · 0 bytes uploaded · paths stripped",
    ));
    out.push_str(&border);

    if r.sources_scanned == 0 {
        out.push_str(&row(
            "No local AI coding-harness traces found on this host.",
        ));
        out.push_str(&border);
        return out;
    }

    let harnesses: Vec<&str> = r.by_harness.iter().map(|h| h.harness.as_str()).collect();
    out.push_str(&row(&format!(
        "Harnesses  : {} ({} active)",
        harnesses.join(", "),
        harnesses.len()
    )));
    out.push_str(&row(&format!(
        "Footprint  : {} sessions · {} events · {}",
        r.total_sessions,
        r.total_events,
        fmt_bytes(r.total_bytes_on_disk)
    )));
    out.push_str(&row(&format!(
        "Tokens     : {} in · {} out · {:.1}% cache hit",
        fmt_num(r.total_input_tokens),
        fmt_num(r.total_output_tokens),
        r.cache_hit_ratio_pct
    )));
    if r.est_api_equiv_usd > 0.0 || r.est_cache_savings_usd > 0.0 {
        out.push_str(&row(&format!(
            "API Equiv* : ${:.2} (cache saved ~${:.2})",
            r.est_api_equiv_usd, r.est_cache_savings_usd
        )));
    }
    // why: people post this card, and a private model's name can say who they work for
    let unknown = r
        .not_priced
        .iter()
        .find(|n| n.reason == LeftOut::UnknownModel.id());
    if let Some(n) = unknown {
        out.push_str(&row(&format!(
            "             {} without a known price not counted",
            count_of(n.models.len(), "model")
        )));
    }
    let others: i64 =
        r.not_priced.iter().map(|n| n.tokens).sum::<i64>() - unknown.map_or(0, |n| n.tokens);
    if others > 0 {
        out.push_str(&row(&format!(
            "             {} other tokens not counted",
            fmt_num(others)
        )));
    }
    if r.expiring_claude_sessions.files_at_risk > 0 {
        out.push_str(&row(&format!(
            "Expiring   : ! {} Claude file(s) expire in <={}d ({}d sweep)",
            r.expiring_claude_sessions.files_at_risk,
            r.expiring_claude_sessions.window_days,
            r.expiring_claude_sessions.retention_days
        )));
    } else {
        out.push_str(&row(&format!(
            "Expiring   : 0 Claude files within {}d sweep window",
            r.expiring_claude_sessions.window_days
        )));
    }
    if r.secret_exposure_total > 0 {
        out.push_str(&row(&format!(
            "Matches    : ! {} distinct match(es) on disk (not printed)",
            r.secret_exposure_total
        )));
        let mut pairs: Vec<(&String, &u64)> = r.secrets_by_rule.iter().collect();
        pairs.sort_by(|a, b| b.1.cmp(a.1));
        let top_rules: Vec<String> = pairs
            .into_iter()
            .take(4)
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        out.push_str(&row(&format!("             {}", top_rules.join(", "))));
    } else {
        out.push_str(&row("Matches    : 0 redaction matches detected"));
    }
    out.push_str(&border);
    out.push_str(&row(&format!(
        "* List prices of {}, not a billed invoice.",
        r.prices_as_of
    )));
    out.push_str(&row("Run yours: tapekeep audit --share (tapekeep.dev)"));
    out.push_str(&border);
    out
}

fn round_cents(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn count_of(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

fn not_priced_line(n: &NotPriced) -> String {
    let mut names: Vec<String> = n
        .models
        .iter()
        .take(5)
        .map(|m| truncate_label(m, 40))
        .collect();
    if n.models.len() > names.len() {
        names.push(format!("{} more", n.models.len() - names.len()));
    }
    let names = names.join(", ");
    if n.reason == LeftOut::UnknownModel.id() {
        let models = count_of(n.models.len(), "model");
        return format!(
            "{models} without a known price ({} tokens): {names}",
            fmt_num(n.tokens)
        );
    }
    format!("{} tokens {}: {names}", fmt_num(n.tokens), n.detail)
}

fn fmt_bytes(b: u64) -> String {
    if b >= 1024 * 1024 * 1024 {
        format!("{:.1} GiB", b as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if b >= 1024 * 1024 {
        format!("{:.1} MiB", b as f64 / (1024.0 * 1024.0))
    } else if b >= 1024 {
        format!("{:.1} KiB", b as f64 / 1024.0)
    } else {
        format!("{b} B")
    }
}

fn fmt_num(n: i64) -> String {
    let abs = n.unsigned_abs();
    if abs >= 1_000_000_000 {
        format!("{:.1}B", n as f64 / 1_000_000_000.0)
    } else if abs >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if abs >= 1_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn truncate_label(s: &str, max_chars: usize) -> String {
    let clean = clean(s);
    let mut out: String = clean.chars().take(max_chars).collect();
    if clean.chars().count() > max_chars && max_chars > 1 {
        out.pop();
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use tapekeep_redact::RedactionPolicy;
    use tempfile::tempdir;

    #[test]
    fn the_days_come_from_the_settings_and_unreadable_settings_say_nothing() {
        let dir = tempdir().unwrap();
        let file = |name: &str, text: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            path
        };
        let missing = dir.path().join("missing.json");
        let own = file("own.json", r#"{"cleanupPeriodDays": 365}"#);
        let silent = file("silent.json", r#"{"model": "x"}"#);
        let company = file("company.json", r#"{"cleanupPeriodDays": 10}"#);
        let broken = file("broken.json", "{ // a note");
        assert_eq!(days_in_settings(&[&missing, &missing]), Some(30));
        assert_eq!(days_in_settings(&[&missing, &own]), Some(365));
        assert_eq!(days_in_settings(&[&silent, &own]), Some(365));
        assert_eq!(days_in_settings(&[&company, &own]), Some(10));
        assert_eq!(days_in_settings(&[&missing, &broken]), None);
        let zero = file("zero.json", r#"{"cleanupPeriodDays": 0}"#);
        assert_eq!(days_in_settings(&[&missing, &zero]), None);
    }

    fn only_claude_in(dir: &Path) -> DiscoveryConfig {
        DiscoveryConfig {
            home_dir: dir.to_path_buf(),
            claude_config_dir: Some(dir.to_path_buf()),
            codex_home: None,
            cursor_user_dir: None,
            vscode_user_dir: None,
            cline_sessions_dir: None,
            opencode_data_dir: None,
            kilo_data_dir: None,
            gemini_dir: None,
            pi_agent_dir: None,
            amp_data_dir: None,
            goose_data_dir: None,
            windsurf_dir: None,
            workspace_roots: vec![],
            extra_harness_dirs: BTreeMap::new(),
        }
    }

    #[test]
    fn audit_computes_deduped_tokens_cache_hit_expiry_and_secret_counts_without_leaking() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("projects/-code-app");
        std::fs::create_dir_all(&proj).unwrap();
        let file = proj.join("sess-audit.jsonl");

        let sample_tok = format!("sk-ant-api03-{}", "x".repeat(26));
        let l1 = format!(
            r#"{{"type":"user","uuid":"u1","timestamp":"2026-12-01T10:00:00Z","sessionId":"s1","message":{{"role":"user","content":"Check {sample_tok}"}}}}"#
        );
        let l2 = r#"{"type":"assistant","uuid":"u2","timestamp":"2026-12-01T10:00:01Z","sessionId":"s1","message":{"id":"m1","role":"assistant","model":"claude-opus-4-6","content":[{"type":"thinking","thinking":"plan"}],"usage":{"input_tokens":100000,"output_tokens":10,"cache_read_input_tokens":900000}}}"#;
        let l3 = r#"{"type":"assistant","uuid":"u3","timestamp":"2026-12-01T10:00:02Z","sessionId":"s1","message":{"id":"m1","role":"assistant","model":"claude-opus-4-6","content":[{"type":"text","text":"done"}],"usage":{"input_tokens":100000,"output_tokens":50000,"cache_read_input_tokens":900000}}}"#;
        std::fs::write(&file, format!("{l1}\n{l2}\n{l3}\n")).unwrap();

        let cfg = only_claude_in(dir.path());
        let redactor = Redactor::compile(&RedactionPolicy::default(), [3u8; 32]).unwrap();
        let file_mtime = std::fs::metadata(&file)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let simulated_now = file_mtime + 25 * 86_400;
        let report = run_local_audit_at(
            &cfg,
            &redactor,
            &TraceIgnore::empty(),
            7,
            Some(30),
            simulated_now,
        );

        assert_eq!(report.total_sessions, 1);
        assert_eq!(report.total_events, 3);
        assert_eq!(report.total_input_tokens, 100_000);
        assert_eq!(report.total_output_tokens, 50_000);
        assert_eq!(report.total_cache_read_tokens, 900_000);
        assert_eq!(report.cache_hit_ratio_pct, 90.0);
        assert_eq!(report.expiring_claude_sessions.files_at_risk, 1);
        assert!(report.secret_exposure_total >= 1);
        assert!(report.secrets_by_rule.contains_key("anthropic_key"));

        let rendered = format_audit_report(&report);
        assert!(!rendered.contains(&sample_tok));
        assert!(rendered.contains("EXPIRING SOON"));
        assert!(rendered.contains("90.0%"));
        assert!(report.est_api_equiv_usd > 0.0);
        assert!(report.est_cache_savings_usd > 0.0);

        let card = format_audit_share_card(&report);
        assert!(!card.contains(&sample_tok));
        assert!(!card.contains("sess-audit.jsonl"));
        assert!(!card.contains("-code-app"));
        assert!(card.contains("TAPEKEEP LOCAL AUDIT"));
        assert!(card.contains("claude-code"));
        assert!(card.contains("anthropic_key="));
        assert!(card.contains("* List prices of 2026-12-22, not a billed invoice."));
    }

    #[test]
    fn folders_that_traceignore_excludes_are_left_out_and_counted() {
        let dir = tempdir().unwrap();
        let logs = dir.path().join("projects/-code");
        std::fs::create_dir_all(&logs).unwrap();
        for (name, tool) in [("open", "Bash"), ("nda", "Secret\u{1b}[31mTool")] {
            let folder = dir.path().join(name);
            std::fs::create_dir_all(&folder).unwrap();
            let line = |uuid: &str, role: &str, content: Value| {
                serde_json::json!({"type": role, "uuid": format!("{name}-{uuid}"), "sessionId": name,
                    "timestamp": "2026-12-01T10:00:00Z", "cwd": folder,
                    "message": {"id": format!("{name}-{uuid}"), "role": role, "content": content}})
                .to_string()
            };
            let call =
                serde_json::json!([{"type": "tool_use", "id": "t", "name": tool, "input": {}}]);
            let result = serde_json::json!([{"type": "tool_result", "tool_use_id": "t", "is_error": true,
                "content": "failed \u{1b}]52;c;eA==\u{7} here"}]);
            let log = [
                line("1", "user", "hello".into()),
                line("2", "assistant", call),
                line("3", "user", result),
            ];
            std::fs::write(logs.join(format!("{name}.jsonl")), log.join("\n") + "\n").unwrap();
        }
        let redactor = Redactor::compile(&RedactionPolicy::default(), [3u8; 32]).unwrap();
        let cfg = only_claude_in(dir.path());
        let audit = |ignore: &TraceIgnore| run_local_audit_at(&cfg, &redactor, ignore, 7, None, 0);

        let all = audit(&TraceIgnore::empty());
        assert_eq!((all.sources_scanned, all.total_sessions), (2, 2));
        let shown = format_audit_report(&all);
        assert!(!shown.contains("Left Out"), "{shown}");
        assert!(!shown.contains(['\u{1b}', '\u{7}']), "{shown:?}");

        std::fs::write(dir.path().join("nda/.traceignore"), "*\n").unwrap();
        let some = audit(&TraceIgnore::empty());
        assert_eq!((some.sources_scanned, some.total_sessions), (1, 1));
        assert_eq!(some.left_out.sessions_by_traceignore, 1);
        assert_eq!(some.left_out.sessions_with_unclear_folder, 0);
        assert!(some.total_bytes_on_disk < all.total_bytes_on_disk);
        let shown = format_audit_report(&some);
        assert!(
            shown.contains("Left Out          : 1 session by .traceignore"),
            "{shown}"
        );
        assert!(!shown.contains("Secret"), "{shown}");

        let none = audit(&TraceIgnore::from_lines("*.jsonl\n").unwrap());
        assert_eq!(none.left_out.files_by_traceignore, 2);
        let shown = format_audit_report(&none);
        assert!(
            shown.contains("2 whole log files by .traceignore"),
            "{shown}"
        );
    }

    #[test]
    fn the_same_value_under_two_rules_counts_once() {
        let marks = [
            "github_token:abcdef12",
            "env_secret:abcdef12",
            "jwt:00000001",
        ]
        .map(str::to_string)
        .into_iter()
        .collect();
        let counts = counts_by_rule(&marks);
        assert_eq!(counts.values().sum::<u64>(), 2);
        assert_eq!(counts.get("env_secret"), Some(&1));
        assert!(!counts.contains_key("github_token"));
    }

    #[test]
    fn generic_matches_are_labeled_as_matches() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("projects/-code-app");
        std::fs::create_dir_all(&proj).unwrap();
        let line = serde_json::json!({"type": "user", "uuid": "pii-1", "timestamp": "2026-12-01T10:00:00Z",
            "sessionId": "pii", "message": {"role": "user", "content": "4111 1111 1111 1111"}});
        std::fs::write(proj.join("pii.jsonl"), format!("{line}\n")).unwrap();
        let redactor = Redactor::compile(&RedactionPolicy::default(), [3u8; 32]).unwrap();
        let report = run_local_audit_at(
            &only_claude_in(dir.path()),
            &redactor,
            &TraceIgnore::empty(),
            7,
            None,
            0,
        );
        assert_eq!(report.secret_exposure_total, 1);
        assert_eq!(report.secret_exposure_files, 1);
        assert_eq!(report.secrets_by_rule.get("credit_card"), Some(&1));
        let shown = format_audit_report(&report);
        assert!(shown.contains("Redaction Matches : 1 distinct match(es)"));
        assert!(!shown.contains("Plaintext Secrets"));
        assert!(!shown.contains("4111"));
    }

    #[test]
    fn a_secret_counts_once_however_often_the_logs_hold_it() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("projects/-code-app");
        std::fs::create_dir_all(&proj).unwrap();
        let [key, other] = ["x", "y"].map(|c| format!("sk-ant-api03-{}", c.repeat(26)));
        let token = format!("ghp_{}", "z1".repeat(18));
        let log = |name: &str, texts: &[String]| {
            let lines = texts.iter().enumerate().map(|(n, text)| {
                let line = serde_json::json!({"type": "user", "uuid": format!("{name}-{n}"), "timestamp": "2026-12-01T10:00:00Z",
                    "sessionId": name, "message": {"role": "user", "content": text}});
                format!("{line}\n")
            });
            std::fs::write(
                proj.join(format!("{name}.jsonl")),
                lines.collect::<String>(),
            )
            .unwrap();
        };
        log(
            "a",
            &[
                format!("use {key}"),
                format!("{key} and {key}"),
                format!("now {other}"),
            ],
        );
        log("b", &[format!("again {key} with {token}")]);
        log(
            "c",
            &["an old mark [REDACTED:jwt:11111111] and nothing else".into()],
        );

        let redactor = Redactor::compile(&RedactionPolicy::default(), [3u8; 32]).unwrap();
        let cfg = only_claude_in(dir.path());
        let report = run_local_audit_at(&cfg, &redactor, &TraceIgnore::empty(), 7, Some(30), 0);
        let by_rule: Vec<_> = report
            .secrets_by_rule
            .iter()
            .map(|(rule, n)| (rule.as_str(), *n))
            .collect();
        assert_eq!(by_rule, [("anthropic_key", 2), ("github_token", 1)]);
        assert_eq!(
            (report.secret_exposure_total, report.secret_exposure_files),
            (3, 2)
        );
        assert!(
            format_audit_report(&report).contains("3 distinct match(es) across 2 local file(s)")
        );
        assert!(format_audit_share_card(&report).contains("! 3 distinct match(es) on disk"));
    }

    #[test]
    fn audit_prices_each_request_and_names_what_it_cannot_price() {
        let dir = tempdir().unwrap();
        let proj = dir.path().join("projects/-code-app");
        std::fs::create_dir_all(&proj).unwrap();
        let line = |id: &str, model: &str, usage: Value| {
            serde_json::json!({
                "type": "assistant", "uuid": format!("u-{id}-{usage}"), "sessionId": "s1",
                "timestamp": "2026-12-22T12:00:00Z",
                "message": {"id": id, "role": "assistant", "model": model, "usage": usage,
                    "content": [{"type": "text", "text": "done"}]},
            })
            .to_string()
        };
        let known_writes = serde_json::json!({
            "input_tokens": 1_000_000, "output_tokens": 1_000_000,
            "cache_creation_input_tokens": 2_000_000,
            "cache_creation": {
                "ephemeral_5m_input_tokens": 1_000_000, "ephemeral_1h_input_tokens": 1_000_000,
            },
        });
        let mut started = known_writes.clone();
        started["output_tokens"] = 1.into();
        let short = serde_json::json!({"input_tokens": 60_000, "output_tokens": 0});
        let log = [
            line("m1", "claude-opus-5-6", started),
            line("m1", "claude-opus-5-6", known_writes),
            line("m2", "claude-haiku-5-5", short.clone()),
            line("m3", "claude-haiku-5-5", short),
            line(
                "m4",
                "claude-sonnet-5-6",
                serde_json::json!({
                    "input_tokens": 1_000_000, "output_tokens": 0,
                    "cache_creation_input_tokens": 7_000,
                }),
            ),
            line(
                "m5",
                "claude-sonnet-5-6",
                serde_json::json!({
                    "input_tokens": 3_000, "output_tokens": 0, "service_tier": "priority",
                }),
            ),
            line(
                "m6",
                "acme-secret-model",
                serde_json::json!({"input_tokens": 9, "output_tokens": 1}),
            ),
            line(
                "m7",
                "claude-opus-9",
                serde_json::json!({"input_tokens": 5, "output_tokens": 0}),
            ),
            line(
                "m8",
                "<synthetic>",
                serde_json::json!({"input_tokens": 0, "output_tokens": 0}),
            ),
        ];
        std::fs::write(proj.join("s1.jsonl"), log.join("\n") + "\n").unwrap();

        let redactor = Redactor::compile(&RedactionPolicy::default(), [3u8; 32]).unwrap();
        let cfg = only_claude_in(dir.path());
        let report = run_local_audit_at(&cfg, &redactor, &TraceIgnore::empty(), 7, Some(30), 0);

        let usd = |model: &str| {
            let found = report.by_model.iter().find(|m| m.model == model);
            found.unwrap().est_api_equiv_usd
        };
        assert_eq!(usd("claude-opus-5-6"), Some(4.0 + 5.0 + 8.0 + 20.0));
        assert_eq!(
            usd("claude-haiku-5-5"),
            Some(0.01),
            "two short prompts, not one long one"
        );
        assert_eq!(usd("claude-sonnet-5-6"), Some(2.0));
        assert_eq!(usd("acme-secret-model"), None);
        assert_eq!(report.est_api_equiv_usd, 39.01);

        let text = format_audit_report(&report);
        for expected in [
            "$39.01 at list prices of 2026-12-22",
            "2 models without a known price (15 tokens): acme-secret-model, claude-opus-9",
            "7.0K tokens written to a cache",
            "3.0K tokens at a special service tier",
        ] {
            assert!(text.contains(expected), "no {expected:?} in:\n{text}");
        }
        let card = format_audit_share_card(&report);
        assert!(
            card.contains("2 models without a known price not counted"),
            "{card}"
        );
        assert!(card.contains("10.0K other tokens not counted"), "{card}");
        assert!(!card.contains("acme-secret-model"));
        let widths: BTreeSet<usize> = card.lines().map(|l| l.chars().count()).collect();
        assert!(
            widths.len() <= 2,
            "the card's right edge is not straight:\n{card}"
        );
        println!("{text}\n{card}");
    }
}
