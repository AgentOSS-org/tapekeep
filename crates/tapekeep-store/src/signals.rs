use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{LazyLock, OnceLock};

use chrono::{DateTime, Utc};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tapekeep_schema::observability::{
    MAX_DRY_RUN_SESSIONS, NewSignalRule, SIGNAL_SEVERITIES, SessionSignalBadge, SignalHit,
    SignalHitNotice, SignalMode, SignalPreview, SignalPreviewRequest, SignalRule, SignalRulePatch,
    SignalRuleWithStats, SignalTestMatch, SignalTestResult, TraceIngested,
};
use tapekeep_schema::{BatchEnvelope, EventRecord, ToolStatus, new_ulid, sha256_bytes};

use crate::db::{Arg, Db, Row, args, caller_args, one_row};
use crate::live::{LiveBody, LiveEvent, SessionOwner};
use crate::observability::{
    MAX_LISTED, SignalHitFilter, audit, bad_input, no_secrets_in, optional_text, short, team_of,
    wall_millis,
};
use crate::{CallerContext, FAILED_STATUSES_SQL, StoreError, is_failed, tool_status};

const MAX_LOOPS_OF_A_SESSION: usize = 50;
const MAX_PATHS_IN_A_HIT: usize = 20;
const MAX_EVENTS_IN_A_HIT: usize = 20;
const MAX_KINDS_IN_A_HIT: usize = 20;
const MAX_EXCERPT_CHARS: usize = 160;
const MAX_REGEX_CHARS: usize = 1000;
const MAX_SHORT_REGEX_CHARS: usize = 256;
const MAX_VALUE_CHARS: usize = 256;
const MAX_REGEX_BYTES: usize = 1 << 20;
const DAYS: usize = 7;

struct BuiltIn {
    name: &'static str,
    severity: &'static str,
    description: &'static str,
    rule_json: &'static str,
}

const BUILT_INS: [BuiltIn; 5] = [
    BuiltIn {
        name: "retry-loop",
        severity: "high",
        description: "A tool failed with the same error 3 or more times in a row.",
        rule_json: r#"{"kind":"retry_loop","min_consecutive":3}"#,
    },
    BuiltIn {
        name: "cache-thrash",
        severity: "medium",
        description: "A session read over 80,000 input tokens and less than 25% of them from the cache.",
        rule_json: r#"{"kind":"cache_thrash","min_input_tokens":80000,"max_cache_ratio":0.25}"#,
    },
    BuiltIn {
        name: "secret-in-prompt",
        severity: "high",
        description: "Secrets were found in a session and hidden before it was stored.",
        rule_json: r#"{"kind":"secret_in_prompt","min_redactions":1}"#,
    },
    BuiltIn {
        name: "scope-drift",
        severity: "medium",
        description: "A session touched files under a sensitive path.",
        rule_json: r#"{"kind":"scope_drift","paths":"migrations/|auth/|security/"}"#,
    },
    BuiltIn {
        name: "latency-spike",
        severity: "medium",
        description: "A step took over 60 seconds, or its first token over 5 seconds.",
        rule_json: r#"{"kind":"latency_spike","max_ttft_ms":5000,"max_duration_ms":60000}"#,
    },
];

const VALID_KINDS: &str = "retry_loop, cache_thrash, secret_in_prompt, scope_drift, latency_spike, \
                           event_match, trace_metric";

// why: `system` and `summary` are what people call the notes of a tool, and the archive stores both as `meta`
const EVENT_KINDS: [(&str, &str); 11] = [
    ("user_msg", "user_msg"),
    ("assistant_msg", "assistant_msg"),
    ("thinking", "thinking"),
    ("tool_call", "tool_call"),
    ("tool_result", "tool_result"),
    ("error", "error"),
    ("usage", "usage"),
    ("system", "meta"),
    ("summary", "meta"),
    ("meta", "meta"),
    ("spool_gap", "spool_gap"),
];

fn stored_kind(kind: &str) -> Option<&'static str> {
    let found = EVENT_KINDS.iter().find(|(name, _)| *name == kind);
    found.map(|(_, stored)| *stored)
}

// why: compiling can take longer than looking at a whole session, and a preview looks at 200 of them
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
struct Pattern {
    source: String,
    ready: OnceLock<Regex>,
}

impl From<String> for Pattern {
    fn from(source: String) -> Self {
        Self {
            source,
            ready: OnceLock::new(),
        }
    }
}

impl From<Pattern> for String {
    fn from(pattern: Pattern) -> Self {
        pattern.source
    }
}

impl PartialEq for Pattern {
    fn eq(&self, other: &Self) -> bool {
        self.source == other.source
    }
}

