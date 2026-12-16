//! Standalone usage tracking for frag: live subscription quotas fetched directly from each
//! agent's frag-isolated home (`env/{claude,codex,agy}`) plus local session/token/model stats
//! queried from `frag.db`. Zero external daemon or desktop-plugin dependency.

use crate::cli::home_rel;
use crate::config::{Config, Paths};
use crate::crew::driver::catalog::{lock_claude_query, try_claude_renewal};
use crate::model::{AgentKind, now_ms};
use crate::query_child::QueryChild;
use crate::store::Store;
use chrono::{DateTime, Local, TimeZone, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{HashMap, hash_map::RandomState};
use std::fs;
use std::hash::BuildHasher;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct QuotaWindow {
    pub label: String,
    /// Fraction used, clamped to `0.0..=1.0`.
    pub percent: f64,
    /// Reset timestamp in epoch milliseconds (UTC).
    pub resets_at_ms: Option<i64>,
}

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct DayBucket {
    /// Local calendar date `YYYY-MM-DD`.
    pub date: String,
    pub tokens: i64,
    pub sessions: usize,
}

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct ModelStat {
    pub model: String,
    pub sessions: usize,
    pub tokens: i64,
}

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct LocalStats {
    pub today_tokens: i64,
    pub today_sessions: usize,
    pub week_tokens: i64,
    pub week_sessions: usize,
    pub total_sessions: usize,
    pub total_prompts: usize,
    pub total_tokens: i64,
    pub recent_days: Vec<DayBucket>,
    pub top_models: Vec<ModelStat>,
}

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct LiveQuota {
    pub account: Option<String>,
    pub tier: Option<String>,
    pub source: String,
    pub limits: Vec<QuotaWindow>,
    /// Untouched third-party weekly buckets are visible only in the Crew pane.
    #[serde(skip)]
    pub unused_weekly: Vec<QuotaWindow>,
    pub fetched_at_ms: i64,
    pub status: Option<String>,
    pub reset_credits: Option<i64>,
    /// When the service said to ask again, after a 429.
    #[serde(skip)]
    pub retry_after_secs: Option<i64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct AgentUsage {
    pub agent: AgentKind,
    pub home: String,
    pub live: LiveQuota,
    pub local: LocalStats,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct UsageSnapshot {
    pub agents: Vec<AgentUsage>,
    pub updated_at_ms: i64,
}

pub fn agent_home_display(paths: &Paths, agent: AgentKind) -> String {
    let p = match agent {
        AgentKind::Claude => paths.claude_root(),
        AgentKind::Codex => paths.codex_root(),
        AgentKind::Agy => paths.agy_home(),
    };
    home_rel(paths, &p.to_string_lossy())
}

/// Local stats of an agent from `frag.db`, without its live quota.
pub fn local_usage(paths: &Paths, store: &Store, cfg: &Config, agent: AgentKind) -> AgentUsage {
    let local = store.agent_usage_stats(agent, cfg.agent(agent).chars_per_token, now_ms()).unwrap_or_default();
    AgentUsage { agent, home: agent_home_display(paths, agent), live: LiveQuota::default(), local }
}

/// Fetches the live quotas of the enabled agents (or one agent) in parallel and waits for them;
/// every fetch has its own timeout. The TUI uses `crate::live` instead.
pub fn fetch_snapshot(paths: &Paths, store: &Store, cfg: &Config, filter: Option<AgentKind>) -> UsageSnapshot {
    let targets = filter.map_or_else(|| cfg.enabled_agents(), |agent| vec![agent]);
    let handles: Vec<_> = targets.into_iter().map(|agent| {
        let (paths, cfg) = (paths.clone(), cfg.clone());
        (agent, thread::spawn(move || fetch_live(&paths, &cfg, agent)))
    }).collect();
    let agents = handles.into_iter().map(|(agent, handle)| {
        let live = handle.join().unwrap_or_else(|_| LiveQuota {
            source: default_source(agent).into(), status: Some("fetch failed".into()), ..LiveQuota::default()
        });
        AgentUsage { live, ..local_usage(paths, store, cfg, agent) }
    }).collect();
    UsageSnapshot { agents, updated_at_ms: now_ms() }
}

/// The quota windows in a frame a running role got: Codex `rateLimits` of
/// `account/rateLimits/updated`, Claude `rate_limit_info` of `rate_limit_event`.
pub fn pushed_windows(agent: AgentKind, frame: &Value) -> Vec<QuotaWindow> {
    match agent {
        // Only the general limit: a model's own limit has another id.
        AgentKind::Codex if frame["limitId"].as_str().is_none_or(|id| id == "codex") => {
            parse_codex_rate_limits(&serde_json::json!({"rateLimits": frame})).0
        }
        AgentKind::Claude => {
            let label = match frame["rateLimitType"].as_str() {
                Some("five_hour") => "Session (5h)",
                Some("seven_day") => "Weekly (7d)",
                _ => return Vec::new(),
            };
            // Unlike the usage endpoint, the event gives a fraction (the Claude Code 2.1 schema:
            // "the fraction of the window used (usually 0-1)").
            let percent = if frame["status"] == "rejected" { Some(1.0) }
                else { frame.get("utilization").and_then(as_f64).map(|used| used.clamp(0.0, 1.0)) };
            let resets_at_ms = frame["resetsAt"].as_i64().filter(|&s| s > 0).map(|s| s * 1000);
            percent.map(|percent| QuotaWindow { label: label.into(), percent, resets_at_ms }).into_iter().collect()
        }
        _ => Vec::new(),
    }
}

fn default_source(agent: AgentKind) -> &'static str {
    match agent {
        AgentKind::Claude => "OAuth API",
        AgentKind::Codex => "app-server RPC",
        AgentKind::Agy => "agy /usage",
    }
}

pub fn fetch_live(paths: &Paths, cfg: &Config, agent: AgentKind) -> LiveQuota {
    match agent {
        AgentKind::Claude => fetch_claude_live(paths, cfg, &mut claude_usage_command(CLAUDE_USAGE_URL),
            Duration::from_secs(20)),
        AgentKind::Codex => fetch_codex_live(paths, cfg),
        AgentKind::Agy => fetch_agy_live(paths, cfg),
    }
}

// ---------- Claude ----------

struct ClaudeLogin {
    token: String,
    expires_at_ms: Option<i64>,
    tier: Option<String>,
}

impl ClaudeLogin {
    fn read(root: &Path) -> Option<Self> {
        let creds = read_claude_credentials(root)?;
        let oauth = creds.get("claudeAiOauth")?;
        Some(Self {
            token: oauth.get("accessToken")?.as_str().filter(|token| !token.is_empty())?.to_owned(),
            expires_at_ms: oauth.get("expiresAt").and_then(Value::as_i64),
            tier: oauth.get("subscriptionType").and_then(Value::as_str).map(capitalize_plan),
        })
    }

    fn expired(&self) -> bool {
        self.expires_at_ms.is_some_and(|expires| expires <= now_ms())
    }

    fn generation(&self) -> u64 {
        static HASHER: LazyLock<RandomState> = LazyLock::new(RandomState::new);
        HASHER.hash_one((&self.token, self.expires_at_ms))
    }
}

enum ClaudeUsageError {
    Expired,
    /// A 429 and its `Retry-After` in seconds.
    Limited(Option<i64>),
    Unavailable(String),
}

fn fetch_claude_live(paths: &Paths, cfg: &Config, usage: &mut Command, renewal_limit: Duration) -> LiveQuota {
    let root = paths.claude_root();
    let mut out = LiveQuota { source: default_source(AgentKind::Claude).into(), ..LiveQuota::default() };

    // Optional email from `.claude.json` in frag's Claude home.
    if let Ok(s) = fs::read_to_string(root.join(".claude.json"))
        && let Ok(v) = serde_json::from_str::<Value>(&s)
    {
        out.account = v
            .pointer("/oauthAccount/emailAddress")
            .and_then(Value::as_str)
            .map(str::to_string);
    }

    let Some(login) = ClaudeLogin::read(&root) else {
        out.status = Some("not signed in (run `frag login claude`)".into());
        return out;
    };
    let result = fetch_claude_limits(usage, &login);
    out.tier = login.tier.clone();
    let result = match result {
        Err(ClaudeUsageError::Expired) => {
            retry_claude_limits(paths, cfg, usage, renewal_limit, login.generation(), &mut out)
        }
        result => result,
    };

    match result {
        Ok(limits) => {
            out.limits = limits;
            out.fetched_at_ms = now_ms();
        }
        Err(ClaudeUsageError::Expired) => out.status = Some("auth expired (run `frag login claude`)".into()),
        Err(ClaudeUsageError::Limited(retry_after)) => {
            out.status = Some("rate limited (429)".into());
            out.retry_after_secs = retry_after;
        }
        Err(ClaudeUsageError::Unavailable(message)) => out.status = Some(message),
    }
    out
}

/// Whether a login that could not be renewed may be tried again.
fn renewal_due(since: Duration) -> bool { since >= Duration::from_secs(15 * 60) }

fn retry_claude_limits(
    paths: &Paths, cfg: &Config, usage: &mut Command, renewal_limit: Duration, failed: u64, out: &mut LiveQuota,
) -> Result<Vec<QuotaWindow>, ClaudeUsageError> {
    use ClaudeUsageError::Expired;
    // Keep only an in-memory fingerprint of the last attempt per home. An attempt without a network
    // fails too, so the same login gets another one later.
    static ATTEMPTED: LazyLock<Mutex<HashMap<PathBuf, (u64, Instant)>>> = LazyLock::new(Mutex::default);
    let _query = lock_claude_query();
    let root = paths.claude_root();
    let mut login = ClaudeLogin::read(&root).ok_or(Expired)?;
    let generation = login.generation();
    // A catalog query or running role may have renewed the login while we waited.
    if generation != failed && !login.expired() {
        let result = fetch_claude_limits(usage, &login);
        out.tier = login.tier;
        return result;
    }
    let mut attempted = ATTEMPTED.lock().unwrap_or_else(|error| error.into_inner());
    if attempted.get(&root).is_some_and(|(last, at)| *last == generation && !renewal_due(at.elapsed())) {
        return Err(Expired);
    }
    attempted.insert(root.clone(), (generation, Instant::now()));
    try_claude_renewal(paths, cfg, renewal_limit);
    login = ClaudeLogin::read(&root).ok_or(Expired)?;
    let result = fetch_claude_limits(usage, &login);
    if matches!(result, Err(Expired)) {
        attempted.insert(root, (login.generation(), Instant::now()));
    }
    out.tier = login.tier;
    result
}

fn fetch_claude_limits(usage: &mut Command, login: &ClaudeLogin) -> Result<Vec<QuotaWindow>, ClaudeUsageError> {
    use ClaudeUsageError::{Expired, Limited, Unavailable};
    if login.expired() {
        return Err(Expired);
    }
    let output = QueryChild::output(usage,
        claude_auth_header(&login.token).as_bytes(), Instant::now() + Duration::from_secs(12))
        .map_err(|error| Unavailable(if error.kind() == io::ErrorKind::TimedOut {
            "network timeout"
        } else { "curl unavailable" }.into()))?;
    if !output.status.success() {
        return Err(Unavailable("network error".into()));
    }

    let raw = String::from_utf8_lossy(&output.stdout);
    let (body, tail) = raw.rsplit_once('\n').unwrap_or((&raw, ""));
    // Three digits, then the `Retry-After` header if there is one.
    let (code, retry_after) = tail.split_at_checked(3).unwrap_or((tail, ""));
    let code: u16 = code.parse().unwrap_or(0);
    if code == 429 {
        return Err(Limited(parse_retry_after(retry_after, now_ms())));
    }
    if code == 401 {
        return Err(Expired);
    }
    if !(200..300).contains(&code) {
        return Err(Unavailable(format!("HTTP {code}")));
    }

    parse_claude_usage(body).map_err(Unavailable)
}

/// `Retry-After` in seconds: a number, or a date. A curl before 7.84 gives neither.
fn parse_retry_after(value: &str, now: i64) -> Option<i64> {
    let value = value.trim();
    value.parse::<i64>().ok()
        .or_else(|| DateTime::parse_from_rfc2822(value).ok().map(|date| (date.timestamp_millis() - now) / 1000))
        .filter(|seconds| *seconds >= 0)
}

/// The request without its login: every process of the machine can read a command line.
fn claude_usage_command(url: &str) -> Command {
    let mut command = Command::new("curl");
    command.args(["--disable", "-sS", "--max-time", "10", "-w", "\n%{http_code}%header{retry-after}", "-H", "@-", "-H", "anthropic-beta: oauth-2025-04-20",
        "-H", "Accept: application/json", url]);
    command
}

/// The header curl reads from stdin (`-H @-`).
fn claude_auth_header(token: &str) -> String { format!("Authorization: Bearer {token}\n") }

fn read_claude_credentials(root: &Path) -> Option<Value> {
    let creds_path = root.join(".credentials.json");
    if let Ok(s) = fs::read_to_string(&creds_path)
        && let Ok(v) = serde_json::from_str::<Value>(&s)
    {
        return Some(v);
    }
    #[cfg(target_os = "macos")]
    {
        read_claude_keychain_credentials(root)
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Claude Code on macOS stores OAuth credentials in the login Keychain under
/// `Claude Code-credentials-<sha256(CLAUDE_CONFIG_DIR)[..8]>` when `CLAUDE_CONFIG_DIR` is set.
/// Only queries the hash for `root` (never the unscoped default entry) so frag stays isolated.
#[cfg(target_os = "macos")]
fn read_claude_keychain_credentials(root: &Path) -> Option<Value> {
    let mut candidates = vec![root.to_string_lossy().into_owned()];
    if let Ok(canon) = fs::canonicalize(root) {
        let c = canon.to_string_lossy().into_owned();
        if !candidates.contains(&c) {
            candidates.push(c);
        }
    }
    for dir in candidates {
        let service = claude_keychain_service(&dir);
        let Ok(out) = QueryChild::output(Command::new("security")
            .args(["find-generic-password", "-s", &service, "-w"]), &[], Instant::now() + Duration::from_secs(10))
        else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let raw = String::from_utf8_lossy(&out.stdout);
        if let Some(v) = parse_keychain_json(raw.trim()) {
            return Some(v);
        }
    }
    None
}

#[allow(dead_code)] // Called on macOS and verified by unit tests on all platforms.
fn parse_keychain_json(raw: &str) -> Option<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(raw) {
        return Some(v);
    }
    // `security find-generic-password -w` hex-encodes secrets that contain newlines or non-ASCII bytes.
    if raw.len() >= 2 && raw.len().is_multiple_of(2) && raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        let bytes: Vec<u8> = (0..raw.len())
            .step_by(2)
            .filter_map(|i| u8::from_str_radix(&raw[i..i + 2], 16).ok())
            .collect();
        if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
            return Some(v);
        }
    }
    None
}

#[allow(dead_code)] // Called on macOS and verified by unit tests on all platforms.
fn claude_keychain_service(config_dir: &str) -> String {
    format!("Claude Code-credentials-{}", sha256_prefix8(config_dir.as_bytes()))
}

/// First 8 lowercase hex characters of SHA-256 (FIPS 180-4), zero external dependencies.
#[allow(dead_code)]
fn sha256_prefix8(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, val) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(val);
        }
    }
    format!("{:08x}", h[0])
}

