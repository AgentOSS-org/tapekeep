use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use argon2::{Algorithm, Argon2, Params, Version};
use base64::Engine as _;
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tapekeep_schema::account::{MIN_PASSWORD_BYTES, is_valid_handle};
use tapekeep_schema::new_ulid;
use thiserror::Error;
use tokio::sync::Semaphore;
use zeroize::Zeroize;

type HmacSha256 = Hmac<Sha256>;

pub const SESSION_COOKIE_NAME: &str = "tk_sess";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Principal {
    #[serde(default = "default_workspace_id")]
    pub workspace_id: String,
    pub actor_type: String,
    pub actor_id: String,
    pub actor_handle: String,
    pub role: OperatorRole,
    pub team_ids: Vec<String>,
    pub token_id: Option<String>,
    pub token_scope: Option<TokenScope>,
    pub allowed_repos: Option<Vec<String>>,
}

fn default_workspace_id() -> String {
    tapekeep_schema::DEFAULT_WORKSPACE_ID.to_string()
}

#[derive(Debug, Error)]
pub enum AuthError {
    #[error("invalid handle '{0}': must match [a-z0-9._-]{{2,32}}")]
    InvalidHandle(String),
    #[error("password must be at least 10 characters")]
    WeakPassword,
    #[error("password hashing failed: {0}")]
    HashFailed(String),
    #[error("rate limited; retry after {retry_after_secs}s")]
    RateLimited {
        retry_after_secs: u64,
        is_first_refusal: bool,
    },
    #[error("invalid or forged MCP session binding")]
    InvalidMcpSession,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperatorRole {
    Owner,
    Admin,
    Member,
    Auditor,
}

impl OperatorRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Admin => "admin",
            Self::Member => "member",
            Self::Auditor => "auditor",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "owner" => Some(Self::Owner),
            "admin" => Some(Self::Admin),
            "member" => Some(Self::Member),
            "auditor" => Some(Self::Auditor),
            _ => None,
        }
    }

    pub fn can_manage_box(&self) -> bool {
        matches!(self, Self::Owner | Self::Admin)
    }

    pub fn can_audit_private(&self) -> bool {
        matches!(self, Self::Owner | Self::Auditor)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenScope {
    Ingest,
    Read,
    McpRead,
    Export,
    Admin,
}

impl TokenScope {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ingest => "ingest",
            Self::Read => "read",
            Self::McpRead => "mcp_read",
            Self::Export => "export",
            Self::Admin => "admin",
        }
    }

    pub fn prefix(&self) -> &'static str {
        match self {
            Self::Ingest => "tk_ing_",
            Self::Read => "tk_rd_",
            Self::McpRead => "tk_mcp_",
            Self::Export => "tk_exp_",
            Self::Admin => "tk_adm_",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s {
            "ingest" => Some(Self::Ingest),
            "read" => Some(Self::Read),
            "mcp_read" => Some(Self::McpRead),
            "export" => Some(Self::Export),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }

    // why: each of the three can get every session, over MCP or as an export, so limiting them would protect nothing
    pub fn allows_read(&self) -> bool {
        matches!(
            self,
            Self::Read | Self::McpRead | Self::Export | Self::Admin
        )
    }
}

pub fn validate_handle(handle: &str) -> Result<String, AuthError> {
    let norm = handle.trim().to_ascii_lowercase();
    if !is_valid_handle(&norm) {
        return Err(AuthError::InvalidHandle(handle.to_string()));
    }
    Ok(norm)
}

#[derive(Debug, Clone, Copy)]
pub struct HashParams {
    pub m_cost_kib: u32,
    pub t_cost: u32,
    pub p_cost: u32,
}

impl Default for HashParams {
    fn default() -> Self {
        Self {
            m_cost_kib: 65_536,
            t_cost: 3,
            p_cost: 1,
        }
    }
}

