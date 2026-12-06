//! Standalone usage tracking for frag: live subscription quotas fetched directly from each
//! agent's frag-isolated home (`env/{claude,codex,agy}`) plus local session/token/model stats
//! queried from `frag.db`. Zero external daemon or desktop-plugin dependency.

use crate::cli::home_rel;
use crate::config::{Config, Paths};
use crate::model::{AgentKind, now_ms};
use crate::store::Store;
use chrono::{DateTime, Local, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
/// Cached live limits older than this are marked stale when displayed.
pub const STALE_AFTER_MS: i64 = 15 * 60 * 1000;
/// Auto-refresh live limits on TUI Usage open if cache is older than this.
pub const AUTO_REFRESH_AFTER_MS: i64 = 2 * 60 * 1000;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct QuotaWindow {
    pub label: String,
    /// Fraction used, clamped to `0.0..=1.0`.
    pub percent: f64,
    /// Reset timestamp in epoch milliseconds (UTC).
    pub resets_at_ms: Option<i64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct DayBucket {
    /// Local calendar date `YYYY-MM-DD`.
    pub date: String,
    pub tokens: i64,
    pub sessions: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ModelStat {
    pub model: String,
    pub sessions: usize,
    pub tokens: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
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

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct LiveQuota {
    pub account: Option<String>,
    pub tier: Option<String>,
    pub source: String,
    pub limits: Vec<QuotaWindow>,
    pub fetched_at_ms: i64,
    pub stale: bool,
    pub status: Option<String>,
    pub reset_credits: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentUsage {
    pub agent: AgentKind,
    pub home: String,
    pub live: LiveQuota,
    pub local: LocalStats,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct UsageSnapshot {
    pub agents: Vec<AgentUsage>,
    pub updated_at_ms: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct UsageCache {
    #[serde(default)]
    live: HashMap<String, LiveQuota>,
    #[serde(default)]
    updated_at_ms: i64,
}

pub fn cache_path(paths: &Paths) -> PathBuf {
    paths.data_dir.join("usage-cache.json")
}

fn read_cache(paths: &Paths) -> UsageCache {
    let Ok(bytes) = fs::read(cache_path(paths)) else { return UsageCache::default() };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn write_cache(paths: &Paths, cache: &UsageCache) {
    let path = cache_path(paths);
    let tmp = path.with_extension("json.tmp");
    let Ok(data) = serde_json::to_vec_pretty(cache) else { return };
    if fs::write(&tmp, &data).is_ok() {
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        let _ = fs::rename(&tmp, &path);
    }
}

pub fn agent_home_display(paths: &Paths, agent: AgentKind) -> String {
    let p = match agent {
        AgentKind::Claude => paths.claude_root(),
        AgentKind::Codex => paths.codex_root(),
        AgentKind::Agy => paths.agy_home(),
    };
    home_rel(paths, &p.to_string_lossy())
}

/// Instant snapshot: combines cached live quotas with fresh local stats from `frag.db`.
pub fn load_snapshot(paths: &Paths, store: &Store, cfg: &Config, now: i64) -> UsageSnapshot {
    let cache = read_cache(paths);
    let mut agents = Vec::new();
    for &agent in &cfg.enabled_agents() {
        let mut live = cache.live.get(agent.as_str()).cloned().unwrap_or_else(|| LiveQuota {
            source: default_source(agent).into(),
            status: Some("not fetched yet".into()),
            ..LiveQuota::default()
        });
        if live.fetched_at_ms > 0 && now.saturating_sub(live.fetched_at_ms) > STALE_AFTER_MS {
            live.stale = true;
        }
        let local = store.agent_usage_stats(agent, cfg.agent(agent).chars_per_token, now).unwrap_or_default();
        agents.push(AgentUsage { agent, home: agent_home_display(paths, agent), live, local });
    }
    UsageSnapshot { agents, updated_at_ms: cache.updated_at_ms }
}

/// Fetches live quotas for enabled agents (or one specific agent) in parallel, updates cache,
/// and returns the merged snapshot.
pub fn refresh_snapshot(paths: &Paths, store: &Store, cfg: &Config, filter: Option<AgentKind>) -> UsageSnapshot {
    let enabled = cfg.enabled_agents();
    let targets: Vec<AgentKind> = match filter {
        Some(a) => vec![a],
        None => enabled.clone(),
    };
    let prev_cache = read_cache(paths);
    let mut handles = Vec::new();
    for agent in targets {
        let p = paths.clone();
        let c = cfg.clone();
        handles.push(thread::spawn(move || (agent, fetch_live(&p, &c, agent))));
    }

    let now = now_ms();
    let mut cache = prev_cache;
    for h in handles {
        if let Ok((agent, fresh)) = h.join() {
            let key = agent.as_str().to_string();
            let merged = merge_live(cache.live.get(&key), fresh);
            cache.live.insert(key, merged);
        }
    }
    cache.updated_at_ms = now;
    write_cache(paths, &cache);

    let mut agents = Vec::new();
    let list = match filter {
        Some(a) => vec![a],
        None => enabled,
    };
    for agent in list {
        let live = cache.live.get(agent.as_str()).cloned().unwrap_or_else(|| LiveQuota {
            source: default_source(agent).into(),
            ..LiveQuota::default()
        });
        let local = store.agent_usage_stats(agent, cfg.agent(agent).chars_per_token, now).unwrap_or_default();
        agents.push(AgentUsage { agent, home: agent_home_display(paths, agent), live, local });
    }
    UsageSnapshot { agents, updated_at_ms: now }
}

fn merge_live(prev: Option<&LiveQuota>, fresh: LiveQuota) -> LiveQuota {
    // If the fresh fetch succeeded (no error status), use it directly.
    if fresh.status.is_none() {
        return fresh;
    }
    // Otherwise keep the last known limits marked stale so the UI stays informative.
    if let Some(old) = prev.filter(|o| !o.limits.is_empty()) {
        LiveQuota {
            account: fresh.account.or_else(|| old.account.clone()),
            tier: fresh.tier.or_else(|| old.tier.clone()),
            source: fresh.source,
            limits: old.limits.clone(),
            fetched_at_ms: old.fetched_at_ms,
            stale: true,
            status: fresh.status,
            reset_credits: fresh.reset_credits.or(old.reset_credits),
        }
    } else {
        fresh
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
        AgentKind::Claude => fetch_claude_live(paths),
        AgentKind::Codex => fetch_codex_live(paths, cfg),
        AgentKind::Agy => fetch_agy_live(paths, cfg),
    }
}

// ---------- Claude ----------

fn fetch_claude_live(paths: &Paths) -> LiveQuota {
    let root = paths.claude_root();
    let mut out = LiveQuota { source: default_source(AgentKind::Claude).into(), ..LiveQuota::default() };

    let creds_path = root.join(".credentials.json");
    let creds: Option<Value> = fs::read_to_string(&creds_path).ok().and_then(|s| serde_json::from_str(&s).ok());
    let oauth = creds.as_ref().and_then(|v| v.get("claudeAiOauth"));
    let token = oauth.and_then(|o| o.get("accessToken")).and_then(Value::as_str).map(str::to_string);
    out.tier = oauth
        .and_then(|o| o.get("subscriptionType"))
        .and_then(Value::as_str)
        .map(capitalize_plan);

    // Optional email from `.claude.json` in frag's Claude home.
    if let Ok(s) = fs::read_to_string(root.join(".claude.json"))
        && let Ok(v) = serde_json::from_str::<Value>(&s)
    {
        out.account = v
            .pointer("/oauthAccount/emailAddress")
            .and_then(Value::as_str)
            .map(str::to_string);
    }

    let Some(token) = token.filter(|t| !t.is_empty()) else {
        out.status = Some("not signed in (run `frag login claude`)".into());
        return out;
    };

    let output = Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            "10",
            "-w",
            "\n%{http_code}",
            "-H",
            &format!("Authorization: Bearer {token}"),
            "-H",
            "anthropic-beta: oauth-2025-04-20",
            "-H",
            "Accept: application/json",
            CLAUDE_USAGE_URL,
        ])
        .stdin(Stdio::null())
        .output();

    let Ok(output) = output else {
        out.status = Some("curl unavailable".into());
        return out;
    };
    if !output.status.success() {
        out.status = Some("network error".into());
        return out;
    }

    let raw = String::from_utf8_lossy(&output.stdout);
    let (body, code_str) = raw.rsplit_once('\n').unwrap_or((&raw, ""));
    let code: u16 = code_str.trim().parse().unwrap_or(0);
    if code == 429 {
        out.status = Some("rate limited (429)".into());
        return out;
    }
    if code == 401 || code == 403 {
        out.status = Some("auth expired (run `frag login claude`)".into());
        return out;
    }
    if !(200..300).contains(&code) {
        out.status = Some(format!("HTTP {code}"));
        return out;
    }

    match parse_claude_usage(body) {
        Ok(limits) => {
            out.limits = limits;
            out.fetched_at_ms = now_ms();
            out.stale = false;
        }
        Err(msg) => out.status = Some(msg),
    }
    out
}

fn parse_claude_usage(body: &str) -> Result<Vec<QuotaWindow>, String> {
    let v: Value = serde_json::from_str(body).map_err(|_| "invalid JSON".to_string())?;
    let mut limits = Vec::new();
    for (key, label) in [("five_hour", "Session (5h)"), ("seven_day", "Weekly (7d)")] {
        if let Some(bucket) = v.get(key).and_then(Value::as_object)
            && let Some(util) = bucket.get("utilization").and_then(as_f64)
        {
            let percent = normalize_util(util);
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

    let bin = cfg.agent(AgentKind::Codex).binary.clone();
    let child = Command::new(&bin)
        .arg("app-server")
        .env("CODEX_HOME", &root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();

    let Ok(mut child) = child else {
        out.status = Some(format!("cannot run `{bin}`"));
        return out;
    };

    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        out.status = Some("app-server stdin failed".into());
        return out;
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        out.status = Some("app-server stdout failed".into());
        return out;
    };

    let (tx, rx) = mpsc::channel::<String>();
    thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let init_req = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"frag-usage","version":"1"}}}"#;
    let init_note = r#"{"jsonrpc":"2.0","method":"initialized","params":{}}"#;
    let read_req = r#"{"jsonrpc":"2.0","id":2,"method":"account/rateLimits/read","params":{}}"#;

    let ok_write = writeln!(stdin, "{init_req}")
        .and_then(|_| stdin.flush())
        .and_then(|_| {
            // Wait for id:1 reply (up to 6s).
            let _ = wait_rpc_id(&rx, 1, Duration::from_secs(6));
            writeln!(stdin, "{init_note}")
        })
        .and_then(|_| writeln!(stdin, "{read_req}"))
        .and_then(|_| stdin.flush())
        .is_ok();

    let reply = if ok_write { wait_rpc_id(&rx, 2, Duration::from_secs(8)) } else { None };
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();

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
    out.stale = false;
    out
}

fn wait_rpc_id(rx: &mpsc::Receiver<String>, target_id: i64, timeout: Duration) -> Option<Value> {
    let deadline = Instant::now() + timeout;
    while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
        let Ok(line) = rx.recv_timeout(rem) else { return None };
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        if v.get("id").and_then(Value::as_i64) == Some(target_id) {
            return Some(v);
        }
    }
    None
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
                percent: (used / 100.0).clamp(0.0, 1.0),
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

    let bin = cfg.agent(AgentKind::Agy).binary.clone();
    let child = Command::new(&bin)
        .args(["-p", "/usage", "--output-format", "json", "--log-file", "/dev/null"])
        .env("HOME", &home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();

    let Ok(mut child) = child else {
        out.status = Some(format!("cannot run `{bin}`"));
        return out;
    };

    let deadline = Instant::now() + Duration::from_secs(18);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                out.status = Some("agy /usage timeout".into());
                return out;
            }
        }
    }

    let Ok(output) = child.wait_with_output() else {
        out.status = Some("agy /usage failed".into());
        return out;
    };

    let body = String::from_utf8_lossy(&output.stdout);
    match parse_agy_usage(&body) {
        Ok(limits) => {
            out.limits = limits;
            out.fetched_at_ms = now_ms();
            out.stale = false;
        }
        Err(msg) => out.status = Some(msg),
    }
    out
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

fn parse_agy_usage(body: &str) -> Result<Vec<QuotaWindow>, String> {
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
                if pct <= 0.0 {
                    continue;
                }
                let win = b.get("window").and_then(Value::as_str).unwrap_or("").to_lowercase();
                let span = if win.contains("week") { "7d" } else { "5h" };
                limits.push(QuotaWindow {
                    label: format!("{short} {span}"),
                    percent: pct,
                    resets_at_ms: agy_bucket_reset_ms(b),
                });
            }
        }
    }

    Ok(limits)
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

fn normalize_util(u: f64) -> f64 {
    let frac = if u > 1.0 { u / 100.0 } else { u };
    frac.clamp(0.0, 1.0)
}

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
                                {"window": "weekly", "resetTime": "2026-12-09T11:03:00Z"}
                            ]
                        }
                    ]
                }
            }
        }"#;
        let limits = parse_agy_usage(body).unwrap();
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
}