fn parse_claude_usage(body: &str) -> Result<Vec<QuotaWindow>, String> {
    let v: Value = serde_json::from_str(body).map_err(|_| "invalid JSON".to_string())?;
    let mut limits = Vec::new();
    for (key, label) in [("five_hour", "Session (5h)"), ("seven_day", "Weekly (7d)")] {
        if let Some(bucket) = v.get(key).and_then(Value::as_object)
            && let Some(util) = bucket.get("utilization").and_then(as_f64)
        {
            // This endpoint reports a percentage: 1.0 is 1 %.
            let percent = percent_used(util);
            let resets_at_ms = bucket.get("resets_at").and_then(Value::as_str).and_then(parse_iso_ms);
            limits.push(QuotaWindow { label: label.into(), percent, resets_at_ms });
        }
    }
    Ok(limits)
}

// ---------- Codex ----------

fn fetch_codex_live(paths: &Paths, cfg: &Config) -> LiveQuota {
    let root = paths.codex_root();
    let mut out = LiveQuota { source: default_source(AgentKind::Codex).into(), ..LiveQuota::default() };

    let auth_path = root.join("auth.json");
    if !auth_path.exists() {
        out.status = Some("not signed in (run `frag login codex`)".into());
        return out;
    }
    if let Ok(s) = fs::read_to_string(&auth_path)
        && let Ok(v) = serde_json::from_str::<Value>(&s)
        && let Some(jwt) = v.pointer("/tokens/id_token").and_then(Value::as_str)
    {
        out.account = jwt_email(jwt);
    }

    let bin = &cfg.agent(AgentKind::Codex).binary;
    let end = Instant::now() + Duration::from_secs(14);
    let Ok(mut child) = QueryChild::spawn(Command::new(bin).arg("app-server").env("CODEX_HOME", &root), end) else {
        out.status = Some(format!("cannot run `{bin}`"));
        return out;
    };
    let reply = codex_quota_reply(&mut child, end);
    drop(child);

    let Some(msg) = reply else {
        out.status = Some("codex app-server timeout".into());
        return out;
    };

    if let Some(err) = msg.get("error").and_then(Value::as_object) {
        let text = err.get("message").and_then(Value::as_str).unwrap_or("error");
        out.status = Some(if text.to_lowercase().contains("auth") {
            "not signed in (run `frag login codex`)".into()
        } else {
            text.chars().take(60).collect()
        });
        return out;
    }

    let result = msg.get("result").cloned().unwrap_or(Value::Null);
    let (limits, tier, credits) = parse_codex_rate_limits(&result);
    out.limits = limits;
    out.tier = tier;
    out.reset_credits = credits;
    out.fetched_at_ms = now_ms();
    out
}