impl HashParams {
    pub fn fast_for_tests() -> Self {
        Self {
            m_cost_kib: 4096,
            t_cost: 1,
            p_cost: 1,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PasswordHasher {
    params: HashParams,
    slots: Arc<Semaphore>,
}

impl PasswordHasher {
    pub fn new(params: HashParams, max_concurrent: usize) -> Self {
        Self {
            params,
            slots: Arc::new(Semaphore::new(max_concurrent.max(1))),
        }
    }

    pub fn default_production() -> Self {
        Self::new(HashParams::default(), 4)
    }

    pub async fn hash_password(&self, password: String) -> Result<String, AuthError> {
        if password.len() < MIN_PASSWORD_BYTES {
            return Err(AuthError::WeakPassword);
        }
        let _permit = Arc::clone(&self.slots)
            .acquire_owned()
            .await
            .map_err(|e| AuthError::HashFailed(e.to_string()))?;
        let params = self.params;
        tokio::task::spawn_blocking(move || hash_password_sync(password, params))
            .await
            .map_err(|e| AuthError::HashFailed(e.to_string()))?
    }

    pub async fn verify_password(&self, password: String, phc: String) -> Result<bool, AuthError> {
        let _permit = Arc::clone(&self.slots)
            .acquire_owned()
            .await
            .map_err(|e| AuthError::HashFailed(e.to_string()))?;
        tokio::task::spawn_blocking(move || verify_password_sync(password, &phc))
            .await
            .map_err(|e| AuthError::HashFailed(e.to_string()))?
    }

    // why: without the same work for an unknown name, a quick answer tells which names exist
    pub async fn verify_for_nobody(&self, password: String) {
        let _ = self.verify_password(password, self.made_up_hash()).await;
    }

    fn made_up_hash(&self) -> String {
        let HashParams {
            m_cost_kib,
            t_cost,
            p_cost,
        } = self.params;
        let (salt, hash) = ("A".repeat(22), "A".repeat(43));
        format!("$argon2id$v=19$m={m_cost_kib},t={t_cost},p={p_cost}${salt}${hash}")
    }
}

pub fn hash_password_sync(mut password: String, hp: HashParams) -> Result<String, AuthError> {
    if password.len() < MIN_PASSWORD_BYTES {
        password.zeroize();
        return Err(AuthError::WeakPassword);
    }
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).map_err(|e| AuthError::HashFailed(e.to_string()))?;
    let params = Params::new(hp.m_cost_kib, hp.t_cost, hp.p_cost, Some(32))
        .map_err(|e| AuthError::HashFailed(e.to_string()))?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut out = [0u8; 32];
    let res = argon2.hash_password_into(password.as_bytes(), &salt, &mut out);
    password.zeroize();
    res.map_err(|e| AuthError::HashFailed(e.to_string()))?;

    let salt_b64 = base64::engine::general_purpose::STANDARD_NO_PAD.encode(salt);
    let hash_b64 = base64::engine::general_purpose::STANDARD_NO_PAD.encode(out);
    out.zeroize();
    Ok(format!(
        "$argon2id$v=19$m={},t={},p={}${salt_b64}${hash_b64}",
        hp.m_cost_kib, hp.t_cost, hp.p_cost
    ))
}

pub fn verify_password_sync(mut password: String, phc: &str) -> Result<bool, AuthError> {
    let parts: Vec<&str> = phc.split('$').collect();
    if parts.len() != 6 || parts[1] != "argon2id" || parts[2] != "v=19" {
        password.zeroize();
        return Ok(false);
    }
    let (mut m, mut t, mut p) = (0u32, 0u32, 0u32);
    for kv in parts[3].split(',') {
        if let Some(v) = kv.strip_prefix("m=") {
            m = v.parse().unwrap_or(0);
        } else if let Some(v) = kv.strip_prefix("t=") {
            t = v.parse().unwrap_or(0);
        } else if let Some(v) = kv.strip_prefix("p=") {
            p = v.parse().unwrap_or(0);
        }
    }
    let Ok(salt) = base64::engine::general_purpose::STANDARD_NO_PAD.decode(parts[4]) else {
        password.zeroize();
        return Ok(false);
    };
    let Ok(expected) = base64::engine::general_purpose::STANDARD_NO_PAD.decode(parts[5]) else {
        password.zeroize();
        return Ok(false);
    };
    if expected.len() != 32 {
        password.zeroize();
        return Ok(false);
    }
    let Ok(params) = Params::new(m, t, p, Some(32)) else {
        password.zeroize();
        return Ok(false);
    };
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut actual = [0u8; 32];
    let res = argon2.hash_password_into(password.as_bytes(), &salt, &mut actual);
    password.zeroize();
    if res.is_err() {
        return Ok(false);
    }
    let matched = bool::from(actual.ct_eq(&expected));
    actual.zeroize();
    Ok(matched)
}

#[derive(Debug, Clone)]
pub struct MintedToken {
    pub token_id: String,
    pub plaintext: String,
    pub prefix: String,
    pub token_hash: Vec<u8>,
}

pub fn mint_scoped_token(scope: TokenScope) -> MintedToken {
    let token_id = new_ulid();
    let mut rand_bytes = [0u8; 24];
    if let Err(err) = getrandom::fill(&mut rand_bytes) {
        panic!("OS CSPRNG unavailable: {err}");
    }
    let secret = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(rand_bytes);
    let plaintext = format!("{}{}_{}", scope.prefix(), &token_id[..10], secret);
    let prefix = plaintext.chars().take(18).collect();
    let token_hash = hash_opaque_secret(&plaintext);
    MintedToken {
        token_id,
        plaintext,
        prefix,
        token_hash,
    }
}

pub fn mint_session_cookie_token() -> (String, Vec<u8>) {
    let mut rand_bytes = [0u8; 32];
    if let Err(err) = getrandom::fill(&mut rand_bytes) {
        panic!("OS CSPRNG unavailable: {err}");
    }
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(rand_bytes);
    let hash = hash_opaque_secret(&raw);
    (raw, hash)
}

pub fn hash_opaque_secret(secret: &str) -> Vec<u8> {
    let mut h = Sha256::new();
    h.update(secret.as_bytes());
    h.finalize().to_vec()
}

pub fn build_session_cookie_header(raw_token: &str, secure: bool, max_age_secs: i64) -> String {
    let sec = if secure { "; Secure" } else { "" };
    format!(
        "{SESSION_COOKIE_NAME}={raw_token}; HttpOnly; SameSite=Lax; Path=/; Max-Age={max_age_secs}{sec}"
    )
}

pub fn build_clear_session_cookie_header(secure: bool) -> String {
    let sec = if secure { "; Secure" } else { "" };
    format!("{SESSION_COOKIE_NAME}=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0{sec}")
}

#[derive(Clone)]
pub struct McpSessionSigner {
    secret: [u8; 32],
}

impl std::fmt::Debug for McpSessionSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpSessionSigner").finish_non_exhaustive()
    }
}

