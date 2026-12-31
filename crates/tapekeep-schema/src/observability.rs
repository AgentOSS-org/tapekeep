use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_SQL_ROWS: u32 = 1000;
pub const DEFAULT_SQL_ROWS: u32 = 200;
pub const MAX_DRY_RUN_SESSIONS: u32 = 200;
pub const MAX_PENDING_PROPOSALS: u32 = 50;
pub const MAX_PROPOSAL_SAMPLES: usize = 10;
pub const DEFAULT_BACKFILL_SESSIONS: u32 = 2000;
pub const MAX_BACKFILL_SESSIONS: u32 = 5000;

pub const SPAN_KINDS: [&str; 6] = ["trace", "agent", "llm", "tool", "retrieval", "error"];
pub const SIGNAL_SEVERITIES: [&str; 3] = ["high", "medium", "info"];

pub const LONGEST_SPAN_MS: i64 = 366 * 24 * 60 * 60 * 1000;
pub const HIGHEST_COST_USD: f64 = 1_000_000.0;

// why: these numbers come from logs and other programs, and one absurd value would spoil every sum it is part of
pub fn span_millis(told: Option<i64>) -> Option<i64> {
    told.filter(|ms| (0..=LONGEST_SPAN_MS).contains(ms))
}

pub fn span_cost(told: Option<f64>) -> Option<f64> {
    told.filter(|usd| (0.0..=HIGHEST_COST_USD).contains(usd))
}

