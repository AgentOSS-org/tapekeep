use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Seek, Write};
use std::ops::Range;
use std::path::Path;
use std::sync::OnceLock;

use aho_corasick::{AhoCorasick, AhoCorasickKind, MatchKind};
use base64::Engine as _;
use globset::{Glob, GlobBuilder, GlobSet, GlobSetBuilder};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tapekeep_schema::{BatchEnvelope, EventRecord, RedactionProof, SessionUpsert};
use thiserror::Error;
use unicode_normalization::UnicodeNormalization;
use zeroize::Zeroize;

mod named_value;

pub const REDACTOR_VERSION: &str = env!("CARGO_PKG_VERSION");
const REGEX_SIZE_LIMIT: usize = 10 * 1024 * 1024;
// why: "\n", "\u0022", "%22" and colour codes end like a word, so \b alone misses the key that follows
const CODE_END: &str = r"(?-u:\\[bfnrt]|\\u[0-9A-Fa-f]{4}|%[0-9A-Fa-f]{2}|\[[0-9;]{0,48}[A-Za-z])";
const SECRET_NAMES: &str = "API[_-]?KEY|SECRET_?KEY|ACCESS_?KEY|PRIVATE_?KEY|CLIENT_?SECRET|WEBHOOK_?SECRET|JWT_?SECRET|APP_?SECRET|SIGNING_?KEY|AUTH_?TOKEN|ACCESS_?TOKEN|REFRESH_?TOKEN|BEARER_?TOKEN(?:_BEDROCK)?|SESSION_?TOKEN|PASSWORD|PASSWD|PASSPHRASE|DATABASE_?URL|POSTGRES_?URL|REDIS_?URL|DSN|ACCOUNT_?KEY";

// why: PWD is also the working folder and "pass" a test result, so these two names have rules of their own
const PASS_NAME: &str = "(?:[A-Z0-9]+_)*(?:PASS|PWD)";
const FLAG_GAP: &str = r#"(?:\\*['"][ \t]*,\s*\\*['"]|[ \t]+(?:\\\r?\n[ \t]*)?\\*['"]?|=\\*['"]?)"#;
const REGISTRY_OR_REDIS: &str = r#"(?-u:\b)(?:(?:docker|podman|nerdctl|buildah|skopeo|helm[ \t]+registry)[ \t]+login(?:[^\r\n;&|\\]|\\+['"]|\\\r?\n)*? -p|(?:redis|valkey)-cli(?:[^\r\n;&|\\]|\\+['"]|\\\r?\n)*? (?:-a|--pass))(?:[ \t]+|=)"#;
// why: "http" is also a word, so only options, methods and addresses may stand before -a
const HTTPIE: &str = r"(?-u:\b)(?:https?|httpie|xhs?)(?:[ \t]+(?:-[^\s]*|[A-Z]+|[^\s-][^\s]*[./:=][^\s]*))*? (?:-a|--auth)(?:[ \t]+|=)";
const SQL_PASSWORD: &str = r"(?-u:\b)(?:(?:IDENTIFIED|(?i-u:create|alter|grant)(?-u:\b)[^\r\n;]*?(?i-u:\bidentified))(?i-u:[ \t]+(?:with[ \t]+[!-~]+[ \t]+)?(?:by|as)[ \t]+(?:password[ \t]+)?)|(?:WITH|(?i-u:create|alter)[ \t]+(?i-u:user|role)(?-u:\b)[^\r\n;]*?)[ \t]+(?i-u:(?:encrypted[ \t]+)?password)[ \t]+)";

const HEADER_NAMES: &str =
    r"(?-u:\\[nrt]|\b)((?i-u:x-api-key|x-auth-token|cookie|set-cookie)[ \t]*:[ \t]*)";
// why: a cookie that is cut after a ";" goes on in the next line of a shell command or in the next string of a list
const HEADER_VALUE: &str = r#"((?:;[ \t]*(?:\\|\\*['"],)\r?\n|[^\r\n]){8,})"#;
// why: in JSON the line of a header ends with its string. The value can also stand on the next line, or in the next string
const HEADER_VALUE_IN_JSON: &str = r#"((?:\\\\)*\\"[ \t]*[,:](?:[^"\\]|\\.){6,}|(?:(?:\\r)?\\n[ \t]*)*(?:;[ \t]*(?:\\\\|(?:\\\\)*(?:'|\\"),)(?:\\r)?\\n|\\r\\n[ \t]|\\[^rn]|[^\r\n"\\]){8,})"#;

#[derive(Debug, Error)]
pub enum RedactError {
    #[error("fail-closed redactor compilation error in rule '{rule_id}': {detail}")]
    RuleCompile { rule_id: String, detail: String },
    #[error("fail-closed policy parse error: {0}")]
    PolicyParse(String),
    #[error("fail-closed .traceignore parse error: {0}")]
    IgnoreParse(String),
    #[error("cannot redact malformed UTF-8 or JSON payload: {0}")]
    InvalidInput(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomRuleSpec {
    pub id: String,
    pub pattern: String,
    #[serde(default)]
    pub replace_group: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RedactionPolicy {
    #[serde(default = "default_true")]
    pub enable_pii: bool,
    #[serde(default = "default_false")]
    pub scrub_emails: bool,
    #[serde(default = "default_true")]
    pub enable_entropy_context: bool,
    #[serde(default)]
    pub custom_rules: Vec<CustomRuleSpec>,
}

fn default_true() -> bool {
    true
}

fn default_false() -> bool {
    false
}

impl Default for RedactionPolicy {
    fn default() -> Self {
        Self {
            enable_pii: true,
            scrub_emails: false,
            enable_entropy_context: true,
            custom_rules: Vec::new(),
        }
    }
}

impl RedactionPolicy {
    pub fn from_toml_str(src: &str) -> Result<Self, RedactError> {
        toml::from_str(src).map_err(|e| RedactError::PolicyParse(e.to_string()))
    }
}

// why: a rule needs one of its words, so one pass for the words of all rules spares most of them
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Word {
    text: &'static str,
    in_any_case: bool,
}

#[derive(Debug, Default)]
struct Words(Vec<Word>);

impl Words {
    fn bits(&mut self, texts: &[&'static str], in_any_case: bool) -> u128 {
        texts.iter().fold(0, |bits, text| {
            let word = Word { text, in_any_case };
            let at = self.0.iter().position(|w| *w == word).unwrap_or_else(|| {
                self.0.push(word);
                self.0.len() - 1
            });
            // why: past 128 words the last bit is shared, which can only make a rule look once too often
            bits | 1 << at.min(127)
        })
    }

    fn any(&mut self, texts: &[&'static str]) -> u128 {
        self.bits(texts, false)
    }

    fn any_case(&mut self, texts: &[&'static str]) -> u128 {
        self.bits(texts, true)
    }
}

#[derive(Debug)]
struct WordSearch {
    search: AhoCorasick,
    words: Vec<Word>,
}

struct Seen {
    words: u128,
    has_colon_or_equals: bool,
}

impl WordSearch {
    fn new(words: Words) -> Result<Self, RedactError> {
        // why: "sk-" stands inside "sk-ant-", so the search has to report words that overlap
        let search = AhoCorasick::builder()
            .kind(Some(AhoCorasickKind::DFA))
            .match_kind(MatchKind::Standard)
            .ascii_case_insensitive(true)
            .build(words.0.iter().map(|w| w.text))
            .map_err(|e| RedactError::RuleCompile {
                rule_id: "words".into(),
                detail: e.to_string(),
            })?;
        Ok(Self {
            search,
            words: words.0,
        })
    }

    fn look(&self, text: &str) -> Seen {
        let mut words = 0;
        for found in self.search.find_overlapping_iter(text) {
            let at = found.pattern().as_usize();
            let word = self.words[at];
            if word.in_any_case || text.as_bytes()[found.range()] == *word.text.as_bytes() {
                words |= 1 << at.min(127);
            }
        }
        Seen {
            words,
            has_colon_or_equals: text.contains([':', '=']),
        }
    }
}

#[derive(Debug, Clone)]
enum Also {
    Nothing,
    ColonOrEquals,
    ColonOrEqualsAndRegex(Regex),
    Regex(Regex),
    Byte(u8),
    Digits(usize),
    ByteAndDigits(u8, usize),
}

#[derive(Debug, Clone)]
struct RulePrefilter {
    words: u128,
    also: Also,
}

impl RulePrefilter {
    #[inline]
    fn may_match(&self, seen: &Seen, input: &str) -> bool {
        if self.words != 0 && self.words & seen.words == 0 {
            return false;
        }
        match &self.also {
            Also::Nothing => true,
            Also::ColonOrEquals => seen.has_colon_or_equals,
            Also::ColonOrEqualsAndRegex(re) => seen.has_colon_or_equals && re.is_match(input),
            Also::Regex(re) => re.is_match(input),
            Also::Byte(byte) => input.as_bytes().contains(byte),
            Also::Digits(min) => has_at_least_digits(input.as_bytes(), *min),
            Also::ByteAndDigits(byte, min) => {
                input.as_bytes().contains(byte) && has_at_least_digits(input.as_bytes(), *min)
            }
        }
    }
}

// why: with their whole shape, only these turn up by chance more than once in 10 billion characters; any other key is always hidden
const STARTS_BY_CHANCE: [&str; 23] = [
    "1//", "4/0A", "ABSK", "AIza", "sk-", "hf_", "rt_", "fw_", "r8_", "ghp_", "gho_", "ghu_",
    "ghs_", "ghr_", "npm_", "gsk_", "csk-", "vck_", "vcp_", "vci_", "ntn_", "sbp_", "xai-",
];
const NEVER_BY_CHANCE: [&str; 6] = [
    "AIzaSy",
    "sk-ant-",
    "sk-proj-",
    "sk-svcacct-",
    "sk-admin-",
    "sk-or-",
];
const OTHER_STARTS: [&str; 24] = [
    "AKIA",
    "ASIA",
    "dapi",
    "pplx-",
    "tvly-",
    "figd_",
    "nvapi-",
    "sntry",
    "lin_api_",
    "sb_secret_",
    "glpat-",
    "github_pat_",
    "GOCSPX-",
    "pypi-",
    "whsec_",
    "crsr_",
    "sgamp_",
    "kilo_",
    "xoxb-",
    "xoxp-",
    "xapp-",
    "_live_",
    "_test_",
    "key_",
];

// why: hiding a chance hit breaks a picture or a signature for good, but a readable key is worse, so in doubt it is a key
fn is_inside_base64(text: &str, start: usize, end: usize) -> bool {
    let (before, rest) = text.as_bytes().split_at(start);
    let (found, after) = rest.split_at(end - start);
    let begins = |starts: &[&str]| starts.iter().any(|s| found.starts_with(s.as_bytes()));
    if !begins(&STARTS_BY_CHANCE) || begins(&NEVER_BY_CHANCE) {
        return false;
    }
    let end = found
        .iter()
        .rposition(|b| *b != b'=')
        .map_or(0, |at| at + 1);
    let (found, after) = if end < found.len() {
        (&found[..end], &b""[..])
    } else {
        (found, after)
    };
    [*b"+/", *b"-_"].iter().any(|signs| {
        let run = Base64Run { signs };
        let (left, right) = (run.end_of(before), run.start_of(after));
        // why: a key follows a line start, a quote, a space, the "+" of a diff, or an escape such as "\u0022"
        if left.len() < 8 || !found.iter().all(|b| run.holds(b)) {
            return false;
        }
        let near = &found[1..found.len().min(Base64Run::LOOK)];
        // why: a second beginning so near is no chance either, it is a row of keys glued together
        if [left, near, right]
            .iter()
            .any(|part| run.holds_a_start(part))
        {
            return false;
        }
        let beside = left.len() + right.len();
        // why: signatures have 400 characters and more, those with "-" and "_" 900, and no key has 512
        let least = if signs == b"-_" { 600 } else { 300 };
        // why: long keys in ordinary text still need redaction unless the enclosing data looks like base64
        if beside >= least && run.looks_random(&[left, right])
            || found.len() >= 512 && run.looks_random(&[left, found, right])
        {
            return true;
        }
        // why: mails and certificates write base64 in lines of 76 or 64
        let width = beside + found.len();
        if signs == b"-_" || !matches!(width, 64 | 76) {
            return false;
        }
        let mut lines = run.lines_above(&before[..before.len() - left.len()], width);
        lines.extend(run.lines_below(&after[right.len()..], width));
        lines.len() >= 4 && run.looks_random(&lines)
    })
}

struct Base64Run<'s> {
    signs: &'s [u8; 2],
}

impl Base64Run<'_> {
    const LOOK: usize = 1024;
    const LINES: usize = 8;

    fn holds(&self, b: &u8) -> bool {
        b.is_ascii_alphanumeric() || self.signs.contains(b)
    }

    fn holds_a_start(&self, part: &[u8]) -> bool {
        (0..part.len()).any(|at| {
            let follows_a_sign = at == 0 || self.signs.contains(&part[at - 1]);
            let mut starts = STARTS_BY_CHANCE.iter().chain(&OTHER_STARTS);
            // why: three characters alone turn up in every second picture, behind a sign they seldom do
            starts.any(|s| (s.len() > 3 || follows_a_sign) && part[at..].starts_with(s.as_bytes()))
        })
    }

    // why: a path or a list of ids has few digits, seldom changes between small and capital letters, or lacks one of the signs
    fn looks_random(&self, parts: &[&[u8]]) -> bool {
        let count =
            |is: &dyn Fn(&u8) -> bool| parts.iter().copied().flatten().filter(|b| is(b)).count();
        let all = count(&|_| true);
        let changes = parts.iter().flat_map(|part| part.windows(2));
        let changes = changes.filter(|two| {
            two.iter().any(u8::is_ascii_lowercase) && two.iter().any(u8::is_ascii_uppercase)
        });
        self.signs.iter().all(|sign| count(&|b| b == sign) >= 2)
            && count(&u8::is_ascii_digit) * 16 >= all
            && changes.count() * 6 >= all
    }

    fn start_of<'a>(&self, text: &'a [u8]) -> &'a [u8] {
        let long = text.iter().take(Self::LOOK).take_while(|b| self.holds(b));
        &text[..long.count()]
    }

    fn end_of<'a>(&self, text: &'a [u8]) -> &'a [u8] {
        let long = text.iter().rev().take(Self::LOOK);
        let at = text.len() - long.take_while(|b| self.holds(b)).count();
        // why: the "n" of a written "\n" is no part of the line that follows
        let is_break = text[..at].ends_with(b"\\") && matches!(text.get(at), Some(b'n' | b'r'));
        &text[at + usize::from(is_break)..]
    }

