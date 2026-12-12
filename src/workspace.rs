//! Remote team workspace client (`frag-server`), Gate 1 privacy firewall pre-flight,
//! local SQLite note/session cache, exclusive rw session lock leases, and `frag server init`.

use crate::adapters;
use crate::config::{self, AccessRole, AutoPublishMode, Config, Paths, RemoteWorkspaceCfg};
use crate::crew::snapshot::{self, Snapshot};
use crate::memory::{frontmatter, slugify};
use crate::model::{AgentKind, ItemKind, ParsedItem, SegmentMeta, now_ms};
use crate::store::{SharedSessionCacheRow, Store};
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
    pub is_crew: bool,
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
    pub crew: Option<Value>,
    #[serde(default)]
    pub tools_included: bool,
    #[serde(default)]
    #[allow(dead_code)]
    pub created_at: String,
    pub updated_at: String,
}

impl TurnTimestamp {
    pub(crate) fn millis(&self) -> Option<i64> {
        match self {
            Self::Epoch(t) => if *t < 10_000_000_000 { t.checked_mul(1000) } else { Some(*t) },
            Self::Iso(t) => parse_rfc3339_ms(t),
        }
    }
}

/// Normal caches keep their existing array. A crew cache stores an object, with
/// an empty object marking a crew summary whose full record has yet to be fetched.
#[derive(Deserialize)]
#[serde(untagged)]
enum CachedSession {
    Session(Vec<RemoteSessionTurn>),
    Crew {
        #[serde(default)]
        turns: Vec<RemoteSessionTurn>,
        #[serde(default)]
        crew: Option<Value>,
    },
}

impl SharedSessionCacheRow {
    pub(crate) fn is_crew(&self) -> bool {
        self.turns_json.starts_with('{')
    }

    /// A list-only entry: `list_remote_sessions` saw the summary, but the record was never fetched.
    pub(crate) fn is_list_only(&self) -> bool {
        self.turns_json.trim() == "{}" || (self.version == 0 && turns_json_is_empty(&self.turns_json))
    }

