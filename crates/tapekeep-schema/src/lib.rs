use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::io::Read;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

pub mod account;
pub mod collectors;
pub mod observability;
pub mod own_server;
pub mod prices;

pub const WIRE_SCHEMA_VERSION: u32 = 1;
pub const PROTOCOL_VERSION: u32 = 1;
pub const PROTOCOL_HEADER: &str = "X-Tapekeep-Protocol";
pub const DEFAULT_WORKSPACE_ID: &str = "default";
pub const UPGRADE_NOTICE: &str = "Upgrading the archive: ";
pub const UPGRADE_LOCK: &str = ".upgrade.lock";
pub const MAX_BATCH_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_SINGLE_EVENT_RAW_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_FEEDBACK_BODY_BYTES: usize = 16 * 1024;

pub const E_USAGE: &str = "E_USAGE";
pub const E_INVALID_INPUT: &str = "E_INVALID_INPUT";
pub const E_AUTH_REQUIRED: &str = "E_AUTH_REQUIRED";
pub const E_FORBIDDEN: &str = "E_FORBIDDEN";
pub const E_NOT_FOUND: &str = "E_NOT_FOUND";
pub const E_CONFLICT: &str = "E_CONFLICT";
pub const E_RATE_LIMITED: &str = "E_RATE_LIMITED";
pub const E_PROTOCOL_MISMATCH: &str = "E_PROTOCOL_MISMATCH";
pub const E_FEEDBACK_DISABLED: &str = "E_FEEDBACK_DISABLED";
pub const E_SERVER_UNREACHABLE: &str = "E_SERVER_UNREACHABLE";
pub const E_SERVICE_UNAVAILABLE: &str = "E_SERVICE_UNAVAILABLE";
pub const E_INTERNAL: &str = "E_INTERNAL";
pub const E_DAMAGED_ENTRIES: &str = "E_DAMAGED_ENTRIES";
pub const DAMAGED_ENTRIES_HEADER: &str = "x-tapekeep-damaged-entries";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiErrorBody {
    pub code: String,
    pub message: String,
    pub hint: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiErrorEnvelope {
    pub error: ApiErrorBody,
}

impl ApiErrorEnvelope {
    pub fn new(
        code: impl Into<String>,
        message: impl Into<String>,
        hint: impl Into<String>,
    ) -> Self {
        Self {
            error: ApiErrorBody {
                code: code.into(),
                message: message.into(),
                hint: hint.into(),
            },
        }
    }
}

pub fn exit_code_for_error_code(code: &str) -> i32 {
    match code {
        E_USAGE | E_INVALID_INPUT | E_PROTOCOL_MISMATCH => 2,
        E_AUTH_REQUIRED | E_FORBIDDEN | E_FEEDBACK_DISABLED => 3,
        E_NOT_FOUND => 4,
        E_CONFLICT | E_RATE_LIMITED => 5,
        _ => 1,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedbackCategory {
    Bug,
    Ux,
    Docs,
    Perf,
    Security,
    Other,
}

impl FeedbackCategory {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Bug => "bug",
            Self::Ux => "ux",
            Self::Docs => "docs",
            Self::Perf => "perf",
            Self::Security => "security",
            Self::Other => "other",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "bug" => Some(Self::Bug),
            "ux" => Some(Self::Ux),
            "docs" => Some(Self::Docs),
            "perf" => Some(Self::Perf),
            "security" => Some(Self::Security),
            "other" => Some(Self::Other),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackChallenge {
    pub nonce: String,
    pub difficulty_bits: u8,
    pub expires_at_utc: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedbackSubmission {
    pub product: String,
    pub version: String,
    #[serde(default)]
    pub os_arch: String,
    pub category: FeedbackCategory,
    pub summary: String,
    #[serde(default)]
    pub repro: String,
    #[serde(default)]
    pub error_codes: Vec<String>,
    #[serde(default)]
    pub doctor_excerpt: String,
}

pub fn verify_feedback_pow(nonce: &str, solution: u64, difficulty_bits: u8) -> bool {
    let bits = difficulty_bits.min(32);
    let mut hasher = Sha256::new();
    hasher.update(nonce.as_bytes());
    hasher.update(b":");
    hasher.update(solution.to_string().as_bytes());
    let digest = hasher.finalize();
    leading_zero_bits(&digest) >= bits as u32
}

pub fn solve_feedback_pow(nonce: &str, difficulty_bits: u8) -> u64 {
    let mut solution = 0u64;
    loop {
        if verify_feedback_pow(nonce, solution, difficulty_bits) {
            return solution;
        }
        solution = solution.wrapping_add(1);
    }
}

pub fn feedback_fingerprint(product: &str, category: FeedbackCategory, summary: &str) -> String {
    let norm: String = summary
        .to_ascii_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut h = blake3::Hasher::new();
    h.update(product.as_bytes());
    h.update(b"|");
    h.update(category.as_str().as_bytes());
    h.update(b"|");
    h.update(norm.as_bytes());
    h.finalize().to_hex()[..24].to_string()
}

fn leading_zero_bits(bytes: &[u8]) -> u32 {
    let mut count = 0u32;
    for &b in bytes {
        if b == 0 {
            count += 8;
        } else {
            count += b.leading_zeros();
            break;
        }
    }
    count
}

#[derive(Debug, Error)]
pub enum SchemaError {
    #[error("zstd compression failed: {0}")]
    Compress(String),
    #[error("zstd decompression failed: {0}")]
    Decompress(String),
    #[error("decompressed payload exceeds {limit} byte ceiling")]
    PayloadTooLarge { limit: usize },
    #[error("zstd expansion ratio exceeds {max_ratio}:1 zip-bomb ceiling")]
    ZipBombDetected { max_ratio: usize },
    #[error("invalid wire batch: {0}")]
    InvalidBatch(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HarnessKind {
    ClaudeCode,
    Codex,
    Cursor,
    Copilot,
    OpenCode,
    GeminiCli,
    Antigravity,
    Cline,
    Aider,
    Pi,
    Amp,
    Goose,
    Grok,
    Windsurf,
    Otlp,
    GenericJsonl,
}

impl HarnessKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Cursor => "cursor",
            Self::Copilot => "copilot",
            Self::OpenCode => "opencode",
            Self::GeminiCli => "gemini-cli",
            Self::Antigravity => "antigravity",
            Self::Cline => "cline",
            Self::Aider => "aider",
            Self::Pi => "pi",
            Self::Amp => "amp",
            Self::Goose => "goose",
            Self::Grok => "grok",
            Self::Windsurf => "windsurf",
            Self::Otlp => "otlp",
            Self::GenericJsonl => "generic-jsonl",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "claude-code" => Some(Self::ClaudeCode),
            "codex" => Some(Self::Codex),
            "cursor" => Some(Self::Cursor),
            "copilot" => Some(Self::Copilot),
            "opencode" => Some(Self::OpenCode),
            "gemini-cli" => Some(Self::GeminiCli),
            "antigravity" => Some(Self::Antigravity),
            "cline" => Some(Self::Cline),
            "aider" => Some(Self::Aider),
            "pi" => Some(Self::Pi),
            "amp" => Some(Self::Amp),
            "goose" => Some(Self::Goose),
            "grok" => Some(Self::Grok),
            "windsurf" => Some(Self::Windsurf),
            "otlp" => Some(Self::Otlp),
            "generic-jsonl" => Some(Self::GenericJsonl),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    Private,
    Team,
}

impl Visibility {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Team => "team",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "private" => Some(Self::Private),
            "team" => Some(Self::Team),
            _ => None,
        }
    }
}

// why: a tool starts a sub-agent for part of a task; a person makes a fork to continue an older chat as a new one
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionLink {
    SubAgent,
    Fork,
}

impl SessionLink {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SubAgent => "sub_agent",
            Self::Fork => "fork",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "sub_agent" => Some(Self::SubAgent),
            "fork" => Some(Self::Fork),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    UserMsg,
    AssistantMsg,
    Thinking,
    ToolCall,
    ToolResult,
    Usage,
    Meta,
    Error,
    SpoolGap,
}

impl EventKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::UserMsg => "user_msg",
            Self::AssistantMsg => "assistant_msg",
            Self::Thinking => "thinking",
            Self::ToolCall => "tool_call",
            Self::ToolResult => "tool_result",
            Self::Usage => "usage",
            Self::Meta => "meta",
            Self::Error => "error",
            Self::SpoolGap => "spool_gap",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "user_msg" => Some(Self::UserMsg),
            "assistant_msg" => Some(Self::AssistantMsg),
            "thinking" => Some(Self::Thinking),
            "tool_call" => Some(Self::ToolCall),
            "tool_result" => Some(Self::ToolResult),
            "usage" => Some(Self::Usage),
            "meta" => Some(Self::Meta),
            "error" => Some(Self::Error),
            "spool_gap" => Some(Self::SpoolGap),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Ok,
    Error,
    Timeout,
    Denied,
    Unknown,
}

impl ToolStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
            Self::Timeout => "timeout",
            Self::Denied => "denied",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "ok" => Some(Self::Ok),
            "error" => Some(Self::Error),
            "timeout" => Some(Self::Timeout),
            "denied" => Some(Self::Denied),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileOp {
    Read,
    Write,
    Edit,
    Delete,
    Grep,
}

impl FileOp {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Edit => "edit",
            Self::Delete => "delete",
            Self::Grep => "grep",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "read" => Some(Self::Read),
            "write" => Some(Self::Write),
            "edit" => Some(Self::Edit),
            "delete" => Some(Self::Delete),
            "grep" => Some(Self::Grep),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactionProof {
    pub checked: bool,
    pub redactor_version: String,
    pub ruleset_sha256: String,
    pub counts: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallRecord {
    pub call_id: Option<String>,
    pub tool_name: String,
    pub status: ToolStatus,
    pub exit_code: Option<i32>,
    pub duration_ms: Option<i64>,
    pub error_fingerprint: Option<String>,
    pub error_summary: Option<String>,
    // why: some tools name a new sub-agent only in the log of the session that started it
    #[serde(default)]
    pub started_session_uid: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRecord {
    pub dedup_key: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub reasoning_tokens: i64,
}

pub const MOST_TOKENS_OF_A_REPLY: i64 = 10_000_000_000;

// why: a damaged log can hold any number. No reply has this many tokens, and a few of the largest numbers do not fit in a sum
pub fn token_count(told: Option<i64>) -> i64 {
    told.filter(|n| (0..=MOST_TOKENS_OF_A_REPLY).contains(n))
        .unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTouchRecord {
    pub path_rel: String,
    pub op: FileOp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionUpsert {
    pub session_uid: String,
    pub harness: HarnessKind,
    pub external_session_id: String,
    pub parent_session_uid: Option<String>,
    #[serde(default)]
    pub parent_link: Option<SessionLink>,
    #[serde(default)]
    pub parent_call_id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    // why: without a title of its own a chat is sent with a prompt as the title, and that must not replace one
    #[serde(default)]
    pub title_from_tool: bool,
    pub repo_slug: Option<String>,
    pub git_branch: Option<String>,
    pub cwd_hash: Option<String>,
    pub primary_model: Option<String>,
    pub visibility: Option<Visibility>,
    pub started_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventRecord {
    pub event_uid: String,
    pub session_uid: String,
    pub seq_num: i64,
    pub parent_event_uid: Option<String>,
    pub event_kind: EventKind,
    pub role: Option<String>,
    pub model: Option<String>,
    pub occurred_at: DateTime<Utc>,
    pub text_body: String,
    pub tool_call: Option<ToolCallRecord>,
    pub usage: Option<UsageRecord>,
    pub files_touched: Vec<FileTouchRecord>,
    pub redaction_count: u64,
    pub raw_verbatim_json: String,
    // why: an archive recognises a repeated upload by the hash of its entries, so a field nobody filled must not be sent
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_estimated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span_kind: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatchEnvelope {
    pub schema_version: u32,
    pub client_id: String,
    pub host_label: String,
    pub redaction_proof: RedactionProof,
    pub sessions: Vec<SessionUpsert>,
    pub events: Vec<EventRecord>,
}

const MAX_ID_BYTES: usize = 200;

fn is_id(id: &str) -> bool {
    let is_divider = |c: char| c == '/' || c == '\\' || c.is_control() || c.is_whitespace();
    (1..=MAX_ID_BYTES).contains(&id.len()) && !id.contains(is_divider)
}

impl BatchEnvelope {
    pub fn validate(&self) -> Result<(), SchemaError> {
        if self.schema_version != WIRE_SCHEMA_VERSION {
            return Err(SchemaError::InvalidBatch(format!(
                "unsupported schema_version {} (expected {})",
                self.schema_version, WIRE_SCHEMA_VERSION
            )));
        }
        if !self.redaction_proof.checked {
            return Err(SchemaError::InvalidBatch(
                "redaction_proof.checked must be true".into(),
            ));
        }
        if self.redaction_proof.ruleset_sha256.len() != 64
            || !self
                .redaction_proof
                .ruleset_sha256
                .bytes()
                .all(|b| b.is_ascii_hexdigit())
        {
            return Err(SchemaError::InvalidBatch(
                "redaction_proof.ruleset_sha256 must be 64 hex chars".into(),
            ));
        }
        if self.client_id.trim().is_empty() {
            return Err(SchemaError::InvalidBatch("client_id is empty".into()));
        }
        let of_sessions = self.sessions.iter().map(|s| &s.session_uid);
        let of_events = self.events.iter().map(|e| &e.session_uid);
        if !of_sessions.chain(of_events).all(|uid| is_id(uid)) {
            return Err(SchemaError::InvalidBatch(format!(
                "a session_uid must have 1 to {MAX_ID_BYTES} characters, \
                 without spaces, slashes, backslashes or control characters"
            )));
        }
        for ev in &self.events {
            if ev.raw_verbatim_json.len() > MAX_SINGLE_EVENT_RAW_BYTES {
                return Err(SchemaError::InvalidBatch(format!(
                    "event {} raw_verbatim_json exceeds {} bytes",
                    ev.event_uid, MAX_SINGLE_EVENT_RAW_BYTES
                )));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngestAck {
    pub batch_idempotency_key: String,
    pub accepted: u64,
    pub deduplicated: u64,
    pub batch_replayed: bool,
}

pub fn derive_session_uid(
    namespace: &str,
    harness: HarnessKind,
    external_session_id: &str,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"tk-ses-v1\0");
    hasher.update(namespace.as_bytes());
    hasher.update(b"\0");
    hasher.update(harness.as_str().as_bytes());
    hasher.update(b"\0");
    hasher.update(external_session_id.as_bytes());
    let digest = hasher.finalize();
    format!("ses_{}", hex::encode(&digest.as_bytes()[..16]))
}

pub fn derive_event_uid(session_uid: &str, source_event_key: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"tk-evt-v1\0");
    hasher.update(session_uid.as_bytes());
    hasher.update(b"\0");
    hasher.update(source_event_key.as_bytes());
    let digest = hasher.finalize();
    format!("evt_{}", hex::encode(&digest.as_bytes()[..16]))
}

pub fn derive_tool_call_uid(event_uid: &str, call_id: &str, tool_name: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"tk-tc-v1\0");
    hasher.update(event_uid.as_bytes());
    hasher.update(b"\0");
    hasher.update(call_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(tool_name.as_bytes());
    let digest = hasher.finalize();
    format!("tc_{}", hex::encode(&digest.as_bytes()[..16]))
}

pub fn derive_batch_idempotency_key(client_id: &str, event_uids: &[String]) -> String {
    let mut sorted = event_uids.to_vec();
    sorted.sort();
    sorted.dedup();
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"tk-batch-v1\0");
    hasher.update(client_id.as_bytes());
    for uid in &sorted {
        hasher.update(b"\0");
        hasher.update(uid.as_bytes());
    }
    let digest = hasher.finalize();
    format!("bat_{}", hex::encode(&digest.as_bytes()[..16]))
}

pub fn derive_error_fingerprint(tool_name: &str, error_summary: &str) -> String {
    let normalized: String = error_summary
        .chars()
        .take(200)
        .map(|c| {
            if c.is_ascii_digit() {
                '#'
            } else {
                c.to_ascii_lowercase()
            }
        })
        .collect();
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"tk-err-v1\0");
    hasher.update(tool_name.as_bytes());
    hasher.update(b"\0");
    hasher.update(normalized.trim().as_bytes());
    hex::encode(&hasher.finalize().as_bytes()[..8])
}

pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().into()
}

pub fn blake3_hex(data: &[u8]) -> String {
    blake3::hash(data).to_hex().to_string()
}

pub fn new_ulid() -> String {
    const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let now_ms = Utc::now().timestamp_millis().max(0).cast_unsigned();
    let mut rand_bytes = [0u8; 10];
    if let Err(err) = getrandom::fill(&mut rand_bytes) {
        panic!("OS CSPRNG unavailable: {err}");
    }

    let mut out = [0u8; 26];
    let mut ts = now_ms;
    for slot in out[..10].iter_mut().rev() {
        let idx = usize::try_from(ts & 0x1F).unwrap_or(0);
        *slot = ALPHABET[idx];
        ts >>= 5;
    }
    let mut val: u128 = 0;
    for &b in &rand_bytes {
        val = (val << 8) | u128::from(b);
    }
    for slot in out[10..26].iter_mut().rev() {
        let idx = usize::try_from(val & 0x1F).unwrap_or(0);
        *slot = ALPHABET[idx];
        val >>= 5;
    }
    out.into_iter().map(char::from).collect()
}

pub const ZSTD_DICT_NONE_ID: i32 = 0;
pub const ZSTD_DICT_V1_ID: i32 = 1;
pub const ZSTD_DICT_MAX_INPUT_BYTES: usize = 8192;
const ZSTD_DICT_V1_BYTES: &[u8] = include_bytes!("zstd_dict_v1.bin");

thread_local! {
    // why: loading the dictionary costs far more than compressing one event with it
    static DICT_V1_COMPRESSORS: RefCell<BTreeMap<i32, zstd::bulk::Compressor<'static>>> =
        const { RefCell::new(BTreeMap::new()) };
}

pub fn zstd_compress(input: &[u8], level: i32) -> Result<Vec<u8>, SchemaError> {
    zstd::bulk::compress(input, level).map_err(|e| SchemaError::Compress(e.to_string()))
}

pub fn zstd_compress_with_dict(
    input: &[u8],
    level: i32,
    dict_id: i32,
) -> Result<Vec<u8>, SchemaError> {
    match dict_id {
        ZSTD_DICT_NONE_ID => zstd_compress(input, level),
        ZSTD_DICT_V1_ID => DICT_V1_COMPRESSORS.with_borrow_mut(|ready| {
            let comp = match ready.entry(level) {
                Entry::Occupied(e) => e.into_mut(),
                Entry::Vacant(e) => e.insert(
                    zstd::bulk::Compressor::with_dictionary(level, ZSTD_DICT_V1_BYTES)
                        .map_err(|e| SchemaError::Compress(e.to_string()))?,
                ),
            };
            comp.compress(input)
                .map_err(|e| SchemaError::Compress(e.to_string()))
        }),
        other => Err(SchemaError::Compress(format!(
            "unsupported zstd_dict_id {other}"
        ))),
    }
}

pub fn zstd_compress_adaptive(input: &[u8], level: i32) -> Result<(Vec<u8>, i32), SchemaError> {
    let plain = zstd_compress(input, level)?;
    if input.len() <= ZSTD_DICT_MAX_INPUT_BYTES {
        let with_dict = zstd_compress_with_dict(input, level, ZSTD_DICT_V1_ID)?;
        if with_dict.len() < plain.len() {
            return Ok((with_dict, ZSTD_DICT_V1_ID));
        }
    }
    Ok((plain, ZSTD_DICT_NONE_ID))
}

fn read_bounded_stream<R: Read>(
    reader: R,
    compressed_len: usize,
    max_bytes: usize,
    max_ratio: usize,
) -> Result<Vec<u8>, SchemaError> {
    let mut limited = reader.take((max_bytes as u64).saturating_add(1));
    let mut out = Vec::with_capacity(compressed_len.saturating_mul(3).min(max_bytes));
    let mut buf = [0u8; 16 * 1024];
    let ratio_floor = compressed_len.max(256);
    loop {
        let n = limited
            .read(&mut buf)
            .map_err(|e| SchemaError::Decompress(e.to_string()))?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        if out.len() > max_bytes {
            return Err(SchemaError::PayloadTooLarge { limit: max_bytes });
        }
        if out.len() > 64 * 1024 && out.len() > ratio_floor.saturating_mul(max_ratio) {
            return Err(SchemaError::ZipBombDetected { max_ratio });
        }
    }
    Ok(out)
}

pub fn zstd_decompress_bounded(
    compressed: &[u8],
    max_bytes: usize,
    max_ratio: usize,
) -> Result<Vec<u8>, SchemaError> {
    if compressed.is_empty() {
        return Err(SchemaError::Decompress("empty zstd frame".into()));
    }
    let decoder = zstd::stream::read::Decoder::new(compressed)
        .map_err(|e| SchemaError::Decompress(e.to_string()))?;
    read_bounded_stream(decoder, compressed.len(), max_bytes, max_ratio)
}

pub fn zstd_decompress_with_dict_bounded(
    compressed: &[u8],
    dict_id: i32,
    max_bytes: usize,
    max_ratio: usize,
) -> Result<Vec<u8>, SchemaError> {
    if compressed.is_empty() {
        return Err(SchemaError::Decompress("empty zstd frame".into()));
    }
    match dict_id {
        ZSTD_DICT_NONE_ID => zstd_decompress_bounded(compressed, max_bytes, max_ratio),
        ZSTD_DICT_V1_ID => {
            let decoder =
                zstd::stream::read::Decoder::with_dictionary(compressed, ZSTD_DICT_V1_BYTES)
                    .map_err(|e| SchemaError::Decompress(e.to_string()))?;
            read_bounded_stream(decoder, compressed.len(), max_bytes, max_ratio)
        }
        other => Err(SchemaError::Decompress(format!(
            "unsupported zstd_dict_id {other}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_count_that_a_reply_can_have_counts() {
        let most = MOST_TOKENS_OF_A_REPLY;
        for (told, wanted) in [
            (None, 0),
            (Some(i64::MIN), 0),
            (Some(-1), 0),
            (Some(0), 0),
            (Some(most), most),
            (Some(most + 1), 0),
            (Some(i64::MAX), 0),
        ] {
            assert_eq!(token_count(told), wanted);
        }
    }

    #[test]
    fn deterministic_ids_are_stable_and_order_independent() {
        let s1 = derive_session_uid("team-a", HarnessKind::ClaudeCode, "uuid-1");
        let s2 = derive_session_uid("team-a", HarnessKind::ClaudeCode, "uuid-1");
        let s3 = derive_session_uid("team-b", HarnessKind::ClaudeCode, "uuid-1");
        assert_eq!(s1, s2);
        assert_ne!(s1, s3);

        let e1 = derive_event_uid(&s1, "line-1");
        let e2 = derive_event_uid(&s1, "line-2");
        assert_eq!(
            derive_batch_idempotency_key("cli-1", &[e1.clone(), e2.clone()]),
            derive_batch_idempotency_key("cli-1", &[e2, e1])
        );
    }

    #[test]
    fn zstd_roundtrip_and_zip_bomb_protection() {
        let payload = b"hello tapekeep trace archive".repeat(20);
        let compressed = zstd_compress(&payload, 3).unwrap();
        let back = zstd_decompress_bounded(&compressed, 1024 * 1024, 50).unwrap();
        assert_eq!(back, payload);

        let bomb = vec![0u8; 256 * 1024];
        let bomb_zst = zstd_compress(&bomb, 3).unwrap();
        let err = zstd_decompress_bounded(&bomb_zst, MAX_BATCH_BYTES, 50).unwrap_err();
        assert!(matches!(err, SchemaError::ZipBombDetected { .. }));

        let err2 = zstd_decompress_bounded(&compressed, 32, 1000).unwrap_err();
        assert!(matches!(err2, SchemaError::PayloadTooLarge { limit: 32 }));
    }

    #[test]
    fn zstd_dict_v1_adaptive_roundtrip_and_unknown_dict_rejection() {
        let event = br#"{"type":"assistant","uuid":"u-1","timestamp":"2026-12-21T10:00:00Z","sessionId":"ses-1","message":{"id":"msg_1","role":"assistant","model":"claude-opus-4-6","content":[{"type":"tool_use","id":"toolu_1","name":"Edit","input":{"file_path":"src/lib.rs"}}],"usage":{"input_tokens":1200,"output_tokens":240,"cache_read_input_tokens":48000}}}"#;
        let plain = zstd_compress(event, 6).unwrap();
        let (adaptive, dict_id) = zstd_compress_adaptive(event, 6).unwrap();
        assert_eq!(dict_id, ZSTD_DICT_V1_ID);
        assert!(adaptive.len() < plain.len());
        let back = zstd_decompress_with_dict_bounded(&adaptive, dict_id, 1024 * 1024, 200).unwrap();
        assert_eq!(back, event);

        let err = zstd_decompress_with_dict_bounded(&adaptive, 99, 1024 * 1024, 200).unwrap_err();
        assert!(matches!(err, SchemaError::Decompress(_)));
    }

    #[test]
    fn a_reused_dict_compressor_writes_the_same_bytes_as_a_fresh_one() {
        for level in [6, 7, 6] {
            for i in 0..400usize {
                let len = (i * 7919) % (ZSTD_DICT_MAX_INPUT_BYTES + 1);
                let input: Vec<u8> = (0..len)
                    .map(|j| b"{\"type\":\"assistant\"} tool_use"[(j * (1 + i % 5) + i) % 28])
                    .collect();
                let fresh = zstd::bulk::Compressor::with_dictionary(level, ZSTD_DICT_V1_BYTES)
                    .unwrap()
                    .compress(&input)
                    .unwrap();
                let reused = zstd_compress_with_dict(&input, level, ZSTD_DICT_V1_ID).unwrap();
                assert_eq!(reused, fresh, "level {level}, input {i}");
            }
        }
    }

    #[test]
    fn ulid_is_26_chars_and_unique() {
        let a = new_ulid();
        let b = new_ulid();
        assert_eq!(a.len(), 26);
        assert_eq!(b.len(), 26);
        assert_ne!(a, b);
    }

    #[test]
    fn feedback_pow_and_exit_code_mapping_are_deterministic() {
        let sol = solve_feedback_pow("tk-nonce-test", 12);
        assert!(verify_feedback_pow("tk-nonce-test", sol, 12));
        assert!(!verify_feedback_pow("tk-nonce-other", sol, 16));
        assert_eq!(exit_code_for_error_code(E_USAGE), 2);
        assert_eq!(exit_code_for_error_code(E_FEEDBACK_DISABLED), 3);
        assert_eq!(exit_code_for_error_code(E_NOT_FOUND), 4);
        assert_eq!(exit_code_for_error_code(E_RATE_LIMITED), 5);
        assert_eq!(
            feedback_fingerprint("tapekeep", FeedbackCategory::Bug, "  WAL   busy "),
            feedback_fingerprint("tapekeep", FeedbackCategory::Bug, "wal busy")
        );
    }
}
