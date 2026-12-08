//! Domain types, request/response DTOs, and validation helpers for `frag-server`.

use chrono::{DateTime, Utc};
use frag_privacy::CustomRule;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::fmt;

/// Access control role for workspace tokens and authenticated sessions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Ro,
    Rw,
    Admin,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Ro => "ro",
            Role::Rw => "rw",
            Role::Admin => "admin",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ro" => Some(Role::Ro),
            "rw" => Some(Role::Rw),
            "admin" => Some(Role::Admin),
            _ => None,
        }
    }

    pub fn can_write(self) -> bool {
        matches!(self, Role::Rw | Role::Admin)
    }

    pub fn is_admin(self) -> bool {
        matches!(self, Role::Admin)
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Authenticated caller identity extracted from a Bearer token or session cookie.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthContext {
    pub actor: String,
    pub role: Role,
    /// `None` for global server admins; `Some(ws)` for workspace-scoped tokens/sessions.
    pub workspace_id: Option<String>,
}

impl AuthContext {
    pub fn is_global_admin(&self) -> bool {
        self.role == Role::Admin && self.workspace_id.is_none()
    }

    pub fn can_access_workspace(&self, ws: &str) -> bool {
        match &self.workspace_id {
            None => self.role == Role::Admin,
            Some(scoped) => scoped == ws,
        }
    }

    pub fn can_write_workspace(&self, ws: &str) -> bool {
        self.can_access_workspace(ws) && self.role.can_write()
    }

    pub fn can_admin_workspace(&self, ws: &str) -> bool {
        self.can_access_workspace(ws) && self.role.is_admin()
    }
}

/// Server-side session backing `frag_session` cookies.
#[derive(Clone, Debug)]
pub struct WebSession {
    pub session_hash: String,
    pub username: String,
    pub role: Role,
    pub workspace_id: Option<String>,
    pub token_id: Option<String>,
    pub expires_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
}

/// Stored admin account (Argon2id password hash only, never plaintext).
#[derive(Clone, Debug)]
pub struct AdminUser {
    pub username: String,
    pub password_hash: String,
    pub created_at: DateTime<Utc>,
}

/// Stored workspace configuration.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Workspace {
    pub id: String,
    pub name: String,
    pub secret_policy: String,
    pub auto_publish: String,
    pub extra_patterns: Vec<CustomRule>,
    pub embed_model: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Workspace configuration paired with live aggregate metrics.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkspaceSummary {
    pub id: String,
    pub name: String,
    pub secret_policy: String,
    pub auto_publish: String,
    pub extra_patterns: Vec<CustomRule>,
    pub embed_model: String,
    pub note_count: u64,
    pub topic_count: u64,
    pub token_count: u64,
    pub blocked_30d: u64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Internal workspace token record (stores SHA-256 hash only, never raw token).
#[derive(Clone, Debug)]
pub struct TokenRecord {
    pub id: String,
    pub workspace_id: String,
    pub actor: String,
    pub role: Role,
    pub prefix: String,
    pub token_hash: String,
    pub expires_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

impl TokenRecord {
    pub fn to_summary(&self) -> TokenSummary {
        TokenSummary {
            id: self.id.clone(),
            actor: self.actor.clone(),
            username: self.actor.clone(),
            role: self.role.as_str().to_string(),
            prefix: self.prefix.clone(),
            expires_at: self.expires_at,
            revoked_at: self.revoked_at,
            last_used_at: self.last_used_at,
            created_at: self.created_at,
        }
    }

    pub fn is_active(&self, now: DateTime<Utc>) -> bool {
        if self.revoked_at.is_some() {
            return false;
        }
        if let Some(exp) = self.expires_at
            && exp <= now
        {
            return false;
        }
        true
    }
}

/// Safe public representation of a token (never includes raw token or hash).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TokenSummary {
    pub id: String,
    pub actor: String,
    pub username: String,
    pub role: String,
    pub prefix: String,
    pub expires_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

/// Knowledge note stored in a workspace.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NoteRecord {
    pub id: String,
    pub workspace_id: String,
    pub title: String,
    pub description: String,
    pub body: String,
    pub kind: String,
    pub topics: Vec<String>,
    pub tags: Vec<String>,
    pub projects: Vec<String>,
    pub status: String,
    pub author: String,
    pub confirmations: i32,
    pub version: i64,
    pub supersedes: Vec<String>,
    pub verified_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Internal note row carrying optional embedding vector for search/dedup.
#[derive(Clone, Debug)]
pub struct StoredNote {
    pub note: NoteRecord,
    pub embedding: Option<Vec<f32>>,
    pub embedding_model: Option<String>,
}

/// Search hit returned by hybrid lexical + vector RRF search.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SearchHit {
    pub id: String,
    pub workspace_id: String,
    pub title: String,
    pub description: String,
    pub kind: String,
    pub topics: Vec<String>,
    pub tags: Vec<String>,
    pub projects: Vec<String>,
    pub author: String,
    pub confirmations: i32,
    pub version: i64,
    pub verified_at: Option<DateTime<Utc>>,
    pub score: f64,
    pub snippet: String,
    pub updated_at: DateTime<Utc>,
}

/// Topic aggregate summary within a workspace.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TopicSummary {
    pub slug: String,
    pub note_count: u64,
    pub verified_count: u64,
    pub session_count: u64,
    pub updated_at: Option<DateTime<Utc>>,
    pub latest_updated_at: Option<DateTime<Utc>>,
}

/// Grouped topic brief response.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TopicBrief {
    pub topic: String,
    pub rules: Vec<NoteRecord>,
    pub decisions: Vec<NoteRecord>,
    pub gotchas: Vec<NoteRecord>,
    pub procedures: Vec<NoteRecord>,
    pub facts: Vec<NoteRecord>,
}

