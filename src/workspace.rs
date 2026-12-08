//! Remote team workspace client (`frag-server`), Gate 1 privacy firewall pre-flight,
//! local SQLite note/session cache, exclusive rw session lock leases, and `frag server init`.

use crate::adapters;
use crate::config::{self, AccessRole, AutoPublishMode, Config, Paths, RemoteWorkspaceCfg};
use crate::memory::{frontmatter, slugify};
use crate::model::{AgentKind, ItemKind, ParsedItem, Role, SegmentMeta, TransferDoc, now_ms};
use crate::store::{IngestState, SharedSessionCacheRow, Store};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, SecondsFormat, Utc};
use frag_privacy::{CustomRule, Firewall, ScanOptions, ScanPolicy};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const DEFAULT_HTTP_TIMEOUT_SECS: u64 = 15;
const SEARCH_HTTP_TIMEOUT_SECS: u64 = 3;

/* ==================== SERVER API DTOS ==================== */

#[derive(Clone, Debug, Deserialize)]
pub struct MeResponse {
    pub authenticated: bool,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    pub setup_complete: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteWorkspaceSummary {
    pub id: String,
    pub name: String,
    pub secret_policy: String,
    pub auto_publish: String,
    #[serde(default)]
    pub extra_patterns: Vec<CustomRule>,
    #[serde(default)]
    pub embed_model: String,
    #[serde(default)]
    pub note_count: u64,
    #[serde(default)]
    pub topic_count: u64,
    #[serde(default)]
    pub token_count: u64,
    #[serde(default)]
    pub blocked_30d: u64,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteNoteRecord {
    pub id: String,
    pub workspace_id: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub body: String,
    pub kind: String,
    #[serde(default)]
    pub topics: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub projects: Vec<String>,
    pub status: String,
    #[serde(default)]
    pub author: String,
    #[serde(default = "default_confirmations")]
    pub confirmations: i32,
    #[serde(default = "default_version")]
    pub version: i64,
    #[serde(default)]
    pub supersedes: Vec<String>,
    #[serde(default)]
    pub verified_at: Option<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
}

fn default_confirmations() -> i32 {
    1
}

fn default_version() -> i64 {
    1
}

#[derive(Clone, Debug, Deserialize)]
pub struct RemoteSearchHit {
    pub id: String,
    pub workspace_id: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub kind: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub topics: Vec<String>,
    #[serde(default)]
    #[allow(dead_code)]
    pub tags: Vec<String>,
    #[serde(default)]
    #[allow(dead_code)]
    pub projects: Vec<String>,
    #[serde(default)]
    pub author: String,
    #[serde(default = "default_confirmations")]
    pub confirmations: i32,
    #[serde(default = "default_version")]
    #[allow(dead_code)]
    pub version: i64,
    #[serde(default)]
    pub verified_at: Option<String>,
    pub score: f64,
    #[serde(default)]
    pub snippet: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub updated_at: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct RemoteTopicSummary {
    pub slug: String,
    pub note_count: u64,
    pub verified_count: u64,
    pub session_count: u64,
    #[serde(default)]
    #[allow(dead_code)]
    pub updated_at: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    pub latest_updated_at: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct RemoteTopicBrief {
    pub topic: String,
    #[serde(default)]
    pub rules: Vec<RemoteNoteRecord>,
    #[serde(default)]
    pub decisions: Vec<RemoteNoteRecord>,
    #[serde(default)]
    pub gotchas: Vec<RemoteNoteRecord>,
    #[serde(default)]
    pub procedures: Vec<RemoteNoteRecord>,
    #[serde(default)]
    pub facts: Vec<RemoteNoteRecord>,
}

impl RemoteTopicBrief {
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
            && self.decisions.is_empty()
            && self.gotchas.is_empty()
            && self.procedures.is_empty()
            && self.facts.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TurnTimestamp {
    Epoch(i64),
    Iso(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSessionTurn {
    pub role: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ts: Option<TurnTimestamp>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct RemoteSessionSummary {
    pub id: String,
    #[allow(dead_code)]
    pub workspace_id: String,
    pub title: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub topics: Vec<String>,
    #[serde(default)]
    pub shared_by: String,
    pub access_mode: String,
    #[serde(default)]
    pub locked_by: Option<String>,
    #[serde(default)]
    pub lock_expires_at: Option<String>,
    pub version: i64,
    pub turn_count: usize,
    #[serde(default)]
    pub tools_included: bool,
    #[serde(default)]
    #[allow(dead_code)]
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct RemoteSessionRecord {
    pub id: String,
    #[allow(dead_code)]
    pub workspace_id: String,
    pub title: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub topics: Vec<String>,
    #[serde(default)]
    pub shared_by: String,
    pub access_mode: String,
    #[serde(default)]
    pub locked_by: Option<String>,
    #[serde(default)]
    pub lock_expires_at: Option<String>,
    pub version: i64,
    #[serde(default)]
    pub turns: Vec<RemoteSessionTurn>,
    #[serde(default)]
    pub tools_included: bool,
    #[serde(default)]
    #[allow(dead_code)]
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct RemoteLockGrant {
    pub lock_token: String,
    pub locked_by: String,
    pub lock_expires_at: String,
    pub version: i64,
}

/* ==================== LOCAL STATE & LOCK LEASES (0600) ==================== */

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLockLease {
    pub workspace: String,
    pub session_id: String,
    pub lock_token: String,
    pub locked_by: String,
    pub lock_expires_at: String,
    pub version: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceRuntimeMeta {
    pub secret_policy: String,
    pub auto_publish: String,
    pub extra_patterns: Vec<CustomRule>,
    pub last_notes_cursor: Option<String>,
    pub actor: Option<String>,
    pub last_synced_at: Option<i64>,
}

pub fn lock_leases_file(paths: &Paths) -> PathBuf {
    paths.data_dir.join("session-locks.json")
}

fn workspace_state_file(paths: &Paths) -> PathBuf {
    paths.data_dir.join("workspaces-state.json")
}

fn lease_key(workspace: &str, session_id: &str) -> String {
    format!("{workspace}:{session_id}")
}

fn write_private_0600(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("state.json");
    let nonce = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let tmp = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!(".{name}.tmp.{}.{nonce}", std::process::id()));
    let write_res = (|| -> Result<()> {
        let mut f = adapters::create_private(&tmp)
            .with_context(|| format!("creating private file {}", tmp.display()))?;
        f.write_all(content.as_bytes())?;
        f.flush()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err).with_context(|| format!("renaming {} to {}", tmp.display(), path.display()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("setting 0600 on {}", path.display()))?;
    }
    Ok(())
}

pub fn load_lock_leases(paths: &Paths) -> Result<BTreeMap<String, SessionLockLease>> {
    let file = lock_leases_file(paths);
    if !file.exists() {
        return Ok(BTreeMap::new());
    }
    let text = fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
    if text.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    let leases: BTreeMap<String, SessionLockLease> =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", file.display()))?;
    Ok(leases)
}

pub fn save_lock_lease(paths: &Paths, lease: SessionLockLease) -> Result<()> {
    let mut leases = load_lock_leases(paths)?;
    let key = lease_key(&lease.workspace, &lease.session_id);
    leases.insert(key, lease);
    let json = serde_json::to_string_pretty(&leases)?;
    write_private_0600(&lock_leases_file(paths), &json)
}

pub fn get_lock_lease(
    paths: &Paths,
    workspace: &str,
    session_id: &str,
) -> Result<Option<SessionLockLease>> {
    let leases = load_lock_leases(paths)?;
    Ok(leases.get(&lease_key(workspace, session_id)).cloned())
}

pub fn remove_lock_lease(paths: &Paths, workspace: &str, session_id: &str) -> Result<bool> {
    let file = lock_leases_file(paths);
    if !file.exists() {
        return Ok(false);
    }
    let mut leases = load_lock_leases(paths)?;
    let removed = leases.remove(&lease_key(workspace, session_id)).is_some();
    if removed {
        let json = serde_json::to_string_pretty(&leases)?;
        write_private_0600(&file, &json)?;
    }
    Ok(removed)
}

fn remove_workspace_leases(paths: &Paths, workspace: &str) -> Result<()> {
    let file = lock_leases_file(paths);
    if !file.exists() {
        return Ok(());
    }
    let mut leases = load_lock_leases(paths)?;
    let before = leases.len();
    leases.retain(|_, v| v.workspace != workspace);
    if leases.len() != before {
        let json = serde_json::to_string_pretty(&leases)?;
        write_private_0600(&file, &json)?;
    }
    Ok(())
}

pub fn load_workspace_states(paths: &Paths) -> BTreeMap<String, WorkspaceRuntimeMeta> {
    let file = workspace_state_file(paths);
    let Ok(text) = fs::read_to_string(&file) else {
        return BTreeMap::new();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

pub fn load_workspace_state(paths: &Paths, workspace: &str) -> WorkspaceRuntimeMeta {
    load_workspace_states(paths)
        .remove(workspace)
        .unwrap_or_default()
}

fn save_workspace_state(
    paths: &Paths,
    workspace: &str,
    meta: WorkspaceRuntimeMeta,
) -> Result<()> {
    let mut all = load_workspace_states(paths);
    all.insert(workspace.to_string(), meta);
    let json = serde_json::to_string_pretty(&all)?;
    write_private_0600(&workspace_state_file(paths), &json)
}

fn remove_workspace_state(paths: &Paths, workspace: &str) -> Result<()> {
    let file = workspace_state_file(paths);
    if !file.exists() {
        return Ok(());
    }
    let mut all = load_workspace_states(paths);
    if all.remove(workspace).is_some() {
        let json = serde_json::to_string_pretty(&all)?;
        write_private_0600(&file, &json)?;
    }
    Ok(())
}

/* ==================== URL VALIDATION & CURL HTTP CLIENT ==================== */

/// Validates a workspace hub URL and enforces HTTPS for non-loopback hosts unless
/// `allow_insecure_http` is true.
pub fn validate_server_url(raw: &str, allow_insecure_http: bool) -> Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        bail!("workspace URL cannot be empty");
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("workspace URL contains invalid whitespace or control characters");
    }

    let (is_https, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (false, r)
    } else {
        bail!("invalid workspace URL '{trimmed}' (expected https:// or http://)");
    };

    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        bail!("workspace URL '{trimmed}' is missing a host");
    }
    if authority.contains('@') {
        bail!("workspace URL must not embed credentials");
    }

    let host = extract_authority_host(authority)?;
    if !is_https && !is_loopback_host(host) && !allow_insecure_http {
        bail!(
            "refusing plain http:// URL for non-loopback host '{host}' (use https:// or pass --allow-insecure-http)"
        );
    }

    Ok(trimmed.to_string())
}

fn extract_authority_host(authority: &str) -> Result<&str> {
    if let Some(after_open) = authority.strip_prefix('[') {
        let Some(close) = after_open.find(']') else {
            bail!("invalid IPv6 host in URL authority '{authority}'");
        };
        let host = &authority[..=close + 1];
        let tail = &after_open[close + 1..];
        if !tail.is_empty() && !tail.starts_with(':') {
            bail!("invalid port in URL authority '{authority}'");
        }
        return Ok(host);
    }
    let host = match authority.rsplit_once(':') {
        Some((h, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => h,
        Some((_, _)) => bail!("invalid port in URL authority '{authority}'"),
        None => authority,
    };
    if host.is_empty() {
        bail!("workspace URL is missing a host");
    }
    Ok(host)
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host == "127.0.0.1"
        || host.eq_ignore_ascii_case("[::1]")
}

fn pct_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn validate_path_segment(label: &str, raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.chars().any(char::is_control)
    {
        bail!("invalid {label}: '{raw}'");
    }
    Ok(trimmed.to_string())
}

fn escape_curl_config_str(s: &str) -> Result<String> {
    if s.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
        bail!("invalid control character in curl parameter");
    }
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            _ => out.push(ch),
        }
    }
    Ok(out)
}

struct PrivateTempFile {
    path: PathBuf,
}

impl PrivateTempFile {
    fn write_json(bytes: &[u8]) -> Result<Self> {
        let dir = std::env::temp_dir();
        for _ in 0..8 {
            let name = format!("frag-ws-{}-{}.json", std::process::id(), uuid::Uuid::new_v4());
            let path = dir.join(name);
            match adapters::create_private(&path) {
                Ok(mut f) => {
                    f.write_all(bytes)?;
                    f.flush()?;
                    return Ok(Self { path });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e).with_context(|| format!("creating temp payload {}", path.display())),
            }
        }
        bail!("could not allocate temporary payload file")
    }
}

impl Drop for PrivateTempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[derive(Clone, Copy)]
struct HttpTarget<'a> {
    url: &'a str,
    token: &'a str,
    ca_cert: Option<&'a str>,
    allow_insecure_http: bool,
    timeout_secs: u64,
}

fn curl_request(
    target: HttpTarget<'_>,
    method: &str,
    path_and_query: &str,
    body: Option<&Value>,
) -> Result<(u16, String)> {
    let base = validate_server_url(target.url, target.allow_insecure_http)?;
    let token = target.token.trim();
    if token.is_empty() {
        bail!("missing workspace token");
    }
    if token.chars().any(|c| c.is_control()) {
        bail!("workspace token contains invalid control characters");
    }
    let full_url = format!("{base}{path_and_query}");
    let proto_spec = if base.starts_with("http://") {
        "=https,http"
    } else {
        "=https"
    };

    let payload_file = match body {
        Some(v) => {
            let json_bytes = serde_json::to_vec(v)?;
            Some(PrivateTempFile::write_json(&json_bytes)?)
        }
        None => None,
    };

    let mut cfg_lines = Vec::new();
    cfg_lines.push(format!("url = \"{}\"", escape_curl_config_str(&full_url)?));
    cfg_lines.push(format!("request = \"{}\"", escape_curl_config_str(method)?));
    cfg_lines.push(format!(
        "header = \"Authorization: Bearer {}\"",
        escape_curl_config_str(token)?
    ));
    cfg_lines.push("header = \"Accept: application/json\"".to_string());
    if let Some(ca) = target.ca_cert.map(str::trim).filter(|s| !s.is_empty()) {
        let expanded = expand_tilde(ca);
        cfg_lines.push(format!("cacert = \"{}\"", escape_curl_config_str(&expanded)?));
    }
    if let Some(ref pf) = payload_file {
        cfg_lines.push("header = \"Content-Type: application/json\"".to_string());
        let p_str = pf.path.to_string_lossy();
        cfg_lines.push(format!(
            "data-binary = \"@{}\"",
            escape_curl_config_str(&p_str)?
        ));
    }
    let mut cfg_stdin = cfg_lines.join("\n");
    cfg_stdin.push('\n');

    let mut child = Command::new("curl")
        .args([
            "-sS",
            "--proto",
            proto_spec,
            "--max-redirs",
            "0",
            "--connect-timeout",
            "5",
            "--max-time",
            &target.timeout_secs.max(1).to_string(),
            "-w",
            "\n%{http_code}",
            "--config",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to run curl")?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(cfg_stdin.as_bytes())?;
    }
    let output = child.wait_with_output().context("waiting for curl")?;
    if !output.status.success() {
        let err_msg = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if err_msg.is_empty() {
            bail!("HTTP request to {base} failed (curl exit {})", output.status);
        }
        bail!("HTTP request to {base} failed: {err_msg}");
    }

    let raw = String::from_utf8_lossy(&output.stdout);
    let (resp_body, code_str) = raw.rsplit_once('\n').unwrap_or((&raw, ""));
    let status: u16 = code_str
        .trim()
        .parse()
        .with_context(|| format!("invalid HTTP status from curl: '{}'", code_str.trim()))?;
    Ok((status, resp_body.to_string()))
}

fn expand_tilde(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return format!("{home}/{rest}");
    }
    path.to_string()
}

fn parse_api_error(status: u16, body: &str) -> anyhow::Error {
    if let Ok(val) = serde_json::from_str::<Value>(body) {
        let code = val.get("error").and_then(Value::as_str).unwrap_or("");
        let msg = val.get("message").and_then(Value::as_str).unwrap_or("");
        match status {
            401 => {
                let detail = if msg.is_empty() { "invalid or expired token" } else { msg };
                return anyhow::anyhow!("authentication failed (401): {detail}");
            }
            403 => {
                let detail = if msg.is_empty() { "forbidden" } else { msg };
                return anyhow::anyhow!("permission denied (403): {detail}");
            }
            409 => {
                if code == "version_conflict" {
                    let cur = val.get("current_version").and_then(Value::as_i64).unwrap_or(0);
                    return anyhow::anyhow!(
                        "version conflict (409): server is at version {cur}; pull/sync before retrying"
                    );
                }
                let detail = if msg.is_empty() { code } else { msg };
                return anyhow::anyhow!("conflict (409): {detail}");
            }
            422 if code == "secret_detected" => {
                let mut refs = Vec::new();
                if let Some(arr) = val.get("findings").and_then(Value::as_array) {
                    for f in arr {
                        let rule = f.get("rule").and_then(Value::as_str).unwrap_or("secret");
                        let line = f.get("line").and_then(Value::as_u64).unwrap_or(1);
                        refs.push(format!("{rule} (line {line})"));
                    }
                }
                let summary = if refs.is_empty() {
                    "secret detected".to_string()
                } else {
                    refs.join(", ")
                };
                return anyhow::anyhow!(
                    "rejected by server Gate 2 firewall (422 secret_detected): {summary}"
                );
            }
            423 => {
                let holder = val.get("locked_by").and_then(Value::as_str).unwrap_or("another user");
                let until = val.get("lock_expires_at").and_then(Value::as_str).unwrap_or("unknown");
                return anyhow::anyhow!(
                    "session is locked (423) by @{holder} until {until}"
                );
            }
            _ => {
                if !msg.is_empty() {
                    return anyhow::anyhow!("server error ({status} {code}): {msg}");
                }
                if !code.is_empty() {
                    return anyhow::anyhow!("server error ({status}): {code}");
                }
            }
        }
    }
    let snippet: String = body.trim().chars().take(200).collect();
    if snippet.is_empty() {
        anyhow::anyhow!("server returned HTTP {status}")
    } else {
        anyhow::anyhow!("server returned HTTP {status}: {snippet}")
    }
}

fn ensure_success(status: u16, body: &str) -> Result<()> {
    if (200..300).contains(&status) {
        Ok(())
    } else {
        Err(parse_api_error(status, body))
    }
}

fn target_for<'a>(
    ws: &'a RemoteWorkspaceCfg,
    token: &'a str,
    timeout_secs: u64,
) -> HttpTarget<'a> {
    HttpTarget {
        url: &ws.url,
        token,
        ca_cert: ws.ca_cert.as_deref(),
        allow_insecure_http: ws.allow_insecure_http,
        timeout_secs,
    }
}

fn find_remote_and_token<'a>(
    paths: &Paths,
    cfg: &'a Config,
    ws_name: &str,
) -> Result<(&'a RemoteWorkspaceCfg, String)> {
    let ws = cfg
        .workspaces
        .remote
        .iter()
        .find(|w| w.name == ws_name)
        .with_context(|| format!("remote workspace '{ws_name}' is not configured (run `frag workspace join` first)"))?;
    let tokens = config::load_workspace_tokens(paths);
    let token = tokens
        .get(ws_name)
        .cloned()
        .filter(|t| !t.trim().is_empty())
        .with_context(|| format!("missing token for workspace '{ws_name}' in {}", paths.workspace_tokens_file().display()))?;
    Ok((ws, token))
}

/* ==================== GATE 1 FIREWALL ==================== */

pub fn build_firewall(extra_patterns: &[CustomRule], local_redact_patterns: &[String]) -> Firewall {
    let mut extra = extra_patterns.to_vec();
    for (i, pattern) in local_redact_patterns.iter().enumerate() {
        if !pattern.trim().is_empty() {
            extra.push(CustomRule {
                name: format!("local_redact_{i}"),
                pattern: pattern.clone(),
            });
        }
    }
    Firewall::new(ScanOptions {
        extra_patterns: extra,
        detect_high_entropy: true,
        strip_local_paths: true,
        strip_origin_session: true,
    })
}

fn firewall_for_workspace(paths: &Paths, cfg: &Config, ws_name: &str) -> Firewall {
    let meta = load_workspace_state(paths, ws_name);
    build_firewall(&meta.extra_patterns, &cfg.memory.redact_patterns)
}

#[derive(Clone, Debug)]
pub struct PublishNoteInput {
    pub title: String,
    pub description: String,
    pub body: String,
    pub kind: String,
    pub topics: Vec<String>,
    pub tags: Vec<String>,
    pub projects: Vec<String>,
    pub supersedes: Vec<String>,
    pub redact: bool,
}

#[derive(Clone, Debug)]
pub struct PublishOutcome {
    pub dry_run: bool,
    pub redacted_count: usize,
    pub stripped_count: usize,
    pub sanitized_title: String,
    pub sanitized_body: String,
    pub note: Option<RemoteNoteRecord>,
}

/// Runs Gate 1 (`frag_privacy::Firewall`) on all note fields BEFORE any HTTP call.
/// Under `Strict` (`!input.redact`), aborts with rule+line findings only (never raw secret!).
pub fn scan_note_gate1(
    fw: &Firewall,
    input: &PublishNoteInput,
) -> Result<(PublishNoteInput, usize, usize)> {
    let policy = if input.redact {
        ScanPolicy::Redact
    } else {
        ScanPolicy::Strict
    };

    let mut blocked: Vec<String> = Vec::new();
    let mut redacted_count = 0usize;
    let mut stripped_count = 0usize;

    let mut scan_field = |field: &str, text: &str| -> String {
        let rep = fw.scan(text, policy);
        stripped_count += rep.stripped.len();
        redacted_count += rep.findings.len();
        if !rep.allowed {
            for f in &rep.findings {
                blocked.push(format!("{field}: {} (line {})", f.rule, f.line));
            }
        }
        rep.sanitized
    };

    let title = scan_field("title", input.title.trim());
    let description = scan_field("description", input.description.trim());
    let body = scan_field("body", &input.body);
    let topics: Vec<String> = input
        .topics
        .iter()
        .map(|t| scan_field("topics", t.trim()))
        .filter(|s| !s.is_empty())
        .collect();
    let tags: Vec<String> = input
        .tags
        .iter()
        .map(|t| scan_field("tags", t.trim()))
        .filter(|s| !s.is_empty())
        .collect();
    let projects: Vec<String> = input
        .projects
        .iter()
        .map(|p| scan_field("projects", p.trim()))
        .filter(|s| !s.is_empty())
        .collect();

    if !blocked.is_empty() {
        bail!(
            "Gate 1 firewall blocked upload (strict mode): {}; remove secrets or pass --redact",
            blocked.join(", ")
        );
    }

    if title.trim().is_empty() || body.trim().is_empty() {
        bail!("note title and body are required");
    }

    Ok((
        PublishNoteInput {
            title,
            description,
            body,
            kind: input.kind.clone(),
            topics,
            tags,
            projects,
            supersedes: input.supersedes.clone(),
            redact: input.redact,
        },
        redacted_count,
        stripped_count,
    ))
}

#[derive(Clone, Debug)]
pub struct SanitizedSession {
    pub title: String,
    pub summary: String,
    pub topics: Vec<String>,
    pub turns: Vec<RemoteSessionTurn>,
    pub redacted_count: usize,
    pub stripped_count: usize,
}

/// Runs Gate 1 (`frag_privacy::Firewall`) on session fields and every turn BEFORE any HTTP call.
pub fn scan_session_gate1(
    fw: &Firewall,
    title: &str,
    summary: &str,
    topics: &[String],
    turns: &[RemoteSessionTurn],
    redact: bool,
) -> Result<SanitizedSession> {
    let policy = if redact {
        ScanPolicy::Redact
    } else {
        ScanPolicy::Strict
    };

    let mut blocked: Vec<String> = Vec::new();
    let mut redacted_count = 0usize;
    let mut stripped_count = 0usize;

    let mut scan_field = |field: &str, text: &str| -> String {
        let rep = fw.scan(text, policy);
        stripped_count += rep.stripped.len();
        redacted_count += rep.findings.len();
        if !rep.allowed {
            for f in &rep.findings {
                blocked.push(format!("{field}: {} (line {})", f.rule, f.line));
            }
        }
        rep.sanitized
    };

    let s_title = scan_field("title", title.trim());
    let s_summary = scan_field("summary", summary.trim());
    let s_topics: Vec<String> = topics
        .iter()
        .map(|t| scan_field("topics", t.trim()))
        .filter(|s| !s.is_empty())
        .collect();

    let mut s_turns = Vec::with_capacity(turns.len());
    for (idx, t) in turns.iter().enumerate() {
        let label = format!("turn {}", idx + 1);
        let text = scan_field(&label, &t.text);
        s_turns.push(RemoteSessionTurn {
            role: t.role.clone(),
            text,
            ts: t.ts.clone(),
        });
    }

    if !blocked.is_empty() {
        bail!(
            "Gate 1 firewall blocked session upload (strict mode): {}; remove secrets or pass --redact",
            blocked.join(", ")
        );
    }

    if s_title.trim().is_empty() {
        bail!("session title cannot be empty");
    }

    Ok(SanitizedSession {
        title: s_title,
        summary: s_summary,
        topics: s_topics,
        turns: s_turns,
        redacted_count,
        stripped_count,
    })
}

/* ==================== WORKSPACE JOIN / LS / SYNC / RM ==================== */

#[derive(Clone, Debug)]
pub struct JoinOpts {
    pub url: String,
    pub workspace: String,
    pub token: String,
    pub topics: Vec<String>,
    pub projects: Vec<String>,
    pub ca_cert: Option<String>,
    pub allow_insecure_http: bool,
}

#[derive(Clone, Debug)]
pub struct JoinResult {
    pub workspace: String,
    pub url: String,
    pub role: String,
    pub actor: String,
    pub auto_publish: AutoPublishMode,
    pub notes_synced: usize,
    pub sessions_synced: usize,
}

#[derive(Clone, Debug, Default)]
pub struct SyncWorkspaceReport {
    pub workspace: String,
    pub notes_synced: usize,
    pub sessions_synced: usize,
}

pub fn join_workspace(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    opts: JoinOpts,
) -> Result<JoinResult> {
    let ws_id = validate_path_segment("workspace id", &opts.workspace)?
        .to_ascii_lowercase();
    let url = validate_server_url(&opts.url, opts.allow_insecure_http)?;
    let token = opts.token.trim();
    if token.is_empty() {
        bail!("--token is required");
    }
    let ca_cert = opts
        .ca_cert
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let tmp_cfg = RemoteWorkspaceCfg {
        name: ws_id.clone(),
        url: url.clone(),
        topics: normalize_list(&opts.topics, true),
        projects: normalize_list(&opts.projects, false),
        auto_sync_mins: 5,
        role: AccessRole::Ro.as_str().to_string(),
        auto_publish: AutoPublishMode::Live,
        ca_cert,
        allow_insecure_http: opts.allow_insecure_http,
    };

    let target = target_for(&tmp_cfg, token, DEFAULT_HTTP_TIMEOUT_SECS);
    let (status, me_body) = curl_request(target, "GET", "/admin/api/me", None)?;
    ensure_success(status, &me_body)?;
    let me: MeResponse = serde_json::from_str(&me_body)
        .context("parsing /admin/api/me response")?;
    if !me.authenticated {
        bail!("workspace token was rejected by server (/admin/api/me)");
    }
    if let Some(ref scoped_ws) = me.workspace_id
        && scoped_ws != &ws_id
    {
        bail!("token is scoped to workspace '{scoped_ws}', not '{ws_id}'");
    }
    let role_str = me
        .role
        .as_deref()
        .and_then(AccessRole::parse)
        .map(AccessRole::as_str)
        .unwrap_or("ro")
        .to_string();
    let actor = me.username.unwrap_or_else(|| "member".to_string());

    let (ws_st, ws_body) = curl_request(target, "GET", "/admin/api/workspaces", None)?;
    ensure_success(ws_st, &ws_body)?;
    let ws_val: Value = serde_json::from_str(&ws_body)
        .context("parsing /admin/api/workspaces response")?;
    let summaries: Vec<RemoteWorkspaceSummary> = ws_val
        .get("workspaces")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .context("decoding workspace summary list")?
        .unwrap_or_default();
    let summary = summaries
        .into_iter()
        .find(|w| w.id == ws_id)
        .with_context(|| format!("workspace '{ws_id}' not accessible with this token"))?;

    let auto_publish = AutoPublishMode::parse(&summary.auto_publish).unwrap_or_default();
    let final_cfg = RemoteWorkspaceCfg {
        role: role_str.clone(),
        auto_publish,
        ..tmp_cfg
    };

    config::save_workspace_token(paths, &ws_id, token)?;
    config::save_remote_workspace(paths, &final_cfg)?;
    save_workspace_state(
        paths,
        &ws_id,
        WorkspaceRuntimeMeta {
            secret_policy: summary.secret_policy,
            auto_publish: summary.auto_publish,
            extra_patterns: summary.extra_patterns,
            last_notes_cursor: None,
            actor: Some(actor.clone()),
            last_synced_at: None,
        },
    )?;

    let mut refreshed_cfg = cfg.clone();
    if let Some(existing) = refreshed_cfg
        .workspaces
        .remote
        .iter_mut()
        .find(|w| w.name == ws_id)
    {
        *existing = final_cfg.clone();
    } else {
        refreshed_cfg.workspaces.remote.push(final_cfg.clone());
    }

    let sync_rep = sync_workspace_with_token(store, paths, &final_cfg, token)?;

    Ok(JoinResult {
        workspace: ws_id,
        url,
        role: role_str,
        actor,
        auto_publish,
        notes_synced: sync_rep.notes_synced,
        sessions_synced: sync_rep.sessions_synced,
    })
}

pub fn sync_all_workspaces(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    name: Option<&str>,
) -> Result<Vec<SyncWorkspaceReport>> {
    if let Some(target_name) = name {
        let (ws, token) = find_remote_and_token(paths, cfg, target_name)?;
        return Ok(vec![sync_workspace_with_token(store, paths, ws, &token)?]);
    }
    let tokens = config::load_workspace_tokens(paths);
    let mut reports = Vec::new();
    for ws in &cfg.workspaces.remote {
        let token = tokens
            .get(&ws.name)
            .cloned()
            .filter(|t| !t.trim().is_empty())
            .with_context(|| format!("missing token for workspace '{}'", ws.name))?;
        reports.push(sync_workspace_with_token(store, paths, ws, &token)?);
    }
    Ok(reports)
}

pub fn sync_workspace_with_token(
    store: &Store,
    paths: &Paths,
    ws: &RemoteWorkspaceCfg,
    token: &str,
) -> Result<SyncWorkspaceReport> {
    let ws_id = validate_path_segment("workspace", &ws.name)?;
    let target = target_for(ws, token, DEFAULT_HTTP_TIMEOUT_SECS);
    let mut runtime = load_workspace_state(paths, &ws_id);

    // Refresh workspace firewall policy / extra_patterns when accessible.
    if let Ok((st, body)) = curl_request(target, "GET", "/admin/api/workspaces", None)
        && (200..300).contains(&st)
        && let Ok(val) = serde_json::from_str::<Value>(&body)
        && let Some(arr) = val.get("workspaces").and_then(Value::as_array)
    {
        for item in arr {
            if let Ok(sum) = serde_json::from_value::<RemoteWorkspaceSummary>(item.clone())
                && sum.id == ws_id
            {
                runtime.secret_policy = sum.secret_policy;
                runtime.auto_publish = sum.auto_publish;
                runtime.extra_patterns = sum.extra_patterns;
                break;
            }
        }
    }

    const NOTES_PAGE_LIMIT: usize = 1000;
    let topic_filters: Vec<Option<&str>> = if ws.topics.is_empty() {
        vec![None]
    } else {
        ws.topics.iter().map(|t| Some(t.as_str())).collect()
    };

    // Fetch notes (either per subscribed topic or full workspace), paginating forward.
    let mut seen_note_ids = HashSet::new();
    let mut notes_synced = 0usize;
    let mut max_cursor = runtime.last_notes_cursor.clone();

    for topic in topic_filters {
        let mut page_since = runtime
            .last_notes_cursor
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        loop {
            let mut path = format!(
                "/v1/workspaces/{}/notes?status=all&order=asc&limit={NOTES_PAGE_LIMIT}",
                pct_encode(&ws_id)
            );
            if let Some(t) = topic {
                path.push_str(&format!("&topic={}", pct_encode(t)));
            }
            if let Some(ref cur) = page_since {
                path.push_str(&format!("&since={}", pct_encode(cur)));
            }
            let (st, body) = curl_request(target, "GET", &path, None)?;
            ensure_success(st, &body)?;
            let resp: Value =
                serde_json::from_str(&body).context("parsing workspace notes response")?;
            let notes: Vec<RemoteNoteRecord> = resp
                .get("notes")
                .cloned()
                .map(serde_json::from_value)
                .transpose()?
                .unwrap_or_default();

            let mut batch_max_updated: Option<String> = None;
            for note in &notes {
                batch_max_updated = pick_newer_rfc3339(batch_max_updated, &note.updated_at);
                if seen_note_ids.insert(note.id.clone()) {
                    cache_remote_note(store, &ws_id, note)?;
                    notes_synced += 1;
                }
            }
            if let Some(ref bm) = batch_max_updated {
                max_cursor = pick_newer_rfc3339(max_cursor, bm);
            }
            if let Some(cur) = resp.get("cursor").and_then(Value::as_str) {
                max_cursor = pick_newer_rfc3339(max_cursor, cur);
            }

            if notes.len() < NOTES_PAGE_LIMIT {
                break;
            }
            let Some(next_since) = batch_max_updated else {
                break;
            };
            let advanced = match page_since.as_deref() {
                None => true,
                Some(prev) => parse_rfc3339_gt(&next_since, prev),
            };
            if !advanced {
                break;
            }
            page_since = Some(next_since);
        }
    }

    // Fetch shared sessions metadata and refresh cached turns when version/updated_at advances.
    let sess_path = format!("/v1/workspaces/{}/sessions", pct_encode(&ws_id));
    let (st, s_body) = curl_request(target, "GET", &sess_path, None)?;
    ensure_success(st, &s_body)?;
    let s_val: Value = serde_json::from_str(&s_body).context("parsing workspace sessions response")?;
    let summaries: Vec<RemoteSessionSummary> = s_val
        .get("sessions")
        .cloned()
        .map(serde_json::from_value)
        .transpose()?
        .unwrap_or_default();

    let mut sessions_synced = 0usize;
    for sum in summaries {
        let updated_ms = parse_rfc3339_ms(&sum.updated_at).unwrap_or_else(now_ms);
        let existing = store.get_shared_session_cache(&sum.id)?;
        let needs_full = match existing.as_ref() {
            None => true,
            Some(row) => {
                row.workspace != ws_id
                    || row.version != sum.version
                    || row.updated_at != updated_ms
                    || turns_json_is_empty(&row.turns_json)
            }
        };
        if needs_full {
            let detail_path = format!(
                "/v1/workspaces/{}/sessions/{}",
                pct_encode(&ws_id),
                pct_encode(&sum.id)
            );
            let (dst, d_body) = curl_request(target, "GET", &detail_path, None)?;
            ensure_success(dst, &d_body)?;
            let rec: RemoteSessionRecord =
                serde_json::from_str(&d_body).context("parsing shared session detail")?;
            cache_remote_session_record(store, &ws_id, &rec)?;
        } else if let Some(mut row) = existing {
            row.locked_by = sum.locked_by;
            row.lock_expires_at = sum
                .lock_expires_at
                .as_deref()
                .and_then(parse_rfc3339_ms);
            store.upsert_shared_session_cache(&row)?;
        }
        sessions_synced += 1;
    }

    runtime.last_notes_cursor = max_cursor;
    runtime.last_synced_at = Some(now_ms());
    save_workspace_state(paths, &ws_id, runtime)?;

    Ok(SyncWorkspaceReport {
        workspace: ws_id,
        notes_synced,
        sessions_synced,
    })
}

pub fn remove_workspace(store: &Store, paths: &Paths, cfg: &Config, name: &str) -> Result<()> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        bail!("workspace name cannot be empty");
    }
    let in_cfg = cfg.workspaces.remote.iter().any(|w| w.name == trimmed);
    let in_tokens = config::load_workspace_tokens(paths).contains_key(trimmed);
    let cached_notes: i64 = store.conn.query_row(
        "SELECT COUNT(*) FROM memory_pages WHERE workspace = ?1",
        [trimmed],
        |r| r.get(0),
    )?;
    let cached_sess: i64 = store.conn.query_row(
        "SELECT COUNT(*) FROM shared_sessions_cache WHERE workspace = ?1",
        [trimmed],
        |r| r.get(0),
    )?;

    if !in_cfg && !in_tokens && cached_notes == 0 && cached_sess == 0 {
        bail!("workspace '{trimmed}' is not configured");
    }

    config::remove_remote_workspace(paths, trimmed)?;
    config::remove_workspace_token(paths, trimmed)?;
    remove_workspace_leases(paths, trimmed)?;
    remove_workspace_state(paths, trimmed)?;

    let tx = store.immediate_tx()?;
    tx.execute("DELETE FROM memory_pages WHERE workspace = ?1", [trimmed])?;
    tx.execute("DELETE FROM shared_sessions_cache WHERE workspace = ?1", [trimmed])?;
    tx.commit()?;
    Ok(())
}

/* ==================== NOTE CACHE, PUBLISH, SEARCH, TOPICS ==================== */

pub fn cache_remote_note(store: &Store, ws_name: &str, note: &RemoteNoteRecord) -> Result<()> {
    let path = format!("remote/{ws_name}/{}", note.id);
    let scope = if note.projects.is_empty() {
        format!("ws:{ws_name}")
    } else {
        format!("project:{}", slugify(&note.projects[0]))
    };
    let pinned = note.verified_at.is_some() || note.kind.eq_ignore_ascii_case("rule");
    let created_at = parse_rfc3339_ms(&note.created_at).unwrap_or_else(now_ms);
    let modified_at = parse_rfc3339_ms(&note.updated_at).unwrap_or(created_at);
    let verified_at = note
        .verified_at
        .as_deref()
        .and_then(parse_rfc3339_ms);
    let tags_text = note.tags.join(" ");
    let topics_text = note.topics.join(" ");
    let semantic_text = format!(
        "{}\n{}\n{}\n{}\n{}",
        note.title, note.description, tags_text, topics_text, note.body
    );
    let content_hash = fnv1a_128_hex(semantic_text.as_bytes());
    let folded_text = frontmatter::fold_text(&semantic_text);

    let tx = store.immediate_tx()?;
    tx.execute(
        "INSERT INTO memory_pages (
           path, id, tier, title, description, kind, scope, agent, status, pinned, is_index,
           created_at, modified_at, expires_at, mtime, size, content_hash, origin_session,
           tags_text, body, folded_text, workspace, author, confirmations, remote_version, verified_at
         ) VALUES (?1,?2,'curated',?3,?4,?5,?6,'any',?7,?8,0,?9,?10,NULL,?10,?11,?12,NULL,?13,?14,?15,?16,?17,?18,?19,?20)
         ON CONFLICT(path) DO UPDATE SET
           id = excluded.id,
           title = excluded.title,
           description = excluded.description,
           kind = excluded.kind,
           scope = excluded.scope,
           status = excluded.status,
           pinned = excluded.pinned,
           created_at = excluded.created_at,
           modified_at = excluded.modified_at,
           mtime = excluded.mtime,
           size = excluded.size,
           content_hash = excluded.content_hash,
           tags_text = excluded.tags_text,
           body = excluded.body,
           folded_text = excluded.folded_text,
           workspace = excluded.workspace,
           author = excluded.author,
           confirmations = excluded.confirmations,
           remote_version = excluded.remote_version,
           verified_at = excluded.verified_at",
        params![
            path,
            note.id,
            note.title,
            note.description,
            note.kind,
            scope,
            note.status,
            i64::from(pinned),
            created_at,
            modified_at,
            note.body.len() as i64,
            content_hash,
            tags_text,
            note.body,
            folded_text,
            ws_name,
            note.author,
            i64::from(note.confirmations),
            note.version,
            verified_at,
        ],
    )?;

    tx.execute("DELETE FROM memory_tags WHERE page_path = ?1", [&path])?;
    for tag in &note.tags {
        let clean = tag.trim().to_ascii_lowercase();
        if !clean.is_empty() {
            tx.execute(
                "INSERT OR IGNORE INTO memory_tags (page_path, tag) VALUES (?1, ?2)",
                params![path, clean],
            )?;
        }
    }

    tx.execute("DELETE FROM memory_projects WHERE page_path = ?1", [&path])?;
    for proj in &note.projects {
        let clean = proj.trim().to_ascii_lowercase();
        if !clean.is_empty() {
            tx.execute(
                "INSERT OR IGNORE INTO memory_projects (page_path, project_key) VALUES (?1, ?2)",
                params![path, clean],
            )?;
        }
    }

    tx.execute("DELETE FROM memory_topics WHERE page_path = ?1", [&path])?;
    for topic in &note.topics {
        let clean = topic.trim().to_ascii_lowercase();
        if !clean.is_empty() {
            tx.execute(
                "INSERT OR IGNORE INTO memory_topics (page_path, topic) VALUES (?1, ?2)",
                params![path, clean],
            )?;
        }
    }

    tx.commit()?;
    Ok(())
}

pub fn cache_remote_session_record(
    store: &Store,
    ws_name: &str,
    rec: &RemoteSessionRecord,
) -> Result<()> {
    let row = SharedSessionCacheRow {
        id: rec.id.clone(),
        workspace: ws_name.to_string(),
        title: rec.title.clone(),
        summary: rec.summary.clone(),
        topics_json: serde_json::to_string(&rec.topics)?,
        shared_by: rec.shared_by.clone(),
        access_mode: rec.access_mode.clone(),
        locked_by: rec.locked_by.clone(),
        lock_expires_at: rec
            .lock_expires_at
            .as_deref()
            .and_then(parse_rfc3339_ms),
        version: rec.version,
        turns_json: serde_json::to_string(&rec.turns)?,
        tools_included: rec.tools_included,
        updated_at: parse_rfc3339_ms(&rec.updated_at).unwrap_or_else(now_ms),
    };
    store.upsert_shared_session_cache(&row)
}

pub fn publish_note(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    ws_name: &str,
    input: PublishNoteInput,
    dry_run: bool,
) -> Result<PublishOutcome> {
    let (ws, token) = find_remote_and_token(paths, cfg, ws_name)?;
    let _ = validate_server_url(&ws.url, ws.allow_insecure_http)?;

    if AccessRole::parse(&ws.role) == Some(AccessRole::Ro) {
        bail!(
            "workspace '{}' has read-only (ro) role; cannot publish notes",
            ws.name
        );
    }

    let fw = firewall_for_workspace(paths, cfg, &ws.name);
    let (sanitized, redacted_count, stripped_count) = scan_note_gate1(&fw, &input)?;

    if dry_run {
        return Ok(PublishOutcome {
            dry_run: true,
            redacted_count,
            stripped_count,
            sanitized_title: sanitized.title,
            sanitized_body: sanitized.body,
            note: None,
        });
    }

    let req_body = json!({
        "title": sanitized.title,
        "description": sanitized.description,
        "body": sanitized.body,
        "kind": sanitized.kind,
        "topics": sanitized.topics,
        "tags": sanitized.tags,
        "projects": sanitized.projects,
        "supersedes": sanitized.supersedes,
        "redact": sanitized.redact,
    });

    let ws_id = validate_path_segment("workspace", &ws.name)?;
    let path = format!("/v1/workspaces/{}/notes", pct_encode(&ws_id));
    let target = target_for(ws, &token, DEFAULT_HTTP_TIMEOUT_SECS);
    let (status, resp_body) = curl_request(target, "POST", &path, Some(&req_body))?;
    ensure_success(status, &resp_body)?;

    let note: RemoteNoteRecord =
        serde_json::from_str(&resp_body).context("parsing created note response")?;
    cache_remote_note(store, &ws_id, &note)?;

    Ok(PublishOutcome {
        dry_run: false,
        redacted_count,
        stripped_count,
        sanitized_title: note.title.clone(),
        sanitized_body: note.body.clone(),
        note: Some(note),
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AutoPublishOutcome {
    Published(String),
    QuarantinedSecrets,
    Skipped,
}

/// Runs Gate 1 `ScanPolicy::Strict` and auto-publishes to `frag-server` when eligible.
/// NEVER makes a network call if any secret is detected.
pub fn try_auto_publish_note(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    ws: &RemoteWorkspaceCfg,
    input: PublishNoteInput,
) -> AutoPublishOutcome {
    if ws.auto_publish == AutoPublishMode::Manual {
        return AutoPublishOutcome::Skipped;
    }
    let Some(role) = AccessRole::parse(&ws.role) else {
        return AutoPublishOutcome::Skipped;
    };
    if !matches!(role, AccessRole::Rw | AccessRole::Admin) {
        return AutoPublishOutcome::Skipped;
    }
    let tokens = config::load_workspace_tokens(paths);
    let Some(token) = tokens.get(&ws.name).filter(|t| !t.trim().is_empty()) else {
        return AutoPublishOutcome::Skipped;
    };
    if validate_server_url(&ws.url, ws.allow_insecure_http).is_err() {
        return AutoPublishOutcome::Skipped;
    }

    let strict_input = PublishNoteInput {
        redact: false,
        ..input
    };
    let fw = firewall_for_workspace(paths, cfg, &ws.name);
    let Ok((sanitized, _, _)) = scan_note_gate1(&fw, &strict_input) else {
        return AutoPublishOutcome::QuarantinedSecrets;
    };

    let Ok(ws_id) = validate_path_segment("workspace", &ws.name) else {
        return AutoPublishOutcome::Skipped;
    };
    let req_body = json!({
        "title": sanitized.title,
        "description": sanitized.description,
        "body": sanitized.body,
        "kind": sanitized.kind,
        "topics": sanitized.topics,
        "tags": sanitized.tags,
        "projects": sanitized.projects,
        "supersedes": sanitized.supersedes,
        "redact": false,
    });
    let path = format!("/v1/workspaces/{}/notes", pct_encode(&ws_id));
    let target = target_for(ws, token, DEFAULT_HTTP_TIMEOUT_SECS);
    let Ok((status, resp_body)) = curl_request(target, "POST", &path, Some(&req_body)) else {
        return AutoPublishOutcome::Skipped;
    };
    if status == 422 {
        return AutoPublishOutcome::QuarantinedSecrets;
    }
    if !(200..300).contains(&status) {
        return AutoPublishOutcome::Skipped;
    }
    let Ok(note) = serde_json::from_str::<RemoteNoteRecord>(&resp_body) else {
        return AutoPublishOutcome::Skipped;
    };
    let _ = cache_remote_note(store, &ws_id, &note);
    AutoPublishOutcome::Published(note.id)
}

pub fn search_workspace(
    ws: &RemoteWorkspaceCfg,
    token: &str,
    query: &str,
    topic: Option<&str>,
    project: Option<&str>,
    limit: usize,
) -> Result<Vec<RemoteSearchHit>> {
    let ws_id = validate_path_segment("workspace", &ws.name)?;
    let path = format!("/v1/workspaces/{}/search", pct_encode(&ws_id));
    let req_body = json!({
        "query": query,
        "topic": topic,
        "project": project,
        "limit": limit.clamp(1, 100),
    });
    let target = target_for(ws, token, SEARCH_HTTP_TIMEOUT_SECS);
    let (status, resp_body) = curl_request(target, "POST", &path, Some(&req_body))?;
    ensure_success(status, &resp_body)?;
    let val: Value = serde_json::from_str(&resp_body).context("parsing workspace search response")?;
    let hits: Vec<RemoteSearchHit> = val
        .get("hits")
        .cloned()
        .map(serde_json::from_value)
        .transpose()?
        .unwrap_or_default();
    Ok(hits)
}

pub fn list_workspace_topics(
    ws: &RemoteWorkspaceCfg,
    token: &str,
) -> Result<Vec<RemoteTopicSummary>> {
    let ws_id = validate_path_segment("workspace", &ws.name)?;
    let path = format!("/v1/workspaces/{}/topics", pct_encode(&ws_id));
    let target = target_for(ws, token, DEFAULT_HTTP_TIMEOUT_SECS);
    let (status, body) = curl_request(target, "GET", &path, None)?;
    ensure_success(status, &body)?;
    let val: Value = serde_json::from_str(&body).context("parsing workspace topics response")?;
    let topics: Vec<RemoteTopicSummary> = val
        .get("topics")
        .cloned()
        .map(serde_json::from_value)
        .transpose()?
        .unwrap_or_default();
    Ok(topics)
}

pub fn fetch_topic_brief(
    store: &Store,
    ws: &RemoteWorkspaceCfg,
    token: &str,
    slug: &str,
) -> Result<RemoteTopicBrief> {
    let ws_id = validate_path_segment("workspace", &ws.name)?;
    let clean_slug = validate_path_segment("topic", slug)?.to_ascii_lowercase();
    let path = format!(
        "/v1/workspaces/{}/topics/{}/brief",
        pct_encode(&ws_id),
        pct_encode(&clean_slug)
    );
    let target = target_for(ws, token, DEFAULT_HTTP_TIMEOUT_SECS);
    let (status, body) = curl_request(target, "GET", &path, None)?;
    ensure_success(status, &body)?;
    let brief: RemoteTopicBrief =
        serde_json::from_str(&body).context("parsing topic brief response")?;
    for n in brief
        .rules
        .iter()
        .chain(&brief.decisions)
        .chain(&brief.gotchas)
        .chain(&brief.procedures)
        .chain(&brief.facts)
    {
        let _ = cache_remote_note(store, &ws_id, n);
    }
    Ok(brief)
}

/// Builds a grouped `RemoteTopicBrief` directly from the local SQLite `memory_pages` +
/// `memory_topics` cache (used offline and in `Store::open_in_memory()` tests).
pub fn local_topic_brief(
    store: &Store,
    workspace: Option<&str>,
    slug: &str,
) -> Result<RemoteTopicBrief> {
    let topic = slug.trim().to_ascii_lowercase();
    let mut notes: Vec<(RemoteNoteRecord, i64)> = Vec::new();
    let mut st = store.conn.prepare(
        "SELECT p.path, p.id, p.workspace, p.title, p.description, p.body, p.kind,
                p.status, p.author, p.confirmations, p.remote_version,
                p.verified_at, p.created_at, p.modified_at
         FROM memory_pages p
         JOIN memory_topics t ON t.page_path = p.path
         WHERE lower(t.topic) = ?1
           AND p.status = 'active'
           AND (?2 IS NULL OR lower(p.workspace) = lower(?2))
         ORDER BY (p.verified_at IS NOT NULL) DESC, p.confirmations DESC, p.modified_at DESC, p.id ASC",
    )?;
    let rows = st.query_map(params![topic, workspace], |r| {
        let path: String = r.get(0)?;
        let verified_ms: Option<i64> = r.get(11)?;
        let created_ms: i64 = r.get(12)?;
        let modified_ms: i64 = r.get(13)?;
        let rec = RemoteNoteRecord {
            id: r.get(1)?,
            workspace_id: r.get(2)?,
            title: r.get(3)?,
            description: r.get(4)?,
            body: r.get(5)?,
            kind: r.get(6)?,
            topics: Vec::new(),
            tags: Vec::new(),
            projects: Vec::new(),
            status: r.get(7)?,
            author: r.get(8)?,
            confirmations: r.get::<_, i64>(9)? as i32,
            version: r.get(10)?,
            supersedes: Vec::new(),
            verified_at: verified_ms.map(ms_to_rfc3339),
            created_at: ms_to_rfc3339(created_ms),
            updated_at: ms_to_rfc3339(modified_ms),
        };
        Ok((path, rec, modified_ms))
    })?;
    for row in rows {
        let (path, mut rec, mod_ms) = row?;
        rec.topics = store.list_memory_topics(&path)?;
        notes.push((rec, mod_ms));
    }

    notes.sort_by(|a, b| {
        b.0.verified_at
            .is_some()
            .cmp(&a.0.verified_at.is_some())
            .then_with(|| b.0.confirmations.cmp(&a.0.confirmations))
            .then_with(|| b.1.cmp(&a.1))
    });

    let mut rules = Vec::new();
    let mut decisions = Vec::new();
    let mut gotchas = Vec::new();
    let mut procedures = Vec::new();
    let mut facts = Vec::new();
    for (note, _) in notes {
        match note.kind.to_ascii_lowercase().as_str() {
            "rule" | "convention" | "policy" => rules.push(note),
            "decision" | "adr" => decisions.push(note),
            "gotcha" | "pitfall" | "warning" | "bug" => gotchas.push(note),
            "procedure" | "runbook" | "howto" | "workflow" => procedures.push(note),
            _ => facts.push(note),
        }
    }

    Ok(RemoteTopicBrief {
        topic,
        rules,
        decisions,
        gotchas,
        procedures,
        facts,
    })
}

pub fn local_topics_summary(store: &Store, workspace: Option<&str>) -> Result<Vec<RemoteTopicSummary>> {
    let mut st = store.conn.prepare(
        "SELECT lower(t.topic) AS slug,
                COUNT(*) AS note_count,
                SUM(CASE WHEN p.verified_at IS NOT NULL THEN 1 ELSE 0 END) AS verified_count,
                MAX(p.modified_at) AS latest_ms
         FROM memory_topics t
         JOIN memory_pages p ON p.path = t.page_path
         WHERE p.status = 'active'
           AND (?1 IS NULL OR lower(p.workspace) = lower(?1))
         GROUP BY lower(t.topic)
         ORDER BY note_count DESC, slug ASC",
    )?;
    let rows = st.query_map(params![workspace], |r| {
        let latest_ms: Option<i64> = r.get(3)?;
        let latest = latest_ms.map(ms_to_rfc3339);
        Ok(RemoteTopicSummary {
            slug: r.get(0)?,
            note_count: r.get::<_, i64>(1)?.max(0) as u64,
            verified_count: r.get::<_, i64>(2)?.max(0) as u64,
            session_count: 0,
            updated_at: latest.clone(),
            latest_updated_at: latest,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/* ==================== SHARED SESSIONS (SHARE / LS / PULL / LOCK / UNLOCK / PUSH) ==================== */

#[derive(Clone, Debug)]
pub struct ShareSessionOpts {
    pub session: String,
    pub workspace: String,
    pub mode: String,
    pub topics: Vec<String>,
    pub include_tools: bool,
    pub redact: bool,
    pub dry_run: bool,
}

#[derive(Clone, Debug)]
pub struct ShareSessionOutcome {
    pub dry_run: bool,
    pub turn_count: usize,
    pub redacted_count: usize,
    pub stripped_count: usize,
    pub record: Option<RemoteSessionRecord>,
}

#[derive(Clone, Debug)]
pub struct PullSessionResult {
    pub local_session_id: String,
    pub record: RemoteSessionRecord,
}

fn build_session_turns_from_store(
    store: &Store,
    sid: &str,
    include_tools: bool,
) -> Result<(String, String, Vec<RemoteSessionTurn>)> {
    let sess = store.session(sid)?;
    if sess.status == "trashed" {
        bail!("session '{}' is in the trash", &sid[..8.min(sid.len())]);
    }
    let items = store.session_items(sid, include_tools)?;
    let mut turns = Vec::new();
    for it in items {
        let ts = it
            .ts
            .and_then(DateTime::from_timestamp_millis)
            .map(|dt| TurnTimestamp::Iso(dt.to_rfc3339_opts(SecondsFormat::Secs, true)));
        match it.kind {
            ItemKind::Injected | ItemKind::Reasoning => continue,
            ItemKind::User => {
                let text = it.text.unwrap_or_default();
                if !text.trim().is_empty() {
                    turns.push(RemoteSessionTurn {
                        role: "user".to_string(),
                        text,
                        ts,
                    });
                }
            }
            ItemKind::Assistant => {
                let text = it.text.unwrap_or_default();
                if !text.trim().is_empty() {
                    turns.push(RemoteSessionTurn {
                        role: "assistant".to_string(),
                        text,
                        ts,
                    });
                }
            }
            ItemKind::CompactSummary if include_tools => {
                let text = it.text.unwrap_or_default();
                if !text.trim().is_empty() {
                    turns.push(RemoteSessionTurn {
                        role: "assistant".to_string(),
                        text: format!("[compact summary]\n{text}"),
                        ts,
                    });
                }
            }
            ItemKind::Tool if include_tools => {
                let marker = it
                    .marker
                    .as_deref()
                    .or(it.tool_name.as_deref())
                    .unwrap_or("tool");
                let mut text = format!("[{marker}]");
                if let Some(out) = it.tool_output.as_deref().filter(|o| !o.trim().is_empty()) {
                    text.push('\n');
                    text.push_str(out);
                }
                turns.push(RemoteSessionTurn {
                    role: "tool".to_string(),
                    text,
                    ts,
                });
            }
            _ => {}
        }
    }
    let summary = format!("{} ({} turns)", sess.title, sess.turns);
    Ok((sess.title, summary, turns))
}

pub fn share_session(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    opts: ShareSessionOpts,
) -> Result<ShareSessionOutcome> {
    let mode = opts.mode.trim().to_ascii_lowercase();
    if mode != "ro" && mode != "rw" {
        bail!("invalid session share mode '{}' (expected 'ro' or 'rw')", opts.mode);
    }

    let (ws, token) = find_remote_and_token(paths, cfg, &opts.workspace)?;
    let _ = validate_server_url(&ws.url, ws.allow_insecure_http)?;
    if AccessRole::parse(&ws.role) == Some(AccessRole::Ro) {
        bail!(
            "workspace '{}' has read-only (ro) role; cannot share sessions",
            ws.name
        );
    }

    let sid = store.resolve_session(&opts.session)?;
    let (title, summary, turns) = build_session_turns_from_store(store, &sid, opts.include_tools)?;

    let fw = firewall_for_workspace(paths, cfg, &ws.name);
    let sanitized = scan_session_gate1(&fw, &title, &summary, &opts.topics, &turns, opts.redact)?;

    if opts.dry_run {
        return Ok(ShareSessionOutcome {
            dry_run: true,
            turn_count: sanitized.turns.len(),
            redacted_count: sanitized.redacted_count,
            stripped_count: sanitized.stripped_count,
            record: None,
        });
    }

    let ws_id = validate_path_segment("workspace", &ws.name)?;
    let req_body = json!({
        "title": sanitized.title,
        "summary": sanitized.summary,
        "topics": sanitized.topics,
        "access_mode": mode,
        "turns": sanitized.turns,
        "tools_included": opts.include_tools,
        "redact": opts.redact,
    });
    let path = format!("/v1/workspaces/{}/sessions", pct_encode(&ws_id));
    let target = target_for(ws, &token, DEFAULT_HTTP_TIMEOUT_SECS);
    let (status, resp_body) = curl_request(target, "POST", &path, Some(&req_body))?;
    ensure_success(status, &resp_body)?;

    let rec: RemoteSessionRecord =
        serde_json::from_str(&resp_body).context("parsing shared session response")?;
    cache_remote_session_record(store, &ws_id, &rec)?;

    Ok(ShareSessionOutcome {
        dry_run: false,
        turn_count: rec.turns.len(),
        redacted_count: sanitized.redacted_count,
        stripped_count: sanitized.stripped_count,
        record: Some(rec),
    })
}

pub fn list_remote_sessions(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    ws_name: &str,
    topic: Option<&str>,
) -> Result<Vec<RemoteSessionSummary>> {
    let (ws, token) = find_remote_and_token(paths, cfg, ws_name)?;
    let ws_id = validate_path_segment("workspace", &ws.name)?;
    let mut path = format!("/v1/workspaces/{}/sessions", pct_encode(&ws_id));
    if let Some(t) = topic.map(str::trim).filter(|s| !s.is_empty()) {
        path.push_str(&format!("?topic={}", pct_encode(t)));
    }
    let target = target_for(ws, &token, DEFAULT_HTTP_TIMEOUT_SECS);
    let (status, body) = curl_request(target, "GET", &path, None)?;
    ensure_success(status, &body)?;
    let val: Value = serde_json::from_str(&body).context("parsing remote sessions response")?;
    let sessions: Vec<RemoteSessionSummary> = val
        .get("sessions")
        .cloned()
        .map(serde_json::from_value)
        .transpose()?
        .unwrap_or_default();

    for sum in &sessions {
        let locked_ms = sum.lock_expires_at.as_deref().and_then(parse_rfc3339_ms);
        if let Some(mut existing) = store.get_shared_session_cache(&sum.id)? {
            let has_turns = existing.workspace == ws_id && !turns_json_is_empty(&existing.turns_json);
            existing.workspace = ws_id.clone();
            existing.title = sum.title.clone();
            existing.summary = sum.summary.clone();
            existing.topics_json = serde_json::to_string(&sum.topics)?;
            existing.shared_by = sum.shared_by.clone();
            existing.access_mode = sum.access_mode.clone();
            existing.locked_by = sum.locked_by.clone();
            existing.lock_expires_at = locked_ms;
            existing.tools_included = sum.tools_included;
            if !has_turns {
                existing.turns_json = "[]".to_string();
                existing.version = 0;
                existing.updated_at = 0;
            }
            store.upsert_shared_session_cache(&existing)?;
        } else {
            store.upsert_shared_session_cache(&SharedSessionCacheRow {
                id: sum.id.clone(),
                workspace: ws_id.clone(),
                title: sum.title.clone(),
                summary: sum.summary.clone(),
                topics_json: serde_json::to_string(&sum.topics)?,
                shared_by: sum.shared_by.clone(),
                access_mode: sum.access_mode.clone(),
                locked_by: sum.locked_by.clone(),
                lock_expires_at: locked_ms,
                version: 0,
                turns_json: "[]".to_string(),
                tools_included: sum.tools_included,
                updated_at: 0,
            })?;
        }
    }

    Ok(sessions)
}

pub fn fetch_remote_session(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    ws_name: &str,
    snap_id: &str,
) -> Result<RemoteSessionRecord> {
    let (ws, token) = find_remote_and_token(paths, cfg, ws_name)?;
    let ws_id = validate_path_segment("workspace", &ws.name)?;
    let clean_id = validate_path_segment("session id", snap_id)?;
    let path = format!(
        "/v1/workspaces/{}/sessions/{}",
        pct_encode(&ws_id),
        pct_encode(&clean_id)
    );
    let target = target_for(ws, &token, DEFAULT_HTTP_TIMEOUT_SECS);
    let (status, body) = curl_request(target, "GET", &path, None)?;
    ensure_success(status, &body)?;
    let rec: RemoteSessionRecord =
        serde_json::from_str(&body).context("parsing shared session response")?;
    cache_remote_session_record(store, &ws_id, &rec)?;
    Ok(rec)
}

pub fn pull_session(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    ws_name: &str,
    snap_id: &str,
) -> Result<PullSessionResult> {
    let rec = fetch_remote_session(store, paths, cfg, ws_name, snap_id)?;
    let cwd = std::env::current_dir()
        .unwrap_or_else(|_| paths.home.clone())
        .to_string_lossy()
        .into_owned();
    let agent = cfg
        .enabled_agents()
        .into_iter()
        .next()
        .unwrap_or(AgentKind::Claude);

    let mut messages: Vec<(Role, String)> = Vec::new();
    let intro = format!(
        "[Shared session {} from ws:{} by @{} (mode={}, v{})]\n{}",
        rec.id, ws_name, rec.shared_by, rec.access_mode, rec.version, rec.summary
    );
    messages.push((Role::User, intro.trim().to_string()));
    if rec
        .turns
        .first()
        .is_some_and(|t| t.role.eq_ignore_ascii_case("user"))
    {
        messages.push((
            Role::Assistant,
            "Loaded shared team session snapshot. Continuing from here.".to_string(),
        ));
    }
    for t in &rec.turns {
        let role = if t.role.eq_ignore_ascii_case("user") {
            Role::User
        } else {
            Role::Assistant
        };
        let text = if t.role.eq_ignore_ascii_case("tool") {
            format!("[tool]\n{}", t.text)
        } else {
            t.text.clone()
        };
        messages.push((role, text));
    }

    let doc = TransferDoc {
        title: rec.title.clone(),
        cwd: cwd.clone(),
        messages,
    };

    let ad = adapters::adapter(agent, paths);
    let native_write = ad.write_native(&doc)?;

    let sid = store.create_session(&rec.title, &cwd, "frag")?;
    store.set_named(&sid)?;

    let now = now_ms();
    let path_s = native_write.path.to_string_lossy().into_owned();
    let seg_meta = SegmentMeta {
        native_id: Some(native_write.native_id.clone()),
        cwd: Some(cwd.clone()),
        title: Some(rec.title.clone()),
        started_at: Some(now),
        last_activity_at: Some(now),
        ..Default::default()
    };
    let seg_id = store.upsert_segment(&crate::store::SegmentUpsert {
        agent,
        native_id: &native_write.native_id,
        transcript_path: &path_s,
        cwd: &cwd,
        meta: &seg_meta,
    })?;
    store.mark_transferred(&seg_id, None, native_write.import_offset as i64)?;
    store.attach_segment(&seg_id, &sid)?;

    let parsed_items: Vec<ParsedItem> = rec
        .turns
        .iter()
        .enumerate()
        .map(|(idx, t)| {
            let is_user = t.role.eq_ignore_ascii_case("user");
            let kind = if is_user {
                ItemKind::User
            } else {
                ItemKind::Assistant
            };
            let ts = t.ts.as_ref().and_then(|ts| match ts {
                TurnTimestamp::Epoch(e) => Some(if *e < 10_000_000_000 { e * 1000 } else { *e }),
                TurnTimestamp::Iso(s) => parse_rfc3339_ms(s),
            });
            let text = if t.role.eq_ignore_ascii_case("tool") {
                format!("[tool]\n{}", t.text)
            } else {
                t.text.clone()
            };
            ParsedItem {
                source_ref: format!("pull:{}:{idx}", rec.id),
                kind,
                text: Some(text),
                tool: None,
                ts,
                starts_turn: is_user,
            }
        })
        .collect();
    store.insert_items(&seg_id, &parsed_items)?;
    store.refresh_segment_stats(&seg_id)?;

    native_write.publish()?;
    let md = fs::metadata(native_write.file()).with_context(|| format!("stat {path_s}"))?;
    #[cfg(unix)]
    let (ino, mtime_ms) = {
        use std::os::unix::fs::MetadataExt;
        (
            md.ino() as i64,
            md.mtime() * 1000 + md.mtime_nsec() / 1_000_000,
        )
    };
    #[cfg(not(unix))]
    let (ino, mtime_ms) = (0i64, now);
    store.put_ingest_state(&IngestState {
        path: path_s,
        agent,
        inode: ino,
        size: md.len() as i64,
        offset: native_write.import_offset as i64,
        mtime: mtime_ms,
    })?;

    Ok(PullSessionResult {
        local_session_id: sid,
        record: rec,
    })
}

pub fn lock_session(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    ws_name: &str,
    snap_id: &str,
    ttl_secs: u64,
) -> Result<RemoteLockGrant> {
    let (ws, token) = find_remote_and_token(paths, cfg, ws_name)?;
    if AccessRole::parse(&ws.role) == Some(AccessRole::Ro) {
        bail!(
            "workspace '{}' has read-only (ro) role; cannot acquire session locks",
            ws.name
        );
    }
    let ws_id = validate_path_segment("workspace", &ws.name)?;
    let clean_id = validate_path_segment("session id", snap_id)?;
    let existing = get_lock_lease(paths, &ws_id, &clean_id)?;
    let req_body = json!({
        "ttl_secs": ttl_secs.clamp(1, 86_400),
        "lock_token": existing.map(|l| l.lock_token),
    });

    let path = format!(
        "/v1/workspaces/{}/sessions/{}/lock",
        pct_encode(&ws_id),
        pct_encode(&clean_id)
    );
    let target = target_for(ws, &token, DEFAULT_HTTP_TIMEOUT_SECS);
    let (status, body) = curl_request(target, "POST", &path, Some(&req_body))?;
    ensure_success(status, &body)?;

    let grant: RemoteLockGrant =
        serde_json::from_str(&body).context("parsing lock grant response")?;

    save_lock_lease(
        paths,
        SessionLockLease {
            workspace: ws_id.clone(),
            session_id: clean_id.clone(),
            lock_token: grant.lock_token.clone(),
            locked_by: grant.locked_by.clone(),
            lock_expires_at: grant.lock_expires_at.clone(),
            version: grant.version,
        },
    )?;

    if let Some(mut cached) = store.get_shared_session_cache(&clean_id)?
        && cached.workspace == ws_id
    {
        cached.locked_by = Some(grant.locked_by.clone());
        cached.lock_expires_at = parse_rfc3339_ms(&grant.lock_expires_at);
        cached.version = grant.version;
        let _ = store.upsert_shared_session_cache(&cached);
    }

    Ok(grant)
}

pub fn unlock_session(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    ws_name: &str,
    snap_id: &str,
    force: bool,
) -> Result<()> {
    let (ws, token) = find_remote_and_token(paths, cfg, ws_name)?;
    let ws_id = validate_path_segment("workspace", &ws.name)?;
    let clean_id = validate_path_segment("session id", snap_id)?;
    let lease = get_lock_lease(paths, &ws_id, &clean_id)?;
    if !force && lease.is_none() {
        bail!(
            "no local lock lease found for session '{clean_id}' in workspace '{ws_id}' (pass --force if workspace admin)"
        );
    }

    let req_body = json!({
        "lock_token": lease.map(|l| l.lock_token),
        "force": force,
    });
    let path = format!(
        "/v1/workspaces/{}/sessions/{}/unlock",
        pct_encode(&ws_id),
        pct_encode(&clean_id)
    );
    let target = target_for(ws, &token, DEFAULT_HTTP_TIMEOUT_SECS);
    let (status, body) = curl_request(target, "POST", &path, Some(&req_body))?;
    ensure_success(status, &body)?;

    remove_lock_lease(paths, &ws_id, &clean_id)?;
    if let Some(mut cached) = store.get_shared_session_cache(&clean_id)?
        && cached.workspace == ws_id
    {
        cached.locked_by = None;
        cached.lock_expires_at = None;
        let _ = store.upsert_shared_session_cache(&cached);
    }

    Ok(())
}

pub fn push_session(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    ws_name: &str,
    snap_id: &str,
    session_id: &str,
    redact: bool,
) -> Result<RemoteSessionRecord> {
    let (ws, token) = find_remote_and_token(paths, cfg, ws_name)?;
    if AccessRole::parse(&ws.role) == Some(AccessRole::Ro) {
        bail!(
            "workspace '{}' has read-only (ro) role; cannot push sessions",
            ws.name
        );
    }
    let ws_id = validate_path_segment("workspace", &ws.name)?;
    let clean_snap = validate_path_segment("session id", snap_id)?;

    let mut lease = get_lock_lease(paths, &ws_id, &clean_snap)?
        .with_context(|| {
            format!(
                "no active lock lease for session '{clean_snap}' in workspace '{ws_id}'; run `frag session lock {clean_snap} --workspace {ws_id}` first"
            )
        })?;

    let cached = store.get_shared_session_cache(&clean_snap)?;
    let include_tools = cached.as_ref().is_some_and(|c| c.tools_included);
    let topics: Vec<String> = cached
        .as_ref()
        .and_then(|c| serde_json::from_str(&c.topics_json).ok())
        .unwrap_or_default();

    let sid = store.resolve_session(session_id)?;
    let (title, summary, turns) = build_session_turns_from_store(store, &sid, include_tools)?;

    let fw = firewall_for_workspace(paths, cfg, &ws_id);
    let sanitized = scan_session_gate1(&fw, &title, &summary, &topics, &turns, redact)?;

    let req_body = json!({
        "lock_token": lease.lock_token,
        "expected_version": lease.version,
        "title": sanitized.title,
        "summary": sanitized.summary,
        "turns": sanitized.turns,
        "tools_included": include_tools,
        "redact": redact,
    });
    let path = format!(
        "/v1/workspaces/{}/sessions/{}",
        pct_encode(&ws_id),
        pct_encode(&clean_snap)
    );
    let target = target_for(ws, &token, DEFAULT_HTTP_TIMEOUT_SECS);
    let (status, resp_body) = curl_request(target, "PUT", &path, Some(&req_body))?;
    ensure_success(status, &resp_body)?;

    let updated: RemoteSessionRecord =
        serde_json::from_str(&resp_body).context("parsing pushed session response")?;
    lease.version = updated.version;
    save_lock_lease(paths, lease)?;
    cache_remote_session_record(store, &ws_id, &updated)?;

    Ok(updated)
}

/* ==================== SERVER INIT (COMPOSE + .ENV) ==================== */

#[derive(Clone, Debug)]
pub struct ServerInitReport {
    pub dir: PathBuf,
    pub compose_file: PathBuf,
    pub env_file: PathBuf,
    pub readme_file: PathBuf,
    pub external_pg: bool,
}

fn random_secret_hex() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

pub fn server_init(dir: &Path, external_pg: bool) -> Result<ServerInitReport> {
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let compose_file = dir.join("docker-compose.yml");
    let env_file = dir.join(".env");
    let readme_file = dir.join("README.md");

    for existing in [&compose_file, &env_file] {
        if existing.exists() {
            bail!(
                "refusing to overwrite existing {} (pick an empty directory or remove it first)",
                existing.display()
            );
        }
    }

    let pg_password = random_secret_hex();
    let bootstrap_token = format!("frag_adm_{}", &random_secret_hex()[..32]);

    let compose = if external_pg {
        r#"services:
  ollama:
    image: ollama/ollama:latest
    profiles: ["embed"]
    restart: unless-stopped
    volumes:
      - frag_ollama:/root/.ollama

  frag-server:
    image: ghcr.io/filip-spaldon/frag-server:latest
    restart: unless-stopped
    ports:
      - "127.0.0.1:${FRAG_PORT:-8787}:8787"
    environment:
      FRAG_BIND: 0.0.0.0:8787
      FRAG_DATABASE_URL: ${FRAG_DATABASE_URL}
      FRAG_BOOTSTRAP_SECRET: ${FRAG_BOOTSTRAP_SECRET:-}
      FRAG_EMBED_URL: ${FRAG_EMBED_URL:-}
      FRAG_EMBED_MODEL: ${FRAG_EMBED_MODEL:-bge-m3}
      FRAG_EMBED_API_KEY: ${FRAG_EMBED_API_KEY:-}
      FRAG_PUBLIC_URL: ${FRAG_PUBLIC_URL:-http://127.0.0.1:8787}
      RUST_LOG: ${RUST_LOG:-frag_server=info}

volumes:
  frag_ollama:
"#
    } else {
        r#"services:
  postgres:
    image: pgvector/pgvector:pg17
    restart: unless-stopped
    environment:
      POSTGRES_USER: ${FRAG_PG_USER:-frag}
      POSTGRES_PASSWORD: ${FRAG_PG_PASSWORD}
      POSTGRES_DB: ${FRAG_PG_DB:-frag}
    volumes:
      - frag_pgdata:/var/lib/postgresql/data
    healthcheck:
      test: ["CMD-SHELL", "pg_isready -U ${FRAG_PG_USER:-frag} -d ${FRAG_PG_DB:-frag}"]
      interval: 5s
      timeout: 3s
      retries: 20

  ollama:
    image: ollama/ollama:latest
    profiles: ["embed"]
    restart: unless-stopped
    volumes:
      - frag_ollama:/root/.ollama

  frag-server:
    image: ghcr.io/filip-spaldon/frag-server:latest
    restart: unless-stopped
    depends_on:
      postgres:
        condition: service_healthy
    ports:
      - "127.0.0.1:${FRAG_PORT:-8787}:8787"
    environment:
      FRAG_BIND: 0.0.0.0:8787
      FRAG_DATABASE_URL: postgres://${FRAG_PG_USER:-frag}:${FRAG_PG_PASSWORD}@postgres:5432/${FRAG_PG_DB:-frag}
      FRAG_BOOTSTRAP_SECRET: ${FRAG_BOOTSTRAP_SECRET:-}
      FRAG_EMBED_URL: ${FRAG_EMBED_URL:-}
      FRAG_EMBED_MODEL: ${FRAG_EMBED_MODEL:-bge-m3}
      FRAG_EMBED_API_KEY: ${FRAG_EMBED_API_KEY:-}
      FRAG_PUBLIC_URL: ${FRAG_PUBLIC_URL:-http://127.0.0.1:8787}
      RUST_LOG: ${RUST_LOG:-frag_server=info}

volumes:
  frag_pgdata:
  frag_ollama:
"#
    };

    let env_text = if external_pg {
        format!(
            "# frag-server configuration (mode 0600 — keep secret)\n\
             FRAG_PORT=8787\n\
             FRAG_PUBLIC_URL=https://frag.example.com\n\
             FRAG_DATABASE_URL=postgres://frag:{pg_password}@your-postgres-host:5432/frag\n\
             FRAG_BOOTSTRAP_SECRET={bootstrap_token}\n\
             FRAG_EMBED_URL=\n\
             FRAG_EMBED_MODEL=bge-m3\n\
             FRAG_EMBED_API_KEY=\n\
             RUST_LOG=frag_server=info\n"
        )
    } else {
        format!(
            "# frag-server configuration (mode 0600 — keep secret)\n\
             FRAG_PORT=8787\n\
             FRAG_PUBLIC_URL=https://frag.example.com\n\
             FRAG_PG_USER=frag\n\
             FRAG_PG_PASSWORD={pg_password}\n\
             FRAG_PG_DB=frag\n\
             FRAG_BOOTSTRAP_SECRET={bootstrap_token}\n\
             FRAG_EMBED_URL=\n\
             FRAG_EMBED_MODEL=bge-m3\n\
             FRAG_EMBED_API_KEY=\n\
             RUST_LOG=frag_server=info\n"
        )
    };

    let readme = format!(
        "# frag-server deployment\n\n\
         1. Review `.env` (update `FRAG_PUBLIC_URL`{pg_hint}).\n\
         2. Start behind a TLS reverse proxy (Caddy/Nginx/Cloudflare Tunnel) bound to `127.0.0.1:8787`:\n\
            ```bash\n\
            docker compose up -d\n\
            ```\n\
            With bundled Ollama embeddings:\n\
            ```bash\n\
            # Set FRAG_EMBED_URL=http://ollama:11434 in .env first\n\
            docker compose --profile embed up -d\n\
            docker compose exec ollama ollama pull bge-m3\n\
            ```\n\
         3. Open `http://127.0.0.1:8787` (or your HTTPS domain) to create the initial admin account\n\
            and generate team workspace join commands.\n\
         4. Join from a workstation:\n\
            ```bash\n\
            frag workspace join https://frag.example.com --workspace <id> --token <frag_ws_...>\n\
            ```\n",
        pg_hint = if external_pg {
            " and `FRAG_DATABASE_URL`"
        } else {
            ""
        }
    );

    fs::write(&compose_file, compose)
        .with_context(|| format!("writing {}", compose_file.display()))?;
    write_private_0600(&env_file, &env_text)?;
    fs::write(&readme_file, readme)
        .with_context(|| format!("writing {}", readme_file.display()))?;

    Ok(ServerInitReport {
        dir: dir.to_path_buf(),
        compose_file,
        env_file,
        readme_file,
        external_pg,
    })
}

/* ==================== HELPERS ==================== */

pub fn parse_rfc3339_ms(raw: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(raw.trim())
        .ok()
        .map(|dt| dt.timestamp_millis())
}

fn turns_json_is_empty(turns_json: &str) -> bool {
    let trimmed = turns_json.trim();
    trimmed.is_empty()
        || (trimmed.starts_with('[')
            && trimmed.ends_with(']')
            && trimmed[1..trimmed.len() - 1].trim().is_empty())
}

fn parse_rfc3339_gt(candidate: &str, current: &str) -> bool {
    match (
        DateTime::parse_from_rfc3339(candidate.trim()),
        DateTime::parse_from_rfc3339(current.trim()),
    ) {
        (Ok(c), Ok(p)) => c > p,
        _ => false,
    }
}

fn pick_newer_rfc3339(current: Option<String>, candidate: &str) -> Option<String> {
    let cand = candidate.trim();
    if cand.is_empty() {
        return current;
    }
    let Ok(cand_dt) = DateTime::parse_from_rfc3339(cand) else {
        return current;
    };
    match current {
        None => Some(cand.to_string()),
        Some(ref prev) => match DateTime::parse_from_rfc3339(prev.trim()) {
            Ok(prev_dt) if cand_dt > prev_dt => Some(cand.to_string()),
            Ok(_) => current,
            Err(_) => Some(cand.to_string()),
        },
    }
}

fn ms_to_rfc3339(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .unwrap_or_else(Utc::now)
        .to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn normalize_list(items: &[String], lowercase: bool) -> Vec<String> {
    let mut out = Vec::new();
    for item in items {
        let t = item.trim();
        if t.is_empty() {
            continue;
        }
        let val = if lowercase {
            t.to_ascii_lowercase()
        } else {
            t.to_string()
        };
        if !out.contains(&val) {
            out.push(val);
        }
    }
    out
}

fn fnv1a_128_hex(bytes: &[u8]) -> String {
    const OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut h = OFFSET;
    for &b in bytes {
        h ^= b as u128;
        h = h.wrapping_mul(PRIME);
    }
    format!("{h:032x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn https_enforcement_allows_https_and_loopback_rejects_remote_http() {
        assert_eq!(
            validate_server_url("https://hub.example.com/", false).unwrap(),
            "https://hub.example.com"
        );
        assert_eq!(
            validate_server_url("http://127.0.0.1:8787/", false).unwrap(),
            "http://127.0.0.1:8787"
        );
        assert_eq!(
            validate_server_url("http://localhost:8787", false).unwrap(),
            "http://localhost:8787"
        );
        assert_eq!(
            validate_server_url("http://[::1]:8787", false).unwrap(),
            "http://[::1]:8787"
        );

        let err = validate_server_url("http://team.example.com:8787", false).unwrap_err();
        assert!(err.to_string().contains("plain http://"), "{err:#}");

        assert_eq!(
            validate_server_url("http://team.example.com:8787", true).unwrap(),
            "http://team.example.com:8787"
        );
        assert!(validate_server_url("https://user:pass@hub.example.com", false).is_err());
        assert!(validate_server_url("ftp://hub.example.com", false).is_err());
        assert!(validate_server_url("https://hub.example.com\nheader=evil", false).is_err());
    }

    #[test]
    fn gate1_blocks_secrets_before_http_and_redacts_and_strips_paths() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();

        // Bind a non-blocking TCP listener so we can assert ZERO connections on strict block.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();

        let ws = RemoteWorkspaceCfg {
            name: "eng".into(),
            url: format!("http://{addr}"),
            role: "rw".into(),
            ..Default::default()
        };
        config::save_remote_workspace(&paths, &ws).unwrap();
        config::save_workspace_token(&paths, "eng", "frag_ws_testtoken1234567890").unwrap();
        let cfg = Config::load(&paths).unwrap();

        let secret = "sk-ant-api03-SuperSecretKey9876543210";
        let err = publish_note(
            &store,
            &paths,
            &cfg,
            "eng",
            PublishNoteInput {
                title: "Leak test".into(),
                description: "Desc".into(),
                body: format!("Using {secret}\nPath: /home/filippaldo/Projects/frag"),
                kind: "fact".into(),
                topics: vec!["security".into()],
                tags: vec![],
                projects: vec![],
                supersedes: vec![],
                redact: false,
            },
            false,
        )
        .unwrap_err();

        let err_s = err.to_string();
        assert!(err_s.contains("anthropic_key"), "{err_s}");
        assert!(err_s.contains("line 1"), "{err_s}");
        assert!(!err_s.contains(secret), "error must never leak raw secret: {err_s}");
        assert!(
            matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
            "Gate 1 must block BEFORE making any curl/HTTP connection"
        );

        // --redact + --dry-run strips /home/<user> to <home>, strips origin_session, and redacts secret.
        let out = publish_note(
            &store,
            &paths,
            &cfg,
            "eng",
            PublishNoteInput {
                title: "Clean test".into(),
                description: String::new(),
                body: format!("origin_session: abc123\nUsing {secret}\nPath: /home/filippaldo/Projects/frag"),
                kind: "fact".into(),
                topics: vec!["security".into()],
                tags: vec![],
                projects: vec![],
                supersedes: vec![],
                redact: true,
            },
            true,
        )
        .unwrap();
        assert!(out.dry_run);
        assert_eq!(out.redacted_count, 1);
        assert!(out.stripped_count >= 2);
        assert!(!out.sanitized_body.contains(secret));
        assert!(!out.sanitized_body.contains("/home/filippaldo"));
        assert!(!out.sanitized_body.contains("origin_session"));
        assert!(out.sanitized_body.contains("[REDACTED:anthropic_key]"));
        assert!(out.sanitized_body.contains("<home>/Projects/frag"));
    }

    #[test]
    fn server_init_generates_compose_and_private_env() {
        let dir = tempfile::tempdir().unwrap();
        let stack_dir = dir.path().join("stack");
        let rep = server_init(&stack_dir, false).unwrap();
        assert!(rep.compose_file.is_file());
        assert!(rep.env_file.is_file());
        assert!(rep.readme_file.is_file());

        let compose = fs::read_to_string(&rep.compose_file).unwrap();
        assert!(compose.contains("pgvector/pgvector:pg17"));
        assert!(compose.contains("frag-server"));
        assert!(compose.contains("FRAG_BOOTSTRAP_SECRET: ${FRAG_BOOTSTRAP_SECRET:-}"));

        let env_txt = fs::read_to_string(&rep.env_file).unwrap();
        assert!(env_txt.contains("FRAG_PG_PASSWORD="));
        assert!(!env_txt.contains("frag_change_me"));
        assert!(env_txt.contains("FRAG_BOOTSTRAP_SECRET=frag_adm_"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&rep.env_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Refuses overwrite.
        assert!(server_init(&stack_dir, false).is_err());

        // External postgres omits postgres service.
        let ext_dir = dir.path().join("ext-stack");
        let ext_rep = server_init(&ext_dir, true).unwrap();
        let ext_compose = fs::read_to_string(&ext_rep.compose_file).unwrap();
        assert!(!ext_compose.contains("pgvector/pgvector"));
        assert!(ext_compose.contains("FRAG_DATABASE_URL"));
        assert!(ext_compose.contains("FRAG_BOOTSTRAP_SECRET: ${FRAG_BOOTSTRAP_SECRET:-}"));
    }

    #[test]
    fn lock_lease_store_roundtrip_and_0600_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();

        assert!(get_lock_lease(&paths, "eng", "s1").unwrap().is_none());

        let lease = SessionLockLease {
            workspace: "eng".into(),
            session_id: "s1".into(),
            lock_token: "lock_tok_secret".into(),
            locked_by: "alice".into(),
            lock_expires_at: "2026-12-08T23:00:00Z".into(),
            version: 3,
        };
        save_lock_lease(&paths, lease.clone()).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(lock_leases_file(&paths))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        assert_eq!(get_lock_lease(&paths, "eng", "s1").unwrap(), Some(lease));
        assert!(remove_lock_lease(&paths, "eng", "s1").unwrap());
        assert!(get_lock_lease(&paths, "eng", "s1").unwrap().is_none());
        assert!(!remove_lock_lease(&paths, "eng", "s1").unwrap());
    }

    struct MockHttpServer {
        addr: std::net::SocketAddr,
        done: std::sync::Arc<std::sync::atomic::AtomicBool>,
        requests: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl MockHttpServer {
        fn spawn<F>(handler: F) -> Self
        where
            F: FnMut(&str, &str) -> (u16, String) + Send + 'static,
        {
            use std::io::{BufRead, BufReader, Read, Write as _};
            use std::sync::atomic::{AtomicBool, Ordering};
            use std::sync::{Arc, Mutex};

            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let done = Arc::new(AtomicBool::new(false));
            let requests = Arc::new(Mutex::new(Vec::new()));
            let done_bg = Arc::clone(&done);
            let reqs_bg = Arc::clone(&requests);

            let handle = std::thread::spawn(move || {
                let mut handler = handler;
                for stream_res in listener.incoming() {
                    if done_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(mut stream) = stream_res else {
                        break;
                    };
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                        continue;
                    }
                    let mut parts = req_line.split_whitespace();
                    let method = parts.next().unwrap_or("").to_string();
                    let path = parts.next().unwrap_or("").to_string();
                    let mut content_len = 0usize;
                    loop {
                        let mut hdr = String::new();
                        if reader.read_line(&mut hdr).unwrap_or(0) == 0 {
                            break;
                        }
                        let trimmed = hdr.trim();
                        if trimmed.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = trimmed.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                    if content_len > 0 {
                        let mut sink = vec![0u8; content_len];
                        let _ = reader.read_exact(&mut sink);
                    }
                    reqs_bg.lock().unwrap().push((method.clone(), path.clone()));
                    let (status, body) = handler(&method, &path);
                    let resp = format!(
                        "HTTP/1.1 {status} Status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
            });

            Self {
                addr,
                done,
                requests,
                handle: Some(handle),
            }
        }

        fn finish(mut self) -> Vec<(String, String)> {
            use std::sync::atomic::Ordering;
            self.done.store(true, Ordering::Release);
            let _ = std::net::TcpStream::connect(self.addr);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for MockHttpServer {
        fn drop(&mut self) {
            use std::sync::atomic::Ordering;
            self.done.store(true, Ordering::Release);
            if self.handle.is_some() {
                let _ = std::net::TcpStream::connect(self.addr);
                if let Some(h) = self.handle.take() {
                    let _ = h.join();
                }
            }
        }
    }

    #[test]
    fn try_auto_publish_note_maps_http_422_to_quarantined_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();

        let server = MockHttpServer::spawn(|method, path| {
            if method == "POST" && path == "/v1/workspaces/eng/notes" {
                (
                    422,
                    r#"{"error":"secret_detected","findings":[{"rule":"org_custom","line":1}]}"#
                        .to_string(),
                )
            } else {
                (404, "{}".to_string())
            }
        });

        let ws = RemoteWorkspaceCfg {
            name: "eng".into(),
            url: format!("http://{}", server.addr),
            role: "rw".into(),
            auto_publish: AutoPublishMode::Live,
            ..Default::default()
        };
        config::save_remote_workspace(&paths, &ws).unwrap();
        config::save_workspace_token(&paths, "eng", "frag_ws_testtoken1234567890").unwrap();
        let cfg = Config::load(&paths).unwrap();

        let outcome = try_auto_publish_note(
            &store,
            &paths,
            &cfg,
            &ws,
            PublishNoteInput {
                title: "Custom org secret".into(),
                description: String::new(),
                body: "internal value ORG-CUSTOM-MARKER".into(),
                kind: "fact".into(),
                topics: vec!["security".into()],
                tags: vec![],
                projects: vec![],
                supersedes: vec![],
                redact: false,
            },
        );
        let reqs = server.finish();
        assert_eq!(reqs, vec![("POST".into(), "/v1/workspaces/eng/notes".into())]);
        assert_eq!(outcome, AutoPublishOutcome::QuarantinedSecrets);
    }

    #[test]
    fn list_remote_sessions_does_not_poison_sync_workspace_cache() {
        use std::sync::{Arc, Mutex};

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();

        let server_version = Arc::new(Mutex::new(1i64));
        let ver_bg = Arc::clone(&server_version);
        let server = MockHttpServer::spawn(move |_method, path| {
            let ver = *ver_bg.lock().unwrap();
            let updated_at = if ver == 1 {
                "2026-12-08T10:00:00Z"
            } else {
                "2026-12-08T11:00:00Z"
            };
            if path == "/admin/api/workspaces" {
                (403, r#"{"error":"forbidden"}"#.to_string())
            } else if path.starts_with("/v1/workspaces/eng/notes") {
                (200, r#"{"notes":[],"cursor":""}"#.to_string())
            } else if path == "/v1/workspaces/eng/sessions" {
                (
                    200,
                    json!({
                        "sessions": [{
                            "id": "sh_1",
                            "workspace_id": "eng",
                            "title": format!("Session v{ver}"),
                            "summary": "sum",
                            "topics": ["rust"],
                            "shared_by": "alice",
                            "access_mode": "rw",
                            "locked_by": null,
                            "lock_expires_at": null,
                            "version": ver,
                            "turn_count": 2,
                            "tools_included": false,
                            "created_at": "2026-12-08T09:00:00Z",
                            "updated_at": updated_at
                        }]
                    })
                    .to_string(),
                )
            } else if path == "/v1/workspaces/eng/sessions/sh_1" {
                (
                    200,
                    json!({
                        "id": "sh_1",
                        "workspace_id": "eng",
                        "title": format!("Session v{ver}"),
                        "summary": "sum",
                        "topics": ["rust"],
                        "shared_by": "alice",
                        "access_mode": "rw",
                        "locked_by": null,
                        "lock_expires_at": null,
                        "version": ver,
                        "turns": [
                            {"role": "user", "text": format!("hello v{ver}")},
                            {"role": "assistant", "text": format!("world v{ver}")}
                        ],
                        "tools_included": false,
                        "created_at": "2026-12-08T09:00:00Z",
                        "updated_at": updated_at
                    })
                    .to_string(),
                )
            } else {
                (404, "{}".to_string())
            }
        });

        let ws = RemoteWorkspaceCfg {
            name: "eng".into(),
            url: format!("http://{}", server.addr),
            role: "rw".into(),
            ..Default::default()
        };
        config::save_remote_workspace(&paths, &ws).unwrap();
        config::save_workspace_token(&paths, "eng", "frag_ws_testtoken1234567890").unwrap();
        let cfg = Config::load(&paths).unwrap();

        // 1. Listing remote sessions before sync must store summary with version=0, updated_at=0.
        let listed = list_remote_sessions(&store, &paths, &cfg, "eng", None).unwrap();
        assert_eq!(listed.len(), 1);
        let row_after_list = store.get_shared_session_cache("sh_1").unwrap().unwrap();
        assert_eq!(row_after_list.version, 0);
        assert_eq!(row_after_list.updated_at, 0);
        assert_eq!(row_after_list.turns_json, "[]");

        // 2. sync_workspace fetches full v1 turns.
        sync_workspace_with_token(&store, &paths, &ws, "frag_ws_testtoken1234567890").unwrap();
        let row_v1 = store.get_shared_session_cache("sh_1").unwrap().unwrap();
        assert_eq!(row_v1.version, 1);
        assert!(row_v1.turns_json.contains("hello v1"));

        // 3. Server bumps to v2; list_remote_sessions updates summary metadata without clobbering turns or bumping version.
        *server_version.lock().unwrap() = 2;
        list_remote_sessions(&store, &paths, &cfg, "eng", None).unwrap();
        let row_after_v2_list = store.get_shared_session_cache("sh_1").unwrap().unwrap();
        assert_eq!(row_after_v2_list.version, 1);
        assert!(row_after_v2_list.turns_json.contains("hello v1"));
        assert_eq!(row_after_v2_list.title, "Session v2");

        // 4. sync_workspace sees version 1 != 2 and fetches v2 turns.
        sync_workspace_with_token(&store, &paths, &ws, "frag_ws_testtoken1234567890").unwrap();
        let row_v2 = store.get_shared_session_cache("sh_1").unwrap().unwrap();
        assert_eq!(row_v2.version, 2);
        assert!(row_v2.turns_json.contains("hello v2"));

        // 5. Even if a legacy cache row is poisoned (matching version & updated_at, empty turns_json),
        //    sync_workspace still fetches full turns.
        let mut poisoned = row_v2.clone();
        poisoned.turns_json = "[]".into();
        store.upsert_shared_session_cache(&poisoned).unwrap();
        sync_workspace_with_token(&store, &paths, &ws, "frag_ws_testtoken1234567890").unwrap();
        let healed = store.get_shared_session_cache("sh_1").unwrap().unwrap();
        assert!(healed.turns_json.contains("hello v2"));

        let _ = server.finish();
    }

    #[test]
    fn sync_workspace_notes_delta_paginates_and_compares_rfc3339_timestamps() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();

        let make_note = |id: &str, updated_at: &str| {
            json!({
                "id": id,
                "workspace_id": "eng",
                "title": format!("Title {id}"),
                "description": "",
                "body": format!("Body {id}"),
                "kind": "fact",
                "topics": ["rust"],
                "tags": [],
                "projects": [],
                "status": "active",
                "author": "alice",
                "confirmations": 1,
                "version": 1,
                "supersedes": [],
                "verified_at": null,
                "created_at": "2026-12-08T10:00:00Z",
                "updated_at": updated_at
            })
        };

        let mut page1_notes = Vec::with_capacity(1000);
        for i in 0..999 {
            page1_notes.push(make_note(&format!("n_{i:04}"), "2026-12-08T12:00:00Z"));
        }
        // Notice: lexicographically "2026-12-08T12:00:00Z" > "2026-12-08T12:00:01.123456Z" ('Z' > '.'),
        // so RFC3339 parsing is required to advance to 12:00:01.123456Z.
        page1_notes.push(make_note("n_0999", "2026-12-08T12:00:01.123456Z"));
        let page1_body = json!({
            "notes": page1_notes,
            "cursor": "2026-12-08T12:00:01.123456Z"
        })
        .to_string();

        let page2_body = json!({
            "notes": [
                make_note("n_1000", "2026-12-08T12:00:02.500Z"),
                make_note("n_1001", "2026-12-08T12:00:02Z"),
            ],
            "cursor": "2026-12-08T12:00:02.500Z"
        })
        .to_string();

        let topic_b_body = json!({
            "notes": [
                make_note("n_b001", "2026-12-08T12:00:00Z")
            ],
            "cursor": "2026-12-08T12:00:00Z"
        })
        .to_string();

        let server = MockHttpServer::spawn(move |_method, path| {
            if path == "/admin/api/workspaces" {
                (403, r#"{"error":"forbidden"}"#.to_string())
            } else if path.starts_with("/v1/workspaces/eng/notes") {
                if path.contains("topic=topic-b") {
                    (200, topic_b_body.clone())
                } else if path.contains("since=2026-12-08T12%3A00%3A01.123456Z") {
                    (200, page2_body.clone())
                } else {
                    (200, page1_body.clone())
                }
            } else if path == "/v1/workspaces/eng/sessions" {
                (200, r#"{"sessions":[]}"#.to_string())
            } else {
                (404, "{}".to_string())
            }
        });

        let ws = RemoteWorkspaceCfg {
            name: "eng".into(),
            url: format!("http://{}", server.addr),
            role: "rw".into(),
            topics: vec!["topic-a".into(), "topic-b".into()],
            ..Default::default()
        };
        config::save_remote_workspace(&paths, &ws).unwrap();
        config::save_workspace_token(&paths, "eng", "frag_ws_testtoken1234567890").unwrap();

        let rep = sync_workspace_with_token(&store, &paths, &ws, "frag_ws_testtoken1234567890").unwrap();
        assert_eq!(rep.notes_synced, 1003);

        let rt = load_workspace_state(&paths, "eng");
        assert_eq!(
            rt.last_notes_cursor.as_deref(),
            Some("2026-12-08T12:00:02.500Z")
        );

        let reqs = server.finish();
        let note_reqs: Vec<&str> = reqs
            .iter()
            .filter(|(_, p)| p.starts_with("/v1/workspaces/eng/notes"))
            .map(|(_, p)| p.as_str())
            .collect();
        assert_eq!(note_reqs.len(), 3);
        assert!(note_reqs[0].contains("order=asc"));
        assert!(note_reqs[0].contains("limit=1000"));
        assert!(note_reqs[1].contains("since=2026-12-08T12%3A00%3A01.123456Z"));

        // Infinite-loop guard: if a full page of 1000 notes fails to advance `since`, stop cleanly.
        let mut stuck_notes = Vec::with_capacity(1000);
        for i in 0..1000 {
            stuck_notes.push(make_note(&format!("s_{i:04}"), "2026-12-08T13:00:00Z"));
        }
        let stuck_body = json!({
            "notes": stuck_notes,
            "cursor": "2026-12-08T13:00:00Z"
        })
        .to_string();
        let stuck_server = MockHttpServer::spawn(move |_method, path| {
            if path == "/admin/api/workspaces" {
                (403, r#"{"error":"forbidden"}"#.to_string())
            } else if path.starts_with("/v1/workspaces/eng2/notes") {
                (200, stuck_body.clone())
            } else if path == "/v1/workspaces/eng2/sessions" {
                (200, r#"{"sessions":[]}"#.to_string())
            } else {
                (404, "{}".to_string())
            }
        });
        let ws2 = RemoteWorkspaceCfg {
            name: "eng2".into(),
            url: format!("http://{}", stuck_server.addr),
            role: "rw".into(),
            ..Default::default()
        };
        let rep2 = sync_workspace_with_token(&store, &paths, &ws2, "frag_ws_testtoken1234567890").unwrap();
        assert_eq!(rep2.notes_synced, 1000);
        let stuck_reqs = stuck_server.finish();
        let stuck_note_reqs = stuck_reqs
            .iter()
            .filter(|(_, p)| p.starts_with("/v1/workspaces/eng2/notes"))
            .count();
        assert_eq!(stuck_note_reqs, 2);
    }
}