pub fn span_kind(told: Option<&str>) -> Option<&'static str> {
    let told = told?.trim();
    SPAN_KINDS
        .into_iter()
        .find(|kind| kind.eq_ignore_ascii_case(told))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSignalBadge {
    pub signal_id: String,
    pub name: String,
    pub severity: String,
    pub count: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScoreSource {
    Human,
    Eval,
    #[default]
    Api,
}

impl ScoreSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Human => "human",
            Self::Eval => "eval",
            Self::Api => "api",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "human" => Some(Self::Human),
            "eval" => Some(Self::Eval),
            "api" => Some(Self::Api),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewScore {
    pub session_uid: String,
    #[serde(default)]
    pub event_uid: Option<String>,
    pub name: String,
    #[serde(default)]
    pub value_num: Option<f64>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub source: ScoreSource,
    #[serde(default)]
    pub comment: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScoreRecord {
    pub score_uid: String,
    pub session_uid: String,
    pub event_uid: Option<String>,
    pub name: String,
    pub value_num: Option<f64>,
    pub label: Option<String>,
    pub source: ScoreSource,
    pub comment: Option<String>,
    pub actor_handle: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalMode {
    #[default]
    Deterministic,
    Llm,
}

impl SignalMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Deterministic => "deterministic",
            Self::Llm => "llm",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "deterministic" => Some(Self::Deterministic),
            "llm" => Some(Self::Llm),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SignalRule {
    pub signal_id: String,
    pub name: String,
    pub description: String,
    pub mode: SignalMode,
    pub rule_json: Value,
    pub severity: String,
    pub enabled: bool,
    pub webhook_url: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SignalRuleWithStats {
    #[serde(flatten)]
    pub rule: SignalRule,
    pub hits_24h: i64,
    pub hits_7d: i64,
    pub daily_7d: Vec<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewSignalRule {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub mode: SignalMode,
    #[serde(default)]
    pub rule_json: Value,
    #[serde(default)]
    pub severity: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub webhook_url: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SignalRulePatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_json: Option<Value>,
    // why: `null` takes the address away, and leaving the field out keeps it
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "told"
    )]
    pub webhook_url: Option<Option<String>>,
}

fn told<'de, D, T>(from: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(from).map(Some)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SignalHit {
    pub hit_uid: String,
    pub signal_id: String,
    pub signal_name: String,
    pub severity: String,
    pub session_uid: String,
    pub event_uid: Option<String>,
    pub reason: String,
    pub detail_json: Value,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignalTestMatch {
    pub session_uid: String,
    pub title: String,
    pub reason: String,
    #[serde(default)]
    pub event_uid: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignalTestResult {
    pub signal_id: String,
    pub sessions_scanned: i64,
    pub matched_count: i64,
    pub matches: Vec<SignalTestMatch>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SignalPreviewRequest {
    #[serde(default)]
    pub mode: SignalMode,
    #[serde(default)]
    pub rule_json: Value,
    #[serde(default)]
    pub limit: Option<i64>,
}

impl SignalPreviewRequest {
    pub fn session_limit(&self) -> i64 {
        let most = i64::from(MAX_DRY_RUN_SESSIONS);
        self.limit.unwrap_or(most).clamp(1, most)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignalPreview {
    pub sessions_scanned: i64,
    pub matched_count: i64,
    pub matches: Vec<SignalTestMatch>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalSource {
    Mcp,
    Cli,
    #[default]
    Api,
}

impl ProposalSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mcp => "mcp",
            Self::Cli => "cli",
            Self::Api => "api",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "mcp" => Some(Self::Mcp),
            "cli" => Some(Self::Cli),
            "api" => Some(Self::Api),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalStatus {
    Pending,
    Approved,
    Dismissed,
}

impl ProposalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Dismissed => "dismissed",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "pending" => Some(Self::Pending),
            "approved" => Some(Self::Approved),
            "dismissed" => Some(Self::Dismissed),
            _ => None,
        }
    }

    // why: `Some(None)` stands for `all`, and nothing at all for a word that is no status
    pub fn parse_filter(s: Option<&str>) -> Option<Option<Self>> {
        match s {
            None => Some(Some(Self::Pending)),
            Some("all") => Some(None),
            Some(s) => Self::parse_str(s).map(Some),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewSignalProposal {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub mode: SignalMode,
    #[serde(default)]
    pub rule_json: Value,
    #[serde(default)]
    pub severity: Option<String>,
    pub rationale: String,
    #[serde(default)]
    pub sample_session_uids: Vec<String>,
    #[serde(default)]
    pub proposed_by_source: ProposalSource,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SignalProposal {
    pub proposal_id: String,
    pub name: String,
    pub description: String,
    pub mode: SignalMode,
    pub rule_json: Value,
    pub severity: String,
    pub rationale: String,
    pub sample_session_uids: Vec<String>,
    pub preview_matched_count: i64,
    pub preview_scanned_count: i64,
    pub proposed_by_actor: String,
    pub proposed_by_source: ProposalSource,
    pub status: ProposalStatus,
    pub reviewed_by_actor: Option<String>,
    pub review_note: Option<String>,
    pub created_signal_id: Option<String>,
    pub created_at: String,
    pub reviewed_at: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ApproveSignalProposal {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_json: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_note: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DismissSignalProposal {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApprovedSignalProposal {
    pub proposal: SignalProposal,
    pub signal: SignalRuleWithStats,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackfillRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_costs: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackfillResult {
    pub sessions_scanned: i64,
    pub rules_evaluated: i64,
    pub hits_added: i64,
    pub costs_estimated: i64,
    pub prices_as_of: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewDataset {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DatasetSummary {
    pub dataset_id: String,
    pub name: String,
    pub description: String,
    pub item_count: i64,
    pub run_count: i64,
    pub latest_pass_rate: Option<f64>,
    pub created_at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NewDatasetItem {
    #[serde(default)]
    pub source_session_uid: Option<String>,
    #[serde(default)]
    pub source_event_uid: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub input_json: Option<Value>,
    #[serde(default)]
    pub expected_json: Option<Value>,
    #[serde(default)]
    pub metadata_json: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DatasetItem {
    pub item_uid: String,
    pub dataset_id: String,
    pub source_session_uid: Option<String>,
    pub source_event_uid: Option<String>,
    pub title: String,
    pub input_json: Value,
    pub expected_json: Value,
    pub metadata_json: Value,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalRunSummary {
    pub run_uid: String,
    pub dataset_id: String,
    pub dataset_name: String,
    pub name: String,
    pub git_sha: Option<String>,
    pub model: Option<String>,
    pub baseline_run_uid: Option<String>,
    pub total_cases: i64,
    pub passed_cases: i64,
    pub pass_rate: f64,
    pub p95_ms: Option<i64>,
    pub total_cost_usd: Option<f64>,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalCaseResult {
    pub item_uid: String,
    #[serde(default)]
    pub output_json: Value,
    pub passed: bool,
    #[serde(default)]
    pub score_num: Option<f64>,
    #[serde(default)]
    pub latency_ms: Option<i64>,
    #[serde(default)]
    pub cost_usd: Option<f64>,
    #[serde(default)]
    pub error_text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewEvalRun {
    pub dataset: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub git_sha: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub baseline_run_uid: Option<String>,
    pub results: Vec<EvalCaseResult>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalRunDetail {
    pub run: EvalRunSummary,
    pub results: Vec<EvalCaseResult>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvalCaseStatus {
    Improved,
    Regressed,
    SamePass,
    SameFail,
    New,
    Removed,
}

impl EvalCaseStatus {
    pub fn of(baseline: Option<bool>, candidate: Option<bool>) -> Self {
        match (baseline, candidate) {
            (Some(false), Some(true)) => Self::Improved,
            (Some(true), Some(false)) => Self::Regressed,
            (Some(true), Some(true)) => Self::SamePass,
            (Some(false), Some(false)) => Self::SameFail,
            (None, _) => Self::New,
            (Some(_), None) => Self::Removed,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalCompareCase {
    pub item_uid: String,
    pub title: String,
    pub source_session_uid: Option<String>,
    pub input_json: Value,
    pub expected_json: Value,
    pub baseline: Option<EvalCaseResult>,
    pub candidate: Option<EvalCaseResult>,
    pub status: EvalCaseStatus,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalCompareResponse {
    pub baseline: EvalRunSummary,
    pub candidate: EvalRunSummary,
    pub pass_rate_delta: f64,
    pub p95_ms_delta: Option<i64>,
    pub cost_usd_delta: Option<f64>,
    pub cases: Vec<EvalCompareCase>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqlQueryRequest {
    pub sql: String,
    #[serde(default)]
    pub limit: Option<i64>,
}

impl SqlQueryRequest {
    pub fn row_limit(&self) -> u32 {
        let asked = self.limit.unwrap_or(i64::from(DEFAULT_SQL_ROWS));
        u32::try_from(asked.clamp(1, i64::from(MAX_SQL_ROWS))).unwrap_or(DEFAULT_SQL_ROWS)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SqlQueryResponse {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub row_count: usize,
    pub truncated: bool,
    pub elapsed_ms: f64,
    pub backend: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TraceIngested {
    pub session_uid: String,
    pub title: String,
    pub harness: String,
    pub repo_slug: Option<String>,
    pub error_count: i64,
    pub started_at: String,
    pub signals: Vec<SessionSignalBadge>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SignalHitNotice {
    pub hit_uid: String,
    pub signal_id: String,
    pub signal_name: String,
    pub severity: String,
    pub session_uid: String,
    pub reason: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScoreCreated {
    pub score_uid: String,
    pub session_uid: String,
    pub event_uid: Option<String>,
    pub name: String,
    pub value_num: Option<f64>,
    pub label: Option<String>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn numbers_no_span_can_have_are_dropped() {
        assert_eq!(span_millis(Some(0)), Some(0));
        assert_eq!(span_millis(Some(-1)), None);
        assert_eq!(span_millis(Some(i64::MAX)), None);
        assert_eq!(span_cost(Some(0.25)), Some(0.25));
        for bad in [-0.01, f64::NAN, f64::INFINITY, 1e300] {
            assert_eq!(span_cost(Some(bad)), None, "{bad}");
        }
        assert_eq!(span_kind(Some(" LLM ")), Some("llm"));
        assert_eq!(span_kind(Some("chat")), None);
        assert_eq!(span_kind(None), None);
    }

    #[test]
    fn a_patch_tells_a_removed_webhook_from_an_absent_one() {
        let absent: SignalRulePatch = serde_json::from_value(json!({"enabled": false})).unwrap();
        assert_eq!(absent.webhook_url, None);
        assert_eq!(absent.enabled, Some(false));
        let removed: SignalRulePatch =
            serde_json::from_value(json!({"webhook_url": null})).unwrap();
        assert_eq!(removed.webhook_url, Some(None));
        let set: SignalRulePatch =
            serde_json::from_value(json!({"webhook_url": "https://x.test/h"})).unwrap();
        assert_eq!(set.webhook_url, Some(Some("https://x.test/h".into())));
    }

    #[test]
    fn a_rule_with_stats_is_one_flat_object() {
        let shown = serde_json::to_value(SignalRuleWithStats {
            rule: SignalRule {
                signal_id: "sig_1".into(),
                name: "retry-loop".into(),
                description: String::new(),
                mode: SignalMode::Deterministic,
                rule_json: json!({"kind": "retry_loop"}),
                severity: "high".into(),
                enabled: true,
                webhook_url: None,
                created_at: "t".into(),
                updated_at: "t".into(),
            },
            hits_24h: 1,
            hits_7d: 2,
            daily_7d: vec![0, 0, 0, 0, 0, 1, 1],
        })
        .unwrap();
        assert_eq!(shown["name"], "retry-loop");
        assert_eq!(shown["mode"], "deterministic");
        assert_eq!(shown["webhook_url"], Value::Null);
        assert_eq!(shown["daily_7d"].as_array().unwrap().len(), 7);
        assert!(shown.get("rule").is_none());
    }

    #[test]
    fn a_row_limit_stays_in_range() {
        let limit = |limit| {
            SqlQueryRequest {
                sql: String::new(),
                limit,
            }
            .row_limit()
        };
        assert_eq!(limit(None), 200);
        assert_eq!(limit(Some(0)), 1);
        assert_eq!(limit(Some(-9)), 1);
        assert_eq!(limit(Some(77)), 77);
        assert_eq!(limit(Some(i64::MAX)), 1000);
    }

    #[test]
    fn a_preview_scans_at_most_200_sessions() {
        let limit = |limit| SignalPreviewRequest {
            limit,
            ..SignalPreviewRequest::default()
        };
        assert_eq!(limit(None).session_limit(), 200);
        assert_eq!(limit(Some(-1)).session_limit(), 1);
        assert_eq!(limit(Some(7)).session_limit(), 7);
        assert_eq!(limit(Some(i64::MAX)).session_limit(), 200);
    }

    #[test]
    fn a_proposal_status_and_source_read_back_as_written() {
        use ProposalStatus::{Approved, Dismissed, Pending};
        for status in [Pending, Approved, Dismissed] {
            let text = status.as_str();
            assert_eq!(ProposalStatus::parse_str(text), Some(status));
            assert_eq!(serde_json::to_value(status).unwrap(), text);
            assert_eq!(ProposalStatus::parse_filter(Some(text)), Some(Some(status)));
        }
        assert_eq!(ProposalStatus::parse_filter(None), Some(Some(Pending)));
        assert_eq!(ProposalStatus::parse_filter(Some("all")), Some(None));
        assert_eq!(ProposalStatus::parse_filter(Some("open")), None);
        for source in [
            ProposalSource::Mcp,
            ProposalSource::Cli,
            ProposalSource::Api,
        ] {
            let text = source.as_str();
            assert_eq!(ProposalSource::parse_str(text), Some(source));
            assert_eq!(serde_json::to_value(source).unwrap(), text);
        }
        assert_eq!(ProposalSource::parse_str("web"), None);
    }

    #[test]
    fn a_compared_case_gets_the_status_of_its_two_results() {
        use EvalCaseStatus::{Improved, New, Regressed, Removed, SameFail, SamePass};
        for (baseline, candidate, status, text) in [
            (Some(false), Some(true), Improved, "improved"),
            (Some(true), Some(false), Regressed, "regressed"),
            (Some(true), Some(true), SamePass, "same_pass"),
            (Some(false), Some(false), SameFail, "same_fail"),
            (None, Some(true), New, "new"),
            (Some(true), None, Removed, "removed"),
        ] {
            assert_eq!(EvalCaseStatus::of(baseline, candidate), status);
            assert_eq!(serde_json::to_value(status).unwrap(), text);
        }
    }
}