    pub(crate) fn snapshot(&self) -> Result<(Vec<RemoteSessionTurn>, Option<Value>)> {
        match serde_json::from_str(&self.turns_json).context("decoding cached session snapshot")? {
            CachedSession::Session(turns) => Ok((turns, None)),
            CachedSession::Crew { turns, crew } => Ok((turns, crew)),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct RemoteLockGrant {
    pub lock_token: String,
    pub locked_by: String,
    pub lock_expires_at: String,
    pub version: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteWorkspaceInstructions {
    #[allow(dead_code)]
    pub workspace_id: String,
    pub content: String,
    pub version: i64,
    #[serde(default)]
    #[allow(dead_code)]
    pub updated_by: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub updated_at: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteWorkspaceSkill {
    #[allow(dead_code)]
    pub workspace_id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    pub version: i64,
    #[serde(default)]
    #[allow(dead_code)]
    pub updated_by: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub created_at: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub updated_at: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteWorkspaceAssets {
    pub instructions: RemoteWorkspaceInstructions,
    #[serde(default)]
    pub skills: Vec<RemoteWorkspaceSkill>,
    #[serde(default)]
    pub etag: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSkillMeta {
    pub name: String,
    pub description: String,
    pub version: i64,
    pub file_count: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceAssetsMeta {
    pub instructions_version: i64,
    pub has_instructions: bool,
    pub etag: String,
    pub synced_at: i64,
    pub skills: Vec<WorkspaceSkillMeta>,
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

fn write_atomic_mode(path: &Path, content: &str, mode: u32) -> Result<()> {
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
        let mut f = if mode == 0o600 {
            adapters::create_private(&tmp)
                .with_context(|| format!("creating private file {}", tmp.display()))?
        } else {
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(mode);
            }
            opts.open(&tmp)
                .with_context(|| format!("creating file {}", tmp.display()))?
        };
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
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .with_context(|| format!("setting {:o} on {}", mode, path.display()))?;
    }
    Ok(())
}

fn write_private_0600(path: &Path, content: &str) -> Result<()> {
    write_atomic_mode(path, content, 0o600)
}

fn write_public_0644(path: &Path, content: &str) -> Result<()> {
    write_atomic_mode(path, content, 0o644)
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

fn lock_lease_updates(paths: &Paths) -> Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    let file = fs::OpenOptions::new().create(true).truncate(false).write(true)
        .mode(0o600).custom_flags(libc::O_NOFOLLOW)
        .open(paths.data_dir.join("session-locks.guard"))?;
    file.lock()?;
    Ok(file)
}

pub fn save_lock_lease(paths: &Paths, lease: SessionLockLease) -> Result<()> {
    let _guard = lock_lease_updates(paths)?;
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

#[cfg(test)]
pub fn has_active_lock_lease(paths: &Paths, workspace: &str, session_id: &str) -> bool {
    let Ok(Some(lease)) = get_lock_lease(paths, workspace, session_id) else {
        return false;
    };
    parse_rfc3339_ms(&lease.lock_expires_at) > Some(now_ms())
}

pub fn remove_lock_lease(paths: &Paths, workspace: &str, session_id: &str) -> Result<bool> {
    let _guard = lock_lease_updates(paths)?;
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
    let _guard = lock_lease_updates(paths)?;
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

pub(crate) fn save_workspace_state(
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
    curl_request_with_headers(target, method, path_and_query, body, &[])
}

fn curl_request_with_headers(
    target: HttpTarget<'_>,
    method: &str,
    path_and_query: &str,
    body: Option<&Value>,
    extra_headers: &[(&str, &str)],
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
    for (k, v) in extra_headers {
        cfg_lines.push(format!(
            "header = \"{}: {}\"",
            escape_curl_config_str(k)?,
            escape_curl_config_str(v)?
        ));
    }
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

#[derive(Debug)]
pub struct SecretBlockedError {
    pub gate: &'static str,
    pub findings: Vec<String>,
    pub message: String,
}

impl std::fmt::Display for SecretBlockedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SecretBlockedError {}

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
                let refs = extract_server_422_findings_list(body);
                let summary = if refs.is_empty() {
                    "secret detected".to_string()
                } else {
                    refs.join(", ")
                };
                let findings = if refs.is_empty() {
                    vec!["secret_detected".to_string()]
                } else {
                    refs
                };
                return SecretBlockedError {
                    gate: "Gate 2",
                    findings,
                    message: format!("rejected by server Gate 2 firewall (422 secret_detected): {summary}"),
                }
                .into();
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
        let message = format!(
            "Gate 1 firewall blocked upload (strict mode): {}; remove secrets or pass --redact",
            blocked.join(", ")
        );
        return Err(SecretBlockedError {
            gate: "Gate 1",
            findings: blocked,
            message,
        }
        .into());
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
    pub crew: Option<Value>,
    pub redacted_count: usize,
    pub stripped_count: usize,
}

/// Runs Gate 1 (`frag_privacy::Firewall`) on session fields and every turn BEFORE any HTTP call.
/// Returns `Ok(Ok(sanitized))` on clean, `Ok(Err(findings))` on strict secret hit, or `Err` on validation error.
pub fn scan_session_gate1_detailed(
    fw: &Firewall,
    title: &str,
    summary: &str,
    topics: &[String],
    turns: &[RemoteSessionTurn],
    redact: bool,
) -> Result<std::result::Result<SanitizedSession, Vec<String>>> {
    scan_snapshot_gate1_detailed(fw, title, summary, topics, turns, redact, None)
}

fn scan_snapshot_gate1_detailed(
    fw: &Firewall,
    title: &str,
    summary: &str,
    topics: &[String],
    turns: &[RemoteSessionTurn],
    redact: bool,
    crew: Option<(&Value, &[String])>,
) -> Result<std::result::Result<SanitizedSession, Vec<String>>> {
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
                if crew.is_some() || f.masked.is_empty() {
                    blocked.push(format!("{field}: {} (line {})", f.rule, f.line));
                } else {
                    blocked.push(format!("{field}: {} ({}, line {})", f.rule, f.masked, f.line));
                }
            }
        }
        let mut text = rep.sanitized;
        if let Some((_, roots)) = crew {
            for root in roots {
                let hits = text.matches(root).count();
                if hits != 0 {
                    text = text.replace(root, "<local-path>");
                    stripped_count += hits;
                }
            }
        }
        text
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

    let scanned_crew = crew.map(|(payload, _)| {
        frag_privacy::scan_json_strings(payload, "crew", true, &mut scan_field)
    });
    if !blocked.is_empty() {
        return Ok(Err(blocked));
    }

    if s_title.trim().is_empty() {
        bail!("session title cannot be empty");
    }

    let crew = if let Some(payload) = scanned_crew {
        let payload = payload.context("crew snapshot keys collide after redaction")?;
        let mut snapshot: Snapshot = serde_json::from_value(payload).context("invalid sanitized crew snapshot")?;
        snapshot.cap_diffs();
        Some(serde_json::to_value(snapshot)?)
    } else {
        None
    };

    Ok(Ok(SanitizedSession {
        title: s_title,
        summary: s_summary,
        topics: s_topics,
        turns: s_turns,
        crew,
        redacted_count,
        stripped_count,
    }))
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
    enforce_gate1(scan_session_gate1_detailed(fw, title, summary, topics, turns, redact)?)
}

fn enforce_gate1(result: std::result::Result<SanitizedSession, Vec<String>>) -> Result<SanitizedSession> {
    match result {
        Ok(sanitized) => Ok(sanitized),
        Err(blocked) => bail!(
            "Gate 1 firewall blocked session upload (strict mode): {}; remove secrets or pass --redact",
            blocked.join(", ")
        ),
    }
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
    pub assets_updated: bool,
}

pub fn join_workspace(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    opts: JoinOpts,
) -> Result<JoinResult> {
    let ws_id = validate_path_segment("workspace id", &opts.workspace)?
        .to_ascii_lowercase();
    if ws_id == "personal" {
        bail!("the workspace name 'personal' is reserved for local sessions; ask the admin for another name");
    }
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
                    || row.is_crew() != sum.is_crew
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

    let assets_updated = sync_workspace_assets_inner(paths, &ws_id, target, true)?;

    runtime.last_notes_cursor = max_cursor;
    runtime.last_synced_at = Some(now_ms());
    save_workspace_state(paths, &ws_id, runtime)?;

    Ok(SyncWorkspaceReport {
        workspace: ws_id,
        notes_synced,
        sessions_synced,
        assets_updated,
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
    if let Ok(ws_id) = validate_ws_name(trimmed) {
        let _ = remove_path_if_exists(&paths.workspace_dir(&ws_id));
        let _ = remove_path_if_exists(&paths.workspace_env_root(&ws_id));
        let _ = remove_path_if_exists(&paths.generated.join("ws").join(&ws_id));
    }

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
    // A crew record this frag cannot read keeps the previous cache entry.
    if rec.crew.as_ref().is_some_and(|crew| Snapshot::from_json(crew).is_err()) {
        return Ok(());
    }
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
        turns_json: if let Some(crew) = &rec.crew {
            json!({"turns": rec.turns, "crew": crew}).to_string()
        } else {
            serde_json::to_string(&rec.turns)?
        },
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
pub enum AutoPublishDetail {
    Published(String),
    QuarantinedSecrets(Vec<String>),
    Skipped,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AutoPublishOutcome {
    Published(String),
    QuarantinedSecrets,
    Skipped,
}

/// Runs Gate 1 `ScanPolicy::Strict` and auto-publishes to `frag-server` when eligible.
/// NEVER makes a network call if any secret is detected.
pub fn try_auto_publish_note_detailed(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    ws: &RemoteWorkspaceCfg,
    input: PublishNoteInput,
) -> AutoPublishDetail {
    if ws.auto_publish == AutoPublishMode::Manual {
        return AutoPublishDetail::Skipped;
    }
    let Some(role) = AccessRole::parse(&ws.role) else {
        return AutoPublishDetail::Skipped;
    };
    if !matches!(role, AccessRole::Rw | AccessRole::Admin) {
        return AutoPublishDetail::Skipped;
    }
    let tokens = config::load_workspace_tokens(paths);
    let Some(token) = tokens.get(&ws.name).filter(|t| !t.trim().is_empty()) else {
        return AutoPublishDetail::Skipped;
    };
    if validate_server_url(&ws.url, ws.allow_insecure_http).is_err() {
        return AutoPublishDetail::Skipped;
    }

    let strict_input = PublishNoteInput {
        redact: false,
        ..input
    };
    let fw = firewall_for_workspace(paths, cfg, &ws.name);
    let sanitized = match scan_note_gate1(&fw, &strict_input) {
        Ok((s, _, _)) => s,
        Err(err) => {
            if let Some(blocked) = err.downcast_ref::<SecretBlockedError>() {
                return AutoPublishDetail::QuarantinedSecrets(blocked.findings.clone());
            }
            return AutoPublishDetail::Skipped;
        }
    };

    let Ok(ws_id) = validate_path_segment("workspace", &ws.name) else {
        return AutoPublishDetail::Skipped;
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
        return AutoPublishDetail::Skipped;
    };
    if status == 422 {
        let is_secret = serde_json::from_str::<Value>(&resp_body)
            .ok()
            .and_then(|v| v.get("error").and_then(Value::as_str).map(|c| c == "secret_detected"))
            .unwrap_or(false);
        if is_secret {
            return AutoPublishDetail::QuarantinedSecrets(extract_server_422_findings(&resp_body));
        }
        return AutoPublishDetail::Skipped;
    }
    if !(200..300).contains(&status) {
        return AutoPublishDetail::Skipped;
    }
    let Ok(note) = serde_json::from_str::<RemoteNoteRecord>(&resp_body) else {
        return AutoPublishDetail::Skipped;
    };
    let _ = cache_remote_note(store, &ws_id, &note);
    AutoPublishDetail::Published(note.id)
}

/// Runs Gate 1 `ScanPolicy::Strict` and auto-publishes to `frag-server` when eligible.
/// NEVER makes a network call if any secret is detected.
#[allow(dead_code)] // kept for existing callers and tests
pub fn try_auto_publish_note(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    ws: &RemoteWorkspaceCfg,
    input: PublishNoteInput,
) -> AutoPublishOutcome {
    match try_auto_publish_note_detailed(store, paths, cfg, ws, input) {
        AutoPublishDetail::Published(id) => AutoPublishOutcome::Published(id),
        AutoPublishDetail::QuarantinedSecrets(_) => AutoPublishOutcome::QuarantinedSecrets,
        AutoPublishDetail::Skipped => AutoPublishOutcome::Skipped,
    }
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
    pub diffs: bool,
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

pub(crate) fn build_session_turns_from_store(
    store: &Store,
    sid: &str,
    include_tools: bool,
) -> Result<(String, String, Vec<RemoteSessionTurn>)> {
    let sess = store.session(sid)?;
    anyhow::ensure!(!store.is_crew_session(sid)?, "crew and role sessions cannot use transcript sharing");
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

pub(crate) fn scan_local_snapshot(
    store: &Store,
    fw: &Firewall,
    sid: &str,
    opts: &ShareSessionOpts,
) -> Result<SanitizedSession> {
    enforce_gate1(scan_local_snapshot_detailed(store, fw, sid, opts)?)
}

/// Like `scan_local_snapshot`, but a Gate 1 block is `Ok(Err(findings))`; every other failure
/// (a refused session, a snapshot that cannot be built) stays an error.
pub(crate) fn scan_local_snapshot_detailed(
    store: &Store,
    fw: &Firewall,
    sid: &str,
    opts: &ShareSessionOpts,
) -> Result<std::result::Result<SanitizedSession, Vec<String>>> {
    if !store.has_crew(sid)? {
        anyhow::ensure!(!opts.diffs, "--diffs is only supported for crew snapshots");
        let (title, summary, turns) = build_session_turns_from_store(store, sid, opts.include_tools)?;
        return scan_session_gate1_detailed(fw, &title, &summary, &opts.topics, &turns, opts.redact);
    }
    anyhow::ensure!(opts.mode.trim().eq_ignore_ascii_case("ro"), "crew snapshots can only be shared in read-only (ro) mode");
    let session = store.session(sid)?;
    anyhow::ensure!(session.workspace == "personal", "share a crew snapshot from its original personal crew");
    let (crew, turns, mut roots) = snapshot::build(store, sid, opts.include_tools, opts.diffs)?;
    // The usual session rules can shorten a root to <home>/... before exact root masking.
    let sanitized_roots = roots.iter().map(|root| fw.scan(root, ScanPolicy::Strict).sanitized)
        .filter(|root| !root.trim().is_empty()).collect::<Vec<_>>();
    roots.extend(sanitized_roots);
    roots.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    roots.dedup();
    let title = session.title;
    let summary = format!("{title} ({} tasks)", crew.tasks.len());
    let crew = serde_json::to_value(crew)?;
    scan_snapshot_gate1_detailed(fw, &title, &summary, &opts.topics, &turns, opts.redact, Some((&crew, &roots)))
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
    let fw = firewall_for_workspace(paths, cfg, &ws.name);
    let sanitized = scan_local_snapshot(store, &fw, &sid, &opts)?;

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
    let mut req_body = json!({
        "title": sanitized.title,
        "summary": sanitized.summary,
        "topics": sanitized.topics,
        "access_mode": mode,
        "turns": sanitized.turns,
        "tools_included": opts.include_tools,
        "redact": opts.redact,
    });
    if let Some(crew) = sanitized.crew {
        req_body["crew"] = crew;
    }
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
            let has_turns = existing.workspace == ws_id && existing.is_crew() == sum.is_crew
                && !turns_json_is_empty(&existing.turns_json);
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
                existing.turns_json = if sum.is_crew { "{}" } else { "[]" }.into();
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
                turns_json: if sum.is_crew { "{}" } else { "[]" }.into(),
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
    let (ws_id, rec) = fetch_remote_record(paths, cfg, ws_name, snap_id)?;
    cache_remote_session_record(store, &ws_id, &rec)?;
    Ok(rec)
}

/// Fetches a shared record without caching it. Crew pulls cache it with their import.
fn fetch_remote_record(
    paths: &Paths,
    cfg: &Config,
    ws_name: &str,
    snap_id: &str,
) -> Result<(String, RemoteSessionRecord)> {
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
    Ok((ws_id, rec))
}

pub fn pull_session(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    ws_name: &str,
    snap_id: &str,
) -> Result<PullSessionResult> {
    pull_session_with(store, paths, cfg, ws_name, snap_id, None, None)
}

pub fn pull_session_with(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    ws_name: &str,
    snap_id: &str,
    agent: Option<AgentKind>,
    cwd: Option<&Path>,
) -> Result<PullSessionResult> {
    let (ws_id, rec) = fetch_remote_record(paths, cfg, ws_name, snap_id)?;
    if rec.crew.is_none() {
        cache_remote_session_record(store, &ws_id, &rec)?;
    }
    pull_session_from_record(store, paths, cfg, ws_name, rec, agent, cwd)
}

fn pull_session_from_record(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    ws_name: &str,
    rec: RemoteSessionRecord,
    agent: Option<AgentKind>,
    cwd: Option<&Path>,
) -> Result<PullSessionResult> {
    let ws_id = validate_ws_name(ws_name)?;
    anyhow::ensure!(!ws_id.eq_ignore_ascii_case("personal"), "the workspace name 'personal' is reserved for local sessions");
    let cwd = cwd
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| {
            std::env::current_dir()
                .unwrap_or_else(|_| paths.home.clone())
                .to_string_lossy()
                .into_owned()
        });
    if let Some(crew) = &rec.crew {
        let snapshot = Snapshot::from_json(crew)?;
        let local_session_id = snapshot::import(store, paths, &ws_id, &cwd, &rec, snapshot)?;
        return Ok(PullSessionResult { local_session_id, record: rec });
    }
    let agent = agent.unwrap_or_else(|| {
        cfg.enabled_agents()
            .into_iter()
            .next()
            .unwrap_or(AgentKind::Claude)
    });

    let share_mode = match rec.access_mode.as_str() {
        "rw" => "rw",
        "ro" => "ro",
        _ => "private",
    };
    let sid = store.create_session_in(&rec.title, &cwd, "frag", &ws_id, share_mode)?;
    store.set_named(&sid)?;

    let now = now_ms();
    // The pulled history lives in frag's DB only: no native transcript file, so no path.
    let native_id = format!("pull-{}", uuid::Uuid::new_v4().simple());
    let seg_meta = SegmentMeta {
        native_id: Some(native_id.clone()),
        cwd: Some(cwd.clone()),
        title: Some(rec.title.clone()),
        started_at: Some(now),
        last_activity_at: Some(now),
        ..Default::default()
    };
    let seg_id = store.upsert_segment(&crate::store::SegmentUpsert {
        agent,
        native_id: &native_id,
        transcript_path: "",
        cwd: &cwd,
        meta: &seg_meta,
    })?;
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
            let ts = t.ts.as_ref().and_then(TurnTimestamp::millis);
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

    let max_item_id = store.session_max_item_id(&sid)?;
    store.set_session_workspace_sync(&sid, share_mode, Some(&rec.id), rec.version, max_item_id)?;

    Ok(PullSessionResult {
        local_session_id: sid,
        record: rec,
    })
}

struct LockConflict {
    locked_by: Option<String>,
    lock_expires_at: Option<String>,
}

fn lock_session_raw(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    ws_name: &str,
    snap_id: &str,
    ttl_secs: u64,
) -> Result<std::result::Result<RemoteLockGrant, LockConflict>> {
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
    if status == 423 {
        let _ = remove_lock_lease(paths, &ws_id, &clean_id);
        let val = serde_json::from_str::<Value>(&body).ok();
        let locked_by = val
            .as_ref()
            .and_then(|v| v.get("locked_by").and_then(Value::as_str))
            .map(str::to_string);
        let lock_expires_at = val
            .as_ref()
            .and_then(|v| v.get("lock_expires_at").and_then(Value::as_str))
            .map(str::to_string);
        return Ok(Err(LockConflict {
            locked_by,
            lock_expires_at,
        }));
    }
    ensure_success(status, &body)?;

    let grant: RemoteLockGrant =
        serde_json::from_str(&body).context("parsing lock grant response")?;

    if let Err(err) = save_lock_lease(
        paths,
        SessionLockLease {
            workspace: ws_id.clone(),
            session_id: clean_id.clone(),
            lock_token: grant.lock_token.clone(),
            locked_by: grant.locked_by.clone(),
            lock_expires_at: grant.lock_expires_at.clone(),
            version: grant.version,
        },
    ) {
        let path = format!(
            "/v1/workspaces/{}/sessions/{}/unlock",
            pct_encode(&ws_id),
            pct_encode(&clean_id),
        );
        let _ = curl_request(
            target_for(ws, &token, DEFAULT_HTTP_TIMEOUT_SECS),
            "POST",
            &path,
            Some(&json!({"lock_token": grant.lock_token, "force": false})),
        );
        return Err(err);
    }

    if let Ok(Some(mut cached)) = store.get_shared_session_cache(&clean_id)
        && cached.workspace == ws_id
    {
        cached.locked_by = Some(grant.locked_by.clone());
        cached.lock_expires_at = parse_rfc3339_ms(&grant.lock_expires_at);
        cached.version = grant.version;
        let _ = store.upsert_shared_session_cache(&cached);
    }

    Ok(Ok(grant))
}

pub fn lock_session(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    ws_name: &str,
    snap_id: &str,
    ttl_secs: u64,
) -> Result<RemoteLockGrant> {
    match lock_session_raw(store, paths, cfg, ws_name, snap_id, ttl_secs)? {
        Ok(grant) => Ok(grant),
        Err(c) => {
            let holder = c.locked_by.as_deref().unwrap_or("another user");
            let until = c.lock_expires_at.as_deref().unwrap_or("unknown");
            bail!("session is locked (423) by @{holder} until {until}");
        }
    }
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

fn push_via_live_sync(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    sid: &str,
    redact: bool,
) -> Result<RemoteSessionRecord> {
    if redact {
        store.set_session_redact_on_push(sid, true)?;
    }
    match sync_local_shared_session_inner(store, paths, cfg, sid)? {
        (LivePushOutcome::Pushed { .. }, Some(rec)) => Ok(rec),
        (LivePushOutcome::SecretBlocked { findings }, _) => bail!(
            "secret detected ({}); remove secrets or pass --redact",
            findings.join(", ")
        ),
        (LivePushOutcome::Conflict { remote_version, locked_by }, _) => bail!(
            "session conflict at v{remote_version}{}",
            locked_by
                .map(|h| format!(" (locked by @{h})"))
                .unwrap_or_default()
        ),
        (LivePushOutcome::SkippedPrivate, _) => bail!(
            "local session '{}' is private; run `frag session share` first",
            &sid[..8.min(sid.len())]
        ),
        (LivePushOutcome::UpToDate, _) => bail!(
            "local session '{}' has no pending turns to push",
            &sid[..8.min(sid.len())]
        ),
        _ => bail!("failed to push local session '{}'", &sid[..8.min(sid.len())]),
    }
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
    let sid = store.resolve_session(session_id)?;
    if store.has_crew(&sid)? {
        let snap_id = validate_path_segment("session id", snap_id)?;
        let existing = fetch_remote_session(store, paths, cfg, &ws_id, &snap_id)?;
        let crew = existing.crew.as_ref().context("target is not a crew snapshot")?;
        let previous = Snapshot::from_json(crew)?;
        let fw = firewall_for_workspace(paths, cfg, &ws_id);
        let sanitized = scan_local_snapshot(store, &fw, &sid, &ShareSessionOpts {
            session: sid.clone(),
            workspace: ws_id.clone(),
            mode: "ro".into(),
            topics: existing.topics,
            include_tools: existing.tools_included,
            diffs: previous.diffs_included,
            redact,
            dry_run: false,
        })?;
        let body = json!({
            "expected_version": existing.version,
            "title": sanitized.title,
            "summary": sanitized.summary,
            "topics": sanitized.topics,
            "turns": sanitized.turns,
            "tools_included": existing.tools_included,
            "crew": sanitized.crew,
            "redact": redact,
        });
        let path = format!("/v1/workspaces/{}/sessions/{}", pct_encode(&ws_id), pct_encode(&snap_id));
        let target = target_for(ws, &token, DEFAULT_HTTP_TIMEOUT_SECS);
        let (status, response) = curl_request(target, "PUT", &path, Some(&body))?;
        ensure_success(status, &response)?;
        let record = serde_json::from_str(&response).context("parsing pushed crew snapshot")?;
        cache_remote_session_record(store, &ws_id, &record)?;
        return Ok(record);
    }
    let local_sess = store.session(&sid)?;

    let is_first_push_recovery = local_sess.remote_snap_id.is_none()
        && local_sess.workspace.eq_ignore_ascii_case(&ws_id)
        && (snap_id.trim().is_empty() || snap_id == sid || sid.starts_with(snap_id));
    if is_first_push_recovery {
        return push_via_live_sync(store, paths, cfg, &sid, redact);
    }

    let clean_snap = validate_path_segment("session id", snap_id)?;

    let lease_opt = get_lock_lease(paths, &ws_id, &clean_snap)?;
    if lease_opt.is_none()
        && local_sess.workspace.eq_ignore_ascii_case(&ws_id)
        && local_sess.remote_snap_id.as_deref() == Some(clean_snap.as_str())
        && (local_sess.sync_status == "secret_blocked" || local_sess.share_mode == "ro")
    {
        return push_via_live_sync(store, paths, cfg, &sid, redact);
    }
    let mut lease = lease_opt.with_context(|| {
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

    let max_item_id = store.session_max_item_id(&sid)?;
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

    let linked = store.session_by_remote_snap(&ws_id, &clean_snap)?;
    let target_sess = if let Some(row) = linked {
        Some(row)
    } else if local_sess.workspace.eq_ignore_ascii_case(&ws_id) {
        Some(local_sess)
    } else {
        None
    };
    if let Some(target) = target_sess {
        let target_max = if target.id == sid {
            max_item_id
        } else {
            store.session_max_item_id(&target.id)?
        };
        let share_mode = if target.share_mode == "ro" { "ro" } else { "rw" };
        store.set_session_workspace_sync(
            &target.id,
            share_mode,
            Some(&updated.id),
            updated.version,
            target_max,
        )?;
        store.set_session_sync_status(&target.id, "")?;
        if redact {
            store.set_session_redact_on_push(&target.id, true)?;
        }
    }

    Ok(updated)
}

/* ==================== WORKSPACE ASSETS, QUARANTINE & LIVE SYNC ==================== */

const MAX_INSTRUCTIONS_BYTES: usize = 256 * 1024;
const MAX_SKILL_FILES: usize = 32;
const MAX_SKILL_TOTAL_BYTES: usize = 512 * 1024;
const MAX_SKILL_PATH_SEGMENTS: usize = 4;

pub fn workspace_instructions_path(paths: &Paths, ws: &str) -> PathBuf {
    paths.workspace_dir(ws).join("instructions.md")
}

pub fn workspace_skills_dir(paths: &Paths, ws: &str) -> PathBuf {
    paths.workspace_dir(ws).join("skills")
}

fn workspace_assets_meta_path(paths: &Paths, ws: &str) -> PathBuf {
    paths.workspace_dir(ws).join("assets.json")
}

pub fn load_workspace_assets_meta(paths: &Paths, ws: &str) -> WorkspaceAssetsMeta {
    let Ok(ws_id) = validate_ws_name(ws) else {
        return WorkspaceAssetsMeta::default();
    };
    let file = workspace_assets_meta_path(paths, &ws_id);
    let Ok(text) = fs::read_to_string(&file) else {
        return WorkspaceAssetsMeta::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

fn validate_ws_name(raw: &str) -> Result<String> {
    let clean = validate_path_segment("workspace", raw)?;
    if clean.contains("..") {
        bail!("invalid workspace: '{raw}'");
    }
    Ok(clean)
}

fn validate_skill_name(name: &str) -> Result<()> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        bail!("skill name must be 1..=64 characters");
    }
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        bail!("skill name must start with a lowercase ASCII letter or digit");
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
    {
        bail!("skill name may only contain lowercase ASCII letters, digits, '-' and '_'");
    }
    Ok(())
}

fn validate_skill_file_path(path: &str) -> Result<()> {
    if path.is_empty() {
        bail!("skill file path cannot be empty");
    }
    if path.starts_with('/') || path.starts_with('\\') {
        bail!("skill file path '{path}' must be relative");
    }
    if path.ends_with('/') {
        bail!("skill file path '{path}' must not end with '/'");
    }
    if path.contains('\\') {
        bail!("skill file path '{path}' must not contain backslashes");
    }
    if path.contains('\0') || path.chars().any(char::is_control) {
        bail!("skill file path must not contain null or control characters");
    }
    let segments: Vec<&str> = path.split('/').collect();
    if segments.len() > MAX_SKILL_PATH_SEGMENTS {
        bail!("skill file path '{path}' exceeds maximum depth of {MAX_SKILL_PATH_SEGMENTS} segments");
    }
    for seg in segments {
        if seg.is_empty() {
            bail!("skill file path '{path}' contains an empty segment");
        }
        if seg == "." || seg == ".." {
            bail!("skill file path '{path}' must not contain '.' or '..' components");
        }
    }
    Ok(())
}

fn validate_skill_files(files: &BTreeMap<String, String>) -> Result<()> {
    if files.len() > MAX_SKILL_FILES {
        bail!("skill bundle exceeds maximum of {MAX_SKILL_FILES} files");
    }
    match files.get("SKILL.md") {
        Some(content) if !content.trim().is_empty() => {}
        _ => bail!("skill bundle must include a non-empty 'SKILL.md' file"),
    }

    let mut total_bytes = 0usize;
    let mut seen_lower: HashSet<String> = HashSet::with_capacity(files.len());
    let mut dir_prefixes_lower: HashSet<String> = HashSet::new();

    for (path, content) in files {
        validate_skill_file_path(path)?;
        let lower = path.to_ascii_lowercase();
        if !seen_lower.insert(lower.clone()) {
            bail!("skill bundle contains duplicate paths differing only by case: '{path}'");
        }
        total_bytes = total_bytes
            .checked_add(content.len())
            .context("skill bundle size overflow")?;
        if total_bytes > MAX_SKILL_TOTAL_BYTES {
            bail!("skill bundle exceeds maximum total size of 512 KiB");
        }
        let mut prefix = String::new();
        let parts: Vec<&str> = lower.split('/').collect();
        for seg in &parts[..parts.len().saturating_sub(1)] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(seg);
            dir_prefixes_lower.insert(prefix.clone());
        }
    }

    for lower in &seen_lower {
        if dir_prefixes_lower.contains(lower) {
            bail!("skill bundle path '{lower}' conflicts with a directory prefix");
        }
    }

    Ok(())
}

fn ensure_real_dir(dir: &Path) -> Result<()> {
    if let Ok(md) = fs::symlink_metadata(dir)
        && md.file_type().is_symlink()
    {
        fs::remove_file(dir).with_context(|| format!("removing symlink at {}", dir.display()))?;
    }
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))
}

fn remove_path_if_exists(path: &Path) -> Result<()> {
    let Ok(md) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    if md.file_type().is_symlink() || !md.is_dir() {
        fs::remove_file(path).with_context(|| format!("removing {}", path.display()))
    } else {
        fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))
    }
}

pub fn materialize_workspace_assets(
    paths: &Paths,
    ws: &str,
    bundle: &RemoteWorkspaceAssets,
) -> Result<WorkspaceAssetsMeta> {
    let ws_id = validate_ws_name(ws)?;

    // Validate the entire bundle BEFORE writing anything to disk.
    if bundle.instructions.content.len() > MAX_INSTRUCTIONS_BYTES {
        bail!(
            "workspace instructions exceed maximum size of {MAX_INSTRUCTIONS_BYTES} bytes (got {} bytes)",
            bundle.instructions.content.len()
        );
    }
    let mut expected_skills: HashSet<String> = HashSet::with_capacity(bundle.skills.len());
    for skill in &bundle.skills {
        validate_skill_name(&skill.name)?;
        if !expected_skills.insert(skill.name.clone()) {
            bail!("duplicate skill name '{}' in workspace assets bundle", skill.name);
        }
        validate_skill_files(&skill.files)?;
    }

    let ws_dir = paths.workspace_dir(&ws_id);
    ensure_real_dir(&ws_dir)?;

    #[cfg(unix)]
    let _sync_lock = {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        let lock_path = ws_dir.join(".sync.lock");
        if let Ok(md) = fs::symlink_metadata(&lock_path)
            && (md.file_type().is_symlink() || md.is_dir())
        {
            remove_path_if_exists(&lock_path)?;
        }
        let lock_file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(&lock_path)
            .with_context(|| format!("opening {}", lock_path.display()))?;
        if unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("locking workspace assets for '{ws_id}'"));
        }
        lock_file
    };

    let inst_path = workspace_instructions_path(paths, &ws_id);
    if let Ok(md) = fs::symlink_metadata(&inst_path)
        && (md.file_type().is_symlink() || md.is_dir())
    {
        remove_path_if_exists(&inst_path)?;
    }
    write_public_0644(&inst_path, &bundle.instructions.content)?;

    let skills_dir = workspace_skills_dir(paths, &ws_id);
    ensure_real_dir(&skills_dir)?;

    for entry in fs::read_dir(&skills_dir).with_context(|| format!("reading {}", skills_dir.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with(".tmp-") || !expected_skills.contains(name_str.as_ref()) {
            remove_path_if_exists(&entry.path())?;
        }
    }

    let mut skill_metas = Vec::with_capacity(bundle.skills.len());
    for skill in &bundle.skills {
        let nonce = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let stage_dir = skills_dir.join(format!(".tmp-{}-{}-{nonce}", skill.name, std::process::id()));
        fs::create_dir_all(&stage_dir)
            .with_context(|| format!("creating staging dir {}", stage_dir.display()))?;

        let write_stage = (|| -> Result<()> {
            for (rel_path, content) in &skill.files {
                let dest = stage_dir.join(rel_path);
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent)
                        .with_context(|| format!("creating {}", parent.display()))?;
                }
                let mut opts = fs::OpenOptions::new();
                opts.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    opts.mode(0o644);
                }
                let mut f = opts
                    .open(&dest)
                    .with_context(|| format!("creating {}", dest.display()))?;
                f.write_all(content.as_bytes())?;
                f.flush()?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&dest, fs::Permissions::from_mode(0o644))?;
                }
            }
            Ok(())
        })();
        if let Err(err) = write_stage {
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(err);
        }

        let target_dir = skills_dir.join(&skill.name);
        if let Err(err) = remove_path_if_exists(&target_dir) {
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(err);
        }
        if let Err(err) = fs::rename(&stage_dir, &target_dir) {
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(err).with_context(|| {
                format!("moving {} to {}", stage_dir.display(), target_dir.display())
            });
        }

        skill_metas.push(WorkspaceSkillMeta {
            name: skill.name.clone(),
            description: skill.description.clone(),
            version: skill.version,
            file_count: skill.files.len(),
        });
    }

    let meta = WorkspaceAssetsMeta {
        instructions_version: bundle.instructions.version,
        has_instructions: !bundle.instructions.content.trim().is_empty(),
        etag: bundle.etag.clone(),
        synced_at: now_ms(),
        skills: skill_metas,
    };
    write_public_0644(
        &workspace_assets_meta_path(paths, &ws_id),
        &serde_json::to_string_pretty(&meta)?,
    )?;

    Ok(meta)
}

fn sync_workspace_assets_inner(
    paths: &Paths,
    ws_id: &str,
    target: HttpTarget<'_>,
    allow_404: bool,
) -> Result<bool> {
    let mut meta = load_workspace_assets_meta(paths, ws_id);
    let etag_hdr = meta.etag.trim().to_string();
    let headers: Vec<(&str, &str)> = if etag_hdr.is_empty() {
        Vec::new()
    } else {
        vec![("If-None-Match", etag_hdr.as_str())]
    };

    let path = format!("/v1/workspaces/{}/assets", pct_encode(ws_id));
    let (status, body) = curl_request_with_headers(target, "GET", &path, None, &headers)?;
    if allow_404 && status == 404 {
        return Ok(false);
    }
    if status == 304 {
        meta.synced_at = now_ms();
        ensure_real_dir(&paths.workspace_dir(ws_id))?;
        write_public_0644(
            &workspace_assets_meta_path(paths, ws_id),
            &serde_json::to_string_pretty(&meta)?,
        )?;
        return Ok(false);
    }
    ensure_success(status, &body)?;

    let bundle: RemoteWorkspaceAssets =
        serde_json::from_str(&body).context("parsing workspace assets response")?;
    materialize_workspace_assets(paths, ws_id, &bundle)?;
    Ok(true)
}

pub fn sync_workspace_assets(
    paths: &Paths,
    cfg: &Config,
    ws_name: &str,
    timeout_secs: Option<u64>,
) -> Result<bool> {
    let (ws, token) = find_remote_and_token(paths, cfg, ws_name)?;
    let ws_id = validate_ws_name(&ws.name)?;
    let target = target_for(ws, &token, timeout_secs.unwrap_or(DEFAULT_HTTP_TIMEOUT_SECS));
    sync_workspace_assets_inner(paths, &ws_id, target, false)
}

pub fn set_workspace_instructions(
    paths: &Paths,
    cfg: &Config,
    ws_name: &str,
    content: &str,
) -> Result<RemoteWorkspaceInstructions> {
    if content.len() > MAX_INSTRUCTIONS_BYTES {
        bail!("instructions content exceeds 256 KiB limit");
    }
    let (ws, token) = find_remote_and_token(paths, cfg, ws_name)?;
    let ws_id = validate_ws_name(&ws.name)?;

    let fw = firewall_for_workspace(paths, cfg, &ws_id);
    let rep = fw.scan(content, ScanPolicy::Strict);
    if !rep.allowed {
        let refs: Vec<String> = rep
            .findings
            .iter()
            .map(|f| format!("instructions: {} (line {})", f.rule, f.line))
            .collect();
        bail!(
            "Gate 1 firewall blocked instructions upload (strict mode): {}",
            refs.join(", ")
        );
    }

    let req_body = json!({ "content": rep.sanitized });
    let path = format!("/v1/workspaces/{}/instructions", pct_encode(&ws_id));
    let target = target_for(ws, &token, DEFAULT_HTTP_TIMEOUT_SECS);
    let (status, resp_body) = curl_request(target, "PUT", &path, Some(&req_body))?;
    ensure_success(status, &resp_body)?;

    let saved: RemoteWorkspaceInstructions =
        serde_json::from_str(&resp_body).context("parsing workspace instructions response")?;
    sync_workspace_assets_inner(paths, &ws_id, target, false)?;
    Ok(saved)
}

fn collect_skill_dir_files(
    root: &Path,
    cur: &Path,
    depth: usize,
    files: &mut BTreeMap<String, String>,
    total_bytes: &mut usize,
) -> Result<()> {
    for entry in fs::read_dir(cur).with_context(|| format!("reading {}", cur.display()))? {
        let entry = entry?;
        let path = entry.path();
        let md = fs::symlink_metadata(&path)
            .with_context(|| format!("inspecting {}", path.display()))?;
        if md.file_type().is_symlink() {
            bail!("symlinks are not allowed in workspace skill directories: {}", path.display());
        }
        let rel = path
            .strip_prefix(root)
            .with_context(|| format!("computing relative path for {}", path.display()))?;
        let rel_str = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        if md.is_dir() {
            if depth + 1 >= MAX_SKILL_PATH_SEGMENTS {
                bail!("skill directory depth exceeds {MAX_SKILL_PATH_SEGMENTS} segments at '{rel_str}'");
            }
            collect_skill_dir_files(root, &path, depth + 1, files, total_bytes)?;
            continue;
        }
        if !md.is_file() {
            bail!("non-regular file is not allowed in skill bundle: '{rel_str}'");
        }
        if files.len() >= MAX_SKILL_FILES {
            bail!("skill bundle exceeds maximum of {MAX_SKILL_FILES} files");
        }
        let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        *total_bytes = total_bytes
            .checked_add(bytes.len())
            .context("skill bundle size overflow")?;
        if *total_bytes > MAX_SKILL_TOTAL_BYTES {
            bail!("skill bundle exceeds maximum total size of 512 KiB");
        }
        let text = String::from_utf8(bytes)
            .map_err(|_| anyhow::anyhow!("skill file '{rel_str}' must be valid UTF-8 text"))?;
        if text.contains('\0') {
            bail!("skill file '{rel_str}' contains binary NUL byte");
        }
        validate_skill_file_path(&rel_str)?;
        files.insert(rel_str, text);
    }
    Ok(())
}

pub fn push_workspace_skill(
    paths: &Paths,
    cfg: &Config,
    ws_name: &str,
    dir: &Path,
) -> Result<RemoteWorkspaceSkill> {
    let md = fs::symlink_metadata(dir)
        .with_context(|| format!("reading skill directory {}", dir.display()))?;
    if md.file_type().is_symlink() {
        bail!("skill directory must not be a symlink: {}", dir.display());
    }
    if !md.is_dir() {
        bail!("skill path is not a directory: {}", dir.display());
    }
    let skill_name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .context("invalid skill directory name")?;
    validate_skill_name(skill_name)?;

    let mut files = BTreeMap::new();
    let mut total_bytes = 0usize;
    collect_skill_dir_files(dir, dir, 0, &mut files, &mut total_bytes)?;
    validate_skill_files(&files)?;

    let (ws, token) = find_remote_and_token(paths, cfg, ws_name)?;
    let ws_id = validate_ws_name(&ws.name)?;

    let fw = firewall_for_workspace(paths, cfg, &ws_id);
    let mut blocked = Vec::new();
    let mut sanitized_files = BTreeMap::new();
    for (rel_path, content) in files {
        let rep = fw.scan(&content, ScanPolicy::Strict);
        if !rep.allowed {
            for f in &rep.findings {
                blocked.push(format!("{rel_path}: {} (line {})", f.rule, f.line));
            }
        }
        sanitized_files.insert(rel_path, rep.sanitized);
    }
    if !blocked.is_empty() {
        bail!(
            "Gate 1 firewall blocked skill upload (strict mode): {}",
            blocked.join(", ")
        );
    }

    let req_body = json!({ "files": sanitized_files });
    let path = format!(
        "/v1/workspaces/{}/skills/{}",
        pct_encode(&ws_id),
        pct_encode(skill_name)
    );
    let target = target_for(ws, &token, DEFAULT_HTTP_TIMEOUT_SECS);
    let (status, resp_body) = curl_request(target, "PUT", &path, Some(&req_body))?;
    ensure_success(status, &resp_body)?;

    let saved: RemoteWorkspaceSkill =
        serde_json::from_str(&resp_body).context("parsing workspace skill response")?;
    sync_workspace_assets_inner(paths, &ws_id, target, false)?;
    Ok(saved)
}

pub fn delete_workspace_skill(
    paths: &Paths,
    cfg: &Config,
    ws_name: &str,
    skill_name: &str,
) -> Result<()> {
    let (ws, token) = find_remote_and_token(paths, cfg, ws_name)?;
    let ws_id = validate_ws_name(&ws.name)?;
    validate_skill_name(skill_name)?;

    let path = format!(
        "/v1/workspaces/{}/skills/{}",
        pct_encode(&ws_id),
        pct_encode(skill_name)
    );
    let target = target_for(ws, &token, DEFAULT_HTTP_TIMEOUT_SECS);
    let (status, resp_body) = curl_request(target, "DELETE", &path, None)?;
    ensure_success(status, &resp_body)?;
    sync_workspace_assets_inner(paths, &ws_id, target, false)?;
    Ok(())
}

pub fn write_quarantine_note(
    paths: &Paths,
    ws_name: &str,
    title: &str,
    body: &str,
    findings: &[String],
) -> Result<PathBuf> {
    let qdir = paths.quarantine_dir();
    ensure_real_dir(&qdir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&qdir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("setting 0700 on {}", qdir.display()))?;
    }

    let ws_slug = slugify(ws_name);
    let title_slug = slugify(title);
    let ws_part = if ws_slug.is_empty() { "workspace" } else { ws_slug.as_str() };
    let title_part = if title_slug.is_empty() { "note" } else { title_slug.as_str() };
    let nonce = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let dest = qdir.join(format!("{}-{ws_part}-{title_part}-{nonce}.md", now_ms()));

    let clean_title = title.replace(['\r', '\n'], " ");
    let clean_ws = ws_name.replace(['\r', '\n'], " ");
    let ts = ms_to_rfc3339(now_ms());
    let mut content = format!(
        "# Quarantine: {clean_title}\n\n- Workspace: {clean_ws}\n- Quarantined at: {ts}\n"
    );
    if !findings.is_empty() {
        content.push_str("- Findings:\n");
        for f in findings {
            content.push_str(&format!("  - {}\n", f.replace(['\r', '\n'], " ")));
        }
    }
    content.push_str("\n---\n\n");
    content.push_str(body);
    if !content.ends_with('\n') {
        content.push('\n');
    }

    write_private_0600(&dest, &content)?;
    Ok(dest)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LivePushOutcome {
    UpToDate,
    Pushed {
        snap_id: String,
        version: i64,
        created: bool,
    },
    SecretBlocked {
        findings: Vec<String>,
    },
    Conflict {
        remote_version: i64,
        locked_by: Option<String>,
    },
    SkippedPrivate,
}

fn extract_server_422_findings_list(body: &str) -> Vec<String> {
    let mut findings = Vec::new();
    if let Ok(val) = serde_json::from_str::<Value>(body)
        && let Some(arr) = val.get("findings").and_then(Value::as_array)
    {
        for f in arr {
            let rule = f.get("rule").and_then(Value::as_str).unwrap_or("secret");
            let line = f.get("line").and_then(Value::as_u64).unwrap_or(1);
            findings.push(format!("{rule} (line {line})"));
        }
    }
    findings
}

fn extract_server_422_findings(body: &str) -> Vec<String> {
    let mut findings = extract_server_422_findings_list(body);
    if findings.is_empty() {
        findings.push("secret_detected".to_string());
    }
    findings
}

fn is_lease_active(lease: &SessionLockLease) -> bool {
    parse_rfc3339_ms(&lease.lock_expires_at) > Some(now_ms())
}

fn remote_lock_is_active(rec: &RemoteSessionRecord) -> bool {
    let Some(holder) = rec.locked_by.as_deref() else {
        return false;
    };
    if holder.trim().is_empty() {
        return false;
    }
    match rec.lock_expires_at.as_deref() {
        Some(raw) => DateTime::parse_from_rfc3339(raw.trim())
            .is_ok_and(|dt| dt.with_timezone(&Utc) > Utc::now()),
        None => true,
    }
}

pub fn sync_local_shared_session(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    sid: &str,
) -> Result<LivePushOutcome> {
    sync_local_shared_session_inner(store, paths, cfg, sid).map(|(outcome, _)| outcome)
}

fn sync_local_shared_session_inner(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    sid: &str,
) -> Result<(LivePushOutcome, Option<RemoteSessionRecord>)> {
    let session = store.session(sid)?;
    if session.workspace == "personal"
        || session.share_mode == "private"
        || session.status == "trashed"
    {
        return Ok((LivePushOutcome::SkippedPrivate, None));
    }
    if session.share_mode != "rw" && session.share_mode != "ro" {
        return Ok((LivePushOutcome::SkippedPrivate, None));
    }

    let max_item_id = store.session_max_item_id(sid)?;
    if max_item_id == 0
        || (session.remote_snap_id.is_some()
            && max_item_id <= session.last_synced_item_id
            && session.sync_status.is_empty())
    {
        return Ok((LivePushOutcome::UpToDate, None));
    }

    let (ws, token) = find_remote_and_token(paths, cfg, &session.workspace)?;
    let ws_id = validate_ws_name(&ws.name)?;
    if AccessRole::parse(&ws.role) == Some(AccessRole::Ro) {
        bail!(
            "workspace '{}' has read-only (ro) role; cannot push sessions",
            ws.name
        );
    }
    let meta = load_workspace_state(paths, &ws_id);
    let redact = session.redact_on_push || meta.secret_policy.eq_ignore_ascii_case("redact");

    let existing_cache = session
        .remote_snap_id
        .as_deref()
        .and_then(|id| store.get_shared_session_cache(id).ok().flatten());
    let include_tools = existing_cache.as_ref().is_some_and(|c| c.tools_included);
    let topics: Vec<String> = existing_cache
        .as_ref()
        .and_then(|c| serde_json::from_str(&c.topics_json).ok())
        .unwrap_or_default();

    let (title, summary, turns) = build_session_turns_from_store(store, sid, include_tools)?;
    let fw = build_firewall(&meta.extra_patterns, &cfg.memory.redact_patterns);
    let sanitized = match scan_session_gate1_detailed(&fw, &title, &summary, &topics, &turns, redact)? {
        Ok(s) => s,
        Err(findings) => {
            store.set_session_sync_status(sid, "secret_blocked")?;
            return Ok((LivePushOutcome::SecretBlocked { findings }, None));
        }
    };

    let target = target_for(ws, &token, DEFAULT_HTTP_TIMEOUT_SECS);
    match session.remote_snap_id.as_deref() {
        None => {
            let req_body = json!({
                "title": sanitized.title,
                "summary": sanitized.summary,
                "topics": sanitized.topics,
                "access_mode": session.share_mode,
                "turns": sanitized.turns,
                "tools_included": include_tools,
                "redact": redact,
            });
            let path = format!("/v1/workspaces/{}/sessions", pct_encode(&ws_id));
            let (status, resp_body) = curl_request(target, "POST", &path, Some(&req_body))?;
            if status == 422 {
                let findings = extract_server_422_findings(&resp_body);
                store.set_session_sync_status(sid, "secret_blocked")?;
                return Ok((LivePushOutcome::SecretBlocked { findings }, None));
            }
            ensure_success(status, &resp_body)?;

            let mut rec: RemoteSessionRecord =
                serde_json::from_str(&resp_body).context("parsing created shared session")?;
            store.set_session_workspace_sync(
                sid,
                &session.share_mode,
                Some(&rec.id),
                rec.version,
                max_item_id,
            )?;
            cache_remote_session_record(store, &ws_id, &rec)?;
            if session.share_mode == "rw" {
                match lock_session_raw(store, paths, cfg, &ws_id, &rec.id, 900)? {
                    Ok(grant) => {
                        rec.locked_by = Some(grant.locked_by);
                        rec.lock_expires_at = Some(grant.lock_expires_at);
                        cache_remote_session_record(store, &ws_id, &rec)?;
                    }
                    Err(c) => {
                        store.set_session_sync_status(sid, "conflict")?;
                        return Ok((
                            LivePushOutcome::Conflict {
                                remote_version: rec.version,
                                locked_by: c.locked_by,
                            },
                            None,
                        ));
                    }
                }
            }
            store.set_session_sync_status(sid, "")?;
            let outcome = LivePushOutcome::Pushed {
                snap_id: rec.id.clone(),
                version: rec.version,
                created: true,
            };
            Ok((outcome, Some(rec)))
        }
        Some(snap_id) => {
            let clean_snap = validate_path_segment("session id", snap_id)?;
            let mut active_lease = None;
            if session.share_mode == "rw" {
                let lease = get_lock_lease(paths, &ws_id, &clean_snap)?
                    .filter(is_lease_active);
                if let Some(l) = lease {
                    active_lease = Some(l);
                } else {
                    let remote = fetch_remote_session(store, paths, cfg, &ws_id, &clean_snap)?;
                    let other_locked = remote_lock_is_active(&remote)
                        && meta
                            .actor
                            .as_deref()
                            .is_none_or(|me| remote.locked_by.as_deref() != Some(me));
                    if remote.version > session.remote_version || other_locked {
                        store.set_session_sync_status(sid, "conflict")?;
                        return Ok((
                            LivePushOutcome::Conflict {
                                remote_version: remote.version,
                                locked_by: remote.locked_by,
                            },
                            None,
                        ));
                    }
                    match lock_session_raw(store, paths, cfg, &ws_id, &clean_snap, 900)? {
                        Ok(grant) => {
                            active_lease = Some(SessionLockLease {
                                workspace: ws_id.clone(),
                                session_id: clean_snap.clone(),
                                lock_token: grant.lock_token,
                                locked_by: grant.locked_by,
                                lock_expires_at: grant.lock_expires_at,
                                version: grant.version,
                            });
                        }
                        Err(c) => {
                            store.set_session_sync_status(sid, "conflict")?;
                            return Ok((
                                LivePushOutcome::Conflict {
                                    remote_version: remote.version,
                                    locked_by: c.locked_by.or(remote.locked_by),
                                },
                                None,
                            ));
                        }
                    }
                }
            }

            let req_body = if let Some(ref lease) = active_lease {
                json!({
                    "lock_token": lease.lock_token,
                    "expected_version": session.remote_version,
                    "title": sanitized.title,
                    "summary": sanitized.summary,
                    "turns": sanitized.turns,
                    "tools_included": include_tools,
                    "redact": redact,
                })
            } else if session.remote_version > 0 {
                json!({
                    "expected_version": session.remote_version,
                    "title": sanitized.title,
                    "summary": sanitized.summary,
                    "turns": sanitized.turns,
                    "tools_included": include_tools,
                    "redact": redact,
                })
            } else {
                json!({
                    "title": sanitized.title,
                    "summary": sanitized.summary,
                    "turns": sanitized.turns,
                    "tools_included": include_tools,
                    "redact": redact,
                })
            };

            let path = format!(
                "/v1/workspaces/{}/sessions/{}",
                pct_encode(&ws_id),
                pct_encode(&clean_snap)
            );
            let (status, resp_body) = curl_request(target, "PUT", &path, Some(&req_body))?;
            if status == 422 {
                let findings = extract_server_422_findings(&resp_body);
                store.set_session_sync_status(sid, "secret_blocked")?;
                return Ok((LivePushOutcome::SecretBlocked { findings }, None));
            }
            if status == 409 || status == 423 || (status == 403 && active_lease.is_some()) {
                if status == 423 || status == 403 {
                    let _ = remove_lock_lease(paths, &ws_id, &clean_snap);
                }
                let val = serde_json::from_str::<Value>(&resp_body).ok();
                let remote_version = val
                    .as_ref()
                    .and_then(|v| v.get("current_version").and_then(Value::as_i64))
                    .unwrap_or(session.remote_version);
                let locked_by = val
                    .as_ref()
                    .and_then(|v| v.get("locked_by").and_then(Value::as_str))
                    .map(str::to_string);
                store.set_session_sync_status(sid, "conflict")?;
                return Ok((
                    LivePushOutcome::Conflict {
                        remote_version,
                        locked_by,
                    },
                    None,
                ));
            }
            ensure_success(status, &resp_body)?;

            let updated: RemoteSessionRecord =
                serde_json::from_str(&resp_body).context("parsing pushed shared session")?;
            if let Some(mut lease) = active_lease {
                lease.version = updated.version;
                save_lock_lease(paths, lease)?;
            }
            store.set_session_workspace_sync(
                sid,
                &session.share_mode,
                Some(&updated.id),
                updated.version,
                max_item_id,
            )?;
            store.set_session_sync_status(sid, "")?;
            cache_remote_session_record(store, &ws_id, &updated)?;
            let outcome = LivePushOutcome::Pushed {
                snap_id: updated.id.clone(),
                version: updated.version,
                created: false,
            };
            Ok((outcome, Some(updated)))
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PullOrResumeOutcome {
    Ready {
        session_id: String,
        remote_snap_id: String,
        remote_version: i64,
        acquired_lock: bool,
        fast_forwarded: bool,
    },
    LockedByOther {
        locked_by: String,
        lock_expires_at: Option<String>,
    },
    Diverged {
        local_session_id: String,
        local_version: i64,
        remote_version: i64,
    },
}

#[allow(clippy::too_many_arguments)]
pub fn pull_or_fast_forward_session(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    ws_name: &str,
    snap_id: &str,
    agent: AgentKind,
    cwd: &Path,
    acquire_rw_lock: bool,
    force_replace_local: bool,
) -> Result<PullOrResumeOutcome> {
    let ws_id = validate_ws_name(ws_name)?;
    let clean_id = validate_path_segment("session id", snap_id)?;
    crate::launch::check_workspace_links(store, paths, &ws_id, &clean_id, None)?;
    let (cache_ws, remote) = fetch_remote_record(paths, cfg, &ws_id, &clean_id)?;
    if remote.crew.is_none() {
        cache_remote_session_record(store, &cache_ws, &remote)?;
    } else {
        let pulled = pull_session_from_record(store, paths, cfg, &ws_id, remote, None, Some(cwd))?;
        return Ok(PullOrResumeOutcome::Ready {
            session_id: pulled.local_session_id,
            remote_snap_id: clean_id,
            remote_version: pulled.record.version,
            acquired_lock: false,
            fast_forwarded: false,
        });
    }
    let local = store.session_by_remote_snap(&ws_id, &clean_id)?;

    if let Some(ref l) = local {
        let has_unsynced = store.session_max_item_id(&l.id)? > l.last_synced_item_id;
        if remote.version > l.remote_version && has_unsynced && !force_replace_local {
            return Ok(PullOrResumeOutcome::Diverged {
                local_session_id: l.id.clone(),
                local_version: l.remote_version,
                remote_version: remote.version,
            });
        }
    }

    let mut acquired_lock = false;
    if acquire_rw_lock {
        match lock_session_raw(store, paths, cfg, &ws_id, &clean_id, 900)? {
            Ok(_) => acquired_lock = true,
            Err(c) => {
                return Ok(PullOrResumeOutcome::LockedByOther {
                    locked_by: c.locked_by.unwrap_or_else(|| "another user".into()),
                    lock_expires_at: c.lock_expires_at,
                });
            }
        }
    }

    if let Some(ref l) = local
        && remote.version <= l.remote_version
    {
        return Ok(PullOrResumeOutcome::Ready {
            session_id: l.id.clone(),
            remote_snap_id: clean_id,
            remote_version: remote.version,
            acquired_lock,
            fast_forwarded: false,
        });
    }

    let result = (|| {
        let pulled = pull_session_from_record(
            store,
            paths,
            cfg,
            &ws_id,
            remote,
            Some(agent),
            Some(cwd),
        )?;

        let mut fast_forwarded = false;
        if let Some(l) = local {
            store.set_session_workspace_sync(
                &l.id,
                "private",
                None,
                l.remote_version,
                l.last_synced_item_id,
            )?;
            store.set_session_sync_status(&l.id, "")?;
            store.set_status(&l.id, "archived")?;
            fast_forwarded = true;
        }

        Ok(PullOrResumeOutcome::Ready {
            session_id: pulled.local_session_id,
            remote_snap_id: pulled.record.id,
            remote_version: pulled.record.version,
            acquired_lock,
            fast_forwarded,
        })
    })();
    if result.is_err() && acquired_lock {
        let _ = unlock_session(store, paths, cfg, &ws_id, &clean_id, false);
    }
    result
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
    image: pgvector/pgvector:pg19
    restart: unless-stopped
    environment:
      POSTGRES_USER: ${FRAG_PG_USER:-frag}
      POSTGRES_PASSWORD: ${FRAG_PG_PASSWORD}
      POSTGRES_DB: ${FRAG_PG_DB:-frag}
    volumes:
      - frag_pgdata:/var/lib/postgresql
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
    trimmed.is_empty() || trimmed == "{}"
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
                body: format!("Using {secret}\nPath: /home/alice/Projects/frag"),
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
                body: format!("origin_session: abc123\nUsing {secret}\nPath: /home/alice/Projects/frag"),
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
        assert!(!out.sanitized_body.contains("/home/alice"));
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
        assert!(compose.contains("pgvector/pgvector:pg19"));
        assert!(compose.contains("frag_pgdata:/var/lib/postgresql"));
        assert!(!compose.contains("/var/lib/postgresql/data"));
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
        fn spawn<F>(mut handler: F) -> Self
        where
            F: FnMut(&str, &str) -> (u16, String) + Send + 'static,
        {
            Self::spawn_full(move |method, path, _headers, _body| handler(method, path))
        }

        fn spawn_full<F>(handler: F) -> Self
        where
            F: FnMut(&str, &str, &BTreeMap<String, String>, &str) -> (u16, String) + Send + 'static,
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
                    let mut hdrs = BTreeMap::new();
                    loop {
                        let mut hdr = String::new();
                        if reader.read_line(&mut hdr).unwrap_or(0) == 0 {
                            break;
                        }
                        let trimmed = hdr.trim();
                        if trimmed.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = trimmed.split_once(':') {
                            let kl = k.trim().to_ascii_lowercase();
                            let vv = v.trim().to_string();
                            if kl == "content-length" {
                                content_len = vv.parse().unwrap_or(0);
                            }
                            hdrs.insert(kl, vv);
                        }
                    }
                    let req_body = if content_len > 0 {
                        let mut buf = vec![0u8; content_len];
                        let _ = reader.read_exact(&mut buf);
                        String::from_utf8_lossy(&buf).into_owned()
                    } else {
                        String::new()
                    };
                    reqs_bg.lock().unwrap().push((method.clone(), path.clone()));
                    let (status, body) = handler(&method, &path, &hdrs, &req_body);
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

    fn crew_snapshot_fixture(paths: &Paths, folder: &Path) -> Result<String> {
        crew_snapshot_fixture_with_goal(paths, folder, "Review the change")
    }

    fn crew_snapshot_fixture_with_goal(paths: &Paths, folder: &Path, goal: &str) -> Result<String> {
        use crate::crew::{config::CrewConfig, driver::mock::Script, engine::{Engine, NewCrew}, model::Changes};
        let engine = Engine::create(Store::open(&paths.db)?, paths.clone(),
            CrewConfig { changes: Changes::Snapshots, ..CrewConfig::default() }, Script::default(),
            NewCrew { title: "Snapshot fixture", goal, folder, preset: "default",
                extra: &[], bypass_confirmation: None })?;
        Ok(engine.id().to_owned())
    }

    #[test]
    fn crew_snapshot_of_a_continued_crew_shares_a_public_goal_by_default() -> Result<()> {
        use crate::crew::db;
        let dir = tempfile::tempdir()?;
        let paths = Paths::with_home(&dir.path().join("home"));
        paths.ensure()?;
        let folder = dir.path().join("work");
        fs::create_dir(&folder)?;
        let old = "5f1e0c2a-old-session-id";
        let goal = format!("Continue the earlier session {old} (\"Fix login\") as a crew. It has no native resume: its \
            history from frag's database follows. Read it, then continue the work; ask the user when the next step is unclear.\n\n\
            [user] earlier prompt\n[tool] Bash cat notes.txt\nseed-tool-output-sentinel");
        let sid = crew_snapshot_fixture_with_goal(&paths, &folder, &goal)?;
        let store = Store::open(&paths.db)?;
        db::event(&store.conn, &sid, db::EventInput { kind: "continued", role: None, task: None, parent: None,
            text: &format!("Continues session {old}"), payload: json!({"session": old}) })?;
        let opts = ShareSessionOpts { session: sid.clone(), workspace: "eng".into(), mode: "ro".into(),
            topics: Vec::new(), include_tools: false, diffs: false, redact: false, dry_run: true };
        let scanned = scan_local_snapshot(&store, &build_firewall(&[], &[]), &sid, &opts)?;
        assert_eq!(scanned.turns[0].text, "Continue the earlier session \"Fix login\" as a crew.");
        let wire = json!({"crew": scanned.crew, "turns": scanned.turns}).to_string();
        for private in [old, "seed-tool-output-sentinel", "earlier prompt", "native resume"] {
            assert!(!wire.contains(private), "leaked {private}");
        }
        Ok(())
    }

    #[test]
    fn crew_snapshot_structured_verdict_keeps_credential_context_for_gate1() -> Result<()> {
        use crate::crew::{db, model::TaskInput};
        let dir = tempfile::tempdir()?;
        let paths = Paths::with_home(&dir.path().join("home"));
        paths.ensure()?;
        let folder = dir.path().join("work");
        fs::create_dir(&folder)?;
        let sid = crew_snapshot_fixture(&paths, &folder)?;
        let store = Store::open(&paths.db)?;
        db::add_tasks(&store.conn, &sid, &[TaskInput { title: "Login".into(), details_md: "Check".into(), verify_md: "Run".into() }])?;
        let verdict = json!({"result":"fail","failures":[{"test":"login","password":"hunter2-hunter2"}]});
        store.conn.execute("UPDATE crew_tasks SET test_json=?2, review_json=?3 WHERE session_id=?1", params![sid,
            verdict.to_string(), json!({"verdict":"changes","findings":[{"file":"db.rs","db_password":"hunter2-hunter2"}]}).to_string()])?;
        let fw = build_firewall(&[], &[]);
        let mut opts = ShareSessionOpts { session: sid.clone(), workspace: "eng".into(), mode: "ro".into(),
            topics: Vec::new(), include_tools: false, diffs: false, redact: false, dry_run: true };
        let error = scan_local_snapshot(&store, &fw, &sid, &opts).unwrap_err().to_string();
        assert!(error.contains("crew.tasks[0].tester_verdict") && error.contains("crew.tasks[0].reviewer_verdict")
            && !error.contains("hunter2"), "{error}");
        opts.redact = true;
        let crew = scan_local_snapshot(&store, &fw, &sid, &opts)?.crew.context("crew")?;
        let task = &Snapshot::from_json(&crew)?.tasks[0];
        let (tester, reviewer) = (task.tester_verdict.as_deref().unwrap(), task.reviewer_verdict.as_deref().unwrap());
        assert!(tester.contains("test: \"login\"") && tester.contains("password: \"[REDACTED:env_secret]\""), "{tester}");
        assert!(reviewer.contains("file: \"db.rs\"") && !reviewer.contains("hunter2"), "{reviewer}");
        Ok(())
    }

    #[test]
    fn workspace_named_personal_cannot_be_joined_or_pulled() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths::with_home(&dir.path().join("home"));
        paths.ensure()?;
        let store = Store::open_in_memory()?;
        let cfg = Config::load(&paths)?;
        let joined = join_workspace(&store, &paths, &cfg, JoinOpts { url: "http://127.0.0.1:9".into(),
            workspace: "Personal".into(), token: "frag_ws_testtoken1234567890".into(), topics: Vec::new(),
            projects: Vec::new(), ca_cert: None, allow_insecure_http: true });
        assert!(joined.unwrap_err().to_string().contains("reserved"));

        // A remote that is configured as `personal` anyway never pulls into the local name.
        let server = MockHttpServer::spawn(|_, _| (200, json!({"id":"snap","workspace_id":"personal","title":"Crew",
            "access_mode":"ro","version":1,"turns":[],"updated_at":"2026-12-12T09:00:00Z","crew":{"format":1,
            "status":"done","changes":"off","roles":[],"tasks":[],"plan":null}}).to_string()));
        config::save_remote_workspace(&paths, &RemoteWorkspaceCfg {
            name: "personal".into(), url: format!("http://{}", server.addr), role: "ro".into(),
            allow_insecure_http: true, ..Default::default()
        })?;
        config::save_workspace_token(&paths, "personal", "frag_ws_testtoken1234567890")?;
        let cfg = Config::load(&paths)?;
        let error = pull_session_with(&store, &paths, &cfg, "personal", "snap", None, Some(dir.path())).unwrap_err();
        assert!(error.to_string().contains("reserved"), "{error:#}");
        assert!(store.session_by_remote_snap("personal", "snap")?.is_none());
        drop(server.finish());
        Ok(())
    }

    #[test]
    fn crew_snapshot_failed_pull_keeps_v1_and_enter_loads_a_newer_synced_version() -> Result<()> {
        use crate::crew::db;
        use crate::tui::app::{App, ListRow, Screen};
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use std::sync::{Arc, Mutex};
        let dir = tempfile::tempdir()?;
        let paths = Paths::with_home(&dir.path().join("home"));
        paths.ensure()?;
        let folder = dir.path().join("work");
        fs::create_dir(&folder)?;
        let record = |version: i64, crew: Value| json!({"id":"crew-snap","workspace_id":"eng","title":"Team crew",
            "access_mode":"ro","version":version,"updated_at":format!("2026-12-12T09:0{version}:00Z"),
            "turns":[{"role":"user","text":format!("Goal v{version}")}],"crew":crew});
        let valid = |title: &str| json!({"format":1,"status":"done","changes":"off",
            "roles":[{"role":"executor","agent":"codex","model":"m","effort":"low"}],
            "tasks":[{"number":1,"title":title,"description":"","verification":"","status":"accepted","tries":1}],
            "plan":null});
        let served = Arc::new(Mutex::new(record(1, valid("First task"))));
        let shared = Arc::clone(&served);
        let server = MockHttpServer::spawn(move |method, path| match (method, path) {
            ("GET", "/v1/workspaces/eng/sessions/crew-snap") => (200, shared.lock().unwrap().to_string()),
            _ => (404, "{}".into()),
        });
        config::save_remote_workspace(&paths, &RemoteWorkspaceCfg {
            name: "eng".into(), url: format!("http://{}", server.addr), role: "ro".into(),
            allow_insecure_http: true, ..Default::default()
        })?;
        config::save_workspace_token(&paths, "eng", "frag_ws_testtoken1234567890")?;
        let cfg = Config::load(&paths)?;
        let store = Store::open(&paths.db)?;
        let v1 = pull_session_with(&store, &paths, &cfg, "eng", "crew-snap", None, Some(&folder))?.local_session_id;
        let still_v1 = |store: &Store| -> Result<()> {
            assert_eq!(store.get_shared_session_cache("crew-snap")?.unwrap().version, 1);
            let local = store.session_by_remote_snap("eng", "crew-snap")?.unwrap();
            assert_eq!((local.id.as_str(), local.remote_version), (v1.as_str(), 1));
            Ok(())
        };

        // A malformed v2 and an unknown format fail the pull and leave the cache and import at v1.
        *served.lock().unwrap() = record(2, json!({"format":1,"status":"done"}));
        let error = format!("{:#}", pull_session_with(&store, &paths, &cfg, "eng", "crew-snap", None, Some(&folder)).unwrap_err());
        assert!(error.contains("invalid crew snapshot (format 1)"), "{error}");
        assert_eq!(fetch_remote_session(&store, &paths, &cfg, "eng", "crew-snap")?.version, 2);
        still_v1(&store)?;
        *served.lock().unwrap() = record(2, json!({"format":2,"pages":[]}));
        let error = format!("{:#}", pull_session_with(&store, &paths, &cfg, "eng", "crew-snap", None, Some(&folder)).unwrap_err());
        assert!(error.contains("unsupported crew snapshot format 2"), "{error}");
        still_v1(&store)?;

        // A sync caches v3; Enter on the v1 crew loads v3 instead of reopening v1.
        *served.lock().unwrap() = record(3, valid("Newer task"));
        assert_eq!(fetch_remote_session(&store, &paths, &cfg, "eng", "crew-snap")?.version, 3);
        let ctx = crate::cli::Ctx { paths, cfg, store };
        let mut app = App::with_cwd(ctx, folder.to_string_lossy().into_owned());
        app.on_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE));
        assert_eq!(app.workspace, "eng");
        app.sel = app.list_rows.iter().position(|row| matches!(row, ListRow::Local { session, .. } if session.id == v1))
            .context("v1 crew row")?;
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.screen, Screen::Console(_)), "{:?}", app.msg.as_ref().map(|message| &message.text));
        let latest = app.ctx.store.session_by_remote_snap("eng", "crew-snap")?.context("v3 import")?;
        assert_eq!(latest.remote_version, 3);
        assert_ne!(latest.id, v1);
        assert_eq!(db::tasks(&app.ctx.store.conn, &latest.id)?[0].input.title, "Newer task");
        assert_eq!(app.ctx.store.session(&v1)?.status, "archived");
        drop(server.finish());
        Ok(())
    }

    #[test]
    fn crew_snapshot_gate1_scans_task_summary_and_diff_and_caps_wire_payload() -> Result<()> {
        use crate::crew::{changes::Tracker, db, model::{Role, TaskInput}};
        let dir = tempfile::tempdir()?;
        let paths = Paths::with_home(&dir.path().join("home"));
        paths.ensure()?;
        let folder = dir.path().join("work");
        fs::create_dir(&folder)?;
        let file = folder.join("example.txt");
        fs::write(&file, "Before\n")?;
        let sid = crew_snapshot_fixture(&paths, &folder)?;
        let store = Store::open(&paths.db)?;
        let db = &store.conn;
        let secret = "frag_ws_testsecret1234567890";
        db::add_tasks(db, &sid, &[TaskInput {
            title: "Task one".into(), details_md: format!("Open {}", file.display()), verify_md: "Read output".into(),
        }])?;
        let task = db::tasks(db, &sid)?[0].id;
        let done = db::enqueue(db, &sid, Role::Executor, "driver-turn-sentinel", "crew_done",
            &json!({"summary": format!("Executor result {secret} in {}", folder.display())}))?;
        db::resolve(db, &sid, done, "handled", &Value::Null, "engine")?;
        for (kind, text, payload) in [
            ("handoff", "crew_done", json!(done)),
            ("message", "The patch is ready", json!({"native_id":"native-event-sentinel"})),
            ("permission_answer", "permission-answer-sentinel", json!("approval")),
            ("plan", "Planner submitted a plan", json!({"first":1,"last":1})),
            ("tool_start", "Optional tool row", json!({"name":"Read","id":"driver-tool-sentinel"})),
        ] {
            db::event(db, &sid, db::EventInput { kind, role: Some(Role::Executor), task: Some(task),
                parent: None, text, payload })?;
        }
        db.execute("UPDATE crew_roles SET native_id='native-role-sentinel' WHERE session_id=?1", [&sid])?;
        db.execute("UPDATE crews SET runtime_json=json_set(runtime_json,'$.private','runtime-sentinel') WHERE session_id=?1", [&sid])?;
        let row = db::crew(db, &sid)?;
        let mut tracker: Tracker = serde_json::from_str(&row.tracker)?;
        tracker.begin_task(task, "Task one")?;
        let mut content = format!("New content with {secret}\n");
        content.push_str(&"A short but plentiful line of patch text.\n".repeat(9000));
        fs::write(&file, content)?;
        tracker.end_task(task, true)?;
        db.execute("UPDATE crews SET tracked_json=?2 WHERE session_id=?1", params![sid, db::encode(&tracker)?])?;

        let fw = build_firewall(&[], &[]);
        let mut opts = ShareSessionOpts { session: sid.clone(), workspace: "eng".into(), mode: "ro".into(),
            topics: Vec::new(), include_tools: false, diffs: true, redact: false, dry_run: true };
        let error = scan_local_snapshot(&store, &fw, &sid, &opts).unwrap_err().to_string();
        assert_eq!(error.matches("frag_workspace_token").count(), 2, "{error}");
        assert!(error.contains("crew.tasks[0].diff") && error.contains("crew.tasks[0].executor_summary")
            && !error.contains(secret), "{error}");

        opts.redact = true;
        let scanned = scan_local_snapshot(&store, &fw, &sid, &opts)?;
        assert_eq!(scanned.redacted_count, 2);
        assert!(scanned.stripped_count >= 2);
        assert_eq!(scanned.turns.iter().map(|turn| turn.role.as_str()).collect::<Vec<_>>(), ["user", "executor"]);
        let crew = scanned.crew.context("crew payload")?;
        let payload = Snapshot::from_json(&crew)?;
        let diff = payload.tasks[0].diff.as_deref().context("missing task diff")?;
        assert!(diff.contains("+++ b/example.txt") && diff.contains("[REDACTED:frag_workspace_token]"));
        assert!((snapshot::DIFF_LIMIT - 64..=snapshot::DIFF_LIMIT).contains(&diff.len()));
        assert!(payload.diffs_truncated && payload.plan.is_some());
        assert!(payload.tasks[0].executor_summary.as_ref().unwrap().contains("[REDACTED:frag_workspace_token]"));
        let wire = json!({"crew": crew, "turns": scanned.turns}).to_string();
        for private in [secret, &sid, &row.cwd, "native-role-sentinel", "native-event-sentinel",
            "driver-turn-sentinel", "driver-tool-sentinel", "runtime-sentinel", "permission-answer-sentinel",
            "role_session_id", "runtime_json", "tracked_json"] {
            assert!(!wire.contains(private), "leaked {private}");
        }
        opts.include_tools = true;
        opts.diffs = false;
        let scanned = scan_local_snapshot(&store, &fw, &sid, &opts)?;
        assert_eq!(scanned.turns.last().unwrap().role, "tool:executor");
        assert!(scanned.crew.unwrap()["tasks"][0].get("diff").is_none());
        let child: String = db.query_row("SELECT role_session_id FROM crew_roles WHERE session_id=?1 AND role='executor'",
            [&sid], |r| r.get(0))?;
        assert!(scan_local_snapshot(&store, &fw, &child, &opts).is_err());
        Ok(())
    }

    #[test]
    fn crew_snapshot_http_share_push_and_remote_open() -> Result<()> {
        use crate::crew::{db, driver::{DriverSource, StubFactory}, engine, model::{Role, TaskInput}, tools::Scope};
        use crate::tui::app::{App, Screen};
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let dir = tempfile::tempdir()?;
        let paths = Paths::with_home(&dir.path().join("home"));
        paths.ensure()?;
        let folder = dir.path().join("work");
        fs::create_dir(&folder)?;
        let sid = crew_snapshot_fixture(&paths, &folder)?;
        let store = Store::open(&paths.db)?;
        db::add_tasks(&store.conn, &sid, &[TaskInput { title: "Check layout".into(), details_md: "Inspect diff".into(),
            verify_md: "Open the console".into() }])?;
        let role_id: String = store.conn.query_row(
            "SELECT role_session_id FROM crew_roles WHERE session_id=?1 AND role='coordinator'",
            [&sid], |row| row.get(0))?;
        let event = |kind, parent, text: &str, payload| db::event(&store.conn, &sid, db::EventInput {
            kind, role: Some(Role::Coordinator), task: None, parent, text, payload,
        });
        event("message", None, "Public summary", Value::Null)?;
        event("tool_start", None, "Public check", json!({"name":"check"}))?;
        event("memory_pass", None, "Memory pass", Value::Null)?;
        let turn = event("turn", None, &format!("Role sessions: {role_id}"), json!({"turn_key":"pass"}))?;
        let tool = event("tool_start", Some(turn), r#"{"query":"Private query"}"#, json!({"name":"memory_query"}))?;
        event("tool_start", Some(tool), "Private nested call", json!({"name":"nested"}))?;
        event("message", Some(turn), "Private note text", Value::Null)?;
        event("memory_error", None, "Private driver diagnostic", Value::Null)?;

        let mut record = json!({});
        let endpoint = "/v1/workspaces/eng/sessions";
        let detail = "/v1/workspaces/eng/sessions/crew-snap";
        let server = MockHttpServer::spawn_full(move |method, path, _, body| match (method, path) {
            ("POST", path) if path == endpoint => {
                record = serde_json::from_str(body).unwrap();
                assert_eq!(record["access_mode"], "ro");
                assert_eq!(record["crew"]["format"], 1);
                let turns = record["turns"].as_array().unwrap();
                for text in ["Public summary", "check: Public check", "Memory pass", "Memory pass ended early"] {
                    assert!(turns.iter().any(|turn| turn["text"] == text), "{turns:?}");
                }
                assert!(!body.contains("Private") && !body.contains(&role_id), "{body}");
                record["id"] = json!("crew-snap");
                record["workspace_id"] = json!("eng");
                record["version"] = json!(1);
                record["updated_at"] = json!("2026-12-12T09:00:00Z");
                (201, record.to_string())
            }
            ("GET", path) if path == endpoint => {
                let mut summary = record.clone();
                let turns = summary["turns"].as_array().unwrap().len();
                summary["turn_count"] = json!(turns);
                summary["is_crew"] = json!(true);
                summary.as_object_mut().unwrap().remove("crew");
                (200, json!({"sessions":[summary]}).to_string())
            }
            ("GET", path) if path == detail => (200, record.to_string()),
            ("PUT", path) if path == detail => {
                let update: Value = serde_json::from_str(body).unwrap();
                assert_eq!(update["expected_version"], 1);
                assert!(update.get("lock_token").is_none());
                for field in ["title", "summary", "topics", "turns", "crew"] {
                    record[field] = update[field].clone();
                }
                record["version"] = json!(2);
                (200, record.to_string())
            }
            _ => (404, "{}".into()),
        });
        config::save_remote_workspace(&paths, &RemoteWorkspaceCfg {
            name: "eng".into(), url: format!("http://{}", server.addr), role: "rw".into(),
            allow_insecure_http: true, ..Default::default()
        })?;
        config::save_workspace_token(&paths, "eng", "frag_ws_testtoken1234567890")?;
        let cfg = Config::load(&paths)?;
        let mut opts = ShareSessionOpts { session: sid.clone(), workspace: "eng".into(), mode: "rw".into(),
            topics: vec!["layout".into()], include_tools: true, diffs: false, redact: false, dry_run: true };
        assert!(share_session(&store, &paths, &cfg, opts.clone()).unwrap_err().to_string().contains("read-only"));
        opts.mode = "ro".into();
        assert!(share_session(&store, &paths, &cfg, opts.clone())?.dry_run);
        opts.dry_run = false;
        assert_eq!(share_session(&store, &paths, &cfg, opts)?.record.unwrap().version, 1);
        assert_eq!(store.session(&sid)?.workspace, "personal");

        db::event(&store.conn, &sid, db::EventInput { kind: "message", role: Some(Role::Executor),
            task: None, parent: None, text: "Snapshot update", payload: Value::Null })?;
        assert_eq!(push_session(&store, &paths, &cfg, "eng", "crew-snap", &sid, false)?.version, 2);
        let reader_db = dir.path().join("reader.db");
        let reader = Store::open(&reader_db)?;
        let listed = list_remote_sessions(&reader, &paths, &cfg, "eng", None)?;
        assert!(listed[0].is_crew);
        assert!(reader.get_shared_session_cache("crew-snap")?.unwrap().is_crew());
        let ctx = crate::cli::Ctx { paths, cfg, store: reader };
        let mut app = App::with_cwd(ctx, folder.to_string_lossy().into_owned());
        app.on_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE));
        assert_eq!(app.workspace, "eng");
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.screen, Screen::Console(_)), "{:?}", app.msg.as_ref().map(|message| &message.text));
        assert!(app.pending.is_none());
        let pulled = app.ctx.store.session_by_remote_snap("eng", "crew-snap")?.context("not pulled")?;
        assert_eq!((pulled.share_mode.as_str(), pulled.remote_version), ("ro", 2));
        assert!(db::tasks(&app.ctx.store.conn, &pulled.id)?.iter().any(|task| task.input.title == "Check layout"));
        let events = db::events(&app.ctx.store.conn, &pulled.id)?;
        assert!(events.iter().any(|event| event.text == "Snapshot update"));
        for marker in ["Memory pass", "Memory pass ended early"] {
            assert!(events.iter().any(|event| event.kind == "message" && event.role.is_none() && event.text == marker));
        }
        assert!(engine::enqueue_user(&app.ctx.store, &pulled.id, engine::Command::Pause, None).is_err());
        let result = engine::Engine::restore(Store::open(&reader_db)?, app.ctx.paths.clone(), &pulled.id,
            DriverSource::Real(Box::new(StubFactory)));
        assert!(matches!(result, Err(error) if error.to_string().contains("team workspace crew is read-only")));
        let role_id: String = app.ctx.store.conn.query_row(
            "SELECT role_session_id FROM crew_roles WHERE session_id=?1 AND role='coordinator'",
            [&pulled.id], |row| row.get(0))?;
        assert!(Scope::bind_driver(&app.ctx.store.conn, &pulled.id, Role::Coordinator, &role_id, "fixture").is_err());
        let same = pull_session_with(&app.ctx.store, &app.ctx.paths, &app.ctx.cfg, "eng", "crew-snap", None, Some(&folder))?;
        assert_eq!(same.local_session_id, pulled.id);
        let requests = server.finish();
        assert_eq!(requests.iter().filter(|(method, _)| method == "POST").count(), 1);
        assert!(requests.iter().all(|(_, path)| !path.ends_with("/lock")));
        Ok(())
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
    fn try_auto_publish_note_detailed_skips_non_secret_errors_and_active_lease_checks_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();