/// Timestamp representation accepted on shared session turns (epoch seconds or ISO string).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TurnTimestamp {
    Epoch(i64),
    Iso(String),
}

/// One dialog turn inside a shared session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTurn {
    pub role: String,
    pub text: String,
    #[serde(default)]
    pub ts: Option<TurnTimestamp>,
}

/// List summary of a shared session (never exposes `lock_token`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SharedSessionSummary {
    pub id: String,
    pub workspace_id: String,
    pub title: String,
    pub summary: String,
    pub topics: Vec<String>,
    pub shared_by: String,
    pub access_mode: String,
    pub locked_by: Option<String>,
    pub lock_expires_at: Option<DateTime<Utc>>,
    pub version: i64,
    pub turn_count: usize,
    pub tools_included: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Full shared session record returned by API (never exposes `lock_token`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SharedSessionRecord {
    pub id: String,
    pub workspace_id: String,
    pub title: String,
    pub summary: String,
    pub topics: Vec<String>,
    pub shared_by: String,
    pub access_mode: String,
    pub locked_by: Option<String>,
    pub lock_expires_at: Option<DateTime<Utc>>,
    pub version: i64,
    pub turns: Vec<SessionTurn>,
    pub tools_included: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Internal shared session record including the private `lock_token`.
#[derive(Clone, Debug)]
pub struct StoredSharedSession {
    pub id: String,
    pub workspace_id: String,
    pub title: String,
    pub summary: String,
    pub topics: Vec<String>,
    pub shared_by: String,
    pub access_mode: String,
    pub locked_by: Option<String>,
    pub lock_token: Option<String>,
    pub lock_expires_at: Option<DateTime<Utc>>,
    pub version: i64,
    pub turns: Vec<SessionTurn>,
    pub tools_included: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl StoredSharedSession {
    /// Active lock metadata visible to callers (clears expired leases).
    pub fn active_lock(&self, now: DateTime<Utc>) -> (Option<String>, Option<DateTime<Utc>>) {
        match (&self.locked_by, self.lock_expires_at) {
            (Some(holder), Some(exp)) if exp > now => (Some(holder.clone()), Some(exp)),
            _ => (None, None),
        }
    }

    pub fn to_summary(&self, now: DateTime<Utc>) -> SharedSessionSummary {
        let (locked_by, lock_expires_at) = self.active_lock(now);
        SharedSessionSummary {
            id: self.id.clone(),
            workspace_id: self.workspace_id.clone(),
            title: self.title.clone(),
            summary: self.summary.clone(),
            topics: self.topics.clone(),
            shared_by: self.shared_by.clone(),
            access_mode: self.access_mode.clone(),
            locked_by,
            lock_expires_at,
            version: self.version,
            turn_count: self.turns.len(),
            tools_included: self.tools_included,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }

    pub fn to_record(&self, now: DateTime<Utc>) -> SharedSessionRecord {
        let (locked_by, lock_expires_at) = self.active_lock(now);
        SharedSessionRecord {
            id: self.id.clone(),
            workspace_id: self.workspace_id.clone(),
            title: self.title.clone(),
            summary: self.summary.clone(),
            topics: self.topics.clone(),
            shared_by: self.shared_by.clone(),
            access_mode: self.access_mode.clone(),
            locked_by,
            lock_expires_at,
            version: self.version,
            turns: self.turns.clone(),
            tools_included: self.tools_included,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

/// Result of acquiring or renewing an exclusive session edit lock.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LockGrant {
    pub lock_token: String,
    pub locked_by: String,
    pub lock_expires_at: DateTime<Utc>,
    pub version: i64,
}

/// Audit trail entry. `detail` must never contain raw secrets, passwords, or tokens.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AuditEvent {
    pub id: i64,
    pub workspace_id: Option<String>,
    pub actor: String,
    pub action: String,
    pub target_id: Option<String>,
    pub detail: Value,
    pub created_at: DateTime<Utc>,
}

/// Embedder status returned by `/health` and `/admin/api/system`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EmbedderStatus {
    pub configured: bool,
    pub model: String,
    pub endpoint: String,
}

/// Aggregate system counters returned by `/admin/api/system`.
#[derive(Clone, Debug, Default)]
pub struct SystemCounts {
    pub total_notes: u64,
    pub embedded_notes: u64,
    pub total_sessions: u64,
}

/// Deserializes `extra_patterns` accepting either `[{ "name", "pattern" }]` or `["pattern"]`.
pub fn deserialize_extra_patterns<'de, D>(deserializer: D) -> Result<Vec<CustomRule>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum RuleOrString {
        Rule(CustomRule),
        Pattern(String),
    }

    let items = Vec::<RuleOrString>::deserialize(deserializer)?;
    Ok(items
        .into_iter()
        .enumerate()
        .map(|(idx, item)| match item {
            RuleOrString::Rule(r) => r,
            RuleOrString::Pattern(pattern) => CustomRule {
                name: format!("custom_{idx}"),
                pattern,
            },
        })
        .collect())
}

/// Deserializes an optional `extra_patterns` field accepting either objects or bare regex strings.
pub fn deserialize_opt_extra_patterns<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<CustomRule>>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum RuleOrString {
        Rule(CustomRule),
        Pattern(String),
    }

    let opt = Option::<Vec<RuleOrString>>::deserialize(deserializer)?;
    Ok(opt.map(|items| {
        items
            .into_iter()
            .enumerate()
            .map(|(idx, item)| match item {
                RuleOrString::Rule(r) => r,
                RuleOrString::Pattern(pattern) => CustomRule {
                    name: format!("custom_{idx}"),
                    pattern,
                },
            })
            .collect()
    }))
}

/// Validates and normalizes a workspace identifier slug (`[a-z0-9][a-z0-9_-]{0,63}`).
pub fn normalize_workspace_id(raw: &str) -> Result<String, &'static str> {
    let id = raw.trim().to_ascii_lowercase();
    if id.is_empty() || id.len() > 64 {
        return Err("workspace id must be 1..=64 characters");
    }
    let bytes = id.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return Err("workspace id must start with an ASCII letter or digit");
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
    {
        return Err("workspace id may only contain lowercase letters, digits, '-' and '_'");
    }
    Ok(id)
}

