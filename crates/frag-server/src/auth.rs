//! Authentication primitives: Argon2id password hashing, SHA-256 token hashing,
//! HttpOnly session cookies, and login rate limiting.

use anyhow::{Result, anyhow};
use argon2::password_hash::rand_core::{OsRng, RngCore};
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use axum::http::HeaderMap;
use axum::http::header::{AUTHORIZATION, COOKIE};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;

pub const SESSION_COOKIE_NAME: &str = "frag_session";
pub const SESSION_TTL_SECS: u64 = 86_400; // 24 hours
pub const DEFAULT_RATE_LIMIT_MAX_FAILURES: usize = 5;
pub const DEFAULT_RATE_LIMIT_WINDOW_SECS: u64 = 60;

fn argon2_instance() -> Argon2<'static> {
    // OWASP Argon2id baseline: 19 MiB memory, 2 iterations, 1 lane.
    let params = Params::new(19_456, 2, 1, None).expect("valid Argon2id params");
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
}

/// Precomputed dummy hash used to equalize timing when a login username does not exist.
fn dummy_password_hash() -> &'static str {
    static DUMMY: OnceLock<String> = OnceLock::new();
    DUMMY.get_or_init(|| {
        hash_password("frag-server-dummy-timing-guard").expect("dummy argon2 hash")
    })
}

/// Hashes a plaintext password using Argon2id with a fresh cryptographic salt.
pub fn hash_password(password: &str) -> Result<String> {
    let salt = SaltString::generate(&mut OsRng);
    let hash = argon2_instance()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| anyhow!("password hashing failed: {e}"))?;
    Ok(hash.to_string())
}

/// Verifies a plaintext password against a stored PHC Argon2id hash.
pub fn verify_password(password: &str, stored_hash: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(stored_hash) else {
        return false;
    };
    argon2_instance()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

/// Runs a dummy Argon2id check when a username is not found so login timing is consistent.
pub fn verify_dummy_password(password: &str) {
    let _ = verify_password(password, dummy_password_hash());
}

/// Returns the lowercase hex SHA-256 digest of `input`.
pub fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

/// Constant-time equality comparison for secrets, hashes, and lock tokens.
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    bool::from(ab.ct_eq(bb))
}

fn random_hex(num_bytes: usize) -> String {
    let mut buf = vec![0u8; num_bytes];
    OsRng.fill_bytes(&mut buf);
    hex::encode(buf)
}

/// Generates a new workspace Bearer token (`frag_ws_<48 hex chars>`), safe display prefix,
/// and its SHA-256 hash. Only the hash and prefix are persisted.
pub fn generate_workspace_token() -> (String, String, String) {
    let raw = format!("frag_ws_{}", random_hex(24));
    let prefix = raw[..12].to_string();
    let hash = sha256_hex(&raw);
    (raw, prefix, hash)
}

/// Generates a new web session cookie value and its SHA-256 hash.
pub fn generate_session_token() -> (String, String) {
    let raw = random_hex(32);
    let hash = sha256_hex(&raw);
    (raw, hash)
}

/// Generates an opaque single-editor session lock token.
pub fn generate_lock_token() -> String {
    random_hex(24)
}