    fn lines_above<'a>(&self, mut text: &'a [u8], width: usize) -> Vec<&'a [u8]> {
        let mut lines = Vec::new();
        while lines.len() < Self::LINES {
            let mut above = text;
            while let Some(shorter) = without_break_at_end(above) {
                above = shorter;
            }
            let line = self.end_of(above);
            if above.len() == text.len() || line.len() != width {
                break;
            }
            text = &above[..above.len() - width];
            lines.push(line);
        }
        lines
    }

    fn lines_below<'a>(&self, mut text: &'a [u8], width: usize) -> Vec<&'a [u8]> {
        let mut lines = Vec::new();
        while lines.len() < Self::LINES {
            let mut below = text;
            while let Some(shorter) = without_break_at_start(below) {
                below = shorter;
            }
            let line = self.start_of(below);
            if below.len() == text.len() || line.len() != width {
                break;
            }
            text = &below[width..];
            lines.push(line);
        }
        lines
    }
}

fn without_break_at_end(text: &[u8]) -> Option<&[u8]> {
    match text {
        [rest @ .., b'\n' | b'\r'] | [rest @ .., b'\\', b'n' | b'r'] => {
            let slashes = rest.iter().rev().take(8).take_while(|b| **b == b'\\');
            Some(&rest[..rest.len() - slashes.count()])
        }
        _ => None,
    }
}

fn without_break_at_start(text: &[u8]) -> Option<&[u8]> {
    let slashes = text.iter().take(8).take_while(|b| **b == b'\\').count();
    match (&text[slashes..], slashes) {
        ([b'\n' | b'\r', rest @ ..], 0) | ([b'n' | b'r', rest @ ..], 1..) => Some(rest),
        _ => None,
    }
}

fn has_at_least_digits(bytes: &[u8], min: usize) -> bool {
    if bytes.len() < min {
        return false;
    }
    let mut count = 0usize;
    for &b in bytes {
        if b.is_ascii_digit() {
            count += 1;
            if count >= min {
                return true;
            }
        }
    }
    false
}

#[derive(Debug, Clone)]
struct CompiledRule {
    id: String,
    regex: Regex,
    in_json: Option<Regex>,
    replace_group: Option<usize>,
    validator: RuleValidator,
    prefilter: RulePrefilter,
    known_by_form: bool,
}

#[derive(Debug, Clone, Copy)]
enum RuleValidator {
    Always,
    NotReference,
    JwtHeaderJson,
    LuhnCard,
    ContextualEntropy,
    KeyLike,
    InQuotes { at_least: usize },
    Named { can_be_variable: bool },
    Pass { is_variable: bool },
    Block,
    NotWord,
    ShortKey,
    FlagKey,
    UrlPassword,
    UrlToken,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactionHit {
    pub rule_id: String,
    pub preview_before: String,
    pub placeholder: String,
}

#[derive(Debug, Clone)]
pub struct ScrubResult {
    pub text: String,
    pub counts: BTreeMap<String, u64>,
    pub hits: Vec<RedactionHit>,
}

pub struct Redactor {
    rules: Vec<CompiledRule>,
    words: WordSearch,
    open_header: Regex,
    known_rule_ids: HashSet<String>,
    max_placeholder_len: usize,
    ruleset_sha256: String,
    placeholder_key: [u8; 32],
}

impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Redactor")
            .field("rule_count", &self.rules.len())
            .field("ruleset_sha256", &self.ruleset_sha256)
            .finish_non_exhaustive()
    }
}

impl Drop for Redactor {
    fn drop(&mut self) {
        self.placeholder_key.zeroize();
    }
}