/// Validates workspace secret policy (`strict` | `redact`).
pub fn validate_secret_policy(raw: &str) -> Result<String, &'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "strict" => Ok("strict".to_string()),
        "redact" => Ok("redact".to_string()),
        _ => Err("secret_policy must be 'strict' or 'redact'"),
    }
}

/// Validates workspace auto-publish policy (`live` | `review` | `manual`).
pub fn validate_auto_publish(raw: &str) -> Result<String, &'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "live" => Ok("live".to_string()),
        "review" => Ok("review".to_string()),
        "manual" => Ok("manual".to_string()),
        _ => Err("auto_publish must be 'live', 'review', or 'manual'"),
    }
}

/// Validates custom firewall regex patterns so invalid or empty-matching patterns fail fast.
pub fn validate_extra_patterns(patterns: &[CustomRule]) -> Result<(), String> {
    for rule in patterns {
        if rule.pattern.trim().is_empty() {
            return Err(format!("custom rule '{}' has an empty pattern", rule.name));
        }
        let compiled = regex::Regex::new(&rule.pattern)
            .map_err(|e| format!("invalid regex in custom rule '{}': {e}", rule.name))?;
        if compiled.is_match("") {
            return Err(format!(
                "custom rule '{}' matches the empty string and is disallowed",
                rule.name
            ));
        }
    }
    Ok(())
}

/// Normalizes a list of string tags/topics/projects: trims, drops empties, deduplicates preserving order.
pub fn normalize_string_list(items: Vec<String>, lowercase: bool) -> Vec<String> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val = if lowercase {
            trimmed.to_ascii_lowercase()
        } else {
            trimmed.to_string()
        };
        if !out.contains(&val) {
            out.push(val);
        }
    }
    out
}