fn codex_quota_reply(child: &mut QueryChild, end: Instant) -> Option<Value> {
    child.send(&json!({"jsonrpc":"2.0","id":1,"method":"initialize",
        "params":{"clientInfo":{"name":"frag-usage","version":"1"}}})).ok()?;
    let _ = child.reply(Instant::now() + Duration::from_secs(6), |frame| frame["id"] == 1);
    child.send(&json!({"jsonrpc":"2.0","method":"initialized","params":{}})).ok()?;
    child.send(&json!({"jsonrpc":"2.0","id":2,"method":"account/rateLimits/read","params":{}})).ok()?;
    child.reply(end, |frame| frame["id"] == 2).ok()
}

fn parse_codex_rate_limits(result: &Value) -> (Vec<QuotaWindow>, Option<String>, Option<i64>) {
    let mut buckets: Vec<(String, &Value)> = Vec::new();
    if let Some(map) = result.get("rateLimitsByLimitId").and_then(Value::as_object) {
        for (k, v) in map {
            if v.is_object() {
                buckets.push((k.clone(), v));
            }
        }
        buckets.sort_by_key(|(k, _)| k != "codex");
    } else if let Some(legacy) = result.get("rateLimits")
        && legacy.is_object()
    {
        buckets.push(("codex".into(), legacy));
    }

    let mut tier: Option<String> = None;
    let mut credits: Option<i64> = None;
    let mut limits = Vec::new();

    for (limit_id, bucket) in &buckets {
        if tier.is_none() {
            tier = bucket.get("planType").and_then(Value::as_str).map(capitalize_plan);
        }
        if credits.is_none() {
            credits = bucket
                .pointer("/credits/balance")
                .and_then(Value::as_i64)
                .or_else(|| bucket.pointer("/resetCredits/available").and_then(Value::as_i64));
        }
        let general = limit_id == "codex" || (buckets.len() == 1 && bucket.get("limitName").is_none());
        let name = bucket
            .get("limitName")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(limit_id);

        for win_key in ["primary", "secondary"] {
            let Some(win) = bucket.get(win_key).and_then(Value::as_object) else { continue };
            let Some(used) = win.get("usedPercent").and_then(as_f64) else { continue };
            let mins = win.get("windowDurationMins").and_then(Value::as_i64).unwrap_or(0);
            let base_label = if mins == 10080 {
                "Weekly (7d)".to_string()
            } else if mins == 300 {
                "Session (5h)".to_string()
            } else if mins > 0 && mins % 60 == 0 {
                format!("{}h window", mins / 60)
            } else if mins > 0 {
                format!("{mins}m window")
            } else {
                "Limit".to_string()
            };
            let label = if general { base_label } else { format!("{name} {base_label}") };
            let resets_at_ms = win
                .get("resetsAt")
                .and_then(Value::as_i64)
                .filter(|&s| s > 0)
                .map(|s| s * 1000);
            limits.push(QuotaWindow {
                label,
                percent: percent_used(used),
                resets_at_ms,
            });
        }
    }

    (limits, tier, credits)
}