impl Redactor {
    pub fn compile(
        policy: &RedactionPolicy,
        placeholder_key: [u8; 32],
    ) -> Result<Self, RedactError> {
        let key = |id: &str, pattern: &str, validator| {
            (
                id.to_owned(),
                format!(r"(?:{CODE_END}|(?-u:\b))(?-u:({pattern}))"),
                Some(1),
                validator,
            )
        };
        let mut raw_specs: Vec<(String, String, Option<usize>, RuleValidator)> = vec![
            // why: matching URL credentials first prevents a key prefix from exposing the remaining password
            (
                "url_credentials".into(),
                r#"([a-zA-Z][a-zA-Z0-9+.-]*://[^/\s:@"?#\\]*:)([^/\s"?#\\]+)(@)"#.into(),
                Some(2),
                RuleValidator::Always,
            ),
            // why: an address of a web page can hold a port and an "@" further on, one of a database does not
            (
                "url_credentials".into(),
                r#"((?-u:\b)(?i-u:postgres(?:ql)?|mysql|mariadb|mongodb|rediss?|valkeys?|amqps?|mssql|sqlserver|clickhouse|cockroachdb|nats|s?ftp|smtps?|ldaps?)(?:\+[a-z0-9]+)?://[^/\s:@"'?#\\\[]*:)([^\s"'\\@]*[/?#][^\s"'\\@]*)@"#.into(),
                Some(2),
                RuleValidator::UrlPassword,
            ),
            (
                "url_credentials".into(),
                r#"((?-u:\b)(?i-u:https?)://)([A-Za-z0-9_~+%-]{20,})(?::[^/\s@"'?#\\]*)?@"#.into(),
                Some(2),
                RuleValidator::UrlToken,
            ),
            (
                "pem_private_key".into(),
                private_key_pattern("PRIVATE KEY"),
                None,
                RuleValidator::Always,
            ),
            (
                "pgp_private_key".into(),
                private_key_pattern("PRIVATE KEY BLOCK"),
                None,
                RuleValidator::Always,
            ),
            (
                "anthropic_key".into(),
                r"(?-u)sk-ant-(?:api|admin)[A-Za-z0-9_-]*".into(),
                None,
                RuleValidator::Always,
            ),
            key("anthropic_key", r"sk-ant-(?:cc|ccsr)-[A-Za-z0-9_.-]{16,}[A-Za-z0-9_-]", RuleValidator::Always),
            key("openai_key", r"sk-(?:proj-|svcacct-|admin-)?[A-Za-z0-9_-]{24,}\b", RuleValidator::Always),
            key("aws_access_key", r"(?:AKIA|ASIA)[0-9A-Z]{16}\b", RuleValidator::Always),
            key("github_token", r"ghs_[A-Za-z0-9._-]{35,}[A-Za-z0-9_-]|(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}\b", RuleValidator::Always),
            (
                "github_token".into(),
                r"github_pat_[A-Za-z0-9_]*".into(),
                None,
                RuleValidator::Always,
            ),
            key("gitlab_token", r"glpat-[A-Za-z0-9_-]{20,}\b", RuleValidator::Always),
            key("stripe_key", r"(?:sk|rk)_(?:live|test)_[A-Za-z0-9]{16,}\b", RuleValidator::Always),
            key("slack_token", r"(?:xox[abeoprs]|xapp)-[0-9A-Za-z-]{10,}\b|hooks\.slack\.com/services/[A-Za-z0-9/]{20,}", RuleValidator::Always),
            key("hf_token", r"hf_[A-Za-z0-9]{24,}\b", RuleValidator::Always),
            key("tapekeep_token", r"tk_(?:ing|rd|mcp|exp|adm)_[A-Za-z0-9_-]{16,}\b", RuleValidator::Always),
            key("jwt", r"eyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{10,}\b", RuleValidator::JwtHeaderJson),
            key("copilot_token", r#"tid=[A-Za-z0-9-]{8,};(?:(?u:[^\s'"\\;])+;){0,40}exp=[0-9]{9,}(?u:[^\s'"\\])*"#, RuleValidator::Always),
            (
                "auth_header".into(),
                r#"(?i-u)(?:\\[nrt]|\b)(authorization\\*['"]?\s*[:=]\s*\\*['"]?(?:bearer|basic|token)\s+)([A-Za-z0-9._~+/=-]{6,})"#.into(),
                Some(2),
                RuleValidator::ShortKey,
            ),
            (
                "auth_header".into(),
                r#"(?-u:\\[nrt]|\b)((?i-u:authorization)\\*['"]?[ \t]*(?:[:=][ \t]*\\*['"]|:[ \t]*))([^\s'"`\\,;]{12,})"#.into(),
                Some(2),
                RuleValidator::FlagKey,
            ),
            (
                "auth_header".into(),
                r#"(?-u:\\[nrt]|\b)((?i-u:authorization)\\*['"]?[ \t]*(?:[:=][ \t]*\\*['"]|:[ \t]*)[A-Za-z][A-Za-z0-9_-]{1,31}[ \t]+)([^\s'"`\\,;]{8,})"#.into(),
                Some(2),
                RuleValidator::FlagKey,
            ),
            (
                "bearer_token".into(),
                r"(?i-u)(?:\\[nrt]|\b)(bearer[ \t]+)([A-Za-z0-9._~+/=-]{20,})".into(),
                Some(2),
                RuleValidator::KeyLike,
            ),
            (
                "api_key_header".into(),
                format!("{HEADER_NAMES}{HEADER_VALUE}"),
                Some(2),
                RuleValidator::Always,
            ),
            // why: X-Auth-Token belongs to the rule above, which hides its whole line
            (
                "auth_header".into(),
                r#"(?-u:\\[nrt]|\b)((?i-u:(?:[a-z0-9]+-)+(?:token|secret))\\*['"]?[ \t]*:[ \t]*\\*['"]?)([^\s'"`\\,;]{8,})"#.into(),
                Some(2),
                RuleValidator::FlagKey,
            ),
            key("vendor_token", r"(?:AIza[A-Za-z0-9_-]{35}|GOCSPX-[A-Za-z0-9_-]{28}|npm_[A-Za-z0-9]{36}|pypi-[A-Za-z0-9_-]{50,}|whsec_[A-Za-z0-9+/=]{24,}|SG\.[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{32,}|do[opr]_v1_[a-f0-9]{64})", RuleValidator::Always),
            key("vendor_token", r"AGE-SECRET-KEY-(?:PQ-)?1[A-Za-z0-9]{50,}", RuleValidator::Always),
            (
                "vendor_token".into(),
                format!(r"(?:{CODE_END}|(?-u:\b)|bot)([0-9]{{8,10}}:AA[A-Za-z0-9_-]{{33}})"),
                Some(1),
                RuleValidator::Always,
            ),
            (
                "vendor_token".into(),
                r#"((?i-u:otpauth(?:-migration)?)://(?:[^\s"'\\]|\\u0026)*?(?:[?&]|\\u0026)(?i-u:secret|data)=)([A-Za-z0-9=%+/_-]{8,})"#.into(),
                Some(2),
                RuleValidator::Always,
            ),
            key("cursor_key", r"key_[0-9a-f]{64}", RuleValidator::Always),
            key("tool_key", r"sgamp_[A-Za-z0-9_-]{16,}|crsr_[A-Za-z0-9_-]{32,}|kilo_(?:pat|bot)_[A-Za-z0-9_-]{16,}|ya29\.[A-Za-z0-9._-]{20,}|AQ\.[A-Za-z0-9_-]{30,}|1//0[A-Za-z0-9_-]{30,}|dapi[0-9a-f]{32}|ABSK[A-Za-z0-9+/]{100,}={0,2}", RuleValidator::KeyLike),
            key("tool_key", r"xai-[A-Za-z0-9_-]{40,}", RuleValidator::ContextualEntropy),
            (
                "tool_key".into(),
                format!(r"(?:{CODE_END}|^|[^A-Za-z0-9_.-])(at-[A-Za-z0-9_-]{{32,}})"),
                Some(1),
                RuleValidator::ContextualEntropy,
            ),
            (
                "cli_key".into(),
                r#"((?:(?i-u:--api-?key)|(?-u:\b)cline[ \t]+auth[ \t][^\r\n]*?-k)\\*['"]?(?:[ \t]*,\s*|[ \t]+(?:\\\r?\n[ \t]*)?|=)\\*['"]?(?:[a-z_-]+=)?)([A-Za-z0-9._~+/=-]{6,})"#.into(),
                Some(2),
                RuleValidator::FlagKey,
            ),
            (
                "cli_key".into(),
                format!(r#"((?i-u:--(?:(?:auth|access|api|bearer|refresh|session)-?)?token|--secret(?:-?(?:access-?)?key)?|--account-key){FLAG_GAP})([^\s'"`\\<\[$%{{(\-.,;:)\]}}|&*][^\s'"`\\]{{7,}})"#),
                Some(2),
                RuleValidator::FlagKey,
            ),
            (
                "cli_key".into(),
                r#"((?m:^|\\n)[ \t]*-[ \t]+['"]?[a-z_-]+=)([A-Za-z0-9._~+/=-]{16,})"#.into(),
                Some(2),
                RuleValidator::KeyLike,
            ),
            // why: a value in quotes can hold spaces, so these come before the rules that stop at one
            (
                "shell_secret".into(),
                format!(r#"(?-u:\\[nrt]|\b)((?:set(?:[ \t]+--?[A-Za-z-]+)+|setx(?:[ \t]+/[mM])?)[ \t]+(?i-u:[A-Z0-9_]*(?:{SECRET_NAMES}|TOKEN|SECRET))[ \t]+)(\\*['"])"#),
                Some(2),
                RuleValidator::InQuotes { at_least: 8 },
            ),
            (
                "cli_password".into(),
                r#"(?-u:\b)(curl(?-u:\b)[^\r\n]*?[ \t](?:-u|--user)[ \t=]*)(\\*['"])[^\s:'"\\]+:"#.into(),
                Some(2),
                RuleValidator::InQuotes { at_least: 4 },
            ),
            (
                "cli_password".into(),
                r#"(?-u:\b)((?:mysql|mysqldump|mysqladmin|mariadb)(?-u:\b)[^\r\n]*?[ \t]-p)(\\*['"])"#.into(),
                Some(2),
                RuleValidator::InQuotes { at_least: 4 },
            ),
            (
                "cli_password".into(),
                r#"(?-u:\b)(sshpass(?-u:\b)[^\r\n]*?[ \t]-p[ \t]*)(\\*['"])"#.into(),
                Some(2),
                RuleValidator::InQuotes { at_least: 4 },
            ),
            (
                "cli_password".into(),
                r#"((?i-u:--(?:password|passwd|passphrase))(?:"[ \t]*,[ \t]*|'[ \t]*,[ \t]*|[ \t]+(?:\\\r?\n[ \t]*)?))(\\*['"])"#.into(),
                Some(2),
                RuleValidator::InQuotes { at_least: 4 },
            ),
            (
                "cli_password".into(),
                format!(r#"({REGISTRY_OR_REDIS})(\\*['"])"#),
                Some(2),
                RuleValidator::InQuotes { at_least: 4 },
            ),
            (
                "cli_password".into(),
                format!(r#"({HTTPIE})(\\*['"])[^\s:'"\\]+:"#),
                Some(2),
                RuleValidator::InQuotes { at_least: 4 },
            ),
            (
                "cli_password".into(),
                format!(r#"({SQL_PASSWORD})(\\*['"])"#),
                Some(2),
                RuleValidator::InQuotes { at_least: 4 },
            ),
            (
                "shell_secret".into(),
                format!(r#"(?-u:\\[nrt]|\b)((?:set(?:[ \t]+--?[A-Za-z-]+)+|setx(?:[ \t]+/[mM])?)[ \t]+(?i-u:[A-Z0-9_]*(?:{SECRET_NAMES}|TOKEN|SECRET))[ \t]+\\*['"]?)([^\s'"\\;$%<]{{16,}})"#),
                Some(2),
                RuleValidator::KeyLike,
            ),
            (
                "env_lookup".into(),
                format!(r#"(\[\\*['"](?i-u:[A-Z0-9_]*(?:{SECRET_NAMES}|TOKEN|SECRET))\\*['"]\][ \t]*=[ \t]*)(\\*['"])"#),
                Some(2),
                RuleValidator::Named { can_be_variable: false },
            ),
            (
                "cli_password".into(),
                r#"(?-u:\b)(curl(?-u:\b)[^\r\n]*?[ \t](?:-u|--user)[ \t=]*['"]?[^\s:'"\\]+:)([^\s'"\\]{4,})"#.into(),
                Some(2),
                RuleValidator::Always,
            ),
            (
                "cli_password".into(),
                r#"(?-u:\b)((?:mysql|mysqldump|mysqladmin|mariadb)(?-u:\b)[^\r\n]*?[ \t]-p)([^\s'"\\]{4,})"#.into(),
                Some(2),
                RuleValidator::Always,
            ),
            (
                "cli_password".into(),
                r#"(?-u:\b)(sshpass(?-u:\b)[^\r\n]*?[ \t]-p[ \t]*)([^\s'"\\<\[\-][^\s'"\\]{3,})"#.into(),
                Some(2),
                RuleValidator::NotReference,
            ),
            (
                "cli_password".into(),
                r#"((?i-u:--(?:password|passwd|passphrase))[ \t]+(?:\\\r?\n[ \t]*)?)([^\s'"\\<\[\-][^\s'"\\]{3,})"#.into(),
                Some(2),
                RuleValidator::NotReference,
            ),
            (
                "cli_password".into(),
                format!(r#"({REGISTRY_OR_REDIS})([^\s'"`\\<\[\-][^\s'"`\\]{{3,}})"#),
                Some(2),
                RuleValidator::NotWord,
            ),
            (
                "cli_password".into(),
                format!(r#"({HTTPIE}[^\s:'"\\]+:)([^\s'"`\\<\[][^\s'"`\\]{{3,}})"#),
                Some(2),
                RuleValidator::NotWord,
            ),
            (
                "cli_password".into(),
                r#"((?-u:\b)(?:machine(?:\s|\\+[nrt])+[^\s'"\\]+|default)(?:\s|\\+[nrt])+login(?:\s|\\+[nrt])+[^\s'"\\]+(?:\s|\\+[nrt])+(?:account(?:\s|\\+[nrt])+[^\s'"\\]+(?:\s|\\+[nrt])+)?password(?:\s|\\+[nrt])+)([^\s'"\\]{4,})"#.into(),
                Some(2),
                RuleValidator::NotWord,
            ),
            (
                "cli_password".into(),
                r#"([ \t]-pass(?:in|out)?[ \t]+pass:)([^\s'"`\\]{4,})"#.into(),
                Some(2),
                RuleValidator::NotWord,
            ),
            (
                "env_secret".into(),
                format!(r#"(?-u:\b)((?i-u:[A-Z0-9_]*?(?:{SECRET_NAMES}))[ \t]*[:=][ \t]*)(\\*['"]|[^\s'",;`\\]+)"#),
                Some(2),
                RuleValidator::Named { can_be_variable: false },
            ),
            (
                "env_secret".into(),
                format!(r#"(?-u:\b|\\[nrt])((?-u:{PASS_NAME})=)(\\*['"]|[^\s'",;`\\]+)"#),
                Some(2),
                RuleValidator::Pass { is_variable: true },
            ),
            // why: "PASS: a_test_2" is the result of a test, so without quotes a short name needs an equals sign
            (
                "env_secret".into(),
                r#"(?-u:\b|\\[nrt])((?i-u:(?:[A-Z0-9]+_)+(?:PASS|PWD)(?:=|:[ \t]*)|(?:PASS|PWD)=))([^\s'",;`\\]+)"#.into(),
                Some(2),
                RuleValidator::Pass { is_variable: false },
            ),
            (
                "env_secret".into(),
                format!(r#"(?-u:\b|\\[nrt])((?i-u:{PASS_NAME})[ \t]*[:=][ \t]*)(\\*['"])"#),
                Some(2),
                RuleValidator::Pass { is_variable: false },
            ),
            (
                "env_secret".into(),
                format!(r#"((?-u:\b|\\[nrt])(?i-u:[A-Z0-9_-]*?(?:{SECRET_NAMES}|{PASS_NAME}))\\*['"]?[ \t]*:[ \t]+[|>][0-9+-]{{0,2}}[ \t]*(?:\r?\n|(?:\\+r)?\\+n)[ \t]+)([^\s"\\])"#),
                Some(2),
                RuleValidator::Block,
            ),
            (
                "cli_password".into(),
                r#"((?i-u:--(?:password|passwd|passphrase))=\\*['"]?)([A-Za-z0-9_@#!^~/+][^\s'"`\\]{5,})"#.into(),
                Some(2),
                RuleValidator::NotWord,
            ),
            (
                "env_token".into(),
                r#"(?-u:\b|\\[nrt])((?-u:[A-Z0-9_]*(?:SECRET|TOKEN))[ \t]*=[ \t]*)(\\*['"]|[^\s'",;`\\]+)"#.into(),
                Some(2),
                RuleValidator::Named { can_be_variable: true },
            ),
            (
                "jwk_private".into(),
                r#"(['"](?:d|p|q|dp|dq|qi|k)\\*['"]\s*:\s*\\*['"])([A-Za-z0-9_-]{16,})"#.into(),
                Some(2),
                RuleValidator::Always,
            ),
            (
                "jwk_private_d".into(),
                r#"(['"]d\\*['"]\s*:\s*\\*['"])([A-Za-z0-9_-]{40,})"#.into(),
                Some(2),
                RuleValidator::Always,
            ),
            (
                "env_secret".into(),
                format!(r#"("(?i-u:[A-Z0-9_-]*?(?:{SECRET_NAMES}))(?:@[^"\\]{{1,200}})?\\*"\s*[:=]\s*\\*")((?:[^"\\]|\\[^"]){{8,}})"#),
                Some(2),
                RuleValidator::Always,
            ),
            (
                "env_secret".into(),
                format!(r#"('(?i-u:[A-Z0-9_-]*?(?:{SECRET_NAMES}))'\s*[:=]\s*')((?:[^'"\\]|\\[^'"]){{8,}})"#),
                Some(2),
                RuleValidator::Always,
            ),
            (
                "env_secret".into(),
                r#"("(?i-u:[A-Z0-9_-]*?(?:PASSWORD|PASSWD|PASSPHRASE))\\*"\s*[:=]\s*\\*")([^"\\]{6,7})\\*""#.into(),
                Some(2),
                RuleValidator::NotWord,
            ),
            (
                "env_secret".into(),
                format!(r#"("(?i-u:{PASS_NAME})\\*"\s*[:=]\s*\\*")((?:[^"\\\s]|\\[^"\s]){{6,}})\\*""#),
                Some(2),
                RuleValidator::Pass { is_variable: false },
            ),
            (
                "env_secret".into(),
                format!(r#"('(?i-u:{PASS_NAME})\\*'\s*[:=]\s*\\*')((?:[^'"\\\s]|\\[^'"\s]){{6,}})\\*'"#),
                Some(2),
                RuleValidator::Pass { is_variable: false },
            ),
        ];

        raw_specs.push((
            "sign_in_token".into(),
            r#"((?:['"](?i-u:access|refresh|id_?token|kilocodeToken|clientToken|[a-z]*OpenAiKey)|(?-u:(?:\b|\\[nrt])[A-Z0-9_]*(?:SECRET|TOKEN)))\\*['"]?[ \t]*:[ \t]*\\*['"]?)([A-Za-z0-9._~+/=-]{24,})"#.into(),
            Some(2),
            RuleValidator::ContextualEntropy,
        ));

        if policy.enable_entropy_context {
            raw_specs.push((
                "high_entropy_secret".into(),
                r#"(?i-u)\b((?:secret|token|key|credential|bearer|passwd)\\*['"]?\s*[:=]\s*\\*['"]?)([A-Za-z0-9+/_=-]{24,})"#.into(),
                Some(2),
                RuleValidator::ContextualEntropy,
            ));
        }

        // why: a named secret can be more than a key, so the rules that go by the name have to see it before these
        raw_specs.extend([
            key("aws_access_key", r"(?:(?:AKIA|ASIA)[0-9A-Z]{16})+\b", RuleValidator::Always),
            key("vendor_token", r"(?:AIza[A-Za-z0-9_-]{35})+", RuleValidator::Always),
            key("tool_key", r"1//1[A-Za-z0-9_-]{30,}|(?:dapi[0-9a-f]{32})+", RuleValidator::KeyLike),
            (
                "cli_key".into(),
                r#"((?i-u:--client-secret)\\*['"]?(?:[ \t]*,\s*|[ \t]+(?:\\\r?\n[ \t]*)?|=)\\*['"]?(?:[a-z_-]+=)?)([A-Za-z0-9._~+/=-]{16,})"#.into(),
                Some(2),
                RuleValidator::KeyLike,
            ),
            key("service_key", r"(?:gsk_|pplx-|fw_|csk-|r8_|vc[kpi]_|ntn_|lin_api_|sbp_)[A-Za-z0-9]{20,}\b|sntry[a-z]_(?:[0-9a-f]{64}|[A-Za-z0-9+/=]{40,}(?:_[A-Za-z0-9+/]{40,43})?)", RuleValidator::KeyLike),
            key("service_key", r"tvly-[A-Za-z0-9-]{28,}|(?:sb_secret_|figd_|nvapi-)[A-Za-z0-9_-]{30,}|(?:4(?:/|%2[Ff])0A|1%2[Ff]%2[Ff][01])[A-Za-z0-9_-]{40,}|rt_[A-Za-z0-9_-]{60,}", RuleValidator::ContextualEntropy),
        ]);

        if policy.enable_pii {
            raw_specs.push((
                "ssn".into(),
                r"(?-u)\b\d{3}-\d{2}-\d{4}\b".into(),
                None,
                RuleValidator::Always,
            ));
            raw_specs.push((
                "credit_card".into(),
                r"(?-u)\b(?:\d[ -]?){13,19}\b".into(),
                None,
                RuleValidator::LuhnCard,
            ));
            if policy.scrub_emails {
                raw_specs.push((
                    "email".into(),
                    r"(?-u)\b[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b".into(),
                    None,
                    RuleValidator::Always,
                ));
            }
        }

        for custom in &policy.custom_rules {
            if custom.id.trim().is_empty()
                || !custom
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                return Err(RedactError::RuleCompile {
                    rule_id: custom.id.clone(),
                    detail: "custom rule id must be non-empty [A-Za-z0-9_-]+".into(),
                });
            }
            if custom.pattern.trim().is_empty() {
                return Err(RedactError::RuleCompile {
                    rule_id: custom.id.clone(),
                    detail: "custom rule pattern must not be empty".into(),
                });
            }
            raw_specs.push((
                format!("custom_{}", custom.id),
                custom.pattern.clone(),
                custom.replace_group,
                RuleValidator::Always,
            ));
        }

        let mut digest = Sha256::new();
        digest.update(REDACTOR_VERSION.as_bytes());
        let mut compiled = Vec::with_capacity(raw_specs.len());
        let mut words = Words::default();
        for (id, pat, group, validator) in raw_specs {
            let regex = RegexBuilder::new(&pat)
                .size_limit(REGEX_SIZE_LIMIT)
                .build()
                .map_err(|e| RedactError::RuleCompile {
                    rule_id: id.clone(),
                    detail: e.to_string(),
                })?;
            if let Some(g) = group
                && g >= regex.captures_len()
            {
                return Err(RedactError::RuleCompile {
                    rule_id: id,
                    detail: format!("replace_group {g} out of range"),
                });
            }
            digest.update(b"\0");
            digest.update(id.as_bytes());
            digest.update(b"=");
            digest.update(pat.as_bytes());
            let prefilter = build_rule_prefilter(&id, &mut words);
            // why: these know a key by its own letters, the others by the name in front of it
            let known_by_form = group != Some(2) && !id.starts_with("custom_");
            let in_json = if id == "api_key_header" {
                let pattern = format!("{HEADER_NAMES}{HEADER_VALUE_IN_JSON}");
                let in_json = Regex::new(&pattern);
                Some(in_json.map_err(|e| RedactError::RuleCompile {
                    rule_id: id.clone(),
                    detail: e.to_string(),
                })?)
            } else {
                None
            };
            compiled.push(CompiledRule {
                id,
                regex,
                in_json,
                replace_group: group,
                validator,
                prefilter,
                known_by_form,
            });
        }

        // why: the value of such a header stands in the string after it
        let open_header = Regex::new(&format!(r"{HEADER_NAMES}(?:[^\r\n]*[;\\])?\s*$"));
        let open_header = open_header.map_err(|e| RedactError::RuleCompile {
            rule_id: "api_key_header".into(),
            detail: e.to_string(),
        })?;

        let mut known_rule_ids: HashSet<String> = compiled.iter().map(|r| r.id.clone()).collect();
        known_rule_ids.insert("jwk_private_d".into());
        known_rule_ids.insert("api_key_header".into());
        let max_placeholder_len = known_rule_ids
            .iter()
            .map(String::len)
            .max()
            .unwrap_or(0)
            .saturating_add(PLACEHOLDER_OPEN.len() + 1 + PLACEHOLDER_TAG_LEN + 1)
            .max(48);

        Ok(Self {
            rules: compiled,
            open_header,
            words: WordSearch::new(words)?,
            known_rule_ids,
            max_placeholder_len,
            ruleset_sha256: hex::encode(digest.finalize()),
            placeholder_key,
        })
    }

    pub fn ruleset_sha256(&self) -> &str {
        &self.ruleset_sha256
    }

    pub fn placeholder(&self, rule_id: &str, secret: &str) -> String {
        let mac = blake3::keyed_hash(&self.placeholder_key, secret.as_bytes());
        let tag8 = hex::encode(&mac.as_bytes()[..4]);
        format!("[REDACTED:{rule_id}:{tag8}]")
    }

    fn is_own_placeholder(&self, text: &str) -> bool {
        placeholder_span(text.as_bytes(), 0)
            .is_some_and(|(id, close)| close + 1 == text.len() && self.known_rule_ids.contains(id))
    }

    fn inside_own_placeholder(&self, text: &str, at: usize) -> bool {
        placeholder_enclosing(text.as_bytes(), at, self.max_placeholder_len)
            .is_some_and(|id| self.known_rule_ids.contains(id))
    }

    fn scrub_text_cow<'a>(
        &self,
        input: &'a str,
        record_hits: bool,
    ) -> (Cow<'a, str>, BTreeMap<String, u64>, Vec<RedactionHit>) {
        self.scrub_cow(input, record_hits, false)
    }

    fn scrub_cow<'a>(
        &self,
        input: &'a str,
        record_hits: bool,
        is_json: bool,
    ) -> (Cow<'a, str>, BTreeMap<String, u64>, Vec<RedactionHit>) {
        if input.is_empty() {
            return (Cow::Borrowed(input), BTreeMap::new(), Vec::new());
        }

        let mut current: Cow<'a, str> = Cow::Borrowed(input);
        let mut counts = BTreeMap::new();
        let mut hits = Vec::new();
        let mut seen = self.words.look(input);

        for rule in &self.rules {
            if !rule.prefilter.may_match(&seen, current.as_ref()) {
                continue;
            }
            let in_json = rule.in_json.as_ref().filter(|_| is_json);
            let regex = in_json.unwrap_or(&rule.regex);
            if !regex.is_match(current.as_ref()) {
                continue;
            }
            let mut next: Option<String> = None;
            let mut last_end = 0usize;

            let mut apply_span = |start: usize, end: usize, matched_str: &str| {
                if start < last_end
                    || self.is_own_placeholder(matched_str)
                    || self.inside_own_placeholder(&current, start)
                {
                    return;
                }
                if !validate_match(rule.validator, matched_str)
                    || rule.known_by_form && is_inside_base64(&current, start, end)
                {
                    return;
                }
                let ph = self.placeholder(&rule.id, matched_str);
                let start = start + usize::from(begins_in_escape(&current, start));
                let out = next.get_or_insert_with(|| String::with_capacity(current.len()));
                out.push_str(&current[last_end..start]);
                out.push_str(&ph);
                last_end = end;

                *counts.entry(rule.id.clone()).or_insert(0) += 1;
                if record_hits && hits.len() < 64 {
                    hits.push(RedactionHit {
                        rule_id: rule.id.clone(),
                        preview_before: mask_preview(matched_str),
                        placeholder: ph,
                    });
                }
            };

            match rule.replace_group {
                None => {
                    for m in regex.find_iter(current.as_ref()) {
                        apply_span(m.start(), m.end(), m.as_str());
                    }
                }
                Some(g) => {
                    let is_placeholder = |s: &str| self.is_own_placeholder(s);
                    for caps in regex.captures_iter(current.as_ref()) {
                        if let Some(span) =
                            value_of(rule.validator, &current, &caps, g, is_json, &is_placeholder)
                        {
                            let (start, end) = (span.start, span.end);
                            apply_span(start, end, &current[span]);
                        }
                    }
                }
            }

            if let Some(mut out) = next {
                out.push_str(&current[last_end..]);
                seen = self.words.look(&out);
                current = Cow::Owned(out);
            }
        }

        (current, counts, hits)
    }

    // why: names like PASSWORD= tell a secret apart, so this asks the rules what they would hide once the value is longer
    fn would_hide_at(&self, before: &str, tail: &str) -> bool {
        let mut from = before.len().saturating_sub(512);
        while !before.is_char_boundary(from) {
            from += 1;
        }
        let before = &before[from..];
        ["", "@"].iter().any(|end| {
            let text =
                format!("{before}{tail}q7Zk2Xw9Lm4Rt8Vb3Ny6Pd1Hs5Jc0GfQ7zK2xW9lM4rT8vB{end}");
            self.rules
                .iter()
                .filter(|rule| !matches!(rule.validator, RuleValidator::ContextualEntropy))
                .filter_map(|rule| Some((rule, rule.replace_group?)))
                .any(|(rule, group)| {
                    let is_placeholder = |s: &str| self.is_own_placeholder(s);
                    rule.regex.captures_iter(&text).any(|caps| {
                        value_of(rule.validator, &text, &caps, group, false, &is_placeholder)
                            .is_some_and(|m| {
                                m.start == before.len()
                                    && m.end > before.len() + tail.len()
                                    && validate_match(rule.validator, &text[m])
                            })
                    })
                })
        })
    }

    pub fn scrub_text(&self, input: &str, record_hits: bool) -> ScrubResult {
        let (text, counts, hits) = self.scrub_text_cow(input, record_hits);
        ScrubResult {
            text: text.into_owned(),
            counts,
            hits,
        }
    }

    pub fn scrub_json_str(
        &self,
        raw_json: &str,
        record_hits: bool,
    ) -> Result<ScrubResult, RedactError> {
        let mut counts = BTreeMap::new();
        let mut hits = Vec::new();

        let parsed = serde_json::from_str::<serde_json::Value>(raw_json);
        let is_json = parsed.is_ok();
        let pass_a: Cow<'_, str> = match parsed {
            Ok(mut val) => {
                let mut mutated = false;
                self.scrub_json_value(&mut val, &mut counts, &mut hits, record_hits, &mut mutated);
                if mutated {
                    Cow::Owned(
                        serde_json::to_string(&val)
                            .map_err(|e| RedactError::InvalidInput(e.to_string()))?,
                    )
                } else {
                    Cow::Borrowed(raw_json)
                }
            }
            Err(_) => {
                let (txt, c, h) = self.scrub_text_cow(raw_json, record_hits);
                merge_counts(&mut counts, &c);
                hits.extend(h);
                txt
            }
        };

        let (pass_b_text, pass_b_counts, pass_b_hits) =
            self.scrub_cow(pass_a.as_ref(), record_hits, is_json);
        merge_counts(&mut counts, &pass_b_counts);
        for h in pass_b_hits {
            if hits.len() < 64 {
                hits.push(h);
            }
        }

        let final_text = match pass_b_text {
            Cow::Borrowed(_) => pass_a.into_owned(),
            // why: a rule of your own can hide a bracket or a bare number, and a broken entry would lose everything in it
            Cow::Owned(s)
                if is_json && serde_json::from_str::<serde::de::IgnoredAny>(&s).is_err() =>
            {
                serde_json::Value::String(s).to_string()
            }
            Cow::Owned(s) => s,
        };

        Ok(ScrubResult {
            text: final_text,
            counts,
            hits,
        })
    }

    fn scrub_json_value(
        &self,
        val: &mut serde_json::Value,
        counts: &mut BTreeMap<String, u64>,
        hits: &mut Vec<RedactionHit>,
        record_hits: bool,
        mutated: &mut bool,
    ) {
        match val {
            serde_json::Value::String(s) => {
                let (text, c, h) = self.scrub_text_cow(s, record_hits);
                if !c.is_empty() {
                    *s = text.into_owned();
                    *mutated = true;
                    merge_counts(counts, &c);
                    for hit in h {
                        if hits.len() < 64 {
                            hits.push(hit);
                        }
                    }
                }
            }
            serde_json::Value::Number(number) => {
                let number = number.to_string();
                let (text, c, h) = self.scrub_text_cow(&number, record_hits);
                if !c.is_empty() {
                    *val = serde_json::Value::String(text.into_owned());
                    *mutated = true;
                    merge_counts(counts, &c);
                    for hit in h {
                        if hits.len() < 64 {
                            hits.push(hit);
                        }
                    }
                }
            }
            serde_json::Value::Array(items) => {
                let mut is_awaited = false;
                for item in items {
                    let is_open = item.as_str().and_then(|s| self.open_header_at(s)).is_some();
                    if is_awaited {
                        self.hide_header_value(item, counts, hits, record_hits, mutated);
                    }
                    is_awaited = is_open;
                    self.scrub_json_value(item, counts, hits, record_hits, mutated);
                }
            }
            serde_json::Value::Object(map) => {
                let is_header = |v: &serde_json::Value| {
                    v.as_str().and_then(|s| self.open_header_at(s)) == Some(0)
                };
                let has_header = map.values().any(is_header);
                for (k, v) in map.iter_mut() {
                    if has_header && !is_header(v) || self.open_header_at(k).is_some() {
                        self.hide_header_value(v, counts, hits, record_hits, mutated);
                    }
                    if k == "d"
                        && let serde_json::Value::String(s) = v
                        && s.len() >= 20
                        && !self.is_own_placeholder(s)
                    {
                        let ph = self.placeholder("jwk_private_d", s);
                        if record_hits && hits.len() < 64 {
                            hits.push(RedactionHit {
                                rule_id: "jwk_private_d".into(),
                                preview_before: mask_preview(s),
                                placeholder: ph.clone(),
                            });
                        }
                        *s = ph;
                        *mutated = true;
                        *counts.entry("jwk_private_d".into()).or_insert(0) += 1;
                        continue;
                    }
                    self.scrub_json_value(v, counts, hits, record_hits, mutated);
                }
            }
            _ => {}
        }
    }

    fn open_header_at(&self, text: &str) -> Option<usize> {
        let text = text.trim();
        // why: this runs on every string of an entry, and nearly all of them end in another way
        if !text.ends_with([':', ';', '\\']) {
            return None;
        }
        self.open_header.find(text).map(|found| found.start())
    }

    fn hide_header_value(
        &self,
        val: &mut serde_json::Value,
        counts: &mut BTreeMap<String, u64>,
        hits: &mut Vec<RedactionHit>,
        record_hits: bool,
        mutated: &mut bool,
    ) {
        let secret = match val {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Number(n) => n.to_string(),
            serde_json::Value::Array(items) => {
                for item in items {
                    self.hide_header_value(item, counts, hits, record_hits, mutated);
                }
                return;
            }
            serde_json::Value::Object(map) => {
                for item in map.values_mut() {
                    self.hide_header_value(item, counts, hits, record_hits, mutated);
                }
                return;
            }
            _ => return,
        };
        if secret.chars().count() < 8 || self.is_own_placeholder(&secret) {
            return;
        }
        let placeholder = self.placeholder("api_key_header", &secret);
        *val = serde_json::Value::String(placeholder.clone());
        *mutated = true;
        *counts.entry("api_key_header".into()).or_insert(0) += 1;
        if record_hits && hits.len() < 64 {
            hits.push(RedactionHit {
                rule_id: "api_key_header".into(),
                preview_before: mask_preview(&secret),
                placeholder,
            });
        }
    }

    pub fn scrub_event(
        &self,
        ev: &mut EventRecord,
        record_hits: bool,
    ) -> Result<(BTreeMap<String, u64>, Vec<RedactionHit>), RedactError> {
        let mut total_counts = BTreeMap::new();
        let mut all_hits = Vec::new();

        let (body_txt, body_counts, body_hits) = self.scrub_text_cow(&ev.text_body, record_hits);
        if let Cow::Owned(s) = body_txt {
            ev.text_body = s;
        }
        merge_counts(&mut total_counts, &body_counts);
        all_hits.extend(body_hits);

        if let Some(tc) = ev.tool_call.as_mut()
            && let Some(summary) = tc.error_summary.as_mut()
        {
            let (s_txt, s_counts, s_hits) = self.scrub_text_cow(summary, record_hits);
            if let Cow::Owned(s) = s_txt {
                *summary = s;
            }
            merge_counts(&mut total_counts, &s_counts);
            all_hits.extend(s_hits);
        }

        for file in &mut ev.files_touched {
            let (path, p_counts, p_hits) = self.scrub_text_cow(&file.path_rel, record_hits);
            if let Cow::Owned(p) = path {
                file.path_rel = p;
            }
            merge_counts(&mut total_counts, &p_counts);
            all_hits.extend(p_hits);
        }

        let raw_res = self.scrub_json_str(&ev.raw_verbatim_json, record_hits)?;
        ev.raw_verbatim_json = raw_res.text;
        merge_counts(&mut total_counts, &raw_res.counts);
        all_hits.extend(raw_res.hits);

        ev.redaction_count = total_counts.values().copied().sum();
        Ok((total_counts, all_hits))
    }

    pub fn scrub_batch(
        &self,
        batch: &mut BatchEnvelope,
        record_hits: bool,
    ) -> Result<Vec<RedactionHit>, RedactError> {
        let mut counts = BTreeMap::new();
        let mut hits = Vec::new();
        // why: a batch that waits is cleaned again, and its title can be a prompt by then
        let is_new = !batch.redaction_proof.checked;

        for ev in &mut batch.events {
            let (ev_counts, ev_hits) = self.scrub_event(ev, record_hits)?;
            merge_counts(&mut counts, &ev_counts);
            for h in ev_hits {
                if hits.len() < 128 {
                    hits.push(h);
                }
            }
        }

        let mut derived_titles: BTreeMap<String, String> = BTreeMap::new();
        for ev in &batch.events {
            if matches!(ev.event_kind, tapekeep_schema::EventKind::UserMsg)
                && !derived_titles.contains_key(&ev.session_uid)
            {
                let t = derive_compact_title(&ev.text_body);
                if !t.is_empty() {
                    derived_titles.insert(ev.session_uid.clone(), t);
                }
            }
        }

        for ses in &mut batch.sessions {
            if let Some(branch) = ses.git_branch.as_mut() {
                let (clean, b_counts, _) = self.scrub_text_cow(branch, false);
                if let Cow::Owned(b) = clean {
                    *branch = b;
                }
                merge_counts(&mut counts, &b_counts);
            }
            if let Some(raw_title) = ses.title.take() {
                let t_res = self.scrub_text(&raw_title, record_hits);
                merge_counts(&mut counts, &t_res.counts);
                for h in t_res.hits {
                    if hits.len() < 128 {
                        hits.push(h);
                    }
                }
                let cleaned = derive_compact_title(&t_res.text);
                if !cleaned.is_empty() {
                    ses.title = Some(cleaned);
                }
            }
            ses.title_from_tool = ses.title.is_some() && (is_new || ses.title_from_tool);
            if ses.title.is_none()
                && let Some(dt) = derived_titles.get(&ses.session_uid)
            {
                ses.title = Some(dt.clone());
            }
        }

        batch.redaction_proof = RedactionProof {
            checked: true,
            redactor_version: REDACTOR_VERSION.to_string(),
            ruleset_sha256: self.ruleset_sha256.clone(),
            counts,
        };
        Ok(hits)
    }
}

pub fn derive_compact_title(raw: &str) -> String {
    let collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = collapsed.chars().take(96).collect();
    if collapsed.chars().count() > 96 {
        out.push('…');
    }
    out
}

// why: in raw JSON, "\npm_" can be a line break and "pm_", and without its letter the escape breaks the whole entry
fn begins_in_escape(text: &str, at: usize) -> bool {
    let (before, found) = text.as_bytes().split_at(at);
    let backslashes = before.iter().rev().take_while(|b| **b == b'\\').count();
    backslashes % 2 == 1 && found.first().is_some_and(|b| b"bfnrtu".contains(b))
}

const PLACEHOLDER_OPEN: &[u8] = b"[REDACTED:";
const PLACEHOLDER_TAG_LEN: usize = 8;

// why: only a closed [REDACTED:<rule_id>:<8 lower hex>] marker can be treated as an already-masked span
fn placeholder_span(bytes: &[u8], open: usize) -> Option<(&str, usize)> {
    let rest = bytes.get(open..)?;
    if !rest.starts_with(PLACEHOLDER_OPEN) {
        return None;
    }
    let id_start = open + PLACEHOLDER_OPEN.len();
    let id_len = bytes[id_start..]
        .iter()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        .count();
    if id_len == 0 {
        return None;
    }
    let colon = id_start + id_len;
    let tag_start = colon + 1;
    let close = tag_start + PLACEHOLDER_TAG_LEN;
    if bytes.get(colon) != Some(&b':') || bytes.get(close) != Some(&b']') {
        return None;
    }
    if !bytes[tag_start..close]
        .iter()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    let rule_id = std::str::from_utf8(&bytes[id_start..colon]).ok()?;
    Some((rule_id, close))
}

fn placeholder_enclosing(bytes: &[u8], at: usize, lookback: usize) -> Option<&str> {
    let from = at.saturating_sub(lookback);
    let rel = bytes[from..at]
        .windows(PLACEHOLDER_OPEN.len())
        .rposition(|w| w == PLACEHOLDER_OPEN)?;
    let open = from + rel;
    let (id, close) = placeholder_span(bytes, open)?;
    (at >= open + PLACEHOLDER_OPEN.len() && at <= close).then_some(id)
}

#[cfg(test)]
fn inside_placeholder(text: &str, at: usize) -> bool {
    placeholder_enclosing(text.as_bytes(), at, 48).is_some()
}

// why: a key can lose its END line, so without one this takes only what still looks like key lines, not the rest of the text
fn private_key_pattern(label: &str) -> String {
    let gap = r"(?:\\+[rnt]| \+\s|[^A-Za-z0-9+/=]){0,16}(?:[0-9]{1,6}[^A-Za-z0-9+/=]{1,4})?";
    let header = r"(?:Proc-Type|DEK-Info|Version|Comment|Hash|Charset): [^\r\n\\]*";
    format!(
        "-----BEGIN [A-Z0-9 ]*{label}-----(?:[\\s\\S]*?-----END [A-Z0-9 ]*{label}-----\
         |(?:{gap}{header})*(?:(?:{gap}[A-Za-z0-9+/=]{{12,}})+(?:{gap}[A-Za-z0-9+/=]+)?)?)"
    )
}

fn has_private_key_header(text: &str) -> bool {
    text.split("-----BEGIN ").skip(1).any(|rest| {
        rest.split_once("-----").is_some_and(|(label, _)| {
            (label.ends_with("PRIVATE KEY") || label.ends_with("PRIVATE KEY BLOCK"))
                && label
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b' ')
        })
    })
}

fn event_canary(ev: &EventRecord) -> Option<&'static str> {
    let summary = ev
        .tool_call
        .as_ref()
        .and_then(|t| t.error_summary.as_deref());
    server_canary_scan(&ev.text_body)
        .or_else(|| server_canary_scan(&ev.raw_verbatim_json))
        .or_else(|| summary.and_then(server_canary_scan))
        .or_else(|| {
            ev.files_touched
                .iter()
                .find_map(|f| server_canary_scan(&f.path_rel))
        })
}

pub fn hide_canaries(batch: &BatchEnvelope) -> Result<Option<(BatchEnvelope, u64)>, &'static str> {
    let title_canary = |s: &SessionUpsert| s.title.as_deref().and_then(server_canary_scan);
    if !batch.events.iter().any(|e| event_canary(e).is_some())
        && !batch.sessions.iter().any(|s| title_canary(s).is_some())
    {
        return Ok(None);
    }
    let rules = server_rules();
    let mut clean = batch.clone();
    let mut hidden = 0;
    for ev in &mut clean.events {
        if let Some(kind) = event_canary(ev) {
            let already = ev.redaction_count;
            rules
                .ok_or(kind)?
                .scrub_event(ev, false)
                .map_err(|_| kind)?;
            ev.redaction_count += already;
            hidden += 1;
        }
        if let Some(kind) = event_canary(ev) {
            return Err(kind);
        }
    }
    for ses in &mut clean.sessions {
        if let Some(kind) = title_canary(ses) {
            let title = ses.title.take().unwrap_or_default();
            ses.title = Some(rules.ok_or(kind)?.scrub_text(&title, false).text);
            hidden += 1;
        }
        if let Some(kind) = title_canary(ses) {
            return Err(kind);
        }
    }
    Ok(Some((clean, hidden)))
}

fn server_rules() -> Option<&'static Redactor> {
    static SERVER_RULES: OnceLock<Option<Redactor>> = OnceLock::new();
    SERVER_RULES
        .get_or_init(|| {
            let mut key = [0u8; 32];
            getrandom::fill(&mut key).ok()?;
            Redactor::compile(&RedactionPolicy::default(), key).ok()
        })
        .as_ref()
}

const SECRET_STARTS: &[&str] = &[
    "sk-",
    "AKIA",
    "ASIA",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "glpat-",
    "sk_live_",
    "sk_test_",
    "rk_live_",
    "rk_test_",
    "xoxa-",
    "xoxb-",
    "xoxe-",
    "xoxo-",
    "xoxp-",
    "xoxr-",
    "xoxs-",
    "xapp-",
    "hooks.slack.com/services/",
    "hf_",
    "tk_ing_",
    "tk_rd_",
    "tk_mcp_",
    "tk_exp_",
    "tk_adm_",
    "eyJ",
    "AIza",
    "GOCSPX-",
    "npm_",
    "pypi-",
    "whsec_",
    "SG.",
    "doo_v1_",
    "dop_v1_",
    "dor_v1_",
    "sgamp_",
    "crsr_",
    "xai-",
    "kilo_pat_",
    "kilo_bot_",
    "ya29.",
    "AQ.",
    "dapi",
    "at-",
    "key_",
    "ABSK",
    "gsk_",
    "pplx-",
    "fw_",
    "csk-",
    "r8_",
    "vck_",
    "vcp_",
    "vci_",
    "ntn_",
    "lin_api_",
    "sbp_",
    "sntry",
    "tvly-",
    "sb_secret_",
    "figd_",
    "nvapi-",
    "4/0A",
    "4%2F0A",
    "1//0",
    "1//1",
    "1%2F%2F",
    "rt_",
    "AGE-SECRET-KEY-1",
];
const SECRET_STARTS_ANYWHERE: &[&str] = &["sk-ant-", "github_pat_"];

fn ends_with_code(before: &str) -> bool {
    static AT_END: OnceLock<Option<Regex>> = OnceLock::new();
    let mut from = before.len().saturating_sub(64);
    while !before.is_char_boundary(from) {
        from += 1;
    }
    AT_END
        .get_or_init(|| Regex::new(&format!("{CODE_END}$")).ok())
        .as_ref()
        .is_some_and(|code| code.is_match(&before[from..]))
}

pub fn is_start_of_secret(before: &str, tail: &str) -> bool {
    if let Some(label) = tail.strip_prefix("-----BEGIN ") {
        return label
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b' ' || b == b'-');
    }
    if tail.is_empty() || tail.contains(char::is_control) {
        return false;
    }
    let key_like = tail
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"_-./+=%".contains(&b));
    let starts = |list: &[&str]| list.iter().any(|start| tail.starts_with(start));
    let new_word = !before.ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        || ends_with_code(before);
    if key_like && (starts(SECRET_STARTS_ANYWHERE) || new_word && starts(SECRET_STARTS)) {
        return true;
    }
    server_rules().is_some_and(|rules| rules.would_hide_at(before, tail))
}

pub fn server_canary_scan(text: &str) -> Option<&'static str> {
    if has_private_key_header(text) {
        return Some("raw_pem_private_key");
    }
    if text.contains("sk-ant-api") || text.contains("sk-ant-admin") {
        return Some("raw_anthropic_key");
    }
    if text.contains("github_pat_") {
        return Some("raw_github_pat");
    }
    None
}

pub fn load_or_create_placeholder_key(path: &Path) -> Result<[u8; 32], RedactError> {
    let failed = |what: &str, e: std::io::Error| {
        RedactError::PolicyParse(format!("{what} {}: {e}", path.display()))
    };
    match std::fs::read(path) {
        Ok(bytes) if !never_filled(&bytes) => return parse_placeholder_key(path, &bytes),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound && !is_being_filled(&e) => {
            return Err(failed("read", e));
        }
        _ => {}
    }

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| failed("create the folder of", e))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }

    let mut options = std::fs::OpenOptions::new();
    options.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|e| failed("open", e))?;
    // why: two processes may start at once, and both must end up with the same key
    file.lock().map_err(|e| failed("lock", e))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| failed("read", e))?;
    if !never_filled(&bytes) {
        return parse_placeholder_key(path, &bytes);
    }

    let mut key = [0u8; 32];
    getrandom::fill(&mut key)
        .map_err(|e| RedactError::PolicyParse(format!("csprng failed: {e}")))?;
    file.set_len(0)
        .and_then(|()| file.rewind())
        .and_then(|()| file.write_all(hex::encode(key).as_bytes()))
        .and_then(|()| file.sync_all())
        .map_err(|e| failed("write", e))?;
    Ok(key)
}

// why: Windows also refuses to read a file while another process holds its lock
fn is_being_filled(e: &std::io::Error) -> bool {
    const ERROR_LOCK_VIOLATION: i32 = 33;
    cfg!(windows) && e.raw_os_error() == Some(ERROR_LOCK_VIOLATION)
}

// why: a crash or a full disk on the first start leaves the file empty, or full of zero bytes
fn never_filled(bytes: &[u8]) -> bool {
    bytes.iter().all(|b| *b == 0 || b.is_ascii_whitespace())
}

fn parse_placeholder_key(path: &Path, bytes: &[u8]) -> Result<[u8; 32], RedactError> {
    let mut key = [0u8; 32];
    hex::decode_to_slice(bytes.trim_ascii(), &mut key).map_err(|_| {
        RedactError::PolicyParse(format!(
            "the key file {} is damaged. Move it away and start again to get a new key; \
             secrets hidden from then on get different tags than before",
            path.display()
        ))
    })?;
    Ok(key)
}

#[derive(Debug, Clone)]
pub struct TraceIgnore {
    set: GlobSet,
    pattern_count: usize,
}

impl TraceIgnore {
    pub fn empty() -> Self {
        Self {
            set: GlobSet::empty(),
            pattern_count: 0,
        }
    }

    pub fn from_lines(content: &str) -> Result<Self, RedactError> {
        let refuse = |line: &str, why: &str| RedactError::IgnoreParse(format!("{line}: {why}"));
        let mut builder = GlobSetBuilder::new();
        let mut count = 0usize;
        for raw in content.trim_start_matches('\u{feff}').lines() {
            // why: a Mac takes both ways to write an accent for one folder, and too much left out is no leak
            let line: String = raw.trim().nfc().collect();
            let line = line.as_str();
            if line.is_empty() || line.starts_with(['#', '!']) {
                continue;
            }
            // why: a folder may be called `a #b`, but most people mean a comment, so both count
            let comment = line
                .match_indices('#')
                .find(|(at, _)| line[..*at].ends_with(char::is_whitespace));
            let rule = comment.map(|(at, _)| line[..at].trim_end());
            let mut is_read = false;
            let mut why = String::new();
            for text in [Some(line), rule].into_iter().flatten() {
                // why: `\` escapes a letter in a .gitignore, and in Windows it divides folders
                for text in [text.to_string(), text.replace('\\', "/")] {
                    match glob_of(&text) {
                        Ok(glob) => {
                            builder.add(glob);
                            is_read = true;
                        }
                        Err(e) => why = e,
                    }
                }
            }
            if !is_read {
                return Err(refuse(line, &why));
            }
            count += 1;
        }
        let set = builder
            .build()
            .map_err(|e| RedactError::IgnoreParse(e.to_string()))?;
        Ok(Self {
            set,
            pattern_count: count,
        })
    }

    pub fn is_ignored(&self, candidate: &str) -> bool {
        if self.pattern_count == 0 {
            return false;
        }
        // why: a rule such as `secret/*` leaves out all that is in a folder, whatever its name
        const ANY_FILE: &str = "\u{1}.\u{1}";
        let composed: Cow<'_, str> = if candidate.is_ascii() {
            Cow::Borrowed(candidate)
        } else {
            Cow::Owned(candidate.nfc().collect())
        };
        let is_divider = |c: char| c == '/' || (cfg!(windows) && c == '\\');
        let mut path = String::new();
        let mut parts = composed
            .split(is_divider)
            .filter(|part| !matches!(*part, "" | "."));
        loop {
            if self.set.is_match(format!("{path}{ANY_FILE}")) {
                return true;
            }
            let Some(part) = parts.next() else {
                return false;
            };
            path.push_str(part);
            if self.set.is_match(&path) {
                return true;
            }
            path.push('/');
        }
    }

    pub fn pattern_count(&self) -> usize {
        self.pattern_count
    }
}

fn glob_of(rule: &str) -> Result<Glob, String> {
    let parts: Vec<_> = rule
        .split('/')
        .filter(|part| !matches!(*part, "" | "."))
        .collect();
    if parts.contains(&"..") {
        return Err("a rule cannot name a folder above its file".to_string());
    }
    let is_from_here = rule.starts_with('/') || parts.first().is_none_or(|p| *p == "**");
    let path = match parts.join("/") {
        all if all.is_empty() => "**".to_string(),
        path if is_from_here => path,
        path => format!("**/{path}"),
    };
    // why: on Macs and Windows `Secret` and `secret` are one folder, and too much left out is no leak
    GlobBuilder::new(&path)
        .case_insensitive(true)
        .literal_separator(true)
        .backslash_escape(true)
        .build()
        .map_err(|e| e.to_string())
}

fn value_of(
    validator: RuleValidator,
    text: &str,
    caps: &regex::Captures<'_>,
    group: usize,
    is_json: bool,
    is_placeholder: &dyn Fn(&str) -> bool,
) -> Option<Range<usize>> {
    let found = caps.get(group)?.range();
    match validator {
        RuleValidator::InQuotes { .. } => {
            named_value::in_quotes(text, found, caps.get(0)?.end(), is_json)
        }
        RuleValidator::Named { .. } => {
            named_value::find(text, caps.get(1)?.range(), found, is_json, is_placeholder)
        }
        // why: in a JSON entry the rule finds the whole value, elsewhere only its first part or its quote
        RuleValidator::Pass { .. } if caps.get(0)?.end() == found.end => {
            named_value::find(text, caps.get(1)?.range(), found, is_json, is_placeholder)
        }
        RuleValidator::Block => Some(named_value::block(text, found.start)),
        _ => Some(found),
    }
}

fn validate_match(validator: RuleValidator, s: &str) -> bool {
    match validator {
        RuleValidator::Always => true,
        RuleValidator::NotReference => !named_value::is_reference(s),
        RuleValidator::InQuotes { at_least } => {
            s.trim().chars().count() >= at_least
                && !named_value::is_reference(s)
                && !named_value::is_slot(s)
        }
        RuleValidator::Named { can_be_variable } => {
            !can_be_variable || !named_value::is_reference(s)
        }
        RuleValidator::Pass { is_variable } => {
            named_value::is_no_place(s) && (is_variable || named_value::is_like_a_password(s))
        }
        RuleValidator::Block => s.trim().chars().count() >= 6 && is_no_word(s),
        RuleValidator::NotWord => is_no_word(s),
        RuleValidator::ShortKey => {
            let has = |kind: fn(&u8) -> bool| s.as_bytes().iter().any(kind);
            let is_mixed = has(u8::is_ascii_digit)
                || has(u8::is_ascii_lowercase) && has(u8::is_ascii_uppercase);
            s.len() >= 8 || is_mixed && !s.eq_ignore_ascii_case("base64")
        }
        RuleValidator::FlagKey => {
            named_value::is_like_a_key(s)
                && (s.bytes().any(|b| b.is_ascii_digit())
                    && s.bytes().any(|b| b.is_ascii_alphabetic())
                    || shannon_entropy(s) >= 4.2)
        }
        RuleValidator::UrlPassword => {
            let digits = s.bytes().take_while(u8::is_ascii_digit).count();
            let is_port = (1..=5).contains(&digits)
                && s.as_bytes()
                    .get(digits)
                    .is_some_and(|b| b"/?#,".contains(b));
            !is_port && !s.starts_with(['/', '[', '{', '<']) && !named_value::is_variable(s)
        }
        RuleValidator::UrlToken => s.split(|c: char| !c.is_ascii_alphanumeric()).any(|run| {
            run.len() >= 16
                && run.bytes().any(|b| b.is_ascii_digit())
                && run.bytes().any(|b| b.is_ascii_alphabetic())
        }),
        RuleValidator::JwtHeaderJson => {
            let Some(header_b64) = s.split('.').next() else {
                return false;
            };
            let Ok(decoded) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(header_b64)
            else {
                return false;
            };
            let Ok(val) = serde_json::from_slice::<serde_json::Value>(&decoded) else {
                return false;
            };
            val.get("alg").is_some()
        }
        RuleValidator::LuhnCard => {
            let digits: Vec<u32> = s.chars().filter_map(|c| c.to_digit(10)).collect();
            if !has_known_card_iin(&digits) {
                return false;
            }
            let mut sum = 0u32;
            for (idx, &d) in digits.iter().rev().enumerate() {
                if idx % 2 == 1 {
                    let dbl = d * 2;
                    sum += if dbl > 9 { dbl - 9 } else { dbl };
                } else {
                    sum += d;
                }
            }
            sum.is_multiple_of(10)
        }
        RuleValidator::ContextualEntropy => {
            if is_exempt_hash_or_uuid(s) || s.contains(".env") {
                return false;
            }
            shannon_entropy(s) >= 4.2
        }
        RuleValidator::KeyLike => {
            let has = |kind: fn(&u8) -> bool| s.as_bytes().iter().any(kind);
            let entropy = shannon_entropy(s);
            entropy >= 4.2
                || entropy >= 3.0 && has(u8::is_ascii_digit) && has(u8::is_ascii_alphabetic)
        }
    }
}

fn is_no_word(s: &str) -> bool {
    !named_value::is_reference(s)
        && !named_value::is_variable(s)
        && !named_value::is_slot(s)
        && !named_value::is_placeholder_word(s)
}

fn has_known_card_iin(digits: &[u32]) -> bool {
    let len = digits.len();
    if !(13..=19).contains(&len) {
        return false;
    }
    let d1 = digits[0];
    let d2 = d1 * 10 + digits[1];
    let d3 = d2 * 10 + digits[2];
    let d4 = d3 * 10 + digits[3];
    (d1 == 4 && matches!(len, 13 | 16 | 19))
        || (len == 16 && ((51..=55).contains(&d2) || (2221..=2720).contains(&d4)))
        || (len == 15 && (d2 == 34 || d2 == 37))
        || (matches!(len, 16 | 19) && (d4 == 6011 || (644..=649).contains(&d3) || d2 == 65))
        || (matches!(len, 14 | 16 | 19)
            && ((300..=305).contains(&d3) || d2 == 36 || d2 == 38 || d2 == 39))
        || ((16..=19).contains(&len) && ((3528..=3589).contains(&d4) || d2 == 62))
}

fn is_exempt_hash_or_uuid(s: &str) -> bool {
    if (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return true;
    }
    if s.len() == 36
        && s.as_bytes()[8] == b'-'
        && s.as_bytes()[13] == b'-'
        && s.as_bytes()[18] == b'-'
        && s.as_bytes()[23] == b'-'
        && s.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
    {
        return true;
    }
    false
}

fn shannon_entropy(s: &str) -> f64 {
    if s.is_empty() {
        return 0.0;
    }
    let mut freq = [0u32; 256];
    let bytes = s.as_bytes();
    for &b in bytes {
        freq[b as usize] += 1;
    }
    let len = bytes.len() as f64;
    let mut ent = 0.0;
    for &c in &freq {
        if c > 0 {
            let p = (c as f64) / len;
            ent -= p * p.log2();
        }
    }
    ent
}

fn mask_preview(secret: &str) -> String {
    let chars: Vec<char> = secret.chars().collect();
    if chars.len() <= 10 {
        return "••••".to_string();
    }
    let head: String = chars[..6].iter().collect();
    format!("{head}••••")
}

fn build_rule_prefilter(rule_id: &str, words: &mut Words) -> RulePrefilter {
    let regex = |pattern: &str| Regex::new(pattern).ok();
    let (words, also) = match rule_id {
        "pem_private_key" | "pgp_private_key" => (words.any(&["-----BEGIN "]), Also::Nothing),
        "anthropic_key" => (words.any(&["sk-ant-"]), Also::Nothing),
        "openai_key" => (words.any(&["sk-"]), Also::Nothing),
        "aws_access_key" => (words.any(&["AKIA", "ASIA"]), Also::Nothing),
        "github_token" => (
            words.any(&["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_"]),
            Also::Nothing,
        ),
        "gitlab_token" => (words.any(&["glpat-"]), Also::Nothing),
        "stripe_key" => (words.any(&["_live_", "_test_"]), Also::Nothing),
        "slack_token" => (
            words.any(&["xox", "xapp-", "hooks.slack.com"]),
            Also::Nothing,
        ),
        "hf_token" => (words.any(&["hf_"]), Also::Nothing),
        "tapekeep_token" => (words.any(&["tk_"]), Also::Nothing),
        "jwt" => (words.any(&["eyJ"]), Also::Nothing),
        "auth_header" => (
            words.any_case(&["authorization", "-token", "-secret"]),
            Also::ColonOrEquals,
        ),
        "api_key_header" => (
            words.any_case(&["x-api-key", "x-auth-token", "cookie"]),
            Also::ColonOrEquals,
        ),
        "url_credentials" => (words.any(&["://"]), Also::Byte(b'@')),
        "vendor_token" => (
            words.any(&[
                "AIza", "GOCSPX-", "npm_", "pypi-", "whsec_", "SG.", "_v1_", "AGE-SECRET-KEY-", ":AA",
            ]) | words.any_case(&["otpauth"]),
            Also::Nothing,
        ),
        "tool_key" => (
            words.any(&[
                "sgamp_", "crsr_", "xai-", "kilo_", "ya29.", "AQ.", "1//0", "1//1", "dapi", "at-", "ABSK",
            ]),
            Also::Nothing,
        ),
        "service_key" => (
            words.any(&[
                "gsk_", "pplx-", "fw_", "csk-", "r8_", "vck_", "vcp_", "vci_", "ntn_", "lin_api_",
                "sbp_", "sntry", "tvly-", "sb_secret_", "figd_", "nvapi-", "4/0A", "rt_",
                "4%2F0A", "4%2f0A", "1%2",
            ]),
            regex(
                r"(?-u)(?:gsk_|pplx-|fw_|csk-|r8_|vc[kpi]_|ntn_|lin_api_|sbp_)[A-Za-z0-9]{20}|sntry[a-z]_|tvly-|sb_secret_|figd_|nvapi-|(?:4(?:/|%2[Ff])0A|1%2[Ff]%2[Ff][01]|rt_)[A-Za-z0-9_-]{40}",
            )
            .map_or(Also::Nothing, Also::Regex),
        ),
        "copilot_token" => (words.any(&["tid="]), Also::Nothing),
        "bearer_token" => (words.any(&["earer", "EARER"]), Also::Nothing),
        "cli_key" => (
            words.any_case(&["api-key", "apikey", "cline", "-token", "-secret", "account-key"]),
            Also::Nothing,
        ),
        "shell_secret" => (words.any(&["set -", "setx"]), Also::Nothing),
        "cursor_key" => (
            words.any(&["key_"]),
            regex(r"(?-u)key_[0-9a-f]{64}").map_or(Also::Nothing, Also::Regex),
        ),
        "env_lookup" => (
            words.any(&["']", "\"]"]),
            regex(r"(?-u)['\x22]\][ \t]*=[ \t]*\\*['\x22]").map_or(Also::Nothing, Also::Regex),
        ),
        "sign_in_token" => (
            words.any_case(&["access", "refresh", "token", "openaikey", "secret"]),
            regex(r"(?-u)(?i:access|refresh|id_?token|kilocodeToken|clientToken|OpenAiKey)\\*['\x22]|SECRET|TOKEN")
                .map_or(Also::ColonOrEquals, Also::ColonOrEqualsAndRegex),
        ),
        "cli_password" => (
            words.any_case(&[
                "curl",
                "mysql",
                "mariadb",
                "sshpass",
                "password",
                "identified",
                "--pass",
                "--auth",
                " -p",
                " -a",
                "-pass",
            ]),
            Also::Nothing,
        ),
        "env_secret" => (
            words.any_case(&[
                "key", "secret", "token", "pass", "pwd", "database", "postgres", "redis", "dsn",
            ]),
            regex(&format!(
                r#"(?i-u){SECRET_NAMES}|(?:PASS|PWD)\\*['"]?[ \t]*[:=]"#
            ))
                .map_or(Also::ColonOrEquals, Also::ColonOrEqualsAndRegex),
        ),
        "env_token" => (
            words.any(&["SECRET", "TOKEN"]),
            regex(r"(?-u)(?:SECRET|TOKEN)[ \t]*=").map_or(Also::ColonOrEquals, Also::Regex),
        ),
        "jwk_private" => (words.any(&["kty"]), Also::Nothing),
        "jwk_private_d" => (words.any(&["\"d\"", "\"d\\", "'d'"]), Also::Nothing),
        "high_entropy_secret" => (
            words.any_case(&["secret", "token", "key", "credential", "bearer", "passwd"]),
            Also::ColonOrEquals,
        ),
        "ssn" => (0, Also::ByteAndDigits(b'-', 9)),
        "credit_card" => (0, Also::Digits(13)),
        "email" => (0, Also::Byte(b'@')),
        _ => (0, Also::Nothing),
    };
    RulePrefilter { words, also }
}

fn merge_counts(dst: &mut BTreeMap<String, u64>, src: &BTreeMap<String, u64>) {
    for (k, &v) in src {
        *dst.entry(k.clone()).or_insert(0) += v;
    }
}

#[cfg(test)]
mod edge_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use tapekeep_schema::{EventKind, FileOp, FileTouchRecord};

    fn test_redactor() -> Redactor {
        Redactor::compile(&RedactionPolicy::default(), [7u8; 32]).unwrap()
    }

    #[test]
    fn one_pass_finds_the_words_that_a_search_for_each_would_find() {
        let redactor = test_redactor();
        let search = &redactor.words;
        assert!(search.words.len() < 128);
        let check = |text: &str| {
            let seen = search.look(text);
            let lower = text.to_ascii_lowercase();
            for (at, word) in search.words.iter().enumerate() {
                let is_there = if word.in_any_case {
                    lower.contains(word.text)
                } else {
                    text.contains(word.text)
                };
                assert_eq!(seen.words >> at & 1 == 1, is_there, "{word:?} in {text:?}");
            }
        };
        let mut state = 7_u64;
        let mut pick = |from: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(3);
            (state >> 33) as usize % from
        };
        for word in &search.words {
            check(word.text);
            check(&word.text[1..]);
            check(&word.text.to_ascii_uppercase());
        }
        for _ in 0..20_000 {
            let mut text = String::new();
            for _ in 0..=pick(6) {
                let word = search.words[pick(search.words.len())].text;
                let (from, to) = (pick(word.len()), pick(word.len()) + 1);
                match pick(6) {
                    0 | 1 => text.push_str(word),
                    2 => text.push_str(&word[from..]),
                    3 => text.push_str(&word[..to]),
                    4 => text.push_str(&word.to_ascii_uppercase()),
                    _ => text.push_str(["\n", "ü", " ", "x", "→"][pick(5)]),
                }
            }
            check(&text);
        }
    }

