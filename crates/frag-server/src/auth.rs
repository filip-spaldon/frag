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
use std::net::{IpAddr, SocketAddr};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;

pub const SESSION_COOKIE_NAME: &str = "frag_session";
pub const SESSION_TTL_SECS: u64 = 86_400; // 24 hours
pub const DEFAULT_RATE_LIMIT_MAX_FAILURES: usize = 5;
pub const DEFAULT_RATE_LIMIT_WINDOW_SECS: u64 = 60;
pub const DEFAULT_MAX_BUCKETS: usize = 10_000;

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

fn parse_ip_token(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let ip = s
        .parse::<IpAddr>()
        .or_else(|_| s.parse::<SocketAddr>().map(|sa| sa.ip()))
        .or_else(|_| {
            s.strip_prefix('[')
                .and_then(|rest| rest.strip_suffix(']'))
                .ok_or(())
                .and_then(|inner| inner.parse::<IpAddr>().map_err(|_| ()))
        })
        .ok()?;
    Some(ip.to_canonical().to_string())
}

/// Extracts the client IP for rate limiting.
///
/// Only reads proxy headers (`X-Forwarded-For` rightmost non-empty valid IP, then `X-Real-IP`)
/// when `trust_proxy` is `true`. Otherwise uses the TCP peer address from `ConnectInfo`, falling
/// back to `"test"` only when `ConnectInfo` is absent (unit tests).
pub fn client_ip_from_request(
    headers: &HeaderMap,
    peer_addr: Option<SocketAddr>,
    trust_proxy: bool,
) -> String {
    if trust_proxy {
        let rightmost_xff = headers
            .get_all("x-forwarded-for")
            .iter()
            .rev()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.rsplit(','))
            .map(str::trim)
            .find(|s| !s.is_empty());
        if let Some(ip) = rightmost_xff.and_then(parse_ip_token) {
            return ip;
        }
        if let Some(ip) = headers
            .get("x-real-ip")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_ip_token)
        {
            return ip;
        }
    }
    peer_addr
        .map(|addr| addr.ip().to_canonical().to_string())
        .unwrap_or_else(|| "test".to_string())
}