// ---------- Agy ----------

fn fetch_agy_live(paths: &Paths, cfg: &Config) -> LiveQuota {
    let home = paths.agy_home();
    let mut out = LiveQuota { source: default_source(AgentKind::Agy).into(), ..LiveQuota::default() };

    let token_path = home.join(".gemini/antigravity-cli/antigravity-oauth-token");
    if !token_path.exists() {
        out.status = Some("not signed in (run `frag login agy`)".into());
        return out;
    }
    out.account = read_agy_email(&token_path);

    let bin = &cfg.agent(AgentKind::Agy).binary;
    let output = match QueryChild::output(&mut agy_usage_command(bin, &home), &[], Instant::now() + Duration::from_secs(18)) {
        Ok(output) => output,
        Err(error) => {
            out.status = Some(if error.kind() == io::ErrorKind::TimedOut { "agy /usage timeout".into() }
                else { format!("cannot run `{bin}`") });
            return out;
        }
    };

    let body = String::from_utf8_lossy(&output.stdout);
    match parse_agy_usage(&body) {
        Ok((limits, unused_weekly)) => {
            out.limits = limits;
            out.unused_weekly = unused_weekly;
            out.fetched_at_ms = now_ms();
        }
        Err(msg) => out.status = Some(msg),
    }
    out
}

fn agy_usage_command(binary: &str, home: &Path) -> Command {
    let mut command = crate::adapters::agy::command(binary, home);
    command.args(["-p", "/usage", "--output-format", "json", "--log-file", "/dev/null"]);
    command
}

fn read_agy_email(token_path: &Path) -> Option<String> {
    let s = fs::read_to_string(token_path).ok()?;
    let v: Value = serde_json::from_str(&s).ok()?;
    if let Some(e) = v.get("email").and_then(Value::as_str) {
        return Some(e.to_string());
    }
    v.get("id_token")
        .or_else(|| v.get("idToken"))
        .and_then(Value::as_str)
        .and_then(jwt_email)
}

fn parse_agy_usage(body: &str) -> Result<(Vec<QuotaWindow>, Vec<QuotaWindow>), String> {
    let v: Value = serde_json::from_str(body.trim()).map_err(|_| "invalid JSON".to_string())?;
    let status = v.get("status").and_then(Value::as_str).unwrap_or("");
    if !status.is_empty() && !status.eq_ignore_ascii_case("SUCCESS") {
        let err = v
            .get("error")
            .or_else(|| v.get("response"))
            .and_then(Value::as_str)
            .unwrap_or("agy /usage error");
        return Err(err.chars().take(60).collect());
    }
    let data = v.pointer("/command/data").and_then(Value::as_object).ok_or_else(|| "no quota data".to_string())?;

    let mut groups: Vec<&serde_json::Map<String, Value>> = data
        .get("groups")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default();

    let synth;
    if groups.is_empty()
        && let Some(b) = data.get("buckets")
    {
        let mut m = serde_json::Map::new();
        m.insert("displayName".into(), Value::String("Gemini".into()));
        m.insert("buckets".into(), b.clone());
        synth = m;
        groups.push(&synth);
    }

    let gemini_idx = groups.iter().position(|g| {
        let n = g.get("displayName").or_else(|| g.get("name")).and_then(Value::as_str).unwrap_or("");
        n.to_lowercase().contains("gemini")
    });

    let mut limits = Vec::new();
    if let Some(idx) = gemini_idx {
        let g = groups[idx];
        let mut session: Option<QuotaWindow> = None;
        let mut weekly: Option<QuotaWindow> = None;
        if let Some(buckets) = g.get("buckets").and_then(Value::as_array) {
            for b in buckets.iter().filter_map(Value::as_object) {
                let Some(pct) = agy_bucket_used(b) else { continue };
                let win = b.get("window").and_then(Value::as_str).unwrap_or("").to_lowercase();
                let bid = b.get("bucketId").or_else(|| b.get("id")).and_then(Value::as_str).unwrap_or("").to_lowercase();
                let name = b.get("displayName").or_else(|| b.get("name")).and_then(Value::as_str).unwrap_or("").to_lowercase();
                let resets_at_ms = agy_bucket_reset_ms(b);
                if win == "5h" || bid.contains("5h") || name.contains("five") {
                    session = Some(QuotaWindow { label: "Session (5h)".into(), percent: pct, resets_at_ms });
                } else if win == "weekly" || bid.contains("weekly") || name.contains("week") {
                    weekly = Some(QuotaWindow { label: "Weekly (7d)".into(), percent: pct, resets_at_ms });
                }
            }
        }
        if let Some(s) = session {
            limits.push(s);
        }
        if let Some(w) = weekly {
            limits.push(w);
        }
    }

    let mut unused_weekly = Vec::new();
    for (i, g) in groups.iter().enumerate() {
        if Some(i) == gemini_idx {
            continue;
        }
        let gname = g.get("displayName").or_else(|| g.get("name")).and_then(Value::as_str).unwrap_or("").trim();
        let short = if gname.to_lowercase().contains("claude") {
            "Claude/GPT"
        } else if gname.is_empty() {
            "3P"
        } else {
            gname
        };
        if let Some(buckets) = g.get("buckets").and_then(Value::as_array) {
            for b in buckets.iter().filter_map(Value::as_object) {
                let Some(pct) = agy_bucket_used(b) else { continue };
                let win = b.get("window").and_then(Value::as_str).unwrap_or("").to_lowercase();
                let span = if win.contains("week") { "7d" } else { "5h" };
                let target = if pct > 0.0 { &mut limits } else if span == "7d" { &mut unused_weekly } else { continue };
                target.push(QuotaWindow {
                    label: format!("{short} {span}"),
                    percent: pct,
                    resets_at_ms: agy_bucket_reset_ms(b),
                });
            }
        }
    }

    Ok((limits, unused_weekly))
}