    #[test]
    fn half_a_secret_is_recognised_wherever_it_was_cut() {
        let r = test_redactor();
        let body = "q7Zk2Xw9Lm4Rt8Vb3Ny6Pd1Hs5Jc0GfQ7zK2xW9lM4rT8vB3nY6pD1hS5jC0gF";
        for start in SECRET_STARTS.iter().chain(SECRET_STARTS_ANYWHERE) {
            assert!(is_start_of_secret("key ", &format!("{start}{body}")));
            assert!(is_start_of_secret("key \"", start));
        }
        for before in [
            "DB_PASSWORD=",
            "password: ",
            "\"client_secret\": \"",
            "Authorization: Bearer ",
            "X-Api-Key: ",
            "curl -u bob:",
            "mysql -u root -p",
            "postgres://bob:",
            "MY_TOKEN=",
        ] {
            for cut in 1..=body.len() {
                let half = &body[..cut];
                let hidden = r.scrub_text(&format!("{before}{half}"), false).counts;
                assert!(
                    !hidden.is_empty() || is_start_of_secret(before, half),
                    "{before}{half}"
                );
            }
        }
        for (before, tail) in [
            ("", "Delete it now"),
            ("The answer is: ", "no, wait"),
            ("The answer is ", "yes"),
            ("see ", "https://good.example/the/right/address"),
            ("https://good.example/", "right"),
            ("ri", "sk-free"),
            ("the key: ", "no"),
            ("password=x and ", "more"),
            ("my ", "sk-learn is fine, no"),
            ("say ", "-----BEGIN and more"),
            ("DB_PASSWORD=", ""),
        ] {
            assert!(!is_start_of_secret(before, tail), "{before}|{tail}");
        }
    }