impl Drop for McpSessionSigner {
    fn drop(&mut self) {
        self.secret.zeroize();
    }
}

impl McpSessionSigner {
    pub fn random() -> Self {
        let mut secret = [0u8; 32];
        if let Err(err) = getrandom::fill(&mut secret) {
            panic!("OS CSPRNG unavailable: {err}");
        }
        Self { secret }
    }

    pub fn from_key(secret: [u8; 32]) -> Self {
        Self { secret }
    }

    pub fn mint_for_token(&self, token_id: &str) -> String {
        let sid = new_ulid();
        let mac = self.compute_mac(&sid, token_id);
        format!("{sid}.{}", hex::encode(&mac[..16]))
    }

    pub fn verify_for_token(&self, session_header: &str, token_id: &str) -> Result<(), AuthError> {
        let Some((sid, sig_hex)) = session_header.split_once('.') else {
            return Err(AuthError::InvalidMcpSession);
        };
        if sid.len() != 26 || sig_hex.len() != 32 {
            return Err(AuthError::InvalidMcpSession);
        }
        let Ok(sig_bytes) = hex::decode(sig_hex) else {
            return Err(AuthError::InvalidMcpSession);
        };
        let expected = self.compute_mac(sid, token_id);
        if bool::from(expected[..16].ct_eq(&sig_bytes)) {
            Ok(())
        } else {
            Err(AuthError::InvalidMcpSession)
        }
    }

    fn compute_mac(&self, sid: &str, token_id: &str) -> [u8; 32] {
        let mut mac = HmacSha256::new_from_slice(&self.secret)
            .unwrap_or_else(|err| panic!("HMAC key invalid: {err}"));
        mac.update(b"tk-mcp-sess-v1\0");
        mac.update(sid.as_bytes());
        mac.update(b"\0");
        mac.update(token_id.as_bytes());
        mac.finalize().into_bytes().into()
    }
}

#[derive(Clone, Debug)]
pub struct AuthRateLimiter {
    inner: Arc<Mutex<RateLimiterState>>,
    window: Duration,
    max_attempts: usize,
    base_lockout: Duration,
}

#[derive(Default, Debug)]
struct RateLimiterState {
    ip_hits: HashMap<String, IpTracker>,
    handle_failures: HashMap<String, FailureTracker>,
    signed_in_from: HashMap<String, HashMap<String, Instant>>,
    refused_tokens: HashMap<String, Instant>,
    cleaned_at: Option<Instant>,
}

#[derive(Default, Debug)]
struct IpTracker {
    hits: VecDeque<Instant>,
    refusals: Refusals,
}