fn agy_bucket_used(b: &serde_json::Map<String, Value>) -> Option<f64> {
    if b.get("disabled").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let rem = b.get("remainingFraction").or_else(|| b.get("remaining_fraction"));
    if let Some(f) = rem.and_then(as_f64) {
        return Some((1.0 - f).clamp(0.0, 1.0));
    }
    let amt = b.get("remainingAmount").or_else(|| b.get("remaining_amount"));
    if let Some(v) = amt {
        if v.as_i64() == Some(0) || v.as_str() == Some("0") {
            return Some(1.0);
        }
        return None;
    }
    if agy_bucket_reset_ms(b).is_some() {
        return Some(1.0);
    }
    None
}

fn agy_bucket_reset_ms(b: &serde_json::Map<String, Value>) -> Option<i64> {
    b.get("resetTime")
        .or_else(|| b.get("reset_time"))
        .and_then(Value::as_str)
        .and_then(parse_iso_ms)
}

// ---------- Helpers ----------

fn as_f64(v: &Value) -> Option<f64> {
    if v.is_boolean() {
        return None;
    }
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
        .filter(|x| x.is_finite())
}

/// A value from 0 to 100 as a fraction.
fn percent_used(percent: f64) -> f64 { (percent / 100.0).clamp(0.0, 1.0) }

fn parse_iso_ms(s: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(s.trim()).ok().map(|dt| dt.timestamp_millis())
}

fn capitalize_plan(s: &str) -> String {
    let t = s.trim();
    let mut c = t.chars();
    match c.next() {
        None => String::new(),
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
    }
}

/// Decodes the email claim from a JWT payload (no signature verification; display only).
fn jwt_email(jwt: &str) -> Option<String> {
    let payload_b64 = jwt.split('.').nth(1)?;
    let decoded = base64url_decode(payload_b64)?;
    let v: Value = serde_json::from_slice(&decoded).ok()?;
    v.get("email")
        .and_then(Value::as_str)
        .or_else(|| v.pointer("/https:~1~1api.openai.com~1profile/email").and_then(Value::as_str))
        .map(str::to_string)
}

fn base64url_decode(input: &str) -> Option<Vec<u8>> {
    let mut buf = Vec::with_capacity(input.len() * 3 / 4);
    let mut val: u32 = 0;
    let mut bits: i32 = -8;
    for b in input.bytes() {
        let d = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            b'=' => break,
            _ => continue,
        };
        val = (val << 6) | u32::from(d);
        bits += 6;
        if bits >= 0 {
            buf.push(((val >> bits) & 0xFF) as u8);
            bits -= 8;
        }
    }
    Some(buf)
}

/// How old a live value is: `now`, `40s`, `4m`, `2h`.
pub fn format_age(ms: i64) -> String {
    match ms / 1000 {
        ..10 => "now".into(),
        seconds @ 10..60 => format!("{seconds}s"),
        seconds @ 60..3600 => format!("{}m", seconds / 60),
        seconds => format!("{}h", seconds / 3600),
    }
}

/// Human-friendly reset countdown: `resets in 3h 32m (01:40)` or `resets Fri 17:59`.
pub fn format_reset(resets_at_ms: Option<i64>, now: i64, compact: bool) -> String {
    let Some(ms) = resets_at_ms else { return String::new() };
    let Some(dt_utc) = Utc.timestamp_millis_opt(ms).single() else { return String::new() };
    let dt = dt_utc.with_timezone(&Local);
    let secs = (ms - now) / 1000;
    if secs <= 0 {
        return if compact { "now".into() } else { "resets soon".into() };
    }
    let mins = secs / 60;
    let hours = mins / 60;
    let days = hours / 24;
    if compact {
        if days >= 1 {
            dt.format("%a").to_string()
        } else if hours >= 1 {
            format!("{hours}h{:02}m", mins % 60)
        } else {
            format!("{mins}m")
        }
    } else if days >= 1 {
        format!("resets in {days}d {}h ({})", hours % 24, dt.format("%a %H:%M"))
    } else if hours >= 1 {
        format!("resets in {hours}h {:02}m ({})", mins % 60, dt.format("%H:%M"))
    } else {
        format!("resets in {mins}m ({})", dt.format("%H:%M"))
    }
}

/// 7-day sparkline using Unicode eighth-blocks.
pub fn sparkline(days: &[DayBucket]) -> String {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let max = days.iter().map(|d| d.tokens).max().unwrap_or(0);
    if max <= 0 {
        return "▁".repeat(days.len().max(1));
    }
    days.iter()
        .map(|d| {
            if d.tokens <= 0 {
                BARS[0]
            } else {
                let idx = ((d.tokens as f64 / max as f64) * 7.0).round() as usize;
                BARS[idx.min(7)]
            }
        })
        .collect()
}