    #[test]
    fn scrubs_provider_keys_pem_jwt_and_env_while_preserving_git_sha() {
        let r = test_redactor();
        let jwt = concat!(
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9",
            ".",
            "eyJzdWIiOiIxMjM0NTY3ODkwIn0",
            ".",
            "dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U"
        );
        let pem_begin = concat!("-----BEGIN ", "PRIVATE KEY-----");
        let pem_end = concat!("-----END ", "PRIVATE KEY-----");
        let git_sha = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";
        let input = format!(
            "ANTHROPIC_API_KEY=sk-ant-api03-1234567890abcdefghijklmnop\n\
             Authorization: Bearer {jwt}\n\
             DATABASE_URL=postgres://admin:supersecret99@db.example:5432/app\n\
             commit={git_sha}\n\
             {pem_begin}\nMIIEvQIBADANBgkqhkiG\n{pem_end}"
        );
        let res = r.scrub_text(&input, true);
        assert!(!res.text.contains("sk-ant-api03"));
        assert!(!res.text.contains("supersecret99"));
        assert!(!res.text.contains("BEGIN PRIVATE KEY"));
        assert!(!res.text.contains("eyJhbGci"));
        assert!(res.text.contains("DATABASE_URL="));
        assert!(res.text.contains(git_sha));
        assert!(res.counts.contains_key("anthropic_key"));
        assert!(res.counts.contains_key("pem_private_key"));
        assert!(res.counts.contains_key("jwt"));
        assert!(server_canary_scan(&res.text).is_none());
    }