/// Formats an `HttpOnly; SameSite=Strict` session cookie header value.
pub fn build_session_cookie(raw_token: &str, max_age_secs: u64, secure: bool) -> String {
    let mut cookie = format!(
        "{SESSION_COOKIE_NAME}={raw_token}; HttpOnly; SameSite=Strict; Path=/; Max-Age={max_age_secs}"
    );
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

/// Formats a `Set-Cookie` header value that immediately expires the session cookie.
pub fn build_clear_session_cookie(secure: bool) -> String {
    let mut cookie =
        format!("{SESSION_COOKIE_NAME}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0");
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

/// Extracts a named cookie value from incoming request `Cookie` headers.
pub fn extract_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    for val in headers.get_all(COOKIE) {
        let Ok(raw) = val.to_str() else {
            continue;
        };
        for pair in raw.split(';') {
            let pair = pair.trim();
            if let Some((k, v)) = pair.split_once('=')
                && k.trim() == name
            {
                let v = v.trim();
                if !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

/// Extracts a Bearer token from the `Authorization` header.
pub fn extract_bearer(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, token) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

/// Extracts a best-effort client identifier for login rate limiting.
pub fn client_ip_from_headers(headers: &HeaderMap, fallback: Option<&str>) -> String {
    if let Some(forwarded) = headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return forwarded.to_string();
    }
    if let Some(real_ip) = headers
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return real_ip.to_string();
    }
    fallback.unwrap_or("local").to_string()
}

/// Sliding-window login rate limiter keyed by both `(ip, identity)` and `ip`.
#[derive(Debug)]
pub struct LoginRateLimiter {
    max_failures: usize,
    max_ip_failures: usize,
    window: Duration,
    buckets: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl Default for LoginRateLimiter {
    fn default() -> Self {
        Self::new(
            DEFAULT_RATE_LIMIT_MAX_FAILURES,
            Duration::from_secs(DEFAULT_RATE_LIMIT_WINDOW_SECS),
        )
    }
}

impl LoginRateLimiter {
    pub fn new(max_failures: usize, window: Duration) -> Self {
        let max_failures = max_failures.max(1);
        Self {
            max_failures,
            max_ip_failures: max_failures.saturating_mul(4).max(max_failures),
            window,
            buckets: Mutex::new(HashMap::new()),
        }
    }

    fn key_pair(ip: &str, identity: &str) -> String {
        format!("pair:{ip}:{}", identity.trim().to_ascii_lowercase())
    }

    fn key_ip(ip: &str) -> String {
        format!("ip:{ip}")
    }

    fn prune(queue: &mut VecDeque<Instant>, now: Instant, window: Duration) {
        while let Some(&ts) = queue.front() {
            if now.saturating_duration_since(ts) >= window {
                queue.pop_front();
            } else {
                break;
            }
        }
    }

    /// Returns `Err(retry_after_secs)` if the caller has exceeded the failure budget.
    pub fn check(&self, ip: &str, identity: &str) -> Result<(), u64> {
        let now = Instant::now();
        let mut guard = self.buckets.lock().expect("rate limiter mutex poisoned");
        let pair_key = Self::key_pair(ip, identity);
        let ip_key = Self::key_ip(ip);

        for (key, limit) in [(&pair_key, self.max_failures), (&ip_key, self.max_ip_failures)] {
            if let Some(q) = guard.get_mut(key) {
                Self::prune(q, now, self.window);
                if q.len() >= limit
                    && let Some(&oldest) = q.front()
                {
                    let elapsed = now.saturating_duration_since(oldest);
                    let remaining = self.window.saturating_sub(elapsed).as_secs().max(1);
                    return Err(remaining);
                }
            }
        }
        Ok(())
    }

    /// Records a failed authentication attempt for both `(ip, identity)` and `ip`.
    pub fn record_failure(&self, ip: &str, identity: &str) {
        let now = Instant::now();
        let mut guard = self.buckets.lock().expect("rate limiter mutex poisoned");

        // Bound map growth under credential-stuffing attacks.
        if guard.len() > 10_000 {
            guard.retain(|_, q| {
                Self::prune(q, now, self.window);
                !q.is_empty()
            });
        }

        for key in [Self::key_pair(ip, identity), Self::key_ip(ip)] {
            let q = guard.entry(key).or_default();
            Self::prune(q, now, self.window);
            q.push_back(now);
        }
    }

    /// Clears the `(ip, identity)` failure counter after a successful login.
    pub fn record_success(&self, ip: &str, identity: &str) {
        let mut guard = self.buckets.lock().expect("rate limiter mutex poisoned");
        guard.remove(&Self::key_pair(ip, identity));
    }
}