#[derive(Debug)]
struct FailureTracker {
    consecutive_failures: u32,
    locked_until: Option<Instant>,
    last_try: Instant,
    refusals: Refusals,
    tried_against: Option<Vec<u8>>,
}

// why: the audit log gets one line for each lock, or a flood of refused tries could fill the disk
#[derive(Default, Debug)]
struct Refusals {
    is_reported: bool,
}

impl Refusals {
    fn refuse(&mut self, wait: Duration) -> AuthError {
        AuthError::RateLimited {
            retry_after_secs: wait.as_secs().max(1),
            is_first_refusal: !std::mem::replace(&mut self.is_reported, true),
        }
    }
}

const CLEAN_EVERY: Duration = Duration::from_secs(60);
const MAX_TRACKED_HANDLES: usize = 100_000;
const KNOWN_ADDRESS_FOR: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const MAX_KNOWN_ADDRESSES: usize = 16;
const REPORT_TOKEN_EVERY: Duration = Duration::from_secs(60);
const MAX_TOKEN_REPORTS: usize = 20;

impl RateLimiterState {
    fn forget_old(&mut self, now: Instant, window: Duration) {
        let is_due = self
            .cleaned_at
            .is_none_or(|at| now.duration_since(at) > CLEAN_EVERY);
        if !is_due {
            return;
        }
        self.cleaned_at = Some(now);
        self.ip_hits.retain(|_, from_ip| {
            from_ip
                .hits
                .back()
                .is_some_and(|&last| now.duration_since(last) <= window)
        });
        // why: forgetting sooner than the longest lock would give more tries than waiting it out
        self.handle_failures
            .retain(|_, t| now.duration_since(t.last_try) <= LONGEST_LOCKOUT);
        self.signed_in_from.retain(|_, addresses| {
            addresses.retain(|_, &mut last| now.duration_since(last) <= KNOWN_ADDRESS_FOR);
            !addresses.is_empty()
        });
    }

    fn is_known_address(&self, bucket: &str, handle: &str) -> bool {
        self.signed_in_from
            .get(handle)
            .is_some_and(|addresses| addresses.contains_key(bucket))
    }

    // why: strangers can lock a name for everybody, so an address its owner signs in from has a count of its own
    fn failures_key(&self, bucket: &str, handle: &str) -> String {
        if self.is_known_address(bucket, handle) {
            // why: no handle contains an @, so this never equals another name
            format!("{handle}@{bucket}")
        } else {
            handle.to_string()
        }
    }

    fn count_failure(&mut self, handle: &str, now: Instant, base_lockout: Duration) {
        if self.handle_failures.len() >= MAX_TRACKED_HANDLES
            && !self.handle_failures.contains_key(handle)
        {
            self.drop_oldest_handles();
        }
        let entry = self
            .handle_failures
            .entry(handle.to_string())
            .or_insert(FailureTracker {
                consecutive_failures: 0,
                locked_until: None,
                last_try: now,
                refusals: Refusals::default(),
                tried_against: None,
            });
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        entry.last_try = now;
        entry.refusals = Refusals::default();
        if let Some(lock_dur) = lock_time(base_lockout, entry.consecutive_failures) {
            entry.locked_until = Some(now + lock_dur);
        }
    }

    // why: names with several failures stay longest, or a flood of made-up names would free a locked account
    fn drop_oldest_handles(&mut self) {
        let mut ages: Vec<_> = self
            .handle_failures
            .values()
            .map(|t| (t.consecutive_failures.min(5), t.last_try))
            .collect();
        let (_, limit, _) = ages.select_nth_unstable(MAX_TRACKED_HANDLES / 10);
        let limit = *limit;
        self.handle_failures
            .retain(|_, t| (t.consecutive_failures.min(5), t.last_try) > limit);
    }
}

// why: a clock cannot count on without end, and adding too long a time to it panics
const LONGEST_LOCKOUT: Duration = Duration::from_secs(24 * 60 * 60);

fn lock_time(base: Duration, failures: u32) -> Option<Duration> {
    let doublings = failures.checked_sub(5)?.min(5);
    Some(base.saturating_mul(1 << doublings).min(LONGEST_LOCKOUT))
}

impl AuthRateLimiter {
    pub fn new(window: Duration, max_attempts: usize, base_lockout: Duration) -> Self {
        Self {
            inner: Arc::new(Mutex::new(RateLimiterState::default())),
            window,
            max_attempts: max_attempts.max(1),
            base_lockout,
        }
    }