    #[test]
    fn scrubs_secret_forms_agents_print() {
        let r = test_redactor();
        let v = |n: usize| "aB3dE5gH7jK9mN1pQ2rS4tU6vW8xY0zC".repeat(3)[..n].to_string();
        let hex64 = "0123456789abcdef".repeat(4);
        let cases = [
            ("{}", ["AI", "za", &v(35)].concat()),
            ("{}", ["GOC", "SPX-", &v(28)].concat()),
            (
                "registry.npmjs.org/:_authToken={}",
                ["np", "m_", &v(36)].concat(),
            ),
            ("{}", ["py", "pi-", &v(70)].concat()),
            ("{}", ["sk_", "test_", &v(24)].concat()),
            ("{}", ["wh", "sec_", &v(32)].concat()),
            ("{}", ["S", "G.", &v(22), ".", &v(43)].concat()),
            ("{}", ["dop", "_v1_", &hex64].concat()),
            ("https://hooks.slack.com/services/T0{}", v(40)),
            ("Cookie: theme=darkmode1; session={}", v(40)),
            (concat!("curl -s -", "u admin:{} https://x.example"), v(16)),
            ("mysql -uroot -p{} db", v(14)),
            ("clientSecret: \"{}\"", v(32)),
            ("apiKey={}", v(32)),
            ("{\"SecretAccessKey\": \"{}\"}", v(40)),
            ("{\"SessionToken\": \"{}\"}", v(80)),
            ("{\"password\": \"{}\"}", "two words, it's".into()),
            ("{\\\"api_key\\\":\\\"{}\\\"}", v(32)),
            ("{'password': '{}'}", v(16)),
            (
                "postgres://app:{}@db.example/x",
                [&v(8), "@", &v(10)].concat(),
            ),
        ];
        for (shape, secret) in cases {
            let out = r.scrub_text(&shape.replacen("{}", &secret, 1), true).text;
            assert!(
                !out.contains(&secret[secret.len() - 8..]),
                "{shape} -> {out}"
            );
        }
    }