        let server = MockHttpServer::spawn(|method, path| {
            if method == "POST" && path == "/v1/workspaces/eng/notes" {
                (422, r#"{"error":"validation_error","message":"bad field"}"#.to_string())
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

        // Empty body is a validation error (not a secret) -> must return Skipped, not QuarantinedSecrets.
        let empty_out = try_auto_publish_note_detailed(
            &store,
            &paths,
            &cfg,
            &ws,
            PublishNoteInput {
                title: "Empty".into(),
                description: String::new(),
                body: "   ".into(),
                kind: "fact".into(),
                topics: vec![],
                tags: vec![],
                projects: vec![],
                supersedes: vec![],
                redact: false,
            },
        );
        assert_eq!(empty_out, AutoPublishDetail::Skipped);

        // Non-secret HTTP 422 must return Skipped, not QuarantinedSecrets.
        let non_secret_422 = try_auto_publish_note_detailed(
            &store,
            &paths,
            &cfg,
            &ws,
            PublishNoteInput {
                title: "Clean Note".into(),
                description: String::new(),
                body: "Normal engineering note.".into(),
                kind: "fact".into(),
                topics: vec![],
                tags: vec![],
                projects: vec![],
                supersedes: vec![],
                redact: false,
            },
        );
        let _ = server.finish();
        assert_eq!(non_secret_422, AutoPublishDetail::Skipped);

        // has_active_lock_lease distinguishes expired vs active leases.
        save_lock_lease(
            &paths,
            SessionLockLease {
                workspace: "eng".into(),
                session_id: "snap-exp".into(),
                lock_token: "tok-exp".into(),
                locked_by: "alice".into(),
                lock_expires_at: "2020-01-01T00:00:00Z".into(),
                version: 1,
            },
        )
        .unwrap();
        save_lock_lease(
            &paths,
            SessionLockLease {
                workspace: "eng".into(),
                session_id: "snap-act".into(),
                lock_token: "tok-act".into(),
                locked_by: "alice".into(),
                lock_expires_at: "2099-01-01T00:00:00Z".into(),
                version: 1,
            },
        )
        .unwrap();
        assert!(!has_active_lock_lease(&paths, "eng", "snap-exp"));
        assert!(has_active_lock_lease(&paths, "eng", "snap-act"));
        assert!(!has_active_lock_lease(&paths, "eng", "snap-missing"));

        // lock_session on 423 Locked must evict any stale local lease.
        let srv_423 = MockHttpServer::spawn(|method, path| {
            if method == "POST" && path == "/v1/workspaces/eng/sessions/snap-act/lock" {
                (
                    423,
                    r#"{"error":"session_locked","locked_by":"bob","lock_expires_at":"2099-01-01T00:00:00Z"}"#
                        .to_string(),
                )
            } else {
                (404, "{}".to_string())
            }
        });
        let ws_423 = RemoteWorkspaceCfg {
            name: "eng".into(),
            url: format!("http://{}", srv_423.addr),
            role: "rw".into(),
            allow_insecure_http: true,
            ..Default::default()
        };
        config::save_remote_workspace(&paths, &ws_423).unwrap();
        let cfg_423 = Config::load(&paths).unwrap();
        assert!(lock_session(&store, &paths, &cfg_423, "eng", "snap-act", 900).is_err());
        let _ = srv_423.finish();
        assert!(
            get_lock_lease(&paths, "eng", "snap-act").unwrap().is_none(),
            "423 from lock_session must evict local lease"
        );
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

    #[test]
    fn materialize_skills_rejects_traversal_and_prunes_stale() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();

        let make_skill = |name: &str, files: BTreeMap<String, String>| RemoteWorkspaceSkill {
            workspace_id: "eng".into(),
            name: name.into(),
            description: "Skill desc".into(),
            files,
            version: 1,
            updated_by: "admin".into(),
            created_at: "2026-12-09T00:00:00Z".into(),
            updated_at: "2026-12-09T00:00:00Z".into(),
        };
        let make_bundle = |inst: &str, skills: Vec<RemoteWorkspaceSkill>, etag: &str| RemoteWorkspaceAssets {
            instructions: RemoteWorkspaceInstructions {
                workspace_id: "eng".into(),
                content: inst.into(),
                version: 1,
                updated_by: "admin".into(),
                updated_at: "2026-12-09T00:00:00Z".into(),
            },
            skills,
            etag: etag.into(),
        };

        // Invalid workspace name rejected before writing.
        let valid_files = BTreeMap::from([("SKILL.md".into(), "# Alpha\nDo things.".into())]);
        let ok_bundle = make_bundle("Team rules", vec![make_skill("alpha", valid_files.clone())], "\"e1\"");
        assert!(materialize_workspace_assets(&paths, "../evil", &ok_bundle).is_err());
        assert!(materialize_workspace_assets(&paths, "a/b", &ok_bundle).is_err());
        assert!(!paths.data_dir.join("evil").exists());

        // Invalid skill names & paths rejected BEFORE touching disk.
        let bad_names = ["../escape", "BadName", "-lead", ""];
        for bad in bad_names {
            let b = make_bundle("x", vec![make_skill(bad, valid_files.clone())], "\"e\"");
            assert!(materialize_workspace_assets(&paths, "eng", &b).is_err(), "bad skill name {bad}");
        }
        let bad_paths = [
            "../outside.md",
            "sub/../../outside.md",
            "/etc/passwd",
            "\\win\\path",
            "a/b/c/d/too-deep.md",
            "bad\0null.md",
        ];
        for bad_path in bad_paths {
            let files = BTreeMap::from([
                ("SKILL.md".into(), "# Skill\nValid".into()),
                (bad_path.into(), "payload".into()),
            ]);
            let b = make_bundle("x", vec![make_skill("good-skill", files)], "\"e\"");
            assert!(materialize_workspace_assets(&paths, "eng", &b).is_err(), "bad path {bad_path}");
        }
        // Missing SKILL.md rejected.
        let missing_main = BTreeMap::from([("README.md".into(), "no main".into())]);
        assert!(
            materialize_workspace_assets(&paths, "eng", &make_bundle("x", vec![make_skill("no-main", missing_main)], "\"e\"")).is_err()
        );
        assert!(!workspace_instructions_path(&paths, "eng").exists(), "must not write before validation succeeds");

        // Materialize valid bundle with 2 skills + nested file.
        let alpha_files = BTreeMap::from([
            ("SKILL.md".into(), "# Alpha\nRun deploy.".into()),
            ("refs/guide.md".into(), "Guide text".into()),
        ]);
        let beta_files = BTreeMap::from([("SKILL.md".into(), "# Beta\nCheck logs.".into())]);
        let meta1 = materialize_workspace_assets(
            &paths,
            "eng",
            &make_bundle("Follow team rules.", vec![make_skill("alpha", alpha_files), make_skill("beta", beta_files)], "\"etag-1\""),
        )
        .unwrap();
        assert_eq!(meta1.instructions_version, 1);
        assert!(meta1.has_instructions);
        assert_eq!(meta1.etag, "\"etag-1\"");
        assert_eq!(meta1.skills.len(), 2);

        let inst_path = workspace_instructions_path(&paths, "eng");
        assert_eq!(fs::read_to_string(&inst_path).unwrap(), "Follow team rules.");
        let alpha_md = workspace_skills_dir(&paths, "eng").join("alpha/SKILL.md");
        let alpha_ref = workspace_skills_dir(&paths, "eng").join("alpha/refs/guide.md");
        let beta_md = workspace_skills_dir(&paths, "eng").join("beta/SKILL.md");
        assert_eq!(fs::read_to_string(&alpha_md).unwrap(), "# Alpha\nRun deploy.");
        assert_eq!(fs::read_to_string(&alpha_ref).unwrap(), "Guide text");
        assert!(beta_md.is_file());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&alpha_md).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o644);
            let inst_mode = fs::metadata(&inst_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(inst_mode, 0o644);
        }

        // Next sync removes `beta` and `alpha/refs/guide.md` -> both pruned cleanly.
        let alpha_v2 = BTreeMap::from([("SKILL.md".into(), "# Alpha v2\nUpdated.".into())]);
        let meta2 = materialize_workspace_assets(
            &paths,
            "eng",
            &make_bundle("", vec![make_skill("alpha", alpha_v2)], "\"etag-2\""),
        )
        .unwrap();
        assert!(!meta2.has_instructions);
        assert_eq!(meta2.skills.len(), 1);
        assert!(!workspace_skills_dir(&paths, "eng").join("beta").exists(), "stale skill must be pruned");
        assert!(!alpha_ref.exists(), "stale file inside updated skill must be pruned");
        assert_eq!(load_workspace_assets_meta(&paths, "eng").etag, "\"etag-2\"");
    }

    #[test]
    fn write_quarantine_note_uses_0600_outside_config_dir() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();

        let qpath = write_quarantine_note(
            &paths,
            "frag-team",
            "Blocked API Secret",
            "Do not use sk-ant-api03-SuperSecretKey9876543210 in prod.",
            &["body: anthropic_key (line 1)".into()],
        )
        .unwrap();

        assert!(qpath.starts_with(paths.quarantine_dir()), "path={}", qpath.display());
        assert!(!qpath.starts_with(&paths.config_dir));
        assert!(!qpath.starts_with(paths.memory_dir()));
        assert!(!paths.memory_dir().exists(), "quarantine must never create memory_dir");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(paths.quarantine_dir()).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            let file_mode = fs::metadata(&qpath).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600);
        }

        let txt = fs::read_to_string(&qpath).unwrap();
        assert!(txt.contains("frag-team"), "{txt}");
        assert!(txt.contains("Blocked API Secret"), "{txt}");
        assert!(txt.contains("anthropic_key (line 1)"), "{txt}");
        assert!(txt.contains("Do not use sk-ant-api03-"), "{txt}");
    }

    #[test]
    fn sync_local_shared_session_secret_blocked_and_redact_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();

        let secret = "sk-ant-api03-SuperSecretKey9876543210";
        let transcript_path = dir.path().join("native-session.jsonl");
        let original_transcript = format!("{{\"role\":\"user\",\"text\":\"Use {secret} at /home/alice/repo\"}}\n");
        fs::write(&transcript_path, &original_transcript).unwrap();

        let server = MockHttpServer::spawn(|method, path| {
            if method == "POST" && path == "/v1/workspaces/eng/sessions" {
                (
                    201,
                    json!({
                        "id": "snap_1",
                        "workspace_id": "eng",
                        "title": "Shared Debug",
                        "summary": "Shared Debug (1 turns)",
                        "topics": [],
                        "shared_by": "alice",
                        "access_mode": "rw",
                        "locked_by": null,
                        "lock_expires_at": null,
                        "version": 1,
                        "turns": [{"role": "user", "text": "Use [REDACTED:anthropic_key] at <home>/repo"}],
                        "tools_included": false,
                        "created_at": "2026-12-09T10:00:00Z",
                        "updated_at": "2026-12-09T10:00:00Z"
                    })
                    .to_string(),
                )
            } else if method == "POST" && path == "/v1/workspaces/eng/sessions/snap_1/lock" {
                (
                    200,
                    json!({
                        "lock_token": "tok_lock_1",
                        "locked_by": "alice",
                        "lock_expires_at": "2099-12-09T10:15:00Z",
                        "version": 1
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
        save_workspace_state(
            &paths,
            "eng",
            WorkspaceRuntimeMeta {
                secret_policy: "strict".into(),
                auto_publish: "live".into(),
                actor: Some("alice".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let cfg = Config::load(&paths).unwrap();

        let sid = store.create_session_in("Shared Debug", "/w", "frag", "eng", "rw").unwrap();
        let seg = store
            .upsert_segment(&crate::store::SegmentUpsert {
                agent: AgentKind::Claude,
                native_id: "n1",
                transcript_path: transcript_path.to_str().unwrap(),
                cwd: "/w",
                meta: &SegmentMeta::default(),
            })
            .unwrap();
        store
            .insert_items(
                &seg,
                &[ParsedItem {
                    source_ref: "u1".into(),
                    kind: ItemKind::User,
                    text: Some(format!("Use {secret} at /home/alice/repo")),
                    tool: None,
                    ts: Some(1_700_000_000_000),
                    starts_turn: true,
                }],
            )
            .unwrap();
        store.refresh_segment_stats(&seg).unwrap();
        store.attach_segment(&seg, &sid).unwrap();

        // Strict policy blocks before any HTTP request and never touches the native transcript.
        let outcome = sync_local_shared_session(&store, &paths, &cfg, &sid).unwrap();
        match outcome {
            LivePushOutcome::SecretBlocked { ref findings } => {
                assert!(!findings.is_empty());
                assert!(findings.iter().any(|f| f.contains("anthropic_key")), "{findings:?}");
                assert!(!findings.iter().any(|f| f.contains(secret)), "findings must not leak raw secret");
            }
            other => panic!("expected SecretBlocked, got {other:?}"),
        }
        assert_eq!(store.session(&sid).unwrap().sync_status, "secret_blocked");
        assert_eq!(fs::read_to_string(&transcript_path).unwrap(), original_transcript);
        assert!(server.requests.lock().unwrap().is_empty(), "Gate 1 must block before HTTP");

        // User enables per-session redact_on_push -> upload succeeds, clears sync_status, acquires lock.
        store.set_session_redact_on_push(&sid, true).unwrap();
        let pushed = sync_local_shared_session(&store, &paths, &cfg, &sid).unwrap();
        assert_eq!(
            pushed,
            LivePushOutcome::Pushed {
                snap_id: "snap_1".into(),
                version: 1,
                created: true,
            }
        );
        let sess = store.session(&sid).unwrap();
        assert_eq!(sess.remote_snap_id.as_deref(), Some("snap_1"));
        assert_eq!(sess.remote_version, 1);
        assert_eq!(sess.last_synced_item_id, store.session_max_item_id(&sid).unwrap());
        assert_eq!(sess.sync_status, "");
        assert_eq!(fs::read_to_string(&transcript_path).unwrap(), original_transcript);

        // Next sync with no new items returns UpToDate without network traffic.
        let count_before = server.requests.lock().unwrap().len();
        assert_eq!(
            sync_local_shared_session(&store, &paths, &cfg, &sid).unwrap(),
            LivePushOutcome::UpToDate
        );
        assert_eq!(server.requests.lock().unwrap().len(), count_before);

        let reqs = server.finish();
        assert_eq!(
            reqs,
            vec![
                ("POST".into(), "/v1/workspaces/eng/sessions".into()),
                ("POST".into(), "/v1/workspaces/eng/sessions/snap_1/lock".into()),
            ]
        );
    }

    #[test]
    fn sync_workspace_assets_conditional_304_and_admin_crud() {
        use std::sync::{Arc, Mutex};

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();

        let state = Arc::new(Mutex::new((
            "Initial rules".to_string(),
            1i64,
            BTreeMap::from([(
                "deploy".to_string(),
                BTreeMap::from([("SKILL.md".to_string(), "# Deploy\nRun safely.".to_string())]),
            )]),
            1i64,
            "\"etag-v1\"".to_string(),
        )));
        let seen_if_none_match = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
        let state_bg = Arc::clone(&state);
        let inm_bg = Arc::clone(&seen_if_none_match);

        let server = MockHttpServer::spawn_full(move |method, path, hdrs, body| {
            let mut st = state_bg.lock().unwrap();
            if path == "/admin/api/workspaces" {
                (403, "{}".into())
            } else if path.starts_with("/v1/workspaces/eng/notes") {
                (200, r#"{"notes":[],"cursor":""}"#.into())
            } else if path == "/v1/workspaces/eng/sessions" {
                (200, r#"{"sessions":[]}"#.into())
            } else if method == "GET" && path == "/v1/workspaces/eng/assets" {
                let inm = hdrs.get("if-none-match").cloned();
                inm_bg.lock().unwrap().push(inm.clone());
                if inm.as_deref() == Some(st.4.as_str()) {
                    return (304, String::new());
                }
                let skills: Vec<Value> = st
                    .2
                    .iter()
                    .map(|(name, files)| {
                        json!({
                            "workspace_id": "eng",
                            "name": name,
                            "description": "Skill desc",
                            "files": files,
                            "version": st.3,
                            "updated_by": "admin",
                            "created_at": "2026-12-09T00:00:00Z",
                            "updated_at": "2026-12-09T00:00:00Z"
                        })
                    })
                    .collect();
                (
                    200,
                    json!({
                        "instructions": {
                            "workspace_id": "eng",
                            "content": st.0,
                            "version": st.1,
                            "updated_by": "admin",
                            "updated_at": "2026-12-09T00:00:00Z"
                        },
                        "skills": skills,
                        "etag": st.4
                    })
                    .to_string(),
                )
            } else if method == "PUT" && path == "/v1/workspaces/eng/instructions" {
                let val: Value = serde_json::from_str(body).unwrap();
                st.0 = val["content"].as_str().unwrap().to_string();
                st.1 += 1;
                st.4 = format!("\"etag-v{}\"", st.1 + st.3);
                (
                    200,
                    json!({
                        "workspace_id": "eng",
                        "content": st.0,
                        "version": st.1,
                        "updated_by": "admin",
                        "updated_at": "2026-12-09T00:01:00Z"
                    })
                    .to_string(),
                )
            } else if method == "PUT" && path == "/v1/workspaces/eng/skills/ops-check" {
                let val: Value = serde_json::from_str(body).unwrap();
                let files: BTreeMap<String, String> = serde_json::from_value(val["files"].clone()).unwrap();
                st.2.insert("ops-check".into(), files);
                st.3 += 1;
                st.4 = format!("\"etag-v{}\"", st.1 + st.3);
                (
                    200,
                    json!({
                        "workspace_id": "eng",
                        "name": "ops-check",
                        "description": "Ops check",
                        "files": st.2["ops-check"],
                        "version": st.3,
                        "updated_by": "admin",
                        "created_at": "2026-12-09T00:02:00Z",
                        "updated_at": "2026-12-09T00:02:00Z"
                    })
                    .to_string(),
                )
            } else if method == "DELETE" && path == "/v1/workspaces/eng/skills/deploy" {
                st.2.remove("deploy");
                st.3 += 1;
                st.4 = format!("\"etag-v{}\"", st.1 + st.3);
                (200, r#"{"ok":true,"deleted":"deploy"}"#.into())
            } else {
                (404, "{}".into())
            }
        });

        let ws = RemoteWorkspaceCfg {
            name: "eng".into(),
            url: format!("http://{}", server.addr),
            role: "admin".into(),
            ..Default::default()
        };
        config::save_remote_workspace(&paths, &ws).unwrap();
        config::save_workspace_token(&paths, "eng", "frag_ws_testtoken1234567890").unwrap();
        let cfg = Config::load(&paths).unwrap();

        // First sync gets 200 and sets assets_updated = true.
        let rep1 = sync_workspace_with_token(&store, &paths, &ws, "frag_ws_testtoken1234567890").unwrap();
        assert!(rep1.assets_updated);
        assert_eq!(fs::read_to_string(workspace_instructions_path(&paths, "eng")).unwrap(), "Initial rules");

        // Second sync sends If-None-Match and gets 304 -> returns false.
        assert!(!sync_workspace_assets(&paths, &cfg, "eng", Some(2)).unwrap());
        let rep2 = sync_workspace_with_token(&store, &paths, &ws, "frag_ws_testtoken1234567890").unwrap();
        assert!(!rep2.assets_updated);

        // Admin set_workspace_instructions updates server & re-syncs cache.
        let saved_inst = set_workspace_instructions(&paths, &cfg, "eng", "Updated team rules").unwrap();
        assert_eq!(saved_inst.version, 2);
        assert_eq!(fs::read_to_string(workspace_instructions_path(&paths, "eng")).unwrap(), "Updated team rules");

        // Gate 1 blocks secret in instructions before HTTP.
        let err = set_workspace_instructions(&paths, &cfg, "eng", "token sk-ant-api03-SuperSecretKey9876543210").unwrap_err();
        assert!(err.to_string().contains("anthropic_key"), "{err:#}");

        // Admin push_workspace_skill reads local skill dir, validates, pushes, re-syncs cache.
        let skill_src = dir.path().join("ops-check");
        fs::create_dir_all(skill_src.join("refs")).unwrap();
        fs::write(skill_src.join("SKILL.md"), "---\ndescription: Ops check\n---\n# Ops\n").unwrap();
        fs::write(skill_src.join("refs/checklist.md"), "1. Verify").unwrap();
        let pushed_skill = push_workspace_skill(&paths, &cfg, "eng", &skill_src).unwrap();
        assert_eq!(pushed_skill.name, "ops-check");
        assert!(workspace_skills_dir(&paths, "eng").join("ops-check/refs/checklist.md").is_file());

        // Rejects symlink or binary file inside skill dir before HTTP.
        let bad_skill_dir = dir.path().join("bad-sym");
        fs::create_dir_all(&bad_skill_dir).unwrap();
        fs::write(bad_skill_dir.join("SKILL.md"), "# Bad\n").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.path(), bad_skill_dir.join("leak")).unwrap();
            assert!(push_workspace_skill(&paths, &cfg, "eng", &bad_skill_dir).is_err());
            fs::remove_file(bad_skill_dir.join("leak")).unwrap();
        }
        fs::write(bad_skill_dir.join("bin.dat"), [0xffu8, 0x00, 0xfe]).unwrap();
        assert!(push_workspace_skill(&paths, &cfg, "eng", &bad_skill_dir).is_err());

        // Admin delete_workspace_skill deletes on server and prunes local cache.
        delete_workspace_skill(&paths, &cfg, "eng", "deploy").unwrap();
        assert!(!workspace_skills_dir(&paths, "eng").join("deploy").exists());

        let inm_seen = seen_if_none_match.lock().unwrap().clone();
        assert_eq!(inm_seen[0], None);
        assert_eq!(inm_seen[1].as_deref(), Some("\"etag-v1\""));
        let _ = server.finish();
    }

    #[test]
    fn sync_local_shared_session_incremental_rw_ro_and_idle_conflict() {
        use std::sync::{Arc, Mutex};

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();

        let put_bodies = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let put_bg = Arc::clone(&put_bodies);
        let remote_ver = Arc::new(Mutex::new(1i64));
        let rv_bg = Arc::clone(&remote_ver);
        let remote_locked_by = Arc::new(Mutex::new(Option::<String>::None));
        let rl_bg = Arc::clone(&remote_locked_by);

        let server = MockHttpServer::spawn_full(move |method, path, _hdrs, body| {
            let mut ver = rv_bg.lock().unwrap();
            let locked = rl_bg.lock().unwrap().clone();
            if method == "PUT" && (path == "/v1/workspaces/eng/sessions/snap_rw" || path == "/v1/workspaces/eng/sessions/snap_ro") {
                let val: Value = serde_json::from_str(body).unwrap();
                put_bg.lock().unwrap().push((path.to_string(), val));
                *ver += 1;
                let mode = if path.ends_with("snap_rw") { "rw" } else { "ro" };
                (
                    200,
                    json!({
                        "id": if mode == "rw" { "snap_rw" } else { "snap_ro" },
                        "workspace_id": "eng",
                        "title": "Sess",
                        "summary": "sum",
                        "topics": [],
                        "shared_by": "alice",
                        "access_mode": mode,
                        "locked_by": locked,
                        "lock_expires_at": null,
                        "version": *ver,
                        "turns": [{"role": "user", "text": "hello"}],
                        "tools_included": false,
                        "created_at": "2026-12-09T10:00:00Z",
                        "updated_at": "2026-12-09T10:05:00Z"
                    })
                    .to_string(),
                )
            } else if method == "GET" && path == "/v1/workspaces/eng/sessions/snap_rw" {
                (
                    200,
                    json!({
                        "id": "snap_rw",
                        "workspace_id": "eng",
                        "title": "Sess",
                        "summary": "sum",
                        "topics": [],
                        "shared_by": "alice",
                        "access_mode": "rw",
                        "locked_by": locked,
                        "lock_expires_at": locked.as_ref().map(|_| "2099-12-09T11:00:00Z"),
                        "version": *ver,
                        "turns": [{"role": "user", "text": "teammate edit"}],
                        "tools_included": false,
                        "created_at": "2026-12-09T10:00:00Z",
                        "updated_at": "2026-12-09T10:05:00Z"
                    })
                    .to_string(),
                )
            } else if method == "POST" && path == "/v1/workspaces/eng/sessions/snap_rw/lock" {
                (
                    200,
                    json!({
                        "lock_token": "tok_renewed",
                        "locked_by": "alice",
                        "lock_expires_at": "2099-12-09T10:30:00Z",
                        "version": *ver
                    })
                    .to_string(),
                )
            } else {
                (404, "{}".into())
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
        save_workspace_state(
            &paths,
            "eng",
            WorkspaceRuntimeMeta {
                secret_policy: "strict".into(),
                actor: Some("alice".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let cfg = Config::load(&paths).unwrap();

        // Private session is skipped.
        let priv_sid = store.create_session_in("Priv", "/w", "frag", "eng", "private").unwrap();
        assert_eq!(sync_local_shared_session(&store, &paths, &cfg, &priv_sid).unwrap(), LivePushOutcome::SkippedPrivate);

        // ro owner update omits lock_token.
        let ro_sid = store.create_session_in("RO Sess", "/w", "frag", "eng", "ro").unwrap();
        let ro_seg = store.upsert_segment(&crate::store::SegmentUpsert {
            agent: AgentKind::Claude, native_id: "ro1", transcript_path: "/ro1", cwd: "/w", meta: &SegmentMeta::default(),
        }).unwrap();
        store.insert_items(&ro_seg, &[ParsedItem {
            source_ref: "u1".into(), kind: ItemKind::User, text: Some("ro turn 1".into()), tool: None, ts: None, starts_turn: true,
        }]).unwrap();
        store.attach_segment(&ro_seg, &ro_sid).unwrap();
        store.set_session_workspace_sync(&ro_sid, "ro", Some("snap_ro"), 1, 0).unwrap();
        assert_eq!(
            sync_local_shared_session(&store, &paths, &cfg, &ro_sid).unwrap(),
            LivePushOutcome::Pushed { snap_id: "snap_ro".into(), version: 2, created: false }
        );

        // rw session with expired lease when remote version == local version re-acquires lock & pushes.
        let rw_sid = store.create_session_in("RW Sess", "/w", "frag", "eng", "rw").unwrap();
        let rw_seg = store.upsert_segment(&crate::store::SegmentUpsert {
            agent: AgentKind::Claude, native_id: "rw1", transcript_path: "/rw1", cwd: "/w", meta: &SegmentMeta::default(),
        }).unwrap();
        store.insert_items(&rw_seg, &[ParsedItem {
            source_ref: "u1".into(), kind: ItemKind::User, text: Some("rw turn 1".into()), tool: None, ts: None, starts_turn: true,
        }]).unwrap();
        store.attach_segment(&rw_seg, &rw_sid).unwrap();
        store.set_session_workspace_sync(&rw_sid, "rw", Some("snap_rw"), 2, 0).unwrap();
        save_lock_lease(&paths, SessionLockLease {
            workspace: "eng".into(),
            session_id: "snap_rw".into(),
            lock_token: "expired_tok".into(),
            locked_by: "alice".into(),
            lock_expires_at: "2020-01-01T00:00:00Z".into(),
            version: 2,
        }).unwrap();
        assert_eq!(
            sync_local_shared_session(&store, &paths, &cfg, &rw_sid).unwrap(),
            LivePushOutcome::Pushed { snap_id: "snap_rw".into(), version: 3, created: false }
        );

        // If lease expires and remote advanced (version 4 > local 3), conflict is detected without overwriting server.
        save_lock_lease(&paths, SessionLockLease {
            workspace: "eng".into(),
            session_id: "snap_rw".into(),
            lock_token: "expired_tok2".into(),
            locked_by: "alice".into(),
            lock_expires_at: "2020-01-01T00:00:00Z".into(),
            version: 3,
        }).unwrap();
        *remote_ver.lock().unwrap() = 4;
        *remote_locked_by.lock().unwrap() = Some("bob".into());
        store.insert_items(&rw_seg, &[ParsedItem {
            source_ref: "u2".into(), kind: ItemKind::User, text: Some("rw turn 2".into()), tool: None, ts: None, starts_turn: true,
        }]).unwrap();
        assert_eq!(
            sync_local_shared_session(&store, &paths, &cfg, &rw_sid).unwrap(),
            LivePushOutcome::Conflict { remote_version: 4, locked_by: Some("bob".into()) }
        );
        assert_eq!(store.session(&rw_sid).unwrap().sync_status, "conflict");

        let puts = put_bodies.lock().unwrap().clone();
        assert_eq!(puts.len(), 2);
        assert!(puts[0].0.ends_with("snap_ro"));
        assert!(puts[0].1.get("lock_token").is_none(), "ro owner update must omit lock_token");
        assert!(puts[1].0.ends_with("snap_rw"));
        assert_eq!(puts[1].1.get("lock_token").and_then(Value::as_str), Some("tok_renewed"));

        let _ = server.finish();
    }

    #[test]
    fn workspace_snapshot_export_refuses_crews_and_roles() -> Result<()> {
        let store = Store::open_in_memory()?;
        let sid = store.create_session("Local transcript", "/work", "frag")?;
        for kind in ["crew", "role"] {
            store.conn.execute("UPDATE sessions SET kind=?1 WHERE id=?2", params![kind, sid])?;
            let err = build_session_turns_from_store(&store, &sid, true).unwrap_err();
            assert!(err.to_string().contains("cannot use transcript sharing"));
        }
        Ok(())
    }

    #[test]
    fn pull_or_fast_forward_session_handles_clean_ff_divergence_and_locks() {
        use std::sync::{Arc, Mutex};

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();

        let remote_ver = Arc::new(Mutex::new(1i64));
        let lock_holder = Arc::new(Mutex::new(Option::<String>::None));
        let rv_bg = Arc::clone(&remote_ver);
        let lh_bg = Arc::clone(&lock_holder);

        let server = MockHttpServer::spawn(move |method, path| {
            let ver = *rv_bg.lock().unwrap();
            let holder = lh_bg.lock().unwrap().clone();
            if method == "GET" && path == "/v1/workspaces/eng/sessions/snap_1" {
                (
                    200,
                    json!({
                        "id": "snap_1",
                        "workspace_id": "eng",
                        "title": "Team Work",
                        "summary": "Summary",
                        "topics": ["rust"],
                        "shared_by": "bob",
                        "access_mode": "rw",
                        "locked_by": holder,
                        "lock_expires_at": holder.as_ref().map(|_| "2099-12-09T12:00:00Z"),
                        "version": ver,
                        "turns": [
                            {"role": "user", "text": format!("turn at v{ver}")},
                            {"role": "assistant", "text": "ack"}
                        ],
                        "tools_included": false,
                        "created_at": "2026-12-09T10:00:00Z",
                        "updated_at": "2026-12-09T10:00:00Z"
                    })
                    .to_string(),
                )
            } else if method == "POST" && path == "/v1/workspaces/eng/sessions/snap_1/lock" {
                if let Some(h) = holder {
                    (
                        423,
                        json!({
                            "error": "session_locked",
                            "locked_by": h,
                            "lock_expires_at": "2099-12-09T12:00:00Z"
                        })
                        .to_string(),
                    )
                } else {
                    (
                        200,
                        json!({
                            "lock_token": "tok_ff",
                            "locked_by": "alice",
                            "lock_expires_at": "2099-12-09T12:00:00Z",
                            "version": ver
                        })
                        .to_string(),
                    )
                }
            } else {
                (404, "{}".into())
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
        let cwd = dir.path().join("proj");
        fs::create_dir_all(&cwd).unwrap();

        // 1. Initial pull (unlinked) acquires lock & links session.
        let r1 = pull_or_fast_forward_session(
            &store, &paths, &cfg, "eng", "snap_1", AgentKind::Claude, &cwd, true, false,
        )
        .unwrap();
        let sid1 = match r1 {
            PullOrResumeOutcome::Ready { session_id, remote_version: 1, acquired_lock: true, fast_forwarded: false, .. } => session_id,
            other => panic!("unexpected r1: {other:?}"),
        };
        let segments = store.session_segments(&sid1).unwrap();
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].origin, "native");
        // The pulled history lives in frag's DB only: no native transcript file.
        assert!(segments[0].transcript_path.is_empty());
        assert_eq!(segments[0].items_count, 2, "the two remote turns");

        // 2. Re-open at same version -> reuses sid1 without fast-forward.
        let r2 = pull_or_fast_forward_session(
            &store, &paths, &cfg, "eng", "snap_1", AgentKind::Claude, &cwd, true, false,
        )
        .unwrap();
        assert_eq!(
            r2,
            PullOrResumeOutcome::Ready {
                session_id: sid1.clone(),
                remote_snap_id: "snap_1".into(),
                remote_version: 1,
                acquired_lock: true,
                fast_forwarded: false,
            }
        );

        // 3. Server advances to v2 while local has NO unsynced turns -> clean fast-forward archives sid1.
        *remote_ver.lock().unwrap() = 2;
        let r3 = pull_or_fast_forward_session(
            &store, &paths, &cfg, "eng", "snap_1", AgentKind::Claude, &cwd, true, false,
        )
        .unwrap();
        let sid2 = match r3 {
            PullOrResumeOutcome::Ready { session_id, remote_version: 2, acquired_lock: true, fast_forwarded: true, .. } => session_id,
            other => panic!("unexpected r3: {other:?}"),
        };
        assert_ne!(sid2, sid1);
        let old = store.session(&sid1).unwrap();
        assert_eq!(old.status, "archived");
        assert_eq!(old.share_mode, "private");
        assert_eq!(old.remote_snap_id, None);

        // 4. Add unsynced local turn to sid2 while server advances to v3 -> Diverged!
        let seg2 = store.session_segments(&sid2).unwrap().pop().unwrap();
        store.insert_items(&seg2.id, &[ParsedItem {
            source_ref: "local-unsynced".into(),
            kind: ItemKind::User,
            text: Some("offline edit".into()),
            tool: None,
            ts: None,
            starts_turn: true,
        }]).unwrap();
        *remote_ver.lock().unwrap() = 3;
        let r4 = pull_or_fast_forward_session(
            &store, &paths, &cfg, "eng", "snap_1", AgentKind::Claude, &cwd, true, false,
        )
        .unwrap();
        assert_eq!(
            r4,
            PullOrResumeOutcome::Diverged {
                local_session_id: sid2.clone(),
                local_version: 2,
                remote_version: 3,
            }
        );

        // 5. If locked by another actor -> LockedByOther (when force_replace_local = true bypasses divergence).
        *lock_holder.lock().unwrap() = Some("bob".into());
        let r5 = pull_or_fast_forward_session(
            &store, &paths, &cfg, "eng", "snap_1", AgentKind::Claude, &cwd, true, true,
        )
        .unwrap();
        assert_eq!(
            r5,
            PullOrResumeOutcome::LockedByOther {
                locked_by: "bob".into(),
                lock_expires_at: Some("2099-12-09T12:00:00Z".into()),
            }
        );
        // Old session sid2 must NOT be archived if lock failed.
        assert_eq!(store.session(&sid2).unwrap().status, "active");

        // 6. Once unlocked, force_replace_local = true replaces & archives sid2 and clears sync_status.
        store.set_session_sync_status(&sid2, "conflict").unwrap();
        *lock_holder.lock().unwrap() = None;
        let r6 = pull_or_fast_forward_session(
            &store, &paths, &cfg, "eng", "snap_1", AgentKind::Claude, &cwd, true, true,
        )
        .unwrap();
        match r6 {
            PullOrResumeOutcome::Ready { session_id, remote_version: 3, fast_forwarded: true, .. } => {
                assert_ne!(session_id, sid2);
                let archived = store.session(&sid2).unwrap();
                assert_eq!(archived.status, "archived");
                assert_eq!(archived.sync_status, "");
            }
            other => panic!("unexpected r6: {other:?}"),
        }

        let _ = server.finish();
    }

    #[test]
    fn sync_local_shared_session_persists_snap_on_post_lock_err_and_evicts_423_lease() {
        use std::sync::{Arc, Mutex};

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();

        let post_count = Arc::new(Mutex::new(0usize));
        let pc_bg = Arc::clone(&post_count);
        let lock_status = Arc::new(Mutex::new(500u16));
        let ls_bg = Arc::clone(&lock_status);
        let put_status = Arc::new(Mutex::new(423u16));
        let ps_bg = Arc::clone(&put_status);

        let server = MockHttpServer::spawn(move |method, path| {
            if method == "POST" && path == "/v1/workspaces/eng/sessions" {
                *pc_bg.lock().unwrap() += 1;
                (
                    201,
                    json!({
                        "id": "snap_retry",
                        "workspace_id": "eng",
                        "title": "Retry",
                        "summary": "Retry (1 turns)",
                        "topics": [],
                        "shared_by": "alice",
                        "access_mode": "rw",
                        "locked_by": null,
                        "lock_expires_at": null,
                        "version": 1,
                        "turns": [{"role": "user", "text": "hello"}],
                        "tools_included": false,
                        "created_at": "2026-12-09T10:00:00Z",
                        "updated_at": "2026-12-09T10:00:00Z"
                    })
                    .to_string(),
                )
            } else if method == "POST" && path == "/v1/workspaces/eng/sessions/snap_retry/lock" {
                let st = *ls_bg.lock().unwrap();
                if st == 200 {
                    (
                        200,
                        json!({
                            "lock_token": "tok_ok",
                            "locked_by": "alice",
                            "lock_expires_at": "2099-12-09T10:30:00Z",
                            "version": 1
                        })
                        .to_string(),
                    )
                } else {
                    (st, r#"{"error":"temporary_error"}"#.to_string())
                }
            } else if method == "GET" && path == "/v1/workspaces/eng/sessions/snap_retry" {
                (
                    200,
                    json!({
                        "id": "snap_retry",
                        "workspace_id": "eng",
                        "title": "Retry",
                        "summary": "Retry (1 turns)",
                        "topics": [],
                        "shared_by": "alice",
                        "access_mode": "rw",
                        "locked_by": null,
                        "lock_expires_at": null,
                        "version": 1,
                        "turns": [{"role": "user", "text": "hello"}],
                        "tools_included": false,
                        "created_at": "2026-12-09T10:00:00Z",
                        "updated_at": "2026-12-09T10:00:00Z"
                    })
                    .to_string(),
                )
            } else if method == "PUT" && path == "/v1/workspaces/eng/sessions/snap_retry" {
                let st = *ps_bg.lock().unwrap();
                if st == 423 {
                    (
                        423,
                        r#"{"error":"session_locked","locked_by":"bob"}"#.to_string(),
                    )
                } else {
                    (
                        200,
                        json!({
                            "id": "snap_retry",
                            "workspace_id": "eng",
                            "title": "Retry",
                            "summary": "Retry (1 turns)",
                            "topics": [],
                            "shared_by": "alice",
                            "access_mode": "rw",
                            "locked_by": "alice",
                            "lock_expires_at": "2099-12-09T10:30:00Z",
                            "version": 2,
                            "turns": [{"role": "user", "text": "hello"}],
                            "tools_included": false,
                            "created_at": "2026-12-09T10:00:00Z",
                            "updated_at": "2026-12-09T10:00:00Z"
                        })
                        .to_string(),
                    )
                }
            } else {
                (404, "{}".into())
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
        // Deliberately leave actor: None to verify is_none_or handling on active remote lock checks too.
        save_workspace_state(&paths, "eng", WorkspaceRuntimeMeta::default()).unwrap();
        let cfg = Config::load(&paths).unwrap();

        let sid = store.create_session_in("Retry", "/w", "frag", "eng", "rw").unwrap();
        let seg = store
            .upsert_segment(&crate::store::SegmentUpsert {
                agent: AgentKind::Claude,
                native_id: "rt1",
                transcript_path: "/rt1",
                cwd: "/w",
                meta: &SegmentMeta::default(),
            })
            .unwrap();
        store
            .insert_items(
                &seg,
                &[ParsedItem {
                    source_ref: "u1".into(),
                    kind: ItemKind::User,
                    text: Some("hello".into()),
                    tool: None,
                    ts: None,
                    starts_turn: true,
                }],
            )
            .unwrap();
        store.attach_segment(&seg, &sid).unwrap();

        // 1. POST succeeds, /lock fails transiently with 500 -> remote_snap_id MUST already be persisted.
        assert!(sync_local_shared_session(&store, &paths, &cfg, &sid).is_err());
        assert_eq!(store.session(&sid).unwrap().remote_snap_id.as_deref(), Some("snap_retry"));
        assert_eq!(*post_count.lock().unwrap(), 1);

        // 2. Next turn triggers PUT (not duplicate POST); when PUT returns 423, local lease is evicted.
        *lock_status.lock().unwrap() = 200;
        store
            .insert_items(
                &seg,
                &[ParsedItem {
                    source_ref: "u2".into(),
                    kind: ItemKind::User,
                    text: Some("turn 2".into()),
                    tool: None,
                    ts: None,
                    starts_turn: true,
                }],
            )
            .unwrap();
        let conflict = sync_local_shared_session(&store, &paths, &cfg, &sid).unwrap();
        assert_eq!(
            conflict,
            LivePushOutcome::Conflict {
                remote_version: 1,
                locked_by: Some("bob".into()),
            }
        );
        assert_eq!(*post_count.lock().unwrap(), 1, "must never duplicate POST after snap_id saved");
        assert!(get_lock_lease(&paths, "eng", "snap_retry").unwrap().is_none(), "423 must evict local lease");

        // 3. Also test symlinked quarantine_dir is safely replaced by write_quarantine_note.
        let decoy = dir.path().join("decoy-q");
        fs::create_dir_all(&decoy).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&decoy, paths.quarantine_dir()).unwrap();
        let q = write_quarantine_note(&paths, "eng", "t", "body", &[]).unwrap();
        assert!(!fs::symlink_metadata(paths.quarantine_dir()).unwrap().file_type().is_symlink());
        assert!(q.is_file());
        assert!(fs::read_dir(&decoy).unwrap().next().is_none());

        let _ = server.finish();
    }

    #[test]
    fn push_session_redact_updates_sqlite_sync_state_and_recovers_first_push() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();

        let put_saw_redact = std::sync::Arc::new(std::sync::Mutex::new(false));
        let post_saw_redact = std::sync::Arc::new(std::sync::Mutex::new(false));
        let put_flag = std::sync::Arc::clone(&put_saw_redact);
        let post_flag = std::sync::Arc::clone(&post_saw_redact);

        let server = MockHttpServer::spawn_full(move |method, path, _headers, body| {
            let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
            if method == "PUT" && path == "/v1/workspaces/eng/sessions/snap_existing" {
                let text = v["turns"][0]["text"].as_str().unwrap_or("");
                assert!(!text.contains("ghp_1234567890"), "raw secret leaked on PUT: {text}");
                assert!(text.contains("[REDACTED:github_token]"), "expected redacted token: {text}");
                if v["redact"] == true {
                    *put_flag.lock().unwrap() = true;
                }
                (
                    200,
                    json!({
                        "id": "snap_existing",
                        "workspace_id": "eng",
                        "title": "Existing Session",
                        "summary": "Existing Session (1 turns)",
                        "topics": [],
                        "shared_by": "alice",
                        "access_mode": "rw",
                        "locked_by": "alice",
                        "lock_expires_at": "2099-12-09T10:30:00Z",
                        "version": 2,
                        "turns": v["turns"],
                        "tools_included": false,
                        "created_at": "2026-12-09T10:00:00Z",
                        "updated_at": "2026-12-09T10:05:00Z"
                    })
                    .to_string(),
                )
            } else if method == "POST" && path == "/v1/workspaces/eng/sessions" {
                let text = v["turns"][0]["text"].as_str().unwrap_or("");
                assert!(!text.contains("ghp_abcdef123456"), "raw secret leaked on POST: {text}");
                assert!(text.contains("[REDACTED:github_token]"), "expected redacted token: {text}");
                if v["redact"] == true {
                    *post_flag.lock().unwrap() = true;
                }
                (
                    201,
                    json!({
                        "id": "snap_recovered",
                        "workspace_id": "eng",
                        "title": "First Push Blocked",
                        "summary": "First Push Blocked (1 turns)",
                        "topics": [],
                        "shared_by": "alice",
                        "access_mode": "rw",
                        "locked_by": null,
                        "lock_expires_at": null,
                        "version": 1,
                        "turns": v["turns"],
                        "tools_included": false,
                        "created_at": "2026-12-09T10:00:00Z",
                        "updated_at": "2026-12-09T10:05:00Z"
                    })
                    .to_string(),
                )
            } else if method == "POST" && path == "/v1/workspaces/eng/sessions/snap_recovered/lock" {
                (
                    200,
                    json!({
                        "lock_token": "tok_rec",
                        "locked_by": "alice",
                        "lock_expires_at": "2099-12-09T10:30:00Z",
                        "version": 1
                    })
                    .to_string(),
                )
            } else {
                (404, format!(r#"{{"unexpected":"{method} {path}"}}"#))
            }
        });

        let ws = RemoteWorkspaceCfg {
            name: "eng".into(),
            url: format!("http://{}", server.addr),
            role: "rw".into(),
            allow_insecure_http: true,
            ..Default::default()
        };
        config::save_remote_workspace(&paths, &ws).unwrap();
        config::save_workspace_token(&paths, "eng", "frag_ws_testtoken1234567890").unwrap();
        let cfg = Config::load(&paths).unwrap();

        // Part 1: Existing snap_id with sync_status = "secret_blocked"
        let sid1 = store.create_session_in("Existing Session", "/w", "frag", "eng", "rw").unwrap();
        let seg1 = store
            .upsert_segment(&crate::store::SegmentUpsert {
                agent: AgentKind::Claude,
                native_id: "p1",
                transcript_path: "/p1",
                cwd: "/w",
                meta: &SegmentMeta::default(),
            })
            .unwrap();
        store
            .insert_items(
                &seg1,
                &[ParsedItem {
                    source_ref: "u1".into(),
                    kind: ItemKind::User,
                    text: Some("token ghp_1234567890abcdefghijklmnopqrstuvwxyz".into()),
                    tool: None,
                    ts: None,
                    starts_turn: true,
                }],
            )
            .unwrap();
        store.attach_segment(&seg1, &sid1).unwrap();
        store.set_session_workspace_sync(&sid1, "rw", Some("snap_existing"), 1, 0).unwrap();
        store.set_session_sync_status(&sid1, "secret_blocked").unwrap();
        save_lock_lease(
            &paths,
            SessionLockLease {
                workspace: "eng".into(),
                session_id: "snap_existing".into(),
                lock_token: "tok_existing".into(),
                locked_by: "alice".into(),
                lock_expires_at: "2099-12-09T10:30:00Z".into(),
                version: 1,
            },
        )
        .unwrap();

        let pushed1 = push_session(&store, &paths, &cfg, "eng", "snap_existing", &sid1, true).unwrap();
        assert_eq!(pushed1.version, 2);
        assert!(*put_saw_redact.lock().unwrap());
        let row1 = store.session(&sid1).unwrap();
        assert_eq!(row1.remote_version, 2);
        assert_eq!(row1.last_synced_item_id, store.session_max_item_id(&sid1).unwrap());
        assert_eq!(row1.sync_status, "");
        assert!(row1.redact_on_push);

        // Part 2: First-push secret_blocked session with remote_snap_id == None
        let sid2 = store.create_session_in("First Push Blocked", "/w", "frag", "eng", "rw").unwrap();
        let seg2 = store
            .upsert_segment(&crate::store::SegmentUpsert {
                agent: AgentKind::Claude,
                native_id: "p2",
                transcript_path: "/p2",
                cwd: "/w",
                meta: &SegmentMeta::default(),
            })
            .unwrap();
        store
            .insert_items(
                &seg2,
                &[ParsedItem {
                    source_ref: "u1".into(),
                    kind: ItemKind::User,
                    text: Some("token ghp_abcdef1234567890abcdefghijklmnopqrst".into()),
                    tool: None,
                    ts: None,
                    starts_turn: true,
                }],
            )
            .unwrap();
        store.attach_segment(&seg2, &sid2).unwrap();
        store.set_session_sync_status(&sid2, "secret_blocked").unwrap();

        let pushed2 = push_session(&store, &paths, &cfg, "eng", &sid2, &sid2, true).unwrap();
        assert_eq!(pushed2.id, "snap_recovered");
        assert_eq!(pushed2.version, 1);
        assert!(*post_saw_redact.lock().unwrap());
        let row2 = store.session(&sid2).unwrap();
        assert_eq!(row2.remote_snap_id.as_deref(), Some("snap_recovered"));
        assert_eq!(row2.remote_version, 1);
        assert_eq!(row2.last_synced_item_id, store.session_max_item_id(&sid2).unwrap());
        assert_eq!(row2.sync_status, "");
        assert!(row2.redact_on_push);

        let _ = server.finish();
    }

    #[test]
    fn materialize_workspace_assets_rejects_oversized_instructions_and_serializes_concurrent_calls() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();

        // 1. Oversized instructions (> 256 KiB) rejected BEFORE writing anything to disk.
        let oversized = RemoteWorkspaceAssets {
            instructions: RemoteWorkspaceInstructions {
                workspace_id: "oversized".into(),
                content: "a".repeat(MAX_INSTRUCTIONS_BYTES + 1),
                version: 1,
                ..Default::default()
            },
            skills: Vec::new(),
            etag: "\"v1\"".into(),
        };
        let err = materialize_workspace_assets(&paths, "oversized", &oversized).unwrap_err();
        assert!(err.to_string().contains("262144") || err.to_string().to_lowercase().contains("exceed"), "{err:#}");
        assert!(
            !paths.workspace_dir("oversized").exists(),
            "oversized instructions must fail before touching disk"
        );

        // 2. Concurrent materializations across threads serialize cleanly under flock without staging races.
        let bundle_a = RemoteWorkspaceAssets {
            instructions: RemoteWorkspaceInstructions {
                workspace_id: "race-ws".into(),
                content: "Bundle A instructions".into(),
                version: 1,
                ..Default::default()
            },
            skills: vec![
                RemoteWorkspaceSkill {
                    name: "shared-skill".into(),
                    description: "A".into(),
                    version: 1,
                    files: BTreeMap::from([
                        ("SKILL.md".into(), "# Skill A\n".into()),
                        ("refs/guide.md".into(), "guide A".into()),
                    ]),
                    ..Default::default()
                },
                RemoteWorkspaceSkill {
                    name: "only-a".into(),
                    description: "Only A".into(),
                    version: 1,
                    files: BTreeMap::from([("SKILL.md".into(), "# Only A\n".into())]),
                    ..Default::default()
                },
            ],
            etag: "\"va\"".into(),
        };
        let bundle_b = RemoteWorkspaceAssets {
            instructions: RemoteWorkspaceInstructions {
                workspace_id: "race-ws".into(),
                content: "Bundle B instructions".into(),
                version: 2,
                ..Default::default()
            },
            skills: vec![
                RemoteWorkspaceSkill {
                    name: "shared-skill".into(),
                    description: "B".into(),
                    version: 2,
                    files: BTreeMap::from([
                        ("SKILL.md".into(), "# Skill B\n".into()),
                        ("refs/guide.md".into(), "guide B".into()),
                    ]),
                    ..Default::default()
                },
                RemoteWorkspaceSkill {
                    name: "only-b".into(),
                    description: "Only B".into(),
                    version: 2,
                    files: BTreeMap::from([("SKILL.md".into(), "# Only B\n".into())]),
                    ..Default::default()
                },
            ],
            etag: "\"vb\"".into(),
        };

        let p1 = paths.clone();
        let p2 = paths.clone();
        let t1 = std::thread::spawn(move || {
            for _ in 0..20 {
                materialize_workspace_assets(&p1, "race-ws", &bundle_a).unwrap();
            }
        });
        let t2 = std::thread::spawn(move || {
            for _ in 0..20 {
                materialize_workspace_assets(&p2, "race-ws", &bundle_b).unwrap();
            }
        });
        t1.join().unwrap();
        t2.join().unwrap();

        let meta = load_workspace_assets_meta(&paths, "race-ws");
        assert!(meta.etag == "\"va\"" || meta.etag == "\"vb\"", "unexpected meta: {meta:?}");
        let lock_path = paths.workspace_dir("race-ws").join(".sync.lock");
        assert!(lock_path.is_file(), "expected .sync.lock file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&lock_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // Final directory state must be consistent with final metadata.
        let inst = fs::read_to_string(workspace_instructions_path(&paths, "race-ws")).unwrap();
        if meta.etag == "\"va\"" {
            assert_eq!(inst, "Bundle A instructions");
            assert!(workspace_skills_dir(&paths, "race-ws").join("only-a/SKILL.md").is_file());
            assert!(!workspace_skills_dir(&paths, "race-ws").join("only-b").exists());
        } else {
            assert_eq!(inst, "Bundle B instructions");
            assert!(workspace_skills_dir(&paths, "race-ws").join("only-b/SKILL.md").is_file());
            assert!(!workspace_skills_dir(&paths, "race-ws").join("only-a").exists());
        }
    }

    #[test]
    fn sync_local_shared_session_evicts_lock_lease_on_403_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();

        let server = MockHttpServer::spawn(|method, path| {
            if method == "PUT" && path == "/v1/workspaces/eng/sessions/snap_403" {
                (
                    403,
                    r#"{"error":"forbidden","message":"active session lock required before editing"}"#
                        .into(),
                )
            } else {
                (404, "{}".into())
            }
        });

        let ws = RemoteWorkspaceCfg {
            name: "eng".into(),
            url: format!("http://{}", server.addr),
            role: "rw".into(),
            allow_insecure_http: true,
            ..Default::default()
        };
        config::save_remote_workspace(&paths, &ws).unwrap();
        config::save_workspace_token(&paths, "eng", "frag_ws_testtoken1234567890").unwrap();
        let cfg = Config::load(&paths).unwrap();

        let sid = store.create_session_in("Force Unlocked", "/w", "frag", "eng", "rw").unwrap();
        let seg = store
            .upsert_segment(&crate::store::SegmentUpsert {
                agent: AgentKind::Claude,
                native_id: "fu1",
                transcript_path: "/fu1",
                cwd: "/w",
                meta: &SegmentMeta::default(),
            })
            .unwrap();
        store
            .insert_items(
                &seg,
                &[ParsedItem {
                    source_ref: "u1".into(),
                    kind: ItemKind::User,
                    text: Some("turn after force unlock".into()),
                    tool: None,
                    ts: None,
                    starts_turn: true,
                }],
            )
            .unwrap();
        store.attach_segment(&seg, &sid).unwrap();
        store.set_session_workspace_sync(&sid, "rw", Some("snap_403"), 1, 0).unwrap();
        save_lock_lease(
            &paths,
            SessionLockLease {
                workspace: "eng".into(),
                session_id: "snap_403".into(),
                lock_token: "stale_token".into(),
                locked_by: "alice".into(),
                lock_expires_at: "2099-12-09T10:30:00Z".into(),
                version: 1,
            },
        )
        .unwrap();

        let out = sync_local_shared_session(&store, &paths, &cfg, &sid).unwrap();
        assert_eq!(
            out,
            LivePushOutcome::Conflict {
                remote_version: 1,
                locked_by: None,
            }
        );
        assert!(
            get_lock_lease(&paths, "eng", "snap_403").unwrap().is_none(),
            "403 while holding local lease must evict stale lock lease"
        );
        assert_eq!(store.session(&sid).unwrap().sync_status, "conflict");
        let _ = server.finish();
    }

    #[test]
    fn remove_workspace_cleans_local_workspace_env_and_generated_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();

        let ws = RemoteWorkspaceCfg {
            name: "cleanup-ws".into(),
            url: "https://example.test".into(),
            role: "rw".into(),
            ..Default::default()
        };
        config::save_remote_workspace(&paths, &ws).unwrap();
        config::save_workspace_token(&paths, "cleanup-ws", "frag_ws_cleanup").unwrap();
        let cfg = Config::load(&paths).unwrap();

        let ws_dir = paths.workspace_dir("cleanup-ws");
        let env_dir = paths.workspace_env_root("cleanup-ws");
        let gen_dir = paths.generated.join("ws").join("cleanup-ws");
        fs::create_dir_all(ws_dir.join("skills")).unwrap();
        fs::write(ws_dir.join("instructions.md"), "hi").unwrap();
        fs::create_dir_all(env_dir.join("codex")).unwrap();
        fs::write(env_dir.join("codex/AGENTS.md"), "hi").unwrap();
        fs::create_dir_all(gen_dir.join("claude")).unwrap();
        fs::write(gen_dir.join("claude/instructions.md"), "hi").unwrap();

        remove_workspace(&store, &paths, &cfg, "cleanup-ws").unwrap();

        assert!(!ws_dir.exists(), "workspaces/<ws> should be removed");
        assert!(!env_dir.exists(), "env-ws/<ws> should be removed");
        assert!(!gen_dir.exists(), "generated/ws/<ws> should be removed");
    }
}