/// Compact token formatter: `0`, `<1k`, `42k`, `1.2M`.
pub fn fmt_tokens(n: i64) -> String {
    if n <= 0 {
        "0".into()
    } else if n < 1_000 {
        "<1k".into()
    } else if n < 1_000_000 {
        format!("{}k", (n + 500) / 1_000)
    } else {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::{fs::PermissionsExt, net::UnixListener};

    struct ClaudeRenewalFixture {
        _dir: tempfile::TempDir,
        paths: Paths,
        cfg: Config,
    }

    impl ClaudeRenewalFixture {
        fn new(expired: bool, action: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let paths = Paths::with_home(dir.path());
            let root = paths.claude_root();
            fs::create_dir_all(&root).unwrap();
            let expires = if expired { 1 } else { i64::MAX };
            fs::write(root.join(".credentials.json"), json!({
                "claudeAiOauth": {"accessToken": "mock-old", "expiresAt": expires}
            }).to_string()).unwrap();

            let script = dir.path().join("claude-mock");
            let setup = r#"#!/bin/sh
set -eu
test "${FRAG_WORKSPACE-unset}" = unset
test "$*" = "-p --input-format stream-json --output-format stream-json --verbose --strict-mcp-config --no-session-persistence"
read -r request
case "$request" in
    *'"subtype":"initialize"'*) ;;
    *) exit 2 ;;
esac
if read -r extra; then exit 2; fi
printf '%s\n' "$$" >> "$CLAUDE_CONFIG_DIR/renewal-pids"
"#;
            fs::write(&script, format!("{setup}{action}\n")).unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
            let mut cfg = Config::default();
            cfg.agents.claude.binary = script.to_string_lossy().into_owned();
            Self { _dir: dir, paths, cfg }
        }

        fn fetch(&self, usage: &mut Command, limit: Duration) -> LiveQuota {
            fetch_claude_live(&self.paths, &self.cfg, usage, limit)
        }

        fn attempts(&self) -> Vec<String> {
            fs::read_to_string(self.paths.claude_root().join("renewal-pids")).unwrap()
                .lines().map(str::to_owned).collect()
        }
    }

    const MOCK_RENEW_CLAUDE: &str = r#"