    #[test]
    fn scrubs_private_key_cut_off_before_its_end_line() {
        let r = test_redactor();
        for label in ["RSA PRIVATE KEY", "PGP PRIVATE KEY BLOCK"] {
            let cut = format!("$ cat key\n-----BEGIN {label}-----\nMIIEvQIBADAN\nBgkqhkiG9w0B…");
            let out = r.scrub_text(&cut, true).text;
            assert!(out.starts_with("$ cat key\n[REDACTED:"), "{out}");
            assert!(!out.contains("MIIE") && !out.contains("Bgkq"), "{out}");
        }
    }

    #[test]
    fn scrubs_env_assignments_jwks_and_file_paths() {
        let r = test_redactor();
        let secret = "aB3dE5gH".repeat(6)[..43].to_string();
        for shape in [
            "APP_SECRET={}",
            "export DEPLOY_TOKEN='{}'",
            "X_TOKEN = {}",
            "CLIENT_SECRET=\\\"{}\\\"",
            "{\\\"stdout\\\":\\\"DB_PASSWORD=\\\\\\\"{}\\\\\\\"\\\"}",
            "{\"kty\":\"RSA\",\"n\":\"public\",\"d\":\"{}\"}",
            "{\"kty\":\"RSA\",\"dp\": \"{}\"}",
            "{\\\"kty\\\":\\\"oct\\\",\\\"k\\\":\\\"{}\\\"}",
            "{'kty': 'EC', 'd': '{}'}",
            "...cut off\",\"d\":\"{}\"}",
        ] {
            let text = shape.replacen("{}", &secret, 1);
            let out = r.scrub_text(&text, false).text;
            assert!(!out.contains(&secret[8..20]), "{shape} -> {out}");
            assert!(
                !out.contains("public") || out.contains("\"n\":\"public\""),
                "{out}"
            );
        }
        let mut ev = canary_event("nothing here");
        ev.files_touched = vec![FileTouchRecord {
            path_rel: format!("tmp/APP_SECRET={secret}/a.txt"),
            op: FileOp::Write,
        }];
        r.scrub_event(&mut ev, false).unwrap();
        assert!(
            ev.files_touched[0]
                .path_rel
                .starts_with("tmp/APP_SECRET=[REDACTED:")
        );
        for ordinary in [
            "GITHUB_TOKEN=${CI_JOB_TOKEN}",
            "TOKEN=$GITHUB_TOKEN",
            "max_tokens = 409600000",
            "let token = extract_bearer(&headers);",
            "{\"d\":\"M12 2L2 7l10 5 10-5-10-5z\",\"q\":\"how-do-i-rotate-a-key\"}",
            "src/token_store/secret_rotation.rs",
        ] {
            assert_eq!(r.scrub_text(ordinary, false).text, ordinary);
        }
    }

    fn canary_event(text: &str) -> EventRecord {
        EventRecord {
            event_uid: "evt_1".into(),
            session_uid: "ses_1".into(),
            seq_num: 1,
            parent_event_uid: None,
            event_kind: EventKind::ToolResult,
            role: None,
            model: None,
            occurred_at: Utc::now(),
            text_body: text.into(),
            tool_call: None,
            usage: None,
            files_touched: Vec::new(),
            redaction_count: 2,
            raw_verbatim_json: serde_json::json!({"out": text, "next": "kept"}).to_string(),
            duration_ms: None,
            ttft_ms: None,
            cost_usd: None,
            cost_estimated: None,
            span_kind: None,
        }
    }

