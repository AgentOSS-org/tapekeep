use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use argon2::{Algorithm, Argon2, Params, Version};
use base64::Engine as _;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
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
    RateLimited { retry_after_secs: u64 },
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

    pub fn allows_read(&self) -> bool {
        matches!(
            self,
            Self::Read | Self::McpRead | Self::Export | Self::Admin
        )
    }
}

pub fn validate_handle(handle: &str) -> Result<String, AuthError> {
    let norm = handle.trim().to_ascii_lowercase();
    if norm.len() < 2
        || norm.len() > 32
        || !norm.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
    {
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
        if password.len() < 10 {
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
    if password.len() < 10 {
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
    ip_hits: HashMap<String, VecDeque<Instant>>,
    handle_failures: HashMap<String, FailureTracker>,
}

#[derive(Debug)]
struct FailureTracker {
    consecutive_failures: u32,
    locked_until: Option<Instant>,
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

    pub fn check_allowed(&self, ip: &str, handle: &str) -> Result<(), AuthError> {
        let now = Instant::now();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());

        if let Some(tracker) = guard.handle_failures.get(handle)
            && let Some(until) = tracker.locked_until
            && until > now
        {
            return Err(AuthError::RateLimited {
                retry_after_secs: (until - now).as_secs().max(1),
            });
        }

        let hits = guard.ip_hits.entry(ip.to_string()).or_default();
        while let Some(&front) = hits.front() {
            if now.duration_since(front) > self.window {
                hits.pop_front();
            } else {
                break;
            }
        }
        if hits.len() >= self.max_attempts {
            let oldest = hits.front().copied().unwrap_or(now);
            let wait = self.window.saturating_sub(now.duration_since(oldest));
            return Err(AuthError::RateLimited {
                retry_after_secs: wait.as_secs().max(1),
            });
        }
        hits.push_back(now);
        Ok(())
    }

    pub fn record_failure(&self, handle: &str) {
        let now = Instant::now();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard
            .handle_failures
            .entry(handle.to_string())
            .or_insert(FailureTracker {
                consecutive_failures: 0,
                locked_until: None,
            });
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        if entry.consecutive_failures >= 5 {
            let shift = (entry.consecutive_failures - 5).min(5);
            let lock_dur = self.base_lockout.saturating_mul(1u32 << shift);
            entry.locked_until = Some(now + lock_dur);
        }
    }

    pub fn record_success(&self, handle: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.handle_failures.remove(handle);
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

    #[test]
    fn rate_limiter_locks_handle_after_repeated_failures() {
        let rl = AuthRateLimiter::new(Duration::from_secs(60), 20, Duration::from_secs(10));
        for _ in 0..5 {
            rl.check_allowed("192.0.2.5", "dev").unwrap();
            rl.record_failure("dev");
        }
        let err = rl.check_allowed("192.0.2.6", "dev").unwrap_err();
        assert!(matches!(err, AuthError::RateLimited { .. }));
        rl.record_success("dev");
        assert!(rl.check_allowed("192.0.2.6", "dev").is_ok());
    }
}