impl Pattern {
    fn regex(&self, what: &str, most: usize) -> Result<&Regex, StoreError> {
        if let Some(ready) = self.ready.get() {
            return Ok(ready);
        }
        if self.source.is_empty() || self.source.chars().count() > most {
            return Err(bad_input(format!(
                "{what} must be a regular expression of 1 to {most} characters"
            )));
        }
        let ready = RegexBuilder::new(&self.source)
            .size_limit(MAX_REGEX_BYTES)
            .build()
            .map_err(|e| bad_input(format!("{what} is not a valid regular expression: {e}")))?;
        Ok(self.ready.get_or_init(|| ready))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WantedStatus {
    Error,
    Ok,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct EventMatch {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    event_kinds: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_name: Option<Pattern>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool_status: Option<WantedStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text_pattern: Option<Pattern>,
    #[serde(default = "one_match")]
    min_matches: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Metric {
    CostUsd,
    InputTokens,
    OutputTokens,
    CacheReadTokens,
    ToolCallCount,
    ErrorCount,
    DurationMs,
    PrimaryModel,
    Harness,
}

impl Metric {
    fn as_str(self) -> &'static str {
        match self {
            Self::CostUsd => "cost_usd",
            Self::InputTokens => "input_tokens",
            Self::OutputTokens => "output_tokens",
            Self::CacheReadTokens => "cache_read_tokens",
            Self::ToolCallCount => "tool_call_count",
            Self::ErrorCount => "error_count",
            Self::DurationMs => "duration_ms",
            Self::PrimaryModel => "primary_model",
            Self::Harness => "harness",
        }
    }

    fn is_text(self) -> bool {
        matches!(self, Self::PrimaryModel | Self::Harness)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Op {
    Gt,
    Gte,
    Lt,
    Lte,
    Eq,
    Neq,
    Contains,
    Matches,
}

impl Op {
    fn as_str(self) -> &'static str {
        match self {
            Self::Gt => "gt",
            Self::Gte => "gte",
            Self::Lt => "lt",
            Self::Lte => "lte",
            Self::Eq => "eq",
            Self::Neq => "neq",
            Self::Contains => "contains",
            Self::Matches => "matches",
        }
    }

    fn sign(self) -> &'static str {
        match self {
            Self::Gt => ">",
            Self::Gte => ">=",
            Self::Lt => "<",
            Self::Lte => "<=",
            Self::Eq => "=",
            Self::Neq => "!=",
            Self::Contains => "contains",
            Self::Matches => "matches",
        }
    }

    fn compares(self, actual: f64, limit: f64) -> bool {
        match self {
            Self::Gt => actual > limit,
            Self::Gte => actual >= limit,
            Self::Lt => actual < limit,
            Self::Lte => actual <= limit,
            Self::Eq => actual == limit,
            Self::Neq => actual != limit,
            Self::Contains | Self::Matches => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    untagged,
    expecting = "value must be a number, or text for primary_model and harness"
)]
enum Limit {
    Number(serde_json::Number),
    Text(Pattern),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TraceMetric {
    metric: Metric,
    op: Op,
    value: Limit,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repo_pattern: Option<Pattern>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    harness: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Check {
    RetryLoop {
        #[serde(default = "three")]
        min_consecutive: usize,
    },
    CacheThrash {
        #[serde(default = "eighty_thousand")]
        min_input_tokens: i64,
        #[serde(default = "a_quarter")]
        max_cache_ratio: f64,
    },
    SecretInPrompt {
        #[serde(default = "one")]
        min_redactions: i64,
    },
    ScopeDrift {
        paths: Pattern,
    },
    LatencySpike {
        #[serde(default)]
        max_ttft_ms: Option<i64>,
        #[serde(default)]
        max_duration_ms: Option<i64>,
    },
    EventMatch(EventMatch),
    TraceMetric(TraceMetric),
}

fn three() -> usize {
    3
}

fn eighty_thousand() -> i64 {
    80_000
}

fn a_quarter() -> f64 {
    0.25
}

fn one() -> i64 {
    1
}

fn one_match() -> usize {
    1
}

fn path_pattern(paths: &Pattern) -> Result<&Regex, StoreError> {
    paths.regex("paths", MAX_REGEX_CHARS)
}

impl EventMatch {
    fn tool(&self) -> Result<Option<&Regex>, StoreError> {
        let tool = self.tool_name.as_ref();
        tool.map(|p| p.regex("tool_name", MAX_SHORT_REGEX_CHARS))
            .transpose()
    }

    fn text(&self) -> Result<Option<&Regex>, StoreError> {
        let text = self.text_pattern.as_ref();
        text.map(|p| p.regex("text_pattern", MAX_REGEX_CHARS))
            .transpose()
    }

    fn check(&self) -> Result<(), StoreError> {
        if let Some(bad) = self.event_kinds.iter().find(|k| stored_kind(k).is_none()) {
            let known: Vec<&str> = EVENT_KINDS.iter().map(|(name, _)| *name).collect();
            return Err(bad_input(format!(
                "event_kinds has the unknown kind '{}'. Use {}",
                short(bad, 40),
                known.join(", ")
            )));
        }
        let (tool, text) = (self.tool()?, self.text()?);
        if self.event_kinds.is_empty()
            && tool.is_none()
            && text.is_none()
            && self.tool_status.is_none()
        {
            return Err(bad_input(
                "event_match needs at least one of event_kinds, tool_name, tool_status and text_pattern",
            ));
        }
        if !(1..=1000).contains(&self.min_matches) {
            return Err(bad_input("min_matches must be from 1 to 1000"));
        }
        Ok(())
    }

    // why: a failed call or result is stored as kind `error`, and whoever asks for results means those too
    fn wants_kind(&self, kind: &str, role: Option<&str>, has_call: bool) -> bool {
        let also = match (kind, has_call, role) {
            ("error", true, Some("assistant")) => "tool_call",
            ("error", true, _) => "tool_result",
            _ => kind,
        };
        self.event_kinds.is_empty()
            || self
                .event_kinds
                .iter()
                .filter_map(|k| stored_kind(k))
                .any(|k| k == kind || k == also)
    }

    fn can_have_changed(&self, now: &Touched<'_>) -> bool {
        // why: a call that arrives late names its result, so a result from before can match only now
        if self.tool_name.is_some() || self.tool_status.is_some() {
            return now.has_calls;
        }
        let Ok(text) = self.text() else {
            return false;
        };
        now.events.iter().any(|ev| {
            let call = ev.tool_call.as_ref();
            let summary = call.and_then(|tc| tc.error_summary.as_deref());
            self.wants_kind(ev.event_kind.as_str(), ev.role.as_deref(), call.is_some())
                && text.is_none_or(|p| {
                    p.is_match(&ev.text_body) || summary.is_some_and(|s| p.is_match(s))
                })
        })
    }
}

impl TraceMetric {
    fn repo(&self) -> Result<Option<&Regex>, StoreError> {
        let repo = self.repo_pattern.as_ref();
        repo.map(|p| p.regex("repo_pattern", MAX_SHORT_REGEX_CHARS))
            .transpose()
    }

    fn check(&self) -> Result<(), StoreError> {
        let metric = self.metric.as_str();
        let takes_text = matches!(self.op, Op::Eq | Op::Neq | Op::Contains | Op::Matches);
        let takes_number = !matches!(self.op, Op::Contains | Op::Matches);
        match (&self.value, self.metric.is_text()) {
            (Limit::Number(_), true) => {
                return Err(bad_input(format!("value must be text for {metric}")));
            }
            (Limit::Text(_), false) => {
                return Err(bad_input(format!("value must be a number for {metric}")));
            }
            (Limit::Number(_), false) if !takes_number => {
                return Err(bad_input(format!(
                    "op for {metric} must be gt, gte, lt, lte, eq or neq"
                )));
            }
            (Limit::Text(_), true) if !takes_text => {
                return Err(bad_input(format!(
                    "op for {metric} must be eq, neq, contains or matches"
                )));
            }
            (Limit::Number(n), false) => {
                if !n.as_f64().is_some_and(|v| v.is_finite() && v >= 0.0) {
                    return Err(bad_input("value must be a finite number of 0 or more"));
                }
            }
            (Limit::Text(text), true) => {
                if self.op == Op::Matches {
                    text.regex("value", MAX_SHORT_REGEX_CHARS)?;
                }
                if text.source.trim().is_empty() || text.source.chars().count() > MAX_VALUE_CHARS {
                    return Err(bad_input(format!(
                        "value must have 1 to {MAX_VALUE_CHARS} characters"
                    )));
                }
            }
        }
        self.repo()?;
        if let Some(harness) = &self.harness
            && (harness.trim().is_empty() || harness.chars().count() > MAX_VALUE_CHARS)
        {
            return Err(bad_input(format!(
                "harness must have 1 to {MAX_VALUE_CHARS} characters"
            )));
        }
        Ok(())
    }
}

impl Check {
    pub(crate) fn parse(rule: &Value) -> Result<Self, StoreError> {
        let check: Self = serde_json::from_value(rule.clone()).map_err(|e| {
            bad_input(format!(
                "rule_json does not describe a check: {e}. Give it a \"kind\": {VALID_KINDS}"
            ))
        })?;
        let is_ok = match &check {
            Self::RetryLoop { min_consecutive } => (2..=1000).contains(min_consecutive),
            Self::CacheThrash {
                min_input_tokens,
                max_cache_ratio,
            } => *min_input_tokens >= 0 && (0.0..=1.0).contains(max_cache_ratio),
            Self::SecretInPrompt { min_redactions } => *min_redactions >= 1,
            Self::ScopeDrift { paths } => path_pattern(paths).map(|_| true)?,
            Self::LatencySpike {
                max_ttft_ms,
                max_duration_ms,
            } => {
                let limits = [max_ttft_ms, max_duration_ms];
                limits.iter().any(|l| l.is_some())
                    && limits.iter().all(|l| l.is_none_or(|v| v >= 0))
            }
            Self::EventMatch(rule) => rule.check().map(|()| true)?,
            Self::TraceMetric(rule) => rule.check().map(|()| true)?,
        };
        if is_ok {
            return Ok(check);
        }
        Err(bad_input(match check {
            Self::RetryLoop { .. } => "min_consecutive must be from 2 to 1000",
            Self::CacheThrash { .. } => {
                "min_input_tokens must not be negative, and max_cache_ratio must be from 0 to 1"
            }
            Self::SecretInPrompt { .. } => "min_redactions must be 1 or more",
            Self::ScopeDrift { .. } => "paths must be a regular expression",
            Self::LatencySpike { .. } => {
                "latency_spike needs max_ttft_ms, max_duration_ms, or both, and none may be negative"
            }
            Self::EventMatch(_) | Self::TraceMetric(_) => "rule_json does not describe a check",
        }))
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Finding {
    anchor: String,
    event_uid: Option<String>,
    reason: String,
    detail: Value,
    happened_at: String,
}

impl Finding {
    fn of_session(reason: String, detail: Value, happened_at: String) -> Self {
        Self {
            anchor: String::new(),
            event_uid: None,
            reason,
            detail,
            happened_at,
        }
    }
}

// why: what one upload holds for one session, so that a rule only reads a session again when something can have changed
#[derive(Debug, Default, Clone)]
struct Touched<'a> {
    events: Vec<&'a EventRecord>,
    has_calls: bool,
    has_usage: bool,
    has_redactions: bool,
    paths: Vec<String>,
    slowest_ms: i64,
    slowest_ttft_ms: i64,
}

fn touched_by<'a>(
    batch: &'a BatchEnvelope,
    stored_sessions: &'a HashMap<&str, String>,
) -> BTreeMap<&'a str, Touched<'a>> {
    let mut touched: BTreeMap<&str, Touched<'_>> = BTreeMap::new();
    for ev in &batch.events {
        let Some(uid) = stored_sessions.get(ev.session_uid.as_str()) else {
            continue;
        };
        let now = touched.entry(uid).or_default();
        now.events.push(ev);
        now.has_calls |= ev.tool_call.is_some();
        now.has_usage |= ev.usage.is_some();
        now.has_redactions |= ev.redaction_count > 0;
        now.paths
            .extend(ev.files_touched.iter().map(|f| f.path_rel.clone()));
        let lasted = ev
            .duration_ms
            .or_else(|| ev.tool_call.as_ref().and_then(|tc| tc.duration_ms));
        now.slowest_ms = now.slowest_ms.max(lasted.unwrap_or(0));
        now.slowest_ttft_ms = now.slowest_ttft_ms.max(ev.ttft_ms.unwrap_or(0));
    }
    touched
}

impl Check {
    fn can_have_changed(&self, now: &Touched<'_>) -> bool {
        match self {
            Self::RetryLoop { .. } => now.has_calls,
            Self::CacheThrash { .. } => now.has_usage,
            Self::SecretInPrompt { .. } => now.has_redactions,
            Self::ScopeDrift { paths } => {
                path_pattern(paths).is_ok_and(|p| now.paths.iter().any(|path| p.is_match(path)))
            }
            Self::LatencySpike {
                max_ttft_ms,
                max_duration_ms,
            } => {
                max_ttft_ms.is_some_and(|most| now.slowest_ttft_ms > most)
                    || max_duration_ms.is_some_and(|most| now.slowest_ms > most)
            }
            Self::EventMatch(rule) => rule.can_have_changed(now),
            Self::TraceMetric(_) => true,
        }
    }

    // why: a longer copy of an entry replaces its text, and a hit must not go on quoting the old one
    async fn is_outdated_by(
        &self,
        db: &dyn Db,
        rule: &SignalRule,
        session_uid: &str,
    ) -> Result<bool, StoreError> {
        if !matches!(self, Self::EventMatch(_)) {
            return Ok(false);
        }
        let sql = "SELECT hit_uid FROM signal_hits
                   WHERE signal_id = $1 AND session_uid = $2 LIMIT 1";
        let hit = one_row(db, sql, &args![&rule.signal_id, session_uid]).await?;
        Ok(hit.is_some())
    }

    async fn findings(&self, db: &dyn Db, session_uid: &str) -> Result<Vec<Finding>, StoreError> {
        match self {
            Self::RetryLoop { min_consecutive } => {
                retry_loops(db, session_uid, *min_consecutive).await
            }
            Self::CacheThrash {
                min_input_tokens,
                max_cache_ratio,
            } => cache_thrash(db, session_uid, *min_input_tokens, *max_cache_ratio).await,
            Self::SecretInPrompt { min_redactions } => {
                hidden_secrets(db, session_uid, *min_redactions).await
            }
            Self::ScopeDrift { paths } => scope_drift(db, session_uid, path_pattern(paths)?).await,
            Self::LatencySpike {
                max_ttft_ms,
                max_duration_ms,
            } => latency_spike(db, session_uid, *max_ttft_ms, *max_duration_ms).await,
            Self::EventMatch(rule) => matching_events(db, session_uid, rule).await,
            Self::TraceMetric(rule) => measured(db, session_uid, rule).await,
        }
    }
}

struct Attempt {
    tool: String,
    event_uid: String,
    occurred_at: String,
    has_outcome: bool,
    failure: Option<(String, String)>,
}

struct Streak {
    fingerprint: String,
    summary: String,
    attempts: Vec<(String, String)>,
}

async fn retry_loops(
    db: &dyn Db,
    session_uid: &str,
    least: usize,
) -> Result<Vec<Finding>, StoreError> {
    let failed = one_row(
        db,
        &format!(
            "SELECT COUNT(*) FROM tool_calls
             WHERE session_uid = $1 AND status IN {FAILED_STATUSES_SQL}"
        ),
        &args![session_uid],
    )
    .await?
    .map_or(0, |row| row.int(0));
    if usize::try_from(failed).unwrap_or(0) < least {
        return Ok(Vec::new());
    }
    let rows = db
        .rows(
            "SELECT tc.call_id, tc.tool_name, tc.status, tc.error_fingerprint, tc.error_summary,
                    e.event_uid, e.occurred_at
             FROM tool_calls tc JOIN events e ON e.event_uid = tc.event_uid
             WHERE tc.session_uid = $1
             ORDER BY e.seq_num, e.occurred_at, e.event_uid",
            &args![session_uid],
        )
        .await?;
    Ok(streaks(attempts(&rows), least))
}

// why: a call and its result are two rows, and only one of the two may say that the call failed
fn attempts(rows: &[Row]) -> Vec<Attempt> {
    let mut found: Vec<Attempt> = Vec::new();
    let mut by_call: HashMap<String, usize> = HashMap::new();
    for row in rows {
        let status = tool_status(&row.text(2));
        let has_outcome = status != ToolStatus::Unknown;
        let summary = row.text(4);
        let failure = is_failed(status).then(|| {
            let fingerprint = row
                .opt_text(3)
                .filter(|f| !f.is_empty())
                .unwrap_or_else(|| summary.clone());
            (fingerprint, summary)
        });
        let call_id = row.opt_text(0).filter(|id| !id.is_empty());
        if let Some(same) = call_id
            .as_ref()
            .and_then(|id| by_call.get(id))
            .and_then(|&at| found.get_mut(at))
        {
            same.has_outcome |= has_outcome;
            if same.failure.is_none() {
                same.failure = failure;
            }
            continue;
        }
        if let Some(id) = call_id {
            by_call.insert(id, found.len());
        }
        found.push(Attempt {
            tool: row.text(1),
            event_uid: row.text(5),
            occurred_at: row.text(6),
            has_outcome,
            failure,
        });
    }
    found.retain(|attempt| attempt.has_outcome);
    found
}

fn streaks(attempts: Vec<Attempt>, least: usize) -> Vec<Finding> {
    let mut found = Vec::new();
    let mut open: BTreeMap<String, Streak> = BTreeMap::new();
    let mut end = |tool: &str, streak: Streak| {
        let count = streak.attempts.len();
        let (Some((first, _)), Some((_, reached_at))) =
            (streak.attempts.first(), streak.attempts.get(least - 1))
        else {
            return;
        };
        let what = match short(streak.summary.lines().next().unwrap_or(""), 160) {
            summary if summary.is_empty() => String::new(),
            summary => format!(": {summary}"),
        };
        found.push(Finding {
            anchor: first.clone(),
            event_uid: Some(first.clone()),
            reason: format!("{tool} failed {count} times in a row with the same error{what}"),
            detail: json!({
                "tool_name": tool,
                "consecutive_errors": count,
                "error_fingerprint": short(&streak.fingerprint, 200),
                "last_event_uid": streak.attempts.last().map(|(uid, _)| uid),
            }),
            happened_at: reached_at.clone(),
        });
    };
    for attempt in attempts {
        let Some((fingerprint, summary)) = attempt.failure else {
            if let Some(streak) = open.remove(&attempt.tool) {
                end(&attempt.tool, streak);
            }
            continue;
        };
        let this = (attempt.event_uid, attempt.occurred_at);
        match open.get_mut(&attempt.tool) {
            Some(streak) if streak.fingerprint == fingerprint => streak.attempts.push(this),
            _ => {
                let new = Streak {
                    fingerprint,
                    summary,
                    attempts: vec![this],
                };
                if let Some(streak) = open.insert(attempt.tool.clone(), new) {
                    end(&attempt.tool, streak);
                }
            }
        }
    }
    for (tool, streak) in open {
        end(&tool, streak);
    }
    found.truncate(MAX_LOOPS_OF_A_SESSION);
    found
}

#[allow(clippy::cast_precision_loss)]
async fn cache_thrash(
    db: &dyn Db,
    session_uid: &str,
    least_tokens: i64,
    most_cached: f64,
) -> Result<Vec<Finding>, StoreError> {
    let sql = "SELECT input_tokens, cache_read_tokens, ended_at FROM sessions
               WHERE session_uid = $1";
    let Some(row) = one_row(db, sql, &args![session_uid]).await? else {
        return Ok(Vec::new());
    };
    let (fresh, cached) = (row.int(0).max(0), row.int(1).max(0));
    let total = fresh.saturating_add(cached);
    if total <= least_tokens || total == 0 {
        return Ok(Vec::new());
    }
    let ratio = cached as f64 / total as f64;
    if ratio >= most_cached {
        return Ok(Vec::new());
    }
    Ok(vec![Finding::of_session(
        format!(
            "{total} input tokens, and only {:.1}% of them came from the cache",
            ratio * 100.0
        ),
        json!({
            "input_tokens": fresh,
            "cache_read_tokens": cached,
            "cache_hit_ratio": (ratio * 10_000.0).round() / 10_000.0,
        }),
        row.text(2),
    )])
}

async fn hidden_secrets(
    db: &dyn Db,
    session_uid: &str,
    least: i64,
) -> Result<Vec<Finding>, StoreError> {
    let sql = "SELECT event_uid, occurred_at, redaction_count, text_body FROM events
               WHERE session_uid = $1 AND redaction_count > 0
               ORDER BY seq_num, occurred_at, event_uid";
    let rows = db.rows(sql, &args![session_uid]).await?;
    let hidden = rows
        .iter()
        .fold(0_i64, |sum, row| sum.saturating_add(row.int(2)));
    let (Some(first), Some(first_at)) = (rows.first(), rows.iter().map(|row| row.text(1)).min())
    else {
        return Ok(Vec::new());
    };
    if hidden < least {
        return Ok(Vec::new());
    }
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    let mut only_counted = 0_i64;
    for row in &rows {
        let text = row.text(3);
        let mut markers = SECRET_MARKER.captures_iter(&text).peekable();
        // why: a secret that only the stored log line held leaves nothing but its number
        if markers.peek().is_none() {
            only_counted = only_counted.saturating_add(row.int(2));
        }
        seen.extend(markers.map(|m| (m[1].to_string(), m[2].to_string())));
    }
    let mut kinds: BTreeMap<&str, i64> = BTreeMap::new();
    for (kind, _) in &seen {
        *kinds.entry(kind).or_default() += 1;
    }
    let kinds: BTreeMap<&str, i64> = kinds.into_iter().take(MAX_KINDS_IN_A_HIT).collect();
    let distinct = count(seen.len()).saturating_add(only_counted);
    let entries = count(rows.len());
    let (secrets, places) = (plural(distinct, "secret"), plural(entries, "entry"));
    let masked = match hidden == distinct {
        true => String::new(),
        false => format!(", masked {}", plural(hidden, "time")),
    };
    Ok(vec![Finding {
        anchor: String::new(),
        event_uid: Some(first.text(0)),
        reason: format!("{secrets} hidden in {places}{masked}"),
        detail: json!({
            "distinct_secrets": distinct,
            "redaction_count": hidden,
            "events": entries,
            "event_uids": event_uids(rows.iter().map(|row| row.text(0))),
            "secret_kinds": kinds,
        }),
        happened_at: first_at,
    }])
}

#[allow(clippy::expect_used)]
static SECRET_MARKER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[REDACTED:([A-Za-z0-9_-]+):([0-9a-f]{8})\]").expect("a fixed pattern is valid")
});

fn count(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

fn event_uids(found: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut uids: Vec<String> = Vec::new();
    for uid in found {
        if uids.len() == MAX_EVENTS_IN_A_HIT {
            break;
        }
        if !uids.contains(&uid) {
            uids.push(uid);
        }
    }
    uids
}

fn plural(count: i64, one: &str) -> String {
    match (count, one.strip_suffix('y')) {
        (1, _) => format!("1 {one}"),
        (_, Some(stem)) => format!("{count} {stem}ies"),
        (_, None) => format!("{count} {one}s"),
    }
}

async fn scope_drift(
    db: &dyn Db,
    session_uid: &str,
    pattern: &Regex,
) -> Result<Vec<Finding>, StoreError> {
    let rows = db
        .rows(
            "SELECT f.path_rel, f.occurred_at, f.event_uid
             FROM files_touched f JOIN events e ON e.event_uid = f.event_uid
             WHERE f.session_uid = $1
             ORDER BY e.seq_num, e.occurred_at, e.event_uid",
            &args![session_uid],
        )
        .await?;
    let matching: Vec<(String, &Row)> = rows
        .iter()
        .map(|row| (row.text(0), row))
        .filter(|(path, _)| pattern.is_match(path))
        .collect();
    let Some(first_at) = matching.iter().map(|(_, row)| row.text(1)).min() else {
        return Ok(Vec::new());
    };
    let touched: BTreeSet<&str> = matching.iter().map(|(path, _)| path.as_str()).collect();
    let paths: Vec<String> = touched
        .iter()
        .take(MAX_PATHS_IN_A_HIT)
        .map(|path| short(path, 300))
        .collect();
    let count = touched.len();
    let named = paths.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
    let more = match count.saturating_sub(3) {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    Ok(vec![Finding::of_session(
        format!("Touched {named}{more}"),
        json!({
            "paths": paths,
            "count": count,
            "event_uids": event_uids(matching.iter().map(|(_, row)| row.text(2))),
        }),
        first_at,
    )])
}

async fn latency_spike(
    db: &dyn Db,
    session_uid: &str,
    most_ttft: Option<i64>,
    most_duration: Option<i64>,
) -> Result<Vec<Finding>, StoreError> {
    let rows = db
        .rows(
            "SELECT e.event_uid, e.occurred_at, e.ttft_ms, COALESCE(e.duration_ms, tc.duration_ms),
                    tc.tool_name
             FROM events e LEFT JOIN tool_calls tc ON tc.event_uid = e.event_uid
             WHERE e.session_uid = $1
               AND (e.ttft_ms > $2 OR COALESCE(e.duration_ms, tc.duration_ms) > $3)
             ORDER BY e.seq_num, e.occurred_at, e.event_uid",
            &args![
                session_uid,
                most_ttft.unwrap_or(i64::MAX),
                most_duration.unwrap_or(i64::MAX),
            ],
        )
        .await?;
    let over = |value: Option<i64>, most: Option<i64>| value.zip(most).filter(|(v, m)| v > m);
    let slowness = |row: &Row| {
        let ttft = over(row.opt_int(2), most_ttft).map(|(v, m)| v - m);
        let lasted = over(row.opt_int(3), most_duration).map(|(v, m)| v - m);
        ttft.max(lasted)
    };
    let Some(worst) = rows.iter().max_by_key(|row| slowness(row)) else {
        return Ok(Vec::new());
    };
    let (ttft, lasted) = (worst.opt_int(2), worst.opt_int(3));
    let tool = worst.opt_text(4);
    let step = tool.as_deref().unwrap_or("A step");
    let mut said = Vec::new();
    if let Some((ms, _)) = over(lasted, most_duration) {
        said.push(format!("{step} took {}", seconds(ms)));
    }
    if let Some((ms, _)) = over(ttft, most_ttft) {
        said.push(format!("the first token took {}", seconds(ms)));
    }
    let mut reason = said.join(", and ");
    if let Some(first) = reason.get_mut(0..1) {
        first.make_ascii_uppercase();
    }
    if rows.len() > 1 {
        reason.push_str(&format!(" ({} slow steps in all)", rows.len()));
    }
    let event_uid = worst.text(0);
    Ok(vec![Finding {
        anchor: String::new(),
        reason,
        detail: json!({
            "duration_ms": lasted,
            "ttft_ms": ttft,
            "tool_name": tool,
            "slow_events": rows.len(),
            "event_uids": event_uids(rows.iter().map(|row| row.text(0))),
        }),
        happened_at: worst.text(1),
        event_uid: Some(event_uid),
    }])
}

#[allow(clippy::cast_precision_loss)]
fn seconds(ms: i64) -> String {
    format!("{:.1} s", ms as f64 / 1000.0)
}

struct MatchedEvent {
    uid: String,
    occurred_at: String,
    kind: String,
    tool: Option<String>,
    excerpt: String,
}

// why: the line that matched says more than what happens to stand around it
fn matched_line(text: &str, found: regex::Match<'_>) -> String {
    let after = &text[found.end()..];
    let end = found.end() + after.find('\n').unwrap_or(after.len());
    excerpt(&text[..end], found.start())
}

fn excerpt(text: &str, at: usize) -> String {
    let (before, from_here) = text.split_at(at);
    let line = before.rsplit('\n').next().unwrap_or("");
    let lead = match line.char_indices().rev().nth(39) {
        Some((start, _)) => format!("…{}", &line[start..]),
        None => line.to_string(),
    };
    let said: String = lead
        .chars()
        .chain(from_here.chars().take(2 * MAX_EXCERPT_CHARS))
        .collect();
    let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
    short(&said, MAX_EXCERPT_CHARS - 1)
}

fn matched_event(rule: &EventMatch, row: &Row) -> Result<Option<MatchedEvent>, StoreError> {
    let (kind, tool, text, summary) = (row.text(2), row.opt_text(4), row.text(5), row.text(6));
    if !rule.wants_kind(&kind, row.opt_text(3).as_deref(), tool.is_some()) {
        return Ok(None);
    }
    if let Some(wanted) = rule.tool()?
        && !tool.as_ref().is_some_and(|name| wanted.is_match(name))
    {
        return Ok(None);
    }
    let excerpt = match rule.text()? {
        Some(wanted) => match (wanted.find(&text), wanted.find(&summary)) {
            (Some(found), _) => matched_line(&text, found),
            (None, Some(found)) => matched_line(&summary, found),
            (None, None) => return Ok(None),
        },
        None => Some(excerpt(&text, 0))
            .filter(|said| !said.is_empty())
            .unwrap_or_else(|| excerpt(&summary, 0)),
    };
    Ok(Some(MatchedEvent {
        uid: row.text(0),
        occurred_at: row.text(1),
        kind,
        tool,
        excerpt,
    }))
}

fn same_for_all<'a>(values: impl IntoIterator<Item = Option<&'a str>>) -> Option<&'a str> {
    let mut values = values.into_iter();
    let first = values.next()??;
    values.all(|v| v == Some(first)).then_some(first)
}

async fn matching_events(
    db: &dyn Db,
    session_uid: &str,
    rule: &EventMatch,
) -> Result<Vec<Finding>, StoreError> {
    let text = match rule.text_pattern {
        Some(_) => "e.text_body",
        None => "SUBSTR(e.text_body, 1, 1000)",
    };
    let status = match rule.tool_status {
        Some(WantedStatus::Error) => format!("AND tc.status IN {FAILED_STATUSES_SQL}"),
        Some(WantedStatus::Ok) => "AND tc.status = 'ok'".into(),
        None if rule.tool_name.is_some() => "AND tc.tool_name IS NOT NULL".into(),
        None => String::new(),
    };
    let wanted: BTreeSet<&str> = rule
        .event_kinds
        .iter()
        .filter_map(|k| stored_kind(k))
        .flat_map(|k| match k {
            "tool_call" | "tool_result" => [k, "error"],
            _ => [k, k],
        })
        .collect();
    let kinds = match wanted.is_empty() {
        true => String::new(),
        false => format!(
            "AND e.event_kind IN ('{}')",
            wanted.into_iter().collect::<Vec<_>>().join("','")
        ),
    };
    let rows = db
        .rows(
            &format!(
                "SELECT e.event_uid, e.occurred_at, e.event_kind, e.role, tc.tool_name, {text},
                        COALESCE(tc.error_summary, '')
                 FROM events e LEFT JOIN tool_calls tc ON tc.event_uid = e.event_uid
                 WHERE e.session_uid = $1 {kinds} {status}
                 ORDER BY e.seq_num, e.occurred_at, e.event_uid"
            ),
            &args![session_uid],
        )
        .await?;
    let mut matched: Vec<MatchedEvent> = Vec::new();
    for row in &rows {
        if let Some(found) = matched_event(rule, row)?
            && matched.last().is_none_or(|last| last.uid != found.uid)
        {
            matched.push(found);
        }
    }
    let (Some(first), Some(reached)) = (matched.first(), matched.get(rule.min_matches - 1)) else {
        return Ok(Vec::new());
    };
    let kind = same_for_all(matched.iter().map(|m| Some(m.kind.as_str())));
    let spans = match (kind, matched.len()) {
        (Some(kind), 1) => format!("1 {kind} span"),
        (Some(kind), n) => format!("{n} {kind} spans"),
        (None, n) => format!("{n} spans"),
    };
    let tool = same_for_all(matched.iter().map(|m| m.tool.as_deref()));
    let tool = tool.map_or(String::new(), |tool| format!(" ({})", short(tool, 100)));
    let said = match first.excerpt.as_str() {
        "" => String::new(),
        said => format!(": {said}"),
    };
    Ok(vec![Finding {
        anchor: first.uid.clone(),
        event_uid: Some(first.uid.clone()),
        reason: format!("Matched {spans}{tool}{said}"),
        detail: json!({
            "matched_count": matched.len(),
            "event_uids": event_uids(matched.iter().map(|m| m.uid.clone())),
            "sample_tool": first.tool,
            "sample_excerpt": first.excerpt,
        }),
        happened_at: reached.occurred_at.clone(),
    }])
}

fn exact_dollars(usd: f64) -> String {
    let text = format!("{usd:.6}");
    let shorter = text.trim_end_matches('0');
    let decimals = shorter.len() - shorter.find('.').map_or(0, |dot| dot + 1);
    format!(
        "${}",
        &text[..shorter.len() + 2_usize.saturating_sub(decimals)]
    )
}

// why: "$1.00 (rule: > $1.00)" would look like a mistake, so more decimals are shown where two hide the difference
fn dollars_beside(usd: f64, limit: f64) -> String {
    for places in [2, 4] {
        let shown = format!("{usd:.places$}");
        if shown != format!("{limit:.places$}") && shown.parse() != Ok(0.0) {
            return format!("${shown}");
        }
    }
    exact_dollars(usd)
}

async fn measured(
    db: &dyn Db,
    session_uid: &str,
    rule: &TraceMetric,
) -> Result<Vec<Finding>, StoreError> {
    let sql = "SELECT harness, primary_model, repo_slug, started_at, ended_at, input_tokens,
                      output_tokens, cache_read_tokens, tool_call_count, error_count
               FROM sessions WHERE session_uid = $1";
    let Some(row) = one_row(db, sql, &args![session_uid]).await? else {
        return Ok(Vec::new());
    };
    let harness = row.text(0);
    if rule.harness.as_ref().is_some_and(|only| *only != harness) {
        return Ok(Vec::new());
    }
    if let Some(repos) = rule.repo()?
        && !row.opt_text(2).is_some_and(|repo| repos.is_match(&repo))
    {
        return Ok(Vec::new());
    }
    let found = match &rule.value {
        Limit::Text(wanted) => {
            let actual = match rule.metric {
                Metric::PrimaryModel => row.opt_text(1),
                _ => Some(harness),
            };
            // why: a trace that does not name its model says nothing about it, so not even `neq` matches
            actual.filter(|a| !a.is_empty()).and_then(|actual| {
                let is_hit = match rule.op {
                    Op::Eq => actual == wanted.source,
                    Op::Neq => actual != wanted.source,
                    Op::Contains => actual.contains(&wanted.source),
                    Op::Matches => wanted
                        .regex("value", MAX_SHORT_REGEX_CHARS)
                        .is_ok_and(|p| p.is_match(&actual)),
                    _ => false,
                };
                let actual = short(&actual, 200);
                is_hit.then(|| (actual.clone(), wanted.source.clone(), json!(actual)))
            })
        }
        Limit::Number(wanted) => {
            let actual = number_of(db, session_uid, rule.metric, &row).await?;
            let limit = wanted.as_f64().unwrap_or(f64::MAX);
            actual.and_then(|actual| {
                let (value, shown) = match actual {
                    Measure::Usd(usd) => (usd, json!(usd)),
                    Measure::Count(n) => (to_float(n), json!(n)),
                };
                let told = match actual {
                    Measure::Usd(usd) => (dollars_beside(usd, limit), exact_dollars(limit)),
                    Measure::Count(n) => (n.to_string(), wanted.to_string()),
                };
                (rule.op.compares(value, limit)).then_some((told.0, told.1, shown))
            })
        }
    };
    let metric = rule.metric.as_str();
    Ok(found
        .map(|(actual, limit, value)| {
            Finding::of_session(
                format!("{metric} was {actual} (rule: {} {limit})", rule.op.sign()),
                json!({
                    "metric": metric,
                    "op": rule.op.as_str(),
                    "threshold": rule.value,
                    "actual": value,
                }),
                row.text(4),
            )
        })
        .into_iter()
        .collect())
}

#[derive(Clone, Copy)]
enum Measure {
    Usd(f64),
    Count(i64),
}

#[allow(clippy::cast_precision_loss)]
fn to_float(n: i64) -> f64 {
    n as f64
}

// why: these are the numbers that a list of sessions shows, so a rule and the console never disagree
async fn number_of(
    db: &dyn Db,
    session_uid: &str,
    metric: Metric,
    session: &Row,
) -> Result<Option<Measure>, StoreError> {
    let column = match metric {
        Metric::InputTokens => 5,
        Metric::OutputTokens => 6,
        Metric::CacheReadTokens => 7,
        Metric::ToolCallCount => 8,
        Metric::ErrorCount => 9,
        Metric::CostUsd | Metric::DurationMs => {
            let sql = "SELECT SUM(cost_usd), MAX(duration_ms) FROM events WHERE session_uid = $1";
            let spans = one_row(db, sql, &args![session_uid]).await?;
            let Some(spans) = spans else {
                return Ok(None);
            };
            if metric == Metric::CostUsd {
                // why: a sum of fractions depends on their order in its last digits
                let usd = spans.real(0).map(|usd| (usd * 1e6).round() / 1e6);
                return Ok(usd.map(Measure::Usd));
            }
            let lasted = wall_millis(&session.text(3), &session.text(4)).max(spans.opt_int(1));
            return Ok(lasted.map(Measure::Count));
        }
        Metric::PrimaryModel | Metric::Harness => return Ok(None),
    };
    Ok(session.opt_int(column).map(Measure::Count))
}

struct StoredRule {
    rule: SignalRule,
    is_builtin: bool,
}

const RULE_COLUMNS: &str = "r.signal_id, r.name, r.description, r.mode, r.rule_json, r.severity,
    r.enabled, r.webhook_url, r.created_at, r.updated_at, r.is_builtin";

fn rule_from_row(row: &Row) -> StoredRule {
    StoredRule {
        rule: SignalRule {
            signal_id: row.text(0),
            name: row.text(1),
            description: row.text(2),
            mode: SignalMode::parse_str(&row.text(3)).unwrap_or_default(),
            rule_json: serde_json::from_str(&row.text(4)).unwrap_or(Value::Null),
            severity: row.text(5),
            enabled: row.flag(6),
            webhook_url: row.opt_text(7),
            created_at: row.text(8),
            updated_at: row.text(9),
        },
        is_builtin: row.flag(10),
    }
}

fn builtin_id(team_id: &str, name: &str) -> String {
    let digest = sha256_bytes(format!("{team_id}\0{name}").as_bytes());
    let hex: String = digest[..13].iter().map(|b| format!("{b:02x}")).collect();
    format!("sig_{hex}")
}

// why: every team gets rules of its own, so an admin who changes one changes nothing for another team
pub(crate) async fn seed_built_ins(db: &dyn Db, only_team: Option<&str>) -> Result<(), StoreError> {
    let teams = match only_team {
        Some(team) => vec![team.to_string()],
        None => {
            let sql = "SELECT t.team_id FROM teams t
                       WHERE (SELECT COUNT(*) FROM signal_rules r
                              WHERE r.team_id = t.team_id AND r.is_builtin) < $1";
            let all = i64::try_from(BUILT_INS.len()).unwrap_or(i64::MAX);
            let rows = db.rows(sql, &args![all]).await?;
            rows.iter().map(|row| row.text(0)).collect()
        }
    };
    let now = Utc::now().to_rfc3339();
    for team in &teams {
        for rule in &BUILT_INS {
            db.run(
                "INSERT INTO signal_rules
                 (signal_id, team_id, name, description, mode, rule_json, severity, enabled,
                  is_builtin, webhook_url, created_at, updated_at)
                 VALUES ($1,$2,$3,$4,'deterministic',$5,$6,$7,$7,NULL,$8,$8)
                 ON CONFLICT DO NOTHING",
                &args![
                    builtin_id(team, rule.name),
                    team,
                    rule.name,
                    rule.description,
                    rule.rule_json,
                    rule.severity,
                    true,
                    &now,
                ],
            )
            .await?;
        }
    }
    Ok(())
}

pub(crate) struct ReadyRule {
    team_id: String,
    rule: SignalRule,
    check: Check,
}

impl ReadyRule {
    pub fn signal_id(&self) -> &str {
        &self.rule.signal_id
    }
}

async fn enabled_rules(db: &dyn Db, teams: Vec<String>) -> Result<Vec<ReadyRule>, StoreError> {
    let rows = db
        .rows(
            &format!(
                "SELECT {RULE_COLUMNS}, r.team_id FROM signal_rules r
                 WHERE r.team_id {} AND r.enabled AND r.mode = 'deterministic'
                 ORDER BY r.signal_id",
                db.who().in_teams
            ),
            &args![teams],
        )
        .await?;
    let ready = rows.iter().filter_map(|row| {
        let rule = rule_from_row(row).rule;
        Some(ReadyRule {
            team_id: row.text(11),
            check: Check::parse(&rule.rule_json).ok()?,
            rule,
        })
    });
    Ok(ready.collect())
}

pub(crate) async fn ready_rules(
    db: &dyn Db,
    caller: &CallerContext,
    only: Option<&str>,
) -> Result<Vec<ReadyRule>, StoreError> {
    let mut rules = enabled_rules(db, caller.team_ids.clone()).await?;
    let Some(only) = only else {
        return Ok(rules);
    };
    let wanted = find(db, caller, only).await?.rule;
    if wanted.mode == SignalMode::Llm {
        return Err(bad_input(LLM_STAYS_OFF));
    }
    if !wanted.enabled {
        return Err(bad_input(format!(
            "signal rule '{}' is turned off. Turn it on first",
            wanted.name
        )));
    }
    rules.retain(|r| r.rule.signal_id == wanted.signal_id);
    if rules.is_empty() {
        Check::parse(&wanted.rule_json)?;
    }
    Ok(rules)
}

pub(crate) async fn add_hits(
    db: &dyn Db,
    team_id: &str,
    session_uid: &str,
    ready: &ReadyRule,
) -> Result<usize, StoreError> {
    if ready.team_id != team_id {
        return Ok(0);
    }
    let found = ready.check.findings(db, session_uid).await?;
    let new = settle(db, team_id, session_uid, &ready.rule, found, Outdated::Keep);
    Ok(new.await?.len())
}

// why: runs in the transaction of the upload, so a session is never stored without its hits
pub(crate) async fn after_upload(
    db: &dyn Db,
    team_id: &str,
    batch: &BatchEnvelope,
    stored_sessions: &HashMap<&str, String>,
    is_watched: bool,
) -> Result<Vec<LiveEvent>, StoreError> {
    let touched = touched_by(batch, stored_sessions);
    let rules = enabled_rules(db, vec![team_id.to_string()]).await?;
    let mut notices = Vec::new();
    for (&session_uid, now) in &touched {
        let mut hits = Vec::new();
        for ReadyRule { rule, check, .. } in &rules {
            if check.can_have_changed(now) || check.is_outdated_by(db, rule, session_uid).await? {
                let found = check.findings(db, session_uid).await?;
                hits.extend(settle(db, team_id, session_uid, rule, found, Outdated::Delete).await?);
            }
        }
        if is_watched {
            notices.extend(what_happened(db, session_uid, hits).await?);
        }
    }
    Ok(notices)
}

// why: somebody who only asks for missing hits must not delete one that others may be looking at
#[derive(Clone, Copy, PartialEq, Eq)]
enum Outdated {
    Delete,
    Keep,
}

// why: entries can arrive in any order and any number of times, and the stored hits must come out the same
async fn settle(
    db: &dyn Db,
    team_id: &str,
    session_uid: &str,
    rule: &SignalRule,
    found: Vec<Finding>,
    outdated: Outdated,
) -> Result<Vec<SignalHitNotice>, StoreError> {
    let stored = db
        .rows(
            "SELECT hit_uid, anchor, event_uid, reason, detail_json FROM signal_hits
             WHERE signal_id = $1 AND session_uid = $2",
            &args![&rule.signal_id, session_uid],
        )
        .await?;
    let mut stored: HashMap<String, Row> =
        stored.into_iter().map(|row| (row.text(1), row)).collect();
    let now = Utc::now();
    let mut new = Vec::new();
    for finding in found {
        let detail = finding.detail.to_string();
        if let Some(old) = stored.remove(&finding.anchor) {
            let is_same = old.opt_text(2) == finding.event_uid
                && old.text(3) == finding.reason
                && old.text(4) == detail;
            if !is_same {
                db.run(
                    "UPDATE signal_hits SET event_uid = $2, reason = $3, detail_json = $4
                     WHERE hit_uid = $1",
                    &args![old.text(0), &finding.event_uid, &finding.reason, detail],
                )
                .await?;
            }
            continue;
        }
        let hit = SignalHitNotice {
            hit_uid: format!("hit_{}", new_ulid()),
            signal_id: rule.signal_id.clone(),
            signal_name: rule.name.clone(),
            severity: rule.severity.clone(),
            session_uid: session_uid.to_string(),
            reason: finding.reason,
            created_at: not_later_than(&finding.happened_at, now),
        };
        let written = db
            .run(
                "INSERT INTO signal_hits
                 (hit_uid, signal_id, session_uid, team_id, anchor, event_uid, reason,
                  detail_json, created_at)
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9) ON CONFLICT DO NOTHING",
                &args![
                    &hit.hit_uid,
                    &hit.signal_id,
                    session_uid,
                    team_id,
                    &finding.anchor,
                    &finding.event_uid,
                    &hit.reason,
                    detail,
                    &hit.created_at,
                ],
            )
            .await?;
        if written > 0 {
            new.push(hit);
        }
    }
    if outdated == Outdated::Keep {
        return Ok(new);
    }
    for gone in stored.values() {
        db.run(
            "DELETE FROM signal_hits WHERE hit_uid = $1",
            &args![gone.text(0)],
        )
        .await?;
    }
    Ok(new)
}

// why: a hit carries the time at which it happened, so a first import of old sessions does not look like a bad day today
fn not_later_than(happened_at: &str, now: DateTime<Utc>) -> String {
    DateTime::parse_from_rfc3339(happened_at)
        .map_or(now, |at| at.with_timezone(&Utc).min(now))
        .to_rfc3339()
}

async fn what_happened(
    db: &dyn Db,
    session_uid: &str,
    hits: Vec<SignalHitNotice>,
) -> Result<Vec<LiveEvent>, StoreError> {
    let sql = "SELECT team_id, actor_handle, visibility, repo_slug, title, harness, error_count,
                      started_at
               FROM sessions WHERE session_uid = $1";
    let args = args![session_uid];
    let Some(row) = one_row(db, sql, &args).await? else {
        return Ok(Vec::new());
    };
    let owner = SessionOwner::from_row(&row, 0);
    let signals = badges(db, "= $1", &args)
        .await?
        .remove(session_uid)
        .unwrap_or_default();
    let ingested = LiveBody::TraceIngested(TraceIngested {
        session_uid: session_uid.to_string(),
        title: row.text(4),
        harness: row.text(5),
        repo_slug: owner.repo_slug.clone(),
        error_count: row.int(6),
        started_at: row.text(7),
        signals,
    });
    Ok(std::iter::once(ingested)
        .chain(hits.into_iter().map(LiveBody::SignalHit))
        .map(|body| LiveEvent {
            owner: owner.clone(),
            body,
        })
        .collect())
}

pub(crate) async fn badges(
    db: &dyn Db,
    of_sessions: &str,
    args: &[Arg],
) -> Result<HashMap<String, Vec<SessionSignalBadge>>, StoreError> {
    let rows = db
        .rows(
            &format!(
                "SELECT h.session_uid, r.signal_id, r.name, r.severity, COUNT(*)
                 FROM signal_hits h JOIN signal_rules r ON r.signal_id = h.signal_id
                 WHERE h.session_uid {of_sessions}
                 GROUP BY h.session_uid, r.signal_id, r.name, r.severity
                 ORDER BY CASE r.severity WHEN 'high' THEN 0 WHEN 'medium' THEN 1 ELSE 2 END,
                          r.name"
            ),
            args,
        )
        .await?;
    let mut found: HashMap<String, Vec<SessionSignalBadge>> = HashMap::new();
    for row in rows {
        found
            .entry(row.text(0))
            .or_default()
            .push(SessionSignalBadge {
                signal_id: row.text(1),
                name: row.text(2),
                severity: row.text(3),
                count: row.int(4),
            });
    }
    Ok(found)
}

fn may_manage(caller: &CallerContext) -> bool {
    caller.role.can_manage_box() && caller.allowed_repos.is_none()
}

pub(crate) fn only_managers(caller: &CallerContext) -> Result<(), StoreError> {
    if may_manage(caller) {
        return Ok(());
    }
    Err(StoreError::Forbidden(
        "only an owner or an admin can change signal rules, and not with a token limited to some repositories".into(),
    ))
}

pub(crate) async fn list(
    db: &dyn Db,
    caller: &CallerContext,
    only: Option<&str>,
) -> Result<Vec<SignalRuleWithStats>, StoreError> {
    let who = db.who();
    let mut args = caller_args(caller).to_vec();
    let now = Utc::now();
    args.push(
        (now - chrono::Duration::days(DAYS as i64))
            .to_rfc3339()
            .into(),
    );
    args.push(only.into());
    let by_time = who.by_bytes;
    let hits = db
        .rows(
            &format!(
                "SELECT h.signal_id, h.created_at FROM signal_hits h
                 JOIN sessions s ON s.session_uid = h.session_uid
                 WHERE h.team_id {} AND h.created_at {by_time} > $5 AND {}
                   AND (CAST($6 AS TEXT) IS NULL OR h.signal_id = $6)",
                who.in_teams,
                who.session("s")
            ),
            &args,
        )
        .await?;
    let mut per_day: HashMap<String, [i64; DAYS]> = HashMap::new();
    for hit in &hits {
        let Ok(at) = DateTime::parse_from_rfc3339(&hit.text(1)) else {
            continue;
        };
        let days_ago = usize::try_from((now - at.with_timezone(&Utc)).num_days()).unwrap_or(0);
        if let Some(day) = per_day
            .entry(hit.text(0))
            .or_default()
            .iter_mut()
            .rev()
            .nth(days_ago)
        {
            *day += 1;
        }
    }
    let rows = db
        .rows(
            &format!(
                "SELECT {RULE_COLUMNS} FROM signal_rules r
                 WHERE r.team_id {} AND (CAST($2 AS TEXT) IS NULL OR r.signal_id = $2)
                 ORDER BY r.is_builtin DESC, r.created_at {by_time}, r.name",
                who.in_teams
            ),
            &args![caller.team_ids.clone(), only],
        )
        .await?;
    let shows_webhooks = may_manage(caller);
    let mut rules: Vec<(bool, SignalRuleWithStats)> = rows
        .iter()
        .map(|row| {
            let StoredRule {
                mut rule,
                is_builtin,
            } = rule_from_row(row);
            // why: whoever knows the address of a webhook can post to it
            if !shows_webhooks {
                rule.webhook_url = None;
            }
            let daily = per_day.get(&rule.signal_id).copied().unwrap_or_default();
            let stats = SignalRuleWithStats {
                rule,
                hits_24h: daily[DAYS - 1],
                hits_7d: daily.iter().sum(),
                daily_7d: daily.to_vec(),
            };
            (is_builtin, stats)
        })
        .collect();
    let place = |name: &str| BUILT_INS.iter().position(|b| b.name == name);
    rules.sort_by_key(|(is_builtin, r)| {
        (
            !is_builtin,
            is_builtin.then(|| place(&r.rule.name)).flatten(),
        )
    });
    Ok(rules.into_iter().map(|(_, rule)| rule).collect())
}

async fn find(
    db: &dyn Db,
    caller: &CallerContext,
    id_or_name: &str,
) -> Result<StoredRule, StoreError> {
    let sql = format!(
        "SELECT {RULE_COLUMNS} FROM signal_rules r
         WHERE r.team_id {} AND (r.signal_id = $2 OR r.name = $2)",
        db.who().in_teams
    );
    one_row(db, &sql, &args![caller.team_ids.clone(), id_or_name])
        .await?
        .map(|row| rule_from_row(&row))
        .ok_or_else(|| StoreError::NotFound(format!("signal rule '{id_or_name}'")))
}

async fn one_with_stats(
    db: &dyn Db,
    caller: &CallerContext,
    signal_id: &str,
) -> Result<SignalRuleWithStats, StoreError> {
    list(db, caller, Some(signal_id))
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| StoreError::NotFound(format!("signal rule '{signal_id}'")))
}

pub(crate) fn rule_name(name: &str) -> Result<String, StoreError> {
    let name = name.trim();
    let is_ok = (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
        && name.starts_with(|c: char| c.is_ascii_alphanumeric());
    if is_ok {
        return Ok(name.to_string());
    }
    Err(bad_input(
        "name must have 1 to 64 lowercase letters, digits, dashes or dots, like slow-tests",
    ))
}

pub(crate) fn severity(told: Option<&str>) -> Result<&'static str, StoreError> {
    let told = told.unwrap_or("medium");
    SIGNAL_SEVERITIES
        .into_iter()
        .find(|s| *s == told)
        .ok_or_else(|| bad_input("severity must be high, medium or info"))
}

fn webhook(url: Option<String>) -> Result<Option<String>, StoreError> {
    let url = optional_text("webhook_url", url, 2000)?;
    match &url {
        Some(u) if !u.starts_with("https://") && !u.starts_with("http://") => {
            Err(bad_input("webhook_url must start with https:// or http://"))
        }
        _ => Ok(url),
    }
}

pub(crate) fn rule_text(mode: SignalMode, rule: &Value) -> Result<String, StoreError> {
    let text = match mode {
        SignalMode::Deterministic => serde_json::to_string(&Check::parse(rule)?),
        SignalMode::Llm if rule.is_object() => serde_json::to_string(rule),
        SignalMode::Llm => {
            return Err(bad_input(
                "rule_json of an llm rule must be an object, like {\"prompt\": \"...\"}",
            ));
        }
    }
    .map_err(|e| bad_input(e.to_string()))?;
    if text.len() > 20_000 {
        return Err(bad_input("rule_json may have at most 20000 bytes"));
    }
    no_secrets_in([text.as_str()])?;
    Ok(text)
}

pub(crate) const LLM_STAYS_OFF: &str =
    "llm rules are stored but no part of Tapekeep runs them yet, so they stay disabled";

pub(crate) async fn create(
    db: &dyn Db,
    caller: &CallerContext,
    new: NewSignalRule,
) -> Result<SignalRuleWithStats, StoreError> {
    only_managers(caller)?;
    let team = team_of(caller)?;
    let name = rule_name(&new.name)?;
    let rule_json = rule_text(new.mode, &new.rule_json)?;
    let is_enabled = new.mode == SignalMode::Deterministic && new.enabled.unwrap_or(true);
    let description =
        optional_text("description", Some(new.description), 1000)?.unwrap_or_default();
    no_secrets_in([description.as_str()])?;
    let signal_id = format!("sig_{}", new_ulid());
    let now = Utc::now().to_rfc3339();
    let written = db
        .run(
            "INSERT INTO signal_rules
             (signal_id, team_id, name, description, mode, rule_json, severity, enabled,
              is_builtin, webhook_url, created_at, updated_at)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$11) ON CONFLICT DO NOTHING",
            &args![
                &signal_id,
                team,
                &name,
                description,
                new.mode.as_str(),
                &rule_json,
                severity(new.severity.as_deref())?,
                is_enabled,
                false,
                webhook(new.webhook_url)?,
                now,
            ],
        )
        .await?;
    if written == 0 {
        return Err(StoreError::Conflict(format!(
            "a signal rule named '{name}' already exists"
        )));
    }
    audit(
        db,
        caller,
        "signal.create",
        ("signal", &signal_id),
        &json!({ "name": name, "mode": new.mode, "rule_json": rule_json }),
    )
    .await?;
    one_with_stats(db, caller, &signal_id).await
}

pub(crate) async fn update(
    db: &dyn Db,
    caller: &CallerContext,
    id_or_name: &str,
    patch: SignalRulePatch,
) -> Result<SignalRuleWithStats, StoreError> {
    only_managers(caller)?;
    let old = find(db, caller, id_or_name).await?.rule;
    if patch == SignalRulePatch::default() {
        return Err(bad_input(
            "nothing to change: send enabled, description, severity, rule_json or webhook_url",
        ));
    }
    if old.mode == SignalMode::Llm && patch.enabled == Some(true) {
        return Err(bad_input(LLM_STAYS_OFF));
    }
    let rule_json = match &patch.rule_json {
        Some(rule) => rule_text(old.mode, rule)?,
        None => old.rule_json.to_string(),
    };
    let description = match patch.description {
        Some(text) => optional_text("description", Some(text), 1000)?.unwrap_or_default(),
        None => old.description,
    };
    no_secrets_in([description.as_str()])?;
    let new_severity = severity(Some(patch.severity.as_deref().unwrap_or(&old.severity)))?;
    let is_enabled = patch.enabled.unwrap_or(old.enabled);
    let changes_webhook = patch.webhook_url.is_some();
    let webhook_url = match patch.webhook_url {
        Some(url) => webhook(url)?,
        None => old.webhook_url,
    };
    db.run(
        "UPDATE signal_rules SET enabled = $2, description = $3, severity = $4, rule_json = $5,
                webhook_url = $6, updated_at = $7
         WHERE signal_id = $1",
        &args![
            &old.signal_id,
            is_enabled,
            description,
            new_severity,
            &rule_json,
            webhook_url,
            Utc::now().to_rfc3339(),
        ],
    )
    .await?;
    audit(
        db,
        caller,
        "signal.update",
        ("signal", &old.signal_id),
        &json!({
            "name": old.name,
            "enabled": is_enabled,
            "severity": new_severity,
            "rule_json": rule_json,
            "webhook_changed": changes_webhook,
        }),
    )
    .await?;
    one_with_stats(db, caller, &old.signal_id).await
}

pub(crate) async fn delete(
    db: &dyn Db,
    caller: &CallerContext,
    id_or_name: &str,
) -> Result<String, StoreError> {
    only_managers(caller)?;
    let old = find(db, caller, id_or_name).await?;
    let (id, name) = (old.rule.signal_id, old.rule.name);
    if old.is_builtin {
        return Err(StoreError::Conflict(format!(
            "'{name}' is built in and cannot be deleted. Disable it instead"
        )));
    }
    let hits = db
        .run("DELETE FROM signal_hits WHERE signal_id = $1", &args![&id])
        .await?;
    db.run("DELETE FROM signal_rules WHERE signal_id = $1", &args![&id])
        .await?;
    audit(
        db,
        caller,
        "signal.delete",
        ("signal", &id),
        &json!({ "name": name, "hits_deleted": hits }),
    )
    .await?;
    Ok(id)
}

pub(crate) async fn hits(
    db: &dyn Db,
    caller: &CallerContext,
    filter: &SignalHitFilter,
) -> Result<Vec<SignalHit>, StoreError> {
    let who = db.who();
    let by_time = who.by_bytes;
    let sql = format!(
        "SELECT h.hit_uid, h.signal_id, r.name, r.severity, h.session_uid, h.event_uid, h.reason,
                h.detail_json, h.created_at
         FROM signal_hits h
         JOIN signal_rules r ON r.signal_id = h.signal_id
         JOIN sessions s ON s.session_uid = h.session_uid
         WHERE h.team_id {} AND {}
           AND (CAST($5 AS TEXT) IS NULL OR r.name = $5 OR r.signal_id = $5)
           AND (CAST($6 AS TEXT) IS NULL OR h.session_uid = $6)
         ORDER BY h.created_at {by_time} DESC, h.hit_uid DESC
         LIMIT $7",
        who.in_teams,
        who.session("s")
    );
    let mut args = caller_args(caller).to_vec();
    args.push((&filter.signal).into());
    args.push((&filter.session_uid).into());
    args.push(i64::from(filter.limit.clamp(1, MAX_LISTED)).into());
    let rows = db.rows(&sql, &args).await?;
    Ok(rows
        .iter()
        .map(|row| SignalHit {
            hit_uid: row.text(0),
            signal_id: row.text(1),
            signal_name: row.text(2),
            severity: row.text(3),
            session_uid: row.text(4),
            event_uid: row.opt_text(5),
            reason: row.text(6),
            detail_json: serde_json::from_str(&row.text(7)).unwrap_or(Value::Null),
            created_at: row.text(8),
        })
        .collect())
}

pub(crate) async fn dry_run(
    db: &dyn Db,
    caller: &CallerContext,
    id_or_name: &str,
) -> Result<SignalTestResult, StoreError> {
    let rule = find(db, caller, id_or_name).await?.rule;
    if rule.mode == SignalMode::Llm {
        return Err(bad_input(LLM_STAYS_OFF));
    }
    let check = Check::parse(&rule.rule_json)?;
    let scan = scan(db, caller, &check, i64::from(MAX_DRY_RUN_SESSIONS)).await?;
    Ok(SignalTestResult {
        signal_id: rule.signal_id,
        sessions_scanned: scan.found.sessions_scanned,
        matched_count: scan.found.matched_count,
        matches: scan.found.matches,
    })
}

struct Scan {
    found: SignalPreview,
    reads_private: bool,
}

async fn scan(
    db: &dyn Db,
    caller: &CallerContext,
    check: &Check,
    limit: i64,
) -> Result<Scan, StoreError> {
    let mut scan = Scan {
        found: SignalPreview::default(),
        reads_private: false,
    };
    if !may_read(caller) {
        return Ok(scan);
    }
    let who = db.who();
    let sql = format!(
        "SELECT s.session_uid, s.title, s.team_id, s.actor_handle, s.visibility, s.repo_slug
         FROM sessions s WHERE {}
         ORDER BY s.started_at {} DESC, s.session_uid DESC LIMIT $5",
        who.session("s"),
        who.by_bytes
    );
    let mut args = caller_args(caller).to_vec();
    args.push(limit.into());
    let recent = db.rows(&sql, &args).await?;
    for ses in &recent {
        let found = check.findings(db, &ses.text(0)).await?;
        if let Some(first) = found.into_iter().next() {
            scan.reads_private |=
                SessionOwner::from_row(ses, 2).is_private_to_somebody_else(caller);
            scan.found.matches.push(SignalTestMatch {
                session_uid: ses.text(0),
                title: ses.text(1),
                reason: first.reason,
                event_uid: first.event_uid,
            });
        }
    }
    scan.found.sessions_scanned = count(recent.len());
    scan.found.matched_count = count(scan.found.matches.len());
    Ok(scan)
}

// why: a token that only uploads sees no session anywhere else, and a pattern of its own would let it read them all
pub(crate) fn may_read(caller: &CallerContext) -> bool {
    caller.token_scope.is_none_or(|scope| scope.allows_read())
}

pub(crate) async fn preview(
    db: &dyn Db,
    caller: &CallerContext,
    asked: &SignalPreviewRequest,
) -> Result<(SignalPreview, bool), StoreError> {
    if asked.mode == SignalMode::Llm {
        return Err(bad_input(
            "llm rules cannot be previewed, since no part of Tapekeep runs them yet",
        ));
    }
    rule_text(asked.mode, &asked.rule_json)?;
    let check = Check::parse(&asked.rule_json)?;
    let scan = scan(db, caller, &check, asked.session_limit()).await?;
    Ok((scan.found, scan.reads_private))
}