    pub fn default_production() -> Self {
        Self::new(Duration::from_secs(60), 10, Duration::from_secs(30))
    }

    // why: a try counts before the slow password check, or many at the same moment all pass before the first one fails
    pub fn start_attempt(&self, ip: &str, handle: Option<&str>) -> Result<(), AuthError> {
        let now = Instant::now();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.forget_old(now, self.window);

        let bucket = rate_limit_key(ip);
        let key = handle.map(|h| guard.failures_key(&bucket, h));
        if let Some(tracker) = key
            .as_ref()
            .and_then(|key| guard.handle_failures.get_mut(key))
            && let Some(until) = tracker.locked_until
            && until > now
        {
            return Err(tracker.refusals.refuse(until - now));
        }

        let from_ip = guard.ip_hits.entry(bucket).or_default();
        while let Some(&front) = from_ip.hits.front() {
            if now.duration_since(front) > self.window {
                from_ip.hits.pop_front();
            } else {
                break;
            }
        }
        if from_ip.hits.len() >= self.max_attempts {
            let oldest = from_ip.hits.front().copied().unwrap_or(now);
            let wait = self.window.saturating_sub(now.duration_since(oldest));
            return Err(from_ip.refusals.refuse(wait));
        }
        from_ip.hits.push_back(now);
        from_ip.refusals = Refusals::default();

        if let Some(key) = key {
            guard.count_failure(&key, now, self.base_lockout);
        }
        Ok(())
    }

    // why: a person who just got a new password must not wait for a lock that wrong tries at the old one caused
    pub fn forget_tries_at_old_password(
        &self,
        ip: &str,
        handle: &str,
        password_hash: &str,
    ) -> bool {
        let current = hash_opaque_secret(password_hash);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let key = guard.failures_key(&rate_limit_key(ip), handle);
        let Some(tracker) = guard.handle_failures.get_mut(&key) else {
            return false;
        };
        let is_new = tracker
            .tried_against
            .as_ref()
            .is_some_and(|old| *old != current);
        if is_new {
            tracker.consecutive_failures = 0;
            tracker.locked_until = None;
            tracker.refusals = Refusals::default();
        }
        tracker.tried_against = Some(current);
        is_new
    }

    pub fn record_success(&self, ip: &str, handle: &str) {
        let now = Instant::now();
        let bucket = rate_limit_key(ip);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let key = guard.failures_key(&bucket, handle);
        guard.handle_failures.remove(&key);
        let addresses = guard.signed_in_from.entry(handle.to_string()).or_default();
        addresses.insert(bucket, now);
        if addresses.len() > MAX_KNOWN_ADDRESSES
            && let Some(oldest) = addresses
                .iter()
                .min_by_key(|(_, last)| **last)
                .map(|(address, _)| address.clone())
        {
            addresses.remove(&oldest);
        }
    }

    // why: requests from many addresses could fill the disk too, so the number of addresses is limited as well
    pub fn should_report_token(&self, ip: &str) -> bool {
        self.should_report_token_at(ip, Instant::now())
    }

    fn should_report_token_at(&self, ip: &str, now: Instant) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let reported = &mut guard.refused_tokens;
        reported.retain(|_, &mut at| now.duration_since(at) < REPORT_TOKEN_EVERY);
        let bucket = rate_limit_key(ip);
        if reported.len() >= MAX_TOKEN_REPORTS || reported.contains_key(&bucket) {
            return false;
        }
        reported.insert(bucket, now);
        true
    }
}