    #[test]
    fn a_key_file_left_empty_by_a_crash_is_filled_once_and_a_damaged_one_is_kept() {
        for start in [None, Some(vec![]), Some(vec![0u8; 64])] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("state/redact-placeholder.key");
            if let Some(bytes) = &start {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, bytes).unwrap();
            }
            let keys: Vec<_> = std::thread::scope(|s| {
                let all: Vec<_> = (0..8)
                    .map(|_| s.spawn(|| load_or_create_placeholder_key(&path).unwrap()))
                    .collect();
                all.into_iter().map(|t| t.join().unwrap()).collect()
            });
            assert!(keys.iter().all(|k| *k == keys[0]), "{start:?}");
            assert_ne!(keys[0], [0u8; 32]);
            assert_eq!(load_or_create_placeholder_key(&path).unwrap(), keys[0]);
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("redact-placeholder.key");
        std::fs::write(&path, "abc123").unwrap();
        let err = load_or_create_placeholder_key(&path).unwrap_err();
        assert!(err.to_string().contains("is damaged"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), b"abc123");
    }

    #[test]
    fn a_key_header_in_code_does_not_take_the_code_after_it() {
        let r = test_redactor();
        let begin = concat!("-----BEGIN ", "RSA PRIVATE KEY-----");
        let code = format!(
            "if text.contains(\"{begin}\") {{\n    return Err(Leak);\n}}\nfn next() {{}}\n"
        );
        let out = r.scrub_text(&code, false).text;
        assert!(out.contains("return Err(Leak);\n}\nfn next() {}"), "{out}");
        assert!(server_canary_scan(&out).is_none(), "{out}");
    }

    #[test]
    fn a_key_without_its_end_is_removed_in_every_layout() {
        let r = test_redactor();
        let line = |i: usize| "aB3dE5gH7jK9mN1pQ2rS4tU6vW8xY0zC".repeat(3)[i..i + 64].to_string();
        let begin = concat!("-----BEGIN ", "EC PRIVATE KEY-----");
        for (join, last) in [
            ("\n", "\n"),
            ("\r\n", "\r\n"),
            ("\\n", "\\n"),
            ("\\\\r\\\\n", "\\\\n"),
            ("\n    ", "\n    "),
            ("\n     2\t", "\n     4\t"),
            ("\n     2→", "\n     4→"),
            ("\\n\" +\n  \"", "\\n\" +\n  \""),
            (
                "\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,00\n\n",
                "\n",
            ),
        ] {
            let text = format!("before {begin}{join}{}{last}{}{last}Qx9z", line(0), line(7));
            let out = r.scrub_text(&text, false).text;
            assert!(
                out.starts_with("before [REDACTED:pem_private_key:"),
                "{out}"
            );
            for part in [&line(0)[..12], &line(7)[52..], "Qx9z"] {
                assert!(!out.contains(part), "{join:?} -> {out}");
            }
        }
    }

    #[test]
    fn whatever_the_server_looks_for_is_already_hidden_by_the_client() {
        let r = test_redactor();
        let bits = [
            "sk-ant-api",
            "sk-ant-admin",
            "github_pat_",
            "-----BEGIN ",
            "RSA ",
            "ENCRYPTED ",
            "PGP ",
            "PRIVATE KEY",
            " BLOCK",
            "-----",
            "-----END ",
            "x",
            "_",
            "-",
            "\n",
            "\"",
            "\\",
            " ",
            "[",
            "{22,}",
            "9",
            "é",
            "TOKEN=",
            "aB3dE5gH7jK9mN1pQ2rS4tU6vW8xY0zC",
        ];
        let mut seed = 7u64;
        let mut hits = 0;
        for _ in 0..1_500 {
            let mut text = String::new();
            for _ in 0..12 {
                seed = seed
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                text.push_str(bits[(seed >> 33) as usize % bits.len()]);
            }
            hits += usize::from(server_canary_scan(&text).is_some());
            let out = r.scrub_text(&text, false).text;
            assert!(server_canary_scan(&out).is_none(), "{text:?} -> {out:?}");
            let mut ev = canary_event(&text);
            r.scrub_event(&mut ev, false).unwrap();
            assert!(event_canary(&ev).is_none(), "{text:?} -> {ev:?}");
            serde_json::from_str::<serde_json::Value>(&ev.raw_verbatim_json).unwrap();
        }
        assert!(
            hits > 300,
            "only {hits} of the texts held something to find"
        );
    }

    #[test]
    fn the_server_hides_a_missed_secret_and_keeps_everything_else() {
        let secret = format!("key {}{}", "sk-ant-api03-", "aB3dE5gH".repeat(4));
        let mut batch = BatchEnvelope {
            schema_version: tapekeep_schema::WIRE_SCHEMA_VERSION,
            client_id: "cli_test".into(),
            host_label: String::new(),
            redaction_proof: RedactionProof {
                checked: true,
                redactor_version: "old".into(),
                ruleset_sha256: "a".repeat(64),
                counts: BTreeMap::new(),
            },
            sessions: Vec::new(),
            events: vec![canary_event("plain text")],
        };
        assert!(hide_canaries(&batch).unwrap().is_none());
        batch.events.push(canary_event(&secret));
        let (clean, hidden) = hide_canaries(&batch).unwrap().unwrap();
        assert_eq!(hidden, 1);
        assert_eq!(clean.events[0], batch.events[0]);
        assert!(
            clean.events[1]
                .text_body
                .starts_with("key [REDACTED:anthropic_key:")
        );
        assert!(
            clean.events[1]
                .raw_verbatim_json
                .contains("\"next\":\"kept\"")
        );
        assert!(!clean.events[1].raw_verbatim_json.contains("aB3dE5gH"));
        assert!(clean.events[1].redaction_count > 2);
    }

    #[test]
    fn only_a_title_that_came_with_the_chat_counts_as_its_own() {
        let session = |uid: &str, title: Option<&str>| {
            serde_json::json!({"session_uid": uid, "harness": "codex", "external_session_id": uid,
                "title": title, "started_at": "2026-12-22T20:00:00Z"})
        };
        let mut batch: BatchEnvelope = serde_json::from_value(serde_json::json!({
            "schema_version": 1, "client_id": "c", "host_label": "h", "events": [],
            "sessions": [session("ses_1", None), session("ses_2", Some("Its own"))],
            "redaction_proof": {"checked": false, "redactor_version": "", "ruleset_sha256": "",
                "counts": {}},
        }))
        .unwrap();
        let mut prompt = canary_event("fix the  parser");
        prompt.event_kind = EventKind::UserMsg;
        batch.events.push(prompt);
        for pass in ["first", "again while it waits"] {
            test_redactor().scrub_batch(&mut batch, false).unwrap();
            let titles = batch.sessions.iter();
            let titles: Vec<_> = titles
                .map(|s| (s.title.as_deref().unwrap(), s.title_from_tool))
                .collect();
            assert_eq!(
                titles,
                [("fix the parser", false), ("Its own", true)],
                "{pass}"
            );
        }
    }

    #[test]
    fn scrubbed_json_stays_valid_and_keeps_its_neighbours() {
        let r = test_redactor();
        let raw = serde_json::json!({
            "password": "hunter2hunter2", "apiKey": null, "access_token": 1234567890,
            "url": "http://127.0.0.1:8080", "mail": "a@b.example"
        })
        .to_string();
        let out = r.scrub_json_str(&raw, true).unwrap().text;
        let val: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(!out.contains("hunter2"));
        assert_eq!(val["access_token"], 1234567890);
        assert_eq!(val["url"], "http://127.0.0.1:8080");
        assert_eq!(val["mail"], "a@b.example");
    }

    #[test]
    fn unicode_expansion_characters_do_not_corrupt_offsets() {
        let r = test_redactor();
        let input = "Straße İstanbul sk-ant-api03-abcdefghijklmnopqrstuvwxyz123456 end";
        let res = r.scrub_text(input, false);
        assert!(
            res.text
                .starts_with("Straße İstanbul [REDACTED:anthropic_key:")
        );
        assert!(res.text.ends_with("] end"));
    }

    #[test]
    fn invalid_custom_regex_fails_closed() {
        let policy = RedactionPolicy {
            custom_rules: vec![CustomRuleSpec {
                id: "broken".into(),
                pattern: "[unclosed(".into(),
                replace_group: None,
            }],
            ..RedactionPolicy::default()
        };
        let err = Redactor::compile(&policy, [1u8; 32]).err().unwrap();
        assert!(matches!(err, RedactError::RuleCompile { .. }));
    }

    #[test]
    fn json_two_pass_scrubs_escaped_pem_and_jwk_d() {
        let r = test_redactor();
        let raw = r#"{"msg":"-----BEGIN PRIVATE KEY-----\nABCDEF123456\n-----END PRIVATE KEY-----","jwk":{"kty":"OKP","d":"abcdefghijklmnopqrstuvwxyz123456"}}"#;
        let mut ev = EventRecord {
            event_uid: "evt_1".into(),
            session_uid: "ses_1".into(),
            seq_num: 1,
            parent_event_uid: None,
            event_kind: EventKind::ToolResult,
            role: Some("tool".into()),
            model: None,
            occurred_at: Utc::now(),
            text_body: "ok".into(),
            tool_call: None,
            usage: None,
            files_touched: vec![],
            redaction_count: 0,
            raw_verbatim_json: raw.into(),
            duration_ms: None,
            ttft_ms: None,
            cost_usd: None,
            cost_estimated: None,
            span_kind: None,
        };
        let (counts, _) = r.scrub_event(&mut ev, true).unwrap();
        assert!(!ev.raw_verbatim_json.contains("BEGIN PRIVATE KEY"));
        assert!(
            !ev.raw_verbatim_json
                .contains("abcdefghijklmnopqrstuvwxyz123456")
        );
        assert!(counts.get("pem_private_key").copied().unwrap_or(0) >= 1);
        assert!(counts.get("jwk_private_d").copied().unwrap_or(0) >= 1);
    }

    #[test]
    fn credit_card_validator_ignores_unix_epoch_timestamps_and_scrubs_real_iin_cards() {
        let r = test_redactor();
        let ts_json = r#"{"createdAt":1766000001000,"timeUnixNano":"1766000000000000000"}"#;
        let res_ts = r.scrub_text(ts_json, false);
        assert_eq!(res_ts.text, ts_json);
        assert!(!res_ts.counts.contains_key("credit_card"));

        let card_num = ["4111", "1111", "1111", "1111"].join("-");
        let res_card = r.scrub_text(&format!("card {card_num}"), false);
        assert!(!res_card.text.contains(&card_num));
        assert_eq!(res_card.counts.get("credit_card"), Some(&1));
    }

    #[test]
    fn a_rule_means_what_it_means_in_a_gitignore() {
        let inside = ["secret", "secret/deep", "clients/acme", "clients/acme/api"];
        let beside = ["", "open", "secrets", "clients", "clients/other"];
        for rule in [
            "secret",
            "secret/",
            "/secret",
            "/secret/",
            "./secret",
            "./secret/",
            "**/secret",
            "**/secret/",
            "secret/*",
            "secret/**",
            "/secret/**",
            "SECRET/",
            "secre[t]",
            "secre?",
            "\\secret",
            ".\\secret\\",
            "secret/ # why",
            "secret # why",
            "secret\t# why",
            " secret ",
            "secret//",
            "!open\nsecret",
            "# [x\n\nsecret\r",
        ] {
            let rules = format!("\u{feff}{rule}\nclients/acme\n");
            let rules = TraceIgnore::from_lines(&rules).unwrap();
            for path in inside {
                assert!(rules.is_ignored(path), "{rule:?} must leave out {path:?}");
            }
            for path in beside {
                assert!(!rules.is_ignored(path), "{rule:?} must not touch {path:?}");
            }
        }
        let is_ignored = |rule: &str, path: &str| {
            let rules = TraceIgnore::from_lines(rule).unwrap();
            rules.is_ignored(path)
        };
        for all in [
            "*",
            "/*",
            "**",
            "/**",
            "./",
            ".",
            "/",
            "*/",
            "*.*",
            "*\n!open/",
            "* # why",
        ] {
            for path in ["", "open", "open/deep"] {
                assert!(is_ignored(all, path), "{all:?} must leave out {path:?}");
            }
        }
        for (rule, path, wanted) in [
            ("secret", "a/b/secret/c", true),
            ("/secret", "a/secret", false),
            ("clients/acme", "old/clients/acme", true),
            ("/clients/acme", "old/clients/acme", false),
            ("clients/*", "clients", true),
            ("clients/*/keys", "clients/acme/keys/x", true),
            ("clients/*/keys", "clients/a/b/keys", false),
            ("a/**/keys", "a/b/c/keys", true),
            (".*", "open", false),
            (".*", ".config/x", true),
            ("*.env", "open", false),
            ("a #b", "a #b/c", true),
            ("a #b", "a/c", true),
            ("a#b", "a", false),
            ("\\#a", "#a", true),
            ("\\!a", "!a", true),
            ("My Project/", "My Project/x", true),
            ("*.jsonl", "/home/me/logs/a.jsonl", true),
            ("/home/me/logs", "/home/me/logs/a.jsonl", true),
        ] {
            assert_eq!(is_ignored(rule, path), wanted, "{rule:?} and {path:?}");
        }
        for unclear in ["[x", "../secret", "a/../b", "secret\n[x"] {
            assert!(TraceIgnore::from_lines(unclear).is_err(), "{unclear:?}");
        }
        assert!(!is_ignored("# only a comment\n\n", "secret"));
    }

    #[test]
    fn deterministic_property_fuzz_1000_hostile_inputs_never_leak_or_panic() {
        let r = test_redactor();
        let weird_chunks = [
            "İ",
            "\u{202e}",
            "\u{200b}",
            "🔥",
            "ß",
            "\"escaped\\nquote\"",
            "1766000001234",
            "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b",
            "SELECT * FROM sessions;",
            "",
        ];
        let mut seed = 0x51a7_cafe_u64;
        for i in 0..1000u64 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let idx_a = usize::try_from(seed % (weird_chunks.len() as u64)).unwrap_or(0);
            let idx_b = usize::try_from((seed >> 16) % (weird_chunks.len() as u64)).unwrap_or(0);
            let a = weird_chunks[idx_a];
            let b = weird_chunks[idx_b];
            let fake_key = format!("sk-ant-api03-prop{i:04}{}", "x".repeat(16));
            let epoch_ms = 1_766_000_000_000u64 + i * 137;
            let input = format!("{a} {epoch_ms} {fake_key} {b}");
            let res = r.scrub_text(&input, false);
            assert!(
                !res.text.contains(&fake_key),
                "secret leaked on iteration {i}: {}",
                res.text
            );
            assert!(
                res.text.contains(&epoch_ms.to_string()),
                "epoch timestamp falsely scrubbed on iteration {i}: {}",
                res.text
            );
            assert!(res.text.contains("REDACTED:anthropic_key"));
        }
    }
}