/// Sliding-window login rate limiter keyed by `(ip, identity)`, `ip`, and global `identity`,
/// with a strict hard cap on tracked buckets to prevent memory exhaustion.
#[derive(Debug)]
pub struct LoginRateLimiter {
    max_failures: usize,
    max_ip_failures: usize,
    max_identity_failures: usize,
    max_buckets: usize,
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
            max_identity_failures: max_failures.saturating_mul(3).max(max_failures),
            max_buckets: DEFAULT_MAX_BUCKETS,
            window,
            buckets: Mutex::new(HashMap::new()),
        }
    }

    #[cfg(test)]
    pub fn with_max_buckets(mut self, max_buckets: usize) -> Self {
        self.max_buckets = max_buckets.max(1);
        self
    }

    #[cfg(test)]
    pub fn bucket_count(&self) -> usize {
        self.buckets
            .lock()
            .expect("rate limiter mutex poisoned")
            .len()
    }

    fn normalize_identity(identity: &str) -> String {
        identity.trim().to_ascii_lowercase()
    }

    fn key_pair(ip: &str, identity: &str) -> String {
        format!("pair:{ip}:{}", Self::normalize_identity(identity))
    }

    fn key_ip(ip: &str) -> String {
        format!("ip:{ip}")
    }

    fn key_identity(identity: &str) -> String {
        format!("id:{}", Self::normalize_identity(identity))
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

    fn evict_for_insert(
        guard: &mut HashMap<String, VecDeque<Instant>>,
        now: Instant,
        window: Duration,
        max_buckets: usize,
    ) {
        if guard.len() < max_buckets {
            return;
        }
        guard.retain(|_, q| {
            Self::prune(q, now, window);
            !q.is_empty()
        });
        if guard.len() < max_buckets {
            return;
        }
        let overflow = guard.len() - max_buckets + 1;
        let evict_count = (max_buckets / 10).max(overflow).min(guard.len());
        let mut entries: Vec<(Instant, String)> = guard
            .iter()
            .map(|(k, q)| (q.back().copied().unwrap_or(now), k.clone()))
            .collect();
        let pivot = evict_count.saturating_sub(1);
        entries.select_nth_unstable_by_key(pivot, |(ts, _)| *ts);
        for (_, key) in entries.into_iter().take(evict_count) {
            guard.remove(&key);
        }
    }

    /// Returns `Err(retry_after_secs)` if the caller has exceeded the failure budget
    /// on `(ip, identity)`, per-IP, or global per-identity buckets.
    pub fn check(&self, ip: &str, identity: &str) -> Result<(), u64> {
        let now = Instant::now();
        let mut guard = self.buckets.lock().expect("rate limiter mutex poisoned");
        let pair_key = Self::key_pair(ip, identity);
        let ip_key = Self::key_ip(ip);
        let id_key = Self::key_identity(identity);

        for (key, limit) in [
            (&pair_key, self.max_failures),
            (&ip_key, self.max_ip_failures),
            (&id_key, self.max_identity_failures),
        ] {
            let mut empty = false;
            if let Some(q) = guard.get_mut(key) {
                Self::prune(q, now, self.window);
                if q.is_empty() {
                    empty = true;
                } else if q.len() >= limit
                    && let Some(&oldest) = q.front()
                {
                    let elapsed = now.saturating_duration_since(oldest);
                    let remaining = self.window.saturating_sub(elapsed).as_secs().max(1);
                    return Err(remaining);
                }
            }
            if empty {
                guard.remove(key);
            }
        }
        Ok(())
    }

    /// Records a failed authentication attempt for `(ip, identity)`, `ip`, and global `identity`.
    pub fn record_failure(&self, ip: &str, identity: &str) {
        let now = Instant::now();
        let mut guard = self.buckets.lock().expect("rate limiter mutex poisoned");

        for (key, limit) in [
            (Self::key_pair(ip, identity), self.max_failures),
            (Self::key_ip(ip), self.max_ip_failures),
            (Self::key_identity(identity), self.max_identity_failures),
        ] {
            if let Some(q) = guard.get_mut(&key) {
                Self::prune(q, now, self.window);
                if q.len() >= limit {
                    q.pop_front();
                }
                q.push_back(now);
            } else {
                Self::evict_for_insert(&mut guard, now, self.window, self.max_buckets);
                let mut q = VecDeque::with_capacity(1);
                q.push_back(now);
                guard.insert(key, q);
            }
        }
    }

    /// Clears the `(ip, identity)` failure counter after a successful login.
    pub fn record_success(&self, ip: &str, identity: &str) {
        let mut guard = self.buckets.lock().expect("rate limiter mutex poisoned");
        guard.remove(&Self::key_pair(ip, identity));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn client_ip_ignores_proxy_headers_unless_trusted() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("1.2.3.4, 203.0.113.5"),
        );
        headers.insert("x-real-ip", HeaderValue::from_static("198.51.100.7"));
        let peer: SocketAddr = "10.0.0.2:41234".parse().unwrap();

        assert_eq!(
            client_ip_from_request(&headers, Some(peer), false),
            "10.0.0.2"
        );
        assert_eq!(client_ip_from_request(&headers, None, false), "test");
        // Trusted proxy reads rightmost non-empty X-Forwarded-For entry.
        assert_eq!(
            client_ip_from_request(&headers, Some(peer), true),
            "203.0.113.5"
        );

        // Invalid rightmost X-Forwarded-For falls back to X-Real-IP, not spoofed leftmost XFF.
        let mut bad_xff = HeaderMap::new();
        bad_xff.insert(
            "x-forwarded-for",
            HeaderValue::from_static("1.2.3.4, not-an-ip"),
        );
        bad_xff.insert("x-real-ip", HeaderValue::from_static("198.51.100.7"));
        assert_eq!(
            client_ip_from_request(&bad_xff, Some(peer), true),
            "198.51.100.7"
        );
    }

    #[test]
    fn rate_limiter_enforces_global_identity_ip_and_hard_bucket_cap() {
        // Global per-identity bucket blocks distributed brute-force from many distinct IPs.
        let limiter = LoginRateLimiter::new(2, Duration::from_secs(60));
        // max_identity_failures = 2 * 3 = 6
        for i in 0..6 {
            let ip = format!("198.51.100.{i}");
            assert!(limiter.check(&ip, "admin").is_ok());
            limiter.record_failure(&ip, "admin");
        }
        // A brand-new IP trying the same username is blocked globally.
        assert!(limiter.check("203.0.113.99", "admin").is_err());
        // Different username from a clean IP is still allowed.
        assert!(limiter.check("203.0.113.99", "alice").is_ok());

        // Per-IP bucket blocks credential stuffing across distinct usernames.
        let ip_limiter = LoginRateLimiter::new(2, Duration::from_secs(60));
        // max_ip_failures = 2 * 4 = 8
        for i in 0..8 {
            let user = format!("user{i}");
            assert!(ip_limiter.check("10.1.2.3", &user).is_ok());
            ip_limiter.record_failure("10.1.2.3", &user);
        }
        assert!(ip_limiter.check("10.1.2.3", "fresh-user").is_err());

        // Hard bucket cap prevents OOM under high-cardinality spray attacks.
        let capped = LoginRateLimiter::new(5, Duration::from_secs(60)).with_max_buckets(25);
        for i in 0..200 {
            capped.record_failure(&format!("10.0.{}.{}", i / 256, i % 256), &format!("u{i}"));
            assert!(
                capped.bucket_count() <= 25,
                "bucket count {} exceeded cap 25",
                capped.bucket_count()
            );
        }
    }
}