// why: an IPv6 user controls a whole /64 block, so counting one address at a time lets them rotate past the limit
fn rate_limit_key(ip: &str) -> String {
    let trimmed = ip.trim();
    let parsed = trimmed
        .parse::<std::net::IpAddr>()
        .or_else(|_| {
            trimmed
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .ok_or(())
                .and_then(|s| s.parse::<std::net::IpAddr>().map_err(|_| ()))
        })
        .ok();
    match parsed.map(|ip| ip.to_canonical()) {
        Some(std::net::IpAddr::V4(v4)) => v4.to_string(),
        Some(std::net::IpAddr::V6(v6)) if v6.is_loopback() => v6.to_string(),
        Some(std::net::IpAddr::V6(v6)) => {
            let masked = std::net::Ipv6Addr::from(u128::from(v6) & !u128::from(u64::MAX));
            format!("{masked}/64")
        }
        None => trimmed.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn argon2id_off_async_hash_and_verify() {
        let hasher = PasswordHasher::new(HashParams::fast_for_tests(), 2);
        let phc = hasher
            .hash_password("correct-horse-battery-staple".into())
            .await
            .unwrap();
        assert!(phc.starts_with("$argon2id$v=19$"));
        let made_up = hasher.made_up_hash();
        let shape = |hash: &str| {
            let (settings, rest) = hash.rsplit_once("$").unwrap();
            let (settings, salt) = settings.rsplit_once("$").unwrap();
            (settings.to_string(), salt.len(), rest.len())
        };
        assert_eq!(shape(&made_up), shape(&phc));
        assert!(
            hasher
                .verify_password("correct-horse-battery-staple".into(), phc.clone())
                .await
                .unwrap()
        );
        assert!(
            !hasher
                .verify_password("wrong-password-attempt".into(), phc)
                .await
                .unwrap()
        );
    }

    #[test]
    fn mcp_session_binding_blocks_cross_token_hijack() {
        let signer = McpSessionSigner::random();
        let sid = signer.mint_for_token("tok_alpha");
        assert!(signer.verify_for_token(&sid, "tok_alpha").is_ok());
        assert!(signer.verify_for_token(&sid, "tok_bravo").is_err());
    }

    fn is_refused(answer: &Result<(), AuthError>) -> bool {
        matches!(answer, Err(AuthError::RateLimited { .. }))
    }

    #[test]
    fn rate_limiter_locks_handle_after_repeated_failures() {
        let rl = AuthRateLimiter::new(Duration::from_secs(60), 20, Duration::from_secs(10));
        for _ in 0..5 {
            rl.start_attempt("192.0.2.5", Some("dev")).unwrap();
        }
        assert!(is_refused(&rl.start_attempt("192.0.2.6", Some("dev"))));
        rl.record_success("192.0.2.5", "dev");
        assert!(rl.start_attempt("192.0.2.6", Some("dev")).is_ok());
    }

    #[test]
    fn strangers_cannot_lock_an_address_the_person_signs_in_from() {
        let rl = AuthRateLimiter::new(Duration::from_secs(60), 50, Duration::from_secs(10));
        let home = "2001:db8:abcd:1::1";
        rl.start_attempt(home, Some("dev")).unwrap();
        rl.record_success(home, "dev");
        for n in 0..5 {
            rl.start_attempt(&format!("192.0.2.{n}"), Some("dev"))
                .unwrap();
        }
        assert!(is_refused(&rl.start_attempt("192.0.2.9", Some("dev"))));
        assert!(rl.start_attempt("2001:db8:abcd:1::2", Some("dev")).is_ok());
        rl.record_success(home, "dev");
        assert!(is_refused(&rl.start_attempt("192.0.2.9", Some("dev"))));

        for _ in 0..5 {
            rl.start_attempt(home, Some("dev")).unwrap();
        }
        assert!(is_refused(&rl.start_attempt(home, Some("dev"))));
        assert!(rl.start_attempt(home, Some("ops")).is_ok());
    }

    #[test]
    fn only_a_changed_password_ends_a_lock() {
        let rl = AuthRateLimiter::new(Duration::from_secs(60), 50, Duration::from_secs(10));
        for known in [false, true] {
            if known {
                rl.record_success("192.0.2.5", "dev");
            }
            for _ in 0..5 {
                rl.start_attempt("192.0.2.5", Some("dev")).unwrap();
                assert!(!rl.forget_tries_at_old_password("192.0.2.5", "dev", "old"));
            }
            assert!(is_refused(&rl.start_attempt("192.0.2.5", Some("dev"))));
            assert!(!rl.forget_tries_at_old_password("192.0.2.5", "dev", "old"));
            assert!(is_refused(&rl.start_attempt("192.0.2.5", Some("dev"))));
            assert!(rl.forget_tries_at_old_password("192.0.2.5", "dev", "new"));
            assert!(rl.start_attempt("192.0.2.5", Some("dev")).is_ok());
            assert!(!rl.forget_tries_at_old_password("192.0.2.5", "dev", "new"));
        }
    }

    #[test]
    fn known_addresses_are_few_and_forgotten_after_a_month() {
        let rl = AuthRateLimiter::default_production();
        for n in 0..=MAX_KNOWN_ADDRESSES {
            rl.record_success(&format!("192.0.2.{n}"), "dev");
        }
        let mut state = rl.inner.lock().unwrap();
        assert_eq!(state.signed_in_from["dev"].len(), MAX_KNOWN_ADDRESSES);
        assert!(!state.is_known_address("192.0.2.0", "dev"));
        state.forget_old(Instant::now() + KNOWN_ADDRESS_FOR * 2, rl.window);
        assert!(state.signed_in_from.is_empty());
    }

    #[test]
    fn a_refused_token_is_reported_once_a_minute_for_each_address() {
        let rl = AuthRateLimiter::default_production();
        let now = Instant::now();
        assert!(rl.should_report_token_at("2001:db8::1", now));
        assert!(!rl.should_report_token_at("2001:db8::2", now));
        let reported = (0..500)
            .filter(|n| rl.should_report_token_at(&format!("10.0.{}.{}", n / 250, n % 250), now))
            .count();
        assert_eq!(reported, MAX_TOKEN_REPORTS - 1);
        assert!(rl.should_report_token_at("2001:db8::1", now + REPORT_TOKEN_EVERY));
    }

    #[test]
    fn tries_at_the_same_moment_cannot_pass_the_lock() {
        let rl = AuthRateLimiter::new(Duration::from_secs(60), 20, Duration::from_secs(10));
        let start = std::sync::Barrier::new(50);
        let let_through = std::thread::scope(|scope| {
            let tries: Vec<_> = (0..50)
                .map(|n| {
                    let (rl, start) = (&rl, &start);
                    scope.spawn(move || {
                        start.wait();
                        rl.start_attempt(&format!("192.0.2.{n}"), Some("dev"))
                            .is_ok()
                    })
                })
                .collect();
            tries
                .into_iter()
                .map(|t| usize::from(t.join().unwrap()))
                .sum::<usize>()
        });
        assert_eq!(let_through, 5);
    }

    #[test]
    fn an_address_is_limited_without_a_name() {
        let rl = AuthRateLimiter::new(Duration::from_secs(60), 3, Duration::from_secs(10));
        for _ in 0..3 {
            rl.start_attempt("192.0.2.5", None).unwrap();
        }
        assert!(is_refused(&rl.start_attempt("192.0.2.5", None)));
        assert!(rl.start_attempt("192.0.2.6", None).is_ok());
    }

    #[test]
    fn only_the_first_refusal_of_a_lock_is_reported() {
        let reported = |answer| match answer {
            Err(AuthError::RateLimited {
                is_first_refusal, ..
            }) => is_first_refusal,
            other => panic!("not refused: {other:?}"),
        };
        let rl = AuthRateLimiter::new(Duration::from_secs(60), 5, Duration::from_secs(10));
        for _ in 0..5 {
            rl.start_attempt("192.0.2.5", Some("dev")).unwrap();
        }
        let by_name = || rl.start_attempt("192.0.2.6", Some("dev"));
        let by_address = || rl.start_attempt("192.0.2.5", Some("ops"));
        assert_eq!([(); 3].map(|()| reported(by_name())), [true, false, false]);
        assert_eq!(
            [(); 3].map(|()| reported(by_address())),
            [true, false, false]
        );
    }

    #[test]
    fn old_tries_are_forgotten() {
        let (window, lock) = (Duration::from_secs(60), Duration::from_secs(30));
        let rl = AuthRateLimiter::new(window, 5, lock);
        rl.start_attempt("192.0.2.5", Some("dev")).unwrap();
        let mut state = rl.inner.lock().unwrap();
        let now = Instant::now();
        state.forget_old(now + CLEAN_EVERY * 2, window);
        assert_eq!((state.ip_hits.len(), state.handle_failures.len()), (0, 1));
        state.forget_old(now + LONGEST_LOCKOUT * 2, window);
        assert_eq!(state.handle_failures.len(), 0);
    }

    #[test]
    fn a_flood_of_made_up_names_is_bounded_and_frees_no_locked_name() {
        let mut state = RateLimiterState::default();
        let (now, lock) = (Instant::now(), Duration::from_secs(30));
        for _ in 0..5 {
            state.count_failure("dev", now, lock);
        }
        for n in 0..MAX_TRACKED_HANDLES * 2 {
            let later = now + Duration::from_millis(1 + n as u64);
            state.count_failure(&format!("made-up-{n}"), later, lock);
        }
        assert!(state.handle_failures.len() <= MAX_TRACKED_HANDLES);
        assert!(state.handle_failures["dev"].locked_until.is_some());
    }

    #[test]
    fn lock_time_doubles_from_the_fifth_failure_and_then_stays() {
        let base = Duration::from_secs(30);
        let seconds = |failures| lock_time(base, failures).map(|t| t.as_secs());
        let first_eleven: Vec<_> = (1..=11).map(seconds).collect();
        let [none, five, six, seven, eight, nine, ten] = [
            None,
            Some(30),
            Some(60),
            Some(120),
            Some(240),
            Some(480),
            Some(960),
        ];
        assert_eq!(
            first_eleven,
            [
                none, none, none, none, five, six, seven, eight, nine, ten, ten
            ]
        );
        assert_eq!(seconds(0), None);
        assert_eq!(seconds(u32::MAX), Some(960));
    }

    #[test]
    fn a_huge_lock_time_is_cut_to_a_day_instead_of_a_panic() {
        for failures in [5, 10, u32::MAX] {
            assert_eq!(lock_time(Duration::MAX, failures), Some(LONGEST_LOCKOUT));
        }
        let rl = AuthRateLimiter::new(Duration::from_secs(60), 20, Duration::MAX);
        for _ in 0..5 {
            rl.start_attempt("192.0.2.5", Some("dev")).unwrap();
        }
        assert!(is_refused(&rl.start_attempt("192.0.2.5", Some("dev"))));
    }

    #[test]
    fn malformed_session_headers_are_refused() {
        let signer = McpSessionSigner::from_key([7; 32]);
        let valid = signer.mint_for_token("tok_alpha");
        assert!(signer.verify_for_token(&valid, "tok_alpha").is_ok());
        let (sid, sig) = valid.split_once('.').unwrap();
        let table = [
            ("nothing", String::new()),
            ("only a dot", ".".into()),
            ("no dot", format!("{sid}{sig}")),
            ("no session", format!(".{sig}")),
            ("no signature", format!("{sid}.")),
            ("session too short", format!("{}.{sig}", &sid[1..])),
            ("session too long", format!("{sid}0.{sig}")),
            ("signature too short", format!("{sid}.{}", &sig[1..])),
            ("signature too long", format!("{sid}.{sig}0")),
            ("signature one byte too long", format!("{sid}.{sig}00")),
            ("two dots in a row", format!("{sid}..{}", &sig[1..])),
            (
                "dot in the session",
                format!("{}.{}.{sig}", &sid[..13], &sid[14..]),
            ),
            (
                "dot in the signature",
                format!("{sid}.{}.{}", &sig[..16], &sig[17..]),
            ),
            ("signature not hex", format!("{sid}.{}", "g".repeat(32))),
            (
                "32 bytes in 16 letters",
                format!("{sid}.{}", "é".repeat(16)),
            ),
            (
                "26 bytes in 13 letters",
                format!("{}.{sig}", "é".repeat(13)),
            ),
            (
                "zero bytes",
                format!("{}.{}", "\0".repeat(26), "\0".repeat(32)),
            ),
            ("space before", format!(" {valid}")),
            ("line end after", format!("{valid}\n")),
            ("another signature", format!("{sid}.{}", "0".repeat(32))),
            (
                "very long",
                format!("{}.{}", "0".repeat(1 << 20), "0".repeat(1 << 20)),
            ),
        ];
        for (what, header) in &table {
            let answer = signer.verify_for_token(header, "tok_alpha");
            assert!(
                matches!(answer, Err(AuthError::InvalidMcpSession)),
                "{what}"
            );
        }
        for cut in 0..valid.len() {
            let start = signer.verify_for_token(&valid[..cut], "tok_alpha");
            assert!(start.is_err(), "only the first {cut} bytes");
            let end = signer.verify_for_token(&valid[cut + 1..], "tok_alpha");
            assert!(end.is_err(), "without the first {} bytes", cut + 1);
        }
    }

    #[test]
    fn ipv6_tries_are_counted_per_64_block() {
        let rl = AuthRateLimiter::new(Duration::from_secs(60), 3, Duration::from_secs(10));
        rl.start_attempt("2001:db8:abcd:1::1", None).unwrap();
        rl.start_attempt("2001:db8:abcd:1:1111:2222:3333:4444", None)
            .unwrap();
        rl.start_attempt("[2001:db8:abcd:1::ffff]", None).unwrap();
        assert!(is_refused(&rl.start_attempt("2001:db8:abcd:1::9999", None)));
        assert!(rl.start_attempt("2001:db8:abcd:2::1", None).is_ok());

        for _ in 0..2 {
            rl.start_attempt("::ffff:192.0.2.5", None).unwrap();
        }
        rl.start_attempt("192.0.2.5", None).unwrap();
        assert!(is_refused(&rl.start_attempt("192.0.2.5", None)));
        assert!(rl.start_attempt("192.0.2.6", None).is_ok());
    }
}