printf '%s\n' '{"claudeAiOauth":{"accessToken":"mock-new","expiresAt":9223372036854775807,"subscriptionType":"max"}}' > "$CLAUDE_CONFIG_DIR/.credentials.json"
"#;
    const CLAUDE_EXPIRED_STATUS: Option<&str> = Some("auth expired (run `frag login claude`)");

    fn claude_usage_endpoint(
        dir: &Path, requests: &'static [(&'static str, u16)],
    ) -> (Command, thread::JoinHandle<()>) {
        let socket = dir.join("usage.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(8);
            for &(token, code) in requests {
                let mut connection = loop {
                    match listener.accept() {
                        Ok((socket, _)) => break socket,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                            thread::sleep(Duration::from_millis(5)),
                        Err(error) => panic!("missing local usage request: {error}"),
                    }
                };
                connection.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let has_header = BufReader::new(&connection).lines().map(Result::unwrap)
                    .take_while(|line| !line.is_empty()).any(|line| line == format!("Authorization: Bearer {token}"));
                assert!(has_header);
                let body = r#"{"five_hour":{"utilization":24}}"#;
                write!(connection, "HTTP/1.1 {code} response\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()).unwrap();
            }
        });
        let mut usage = claude_usage_command("http://localhost/usage");
        usage.args(["--noproxy", "*", "--unix-socket"]).arg(socket);
        (usage, server)
    }

    #[test]
    fn claude_usage_renews_an_expired_login_before_requesting_quota() {
        let fixture = ClaudeRenewalFixture::new(true, MOCK_RENEW_CLAUDE);
        let (mut usage, server) = claude_usage_endpoint(fixture._dir.path(), &[("mock-new", 200)]);
        let quota = fixture.fetch(&mut usage, Duration::from_secs(3));
        assert_eq!(quota.status, None);
        assert_eq!(quota.tier.as_deref(), Some("Max"));
        assert_eq!(quota.limits[0].percent, 0.24);
        assert_eq!(fixture.attempts().len(), 1);
        server.join().unwrap();
    }

    #[test]
    fn claude_usage_reads_retry_after() {
        let fixture = ClaudeRenewalFixture::new(false, "exit 1");
        let socket = fixture._dir.path().join("usage.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let (mut connection, _) = listener.accept().unwrap();
            BufReader::new(&connection).lines().map(Result::unwrap).take_while(|line| !line.is_empty()).for_each(drop);
            write!(connection, "HTTP/1.1 429 limited\r\nRetry-After: 420\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}").unwrap();
        });
        let mut usage = claude_usage_command("http://localhost/usage");
        usage.args(["--noproxy", "*", "--unix-socket"]).arg(socket);
        let quota = fixture.fetch(&mut usage, Duration::from_secs(3));
        assert_eq!((quota.status.as_deref(), quota.retry_after_secs), (Some("rate limited (429)"), Some(420)));
        server.join().unwrap();

        let now = DateTime::parse_from_rfc3339("2026-12-13T10:00:00Z").unwrap().timestamp_millis();
        assert_eq!(parse_retry_after("Sun, 13 Dec 2026 10:02:00 GMT", now), Some(120));
        for old in ["", "%header{retry-after}", "-5", "Sun, 13 Dec 2026 09:00:00 GMT"] { assert_eq!(parse_retry_after(old, now), None); }
    }

    #[test]
    fn an_age_reads_from_now_to_hours() {
        assert_eq!([-5, 9_999, 40_000, 4 * 60_000 + 59_000, 2 * 3_600_000].map(format_age), ["now", "now", "40s", "4m", "2h"]);
    }

    #[test]
    fn claude_usage_reports_expiry_and_does_not_repeat_a_failed_renewal_on_poll() {
        let fixture = ClaudeRenewalFixture::new(true, "exit 1");
        let mut usage = claude_usage_command("http://unused.invalid/usage");
        usage.arg("--unix-socket").arg(fixture._dir.path().join("absent.sock"));
        for _ in 0..3 {
            let quota = fixture.fetch(&mut usage, Duration::from_secs(3));
            assert_eq!(quota.status.as_deref(), CLAUDE_EXPIRED_STATUS);
            assert!(quota.limits.is_empty());
        }
        assert_eq!(fixture.attempts().len(), 1);
        fs::write(fixture.paths.claude_root().join(".credentials.json"), json!({
            "claudeAiOauth": {"accessToken": "mock-other", "expiresAt": 1}
        }).to_string()).unwrap();
        assert_eq!(fixture.fetch(&mut usage, Duration::from_secs(3)).status.as_deref(), CLAUDE_EXPIRED_STATUS);
        assert_eq!(fixture.attempts().len(), 2);
    }

    #[test]
    fn a_failed_renewal_is_due_again_after_fifteen_minutes() {
        assert!(!renewal_due(Duration::from_secs(15 * 60 - 1)));
        assert!(renewal_due(Duration::from_secs(15 * 60)));
    }

    #[test]
    fn claude_usage_renews_and_retries_once_after_a_401() {
        let fixture = ClaudeRenewalFixture::new(false, MOCK_RENEW_CLAUDE);
        let (mut usage, server) = claude_usage_endpoint(fixture._dir.path(), &[("mock-old", 401), ("mock-new", 200)]);
        let quota = fixture.fetch(&mut usage, Duration::from_secs(3));
        assert_eq!(quota.status, None);
        assert_eq!(quota.limits[0].percent, 0.24);
        assert_eq!(fixture.attempts().len(), 1);
        server.join().unwrap();
    }

    #[test]
    fn claude_usage_does_not_renew_again_when_the_retry_also_returns_401() {
        let fixture = ClaudeRenewalFixture::new(false, MOCK_RENEW_CLAUDE);
        let (mut usage, server) = claude_usage_endpoint(fixture._dir.path(),
            &[("mock-old", 401), ("mock-new", 401), ("mock-new", 401)]);
        for _ in 0..2 {
            assert_eq!(fixture.fetch(&mut usage, Duration::from_secs(3)).status.as_deref(), CLAUDE_EXPIRED_STATUS);
        }
        assert_eq!(fixture.attempts().len(), 1);
        server.join().unwrap();
    }

    #[test]
    fn claude_usage_stops_a_hanging_renewal_at_the_deadline() {
        let fixture = ClaudeRenewalFixture::new(true, "exec sleep 30");
        let mut usage = claude_usage_command("http://unused.invalid/usage");
        usage.arg("--unix-socket").arg(fixture._dir.path().join("absent.sock"));
        let started = Instant::now();
        let quota = fixture.fetch(&mut usage, Duration::from_millis(500));
        assert_eq!(quota.status.as_deref(), CLAUDE_EXPIRED_STATUS);
        assert!(started.elapsed() < Duration::from_secs(5));
        let attempts = fixture.attempts();
        assert_eq!(attempts.len(), 1);
        crate::query_child::tests::assert_process_stopped(&attempts[0]);
    }

    #[test]
    fn parses_claude_usage_payload() {
        let body = r#"{
            "five_hour": {"utilization": 2.0, "resets_at": "2026-12-07T00:40:00Z"},
            "seven_day": {"utilization": 30.0, "resets_at": "2026-12-11T16:59:59Z"}
        }"#;
        let limits = parse_claude_usage(body).unwrap();
        assert_eq!(limits.len(), 2);
        assert_eq!(limits[0].label, "Session (5h)");
        assert!((limits[0].percent - 0.02).abs() < 1e-6);
        assert!(limits[0].resets_at_ms.is_some());
        assert_eq!(limits[1].label, "Weekly (7d)");
        assert!((limits[1].percent - 0.30).abs() < 1e-6);
    }

    #[test]
    fn claude_utilization_is_a_percentage() {
        for (used, percent) in [(0.5, 0.005), (1.0, 0.01), (100.0, 1.0)] {
            let body = serde_json::json!({"five_hour": {"utilization": used}}).to_string();
            assert!((parse_claude_usage(&body).unwrap()[0].percent - percent).abs() < 1e-9, "{used}");
        }
    }

    #[test]
    fn the_claude_token_goes_through_stdin_only() {
        let command = claude_usage_command(CLAUDE_USAGE_URL);
        let args: Vec<_> = command.get_args().map(|arg| arg.to_string_lossy()).collect();
        assert!(args.windows(2).any(|pair| pair == ["-H", "@-"]), "{args:?}");
        assert!(!args.iter().any(|arg| arg.contains("Authorization") || arg.contains("Bearer")), "{args:?}");
        let echoed = QueryChild::output(&mut Command::new("cat"), claude_auth_header("secret-token").as_bytes(),
            Instant::now() + Duration::from_secs(2)).unwrap();
        assert_eq!(echoed.stdout, b"Authorization: Bearer secret-token\n");
    }

    #[test]
    fn curl_trace_config_cannot_record_the_claude_header() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let trace = dir.path().join("trace");
        let socket = dir.path().join("http");
        fs::write(dir.path().join(".curlrc"), format!("trace-ascii = \"{}\"\n", trace.display())).unwrap();
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        let token = "dummy-usage-token";
        let server = thread::spawn(move || {
            let mut connection = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < end =>
                        thread::sleep(Duration::from_millis(5)),
                    Err(error) => panic!("local curl request failed: {error}"),
                }
            };
            connection.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let headers = BufReader::new(&connection).lines().map(Result::unwrap)
                .take_while(|line| !line.is_empty()).collect::<Vec<_>>();
            connection.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").unwrap();
            headers
        });
        let mut command = claude_usage_command("http://localhost/usage");
        command.env("CURL_HOME", dir.path()).env("HOME", dir.path()).env("XDG_CONFIG_HOME", dir.path())
            .args(["--noproxy", "*", "--unix-socket"]).arg(socket);
        let output = QueryChild::output(&mut command, claude_auth_header(token).as_bytes(), end).unwrap();
        assert_eq!(output.stdout, b"{}\n200");
        assert!(server.join().unwrap().iter().any(|header| header == &format!("Authorization: Bearer {token}")));
        assert!(!trace.exists());
        assert_eq!(command.get_args().next().unwrap(), "--disable");
    }

    #[test]
    fn agy_quota_command_uses_frag_home_and_removes_profile_overrides() {
        let home = Path::new("/mock/frag/agy");
        let command = agy_usage_command("agy", home);
        let env: std::collections::BTreeMap<_, _> = command.get_envs().collect();
        assert_eq!(env[std::ffi::OsStr::new("HOME")], Some(home.as_os_str()));
        for name in ["ANTIGRAVITY_GEMINI_DIR", "ANTIGRAVITY_APP_DATA_DIR", "ANTIGRAVITY_EXECUTABLE_DATA_DIR"] {
            assert_eq!(env.get(std::ffi::OsStr::new(name)), Some(&None));
        }
    }

    #[test]
    fn agy_usage_drains_both_pipes_before_waiting_for_exit() {
        let temp = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(temp.path());
        let profile = paths.agy_root().join("antigravity-cli");
        fs::create_dir_all(&profile).unwrap();
        fs::write(profile.join("antigravity-oauth-token"), r#"{"email":"fixture@example.invalid"}"#).unwrap();
        let script = temp.path().join("agy-mock");
        fs::write(&script, r#"#!/bin/sh
dd if=/dev/zero bs=1024 count=512 >&2 2>/dev/null
dd if=/dev/zero bs=1024 count=512 2>/dev/null | tr '\000' ' '
echo '{"command":{"data":{"groups":[{"displayName":"Gemini","buckets":[{"window":"5h","remainingFraction":0.5}]}]}}}'
"#).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let mut cfg = Config::default();
        cfg.agents.agy.binary = script.to_string_lossy().into_owned();
        let quota = fetch_agy_live(&paths, &cfg);
        assert_eq!(quota.status, None);
        assert_eq!(quota.limits[0].percent, 0.5);
    }

    #[test]
    fn codex_quota_cleans_up_a_helper_inheriting_stdout() {
        let end = Instant::now() + Duration::from_secs(3);
        let script = r#"
read -r line
echo '{"id":1,"result":{}}'
read -r line; read -r line
sleep 30 &
printf '{"id":2,"result":{"helper":%s}}\n' "$!"
"#;
        let mut child = QueryChild::spawn(Command::new("sh").args(["-c", script]), end).unwrap();
        let reply = codex_quota_reply(&mut child, end).unwrap();
        let pid = reply["result"]["helper"].as_u64().unwrap().to_string();
        drop(child);
        crate::query_child::tests::assert_process_stopped(&pid);
    }

    #[test]
    fn parses_codex_rate_limits_payload() {
        let v: Value = serde_json::from_str(r#"{
            "rateLimitsByLimitId": {
                "codex": {
                    "planType": "plus",
                    "primary": {"usedPercent": 12.5, "windowDurationMins": 300, "resetsAt": 1796600000},
                    "secondary": {"usedPercent": 40, "windowDurationMins": 10080, "resetsAt": 1796900000},
                    "resetCredits": {"available": 2}
                }
            }
        }"#).unwrap();
        let (limits, tier, credits) = parse_codex_rate_limits(&v);
        assert_eq!(tier.as_deref(), Some("Plus"));
        assert_eq!(credits, Some(2));
        assert_eq!(limits.len(), 2);
        assert_eq!(limits[0].label, "Session (5h)");
        assert!((limits[0].percent - 0.125).abs() < 1e-6);
        assert_eq!(limits[1].label, "Weekly (7d)");
        assert!((limits[1].percent - 0.40).abs() < 1e-6);
    }

    #[test]
    fn reads_windows_pushed_by_running_roles() {
        use serde_json::json;
        let window = |label: &str, percent, resets_at_ms| QuotaWindow { label: label.into(), percent, resets_at_ms };
        let mut codex = json!({"limitId":"codex","primary":{"usedPercent":42,"windowDurationMins":300,"resetsAt":1796600000},"secondary":null});
        assert_eq!(pushed_windows(AgentKind::Codex, &codex), [window("Session (5h)", 0.42, Some(1_796_600_000_000))]);
        codex["limitId"] = "one-model".into();
        assert!(pushed_windows(AgentKind::Codex, &codex).is_empty());
        let mut claude = json!({"status":"allowed_warning","rateLimitType":"five_hour","utilization":0.9,"resetsAt":1796600000});
        assert_eq!(pushed_windows(AgentKind::Claude, &claude), [window("Session (5h)", 0.9, Some(1_796_600_000_000))]);
        claude["status"] = "allowed".into();
        claude["utilization"] = 0.01.into();
        assert!((pushed_windows(AgentKind::Claude, &claude)[0].percent - 0.01).abs() < 1e-9);
        claude.as_object_mut().unwrap().remove("utilization");
        assert!(pushed_windows(AgentKind::Claude, &claude).is_empty());
        assert_eq!(pushed_windows(AgentKind::Claude, &json!({"status":"rejected","rateLimitType":"seven_day"})), [window("Weekly (7d)", 1.0, None)]);
    }

    #[test]
    fn parses_agy_usage_payload() {
        let body = r#"{
            "status": "SUCCESS",
            "command": {
                "data": {
                    "groups": [
                        {
                            "displayName": "Gemini",
                            "buckets": [
                                {"window": "5h", "remainingFraction": 0.85, "resetTime": "2026-12-06T23:10:54Z"},
                                {"window": "weekly", "remainingFraction": 0.97, "resetTime": "2026-12-13T18:10:54Z"}
                            ]
                        },
                        {
                            "displayName": "Claude/GPT",
                            "buckets": [
                                {"window": "weekly", "remainingFraction": 1.0},
                                {"window": "weekly", "resetTime": "2026-12-09T11:03:00Z"}
                            ]
                        }
                    ]
                }
            }
        }"#;
        let (limits, unused) = parse_agy_usage(body).unwrap();
        assert_eq!(unused[0].percent, 0.0);
        assert_eq!(limits.len(), 3);
        assert_eq!(limits[0].label, "Session (5h)");
        assert!((limits[0].percent - 0.15).abs() < 1e-4);
        assert_eq!(limits[1].label, "Weekly (7d)");
        assert!((limits[1].percent - 0.03).abs() < 1e-4);
        assert_eq!(limits[2].label, "Claude/GPT 7d");
        assert!((limits[2].percent - 1.0).abs() < 1e-4);
    }

    #[test]
    fn sparkline_and_tokens_format() {
        let days = vec![
            DayBucket { date: "2026-12-01".into(), tokens: 0, sessions: 0 },
            DayBucket { date: "2026-12-02".into(), tokens: 50_000, sessions: 1 },
            DayBucket { date: "2026-12-03".into(), tokens: 100_000, sessions: 2 },
        ];
        assert_eq!(sparkline(&days), "▁▅█");
        assert_eq!(fmt_tokens(0), "0");
        assert_eq!(fmt_tokens(400), "<1k");
        assert_eq!(fmt_tokens(42_400), "42k");
        assert_eq!(fmt_tokens(1_250_000), "1.2M");
    }

    #[test]
    fn claude_keychain_service_matches_sha256_prefix() {
        // FIPS 180-4 SHA-256("abc") starts with ba7816bf.
        assert_eq!(sha256_prefix8(b"abc"), "ba7816bf");
        assert_eq!(sha256_prefix8(b""), "e3b0c442");
        assert_eq!(
            claude_keychain_service("/Users/alice/.local/share/frag/env/claude"),
            format!(
                "Claude Code-credentials-{}",
                sha256_prefix8(b"/Users/alice/.local/share/frag/env/claude")
            )
        );
        // Hex-encoded JSON payload as emitted by macOS `security -w` when newlines are present.
        let json = r#"{"claudeAiOauth":{"accessToken":"tok"}}"#;
        let hex: String = json.bytes().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            parse_keychain_json(&hex)
                .and_then(|v| v.pointer("/claudeAiOauth/accessToken").and_then(Value::as_str).map(str::to_string))
                .as_deref(),
            Some("tok")
        );
    }
}
