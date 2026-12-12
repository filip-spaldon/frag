//! Storage abstraction (`HubStore`) and deterministic `InMemoryStore` implementation.

use crate::auth::constant_time_eq;
use crate::embed::cosine_similarity;
use crate::model::{
    AdminUser, AuditEvent, LockGrant, NoteRecord, Role, SearchHit, SessionTurn,
    SharedSessionRecord, SharedSessionSummary, StoredNote, StoredSharedSession, SystemCounts,
    TokenRecord, TokenSummary, TopicBrief, TopicSummary, WebSession, Workspace,
    WorkspaceAssetsBundle, WorkspaceInstructions, WorkspaceSkill, WorkspaceSummary,
    compute_assets_etag, default_workspace_instructions,
};
use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use frag_privacy::CustomRule;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use tokio::sync::RwLock;

pub const DEDUP_COSINE_THRESHOLD: f32 = 0.92;
pub const RRF_K: f64 = 60.0;

/// Typed errors returned by `HubStore` implementations and mapped to HTTP status codes.
#[derive(Debug)]
pub enum StoreError {
    AlreadyExists(String),
    NotFound(String),
    Forbidden(String),
    VersionConflict {
        current_version: i64,
    },
    SessionLocked {
        locked_by: String,
        lock_expires_at: DateTime<Utc>,
    },
    Internal(anyhow::Error),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::AlreadyExists(msg) => write!(f, "already exists: {msg}"),
            StoreError::NotFound(msg) => write!(f, "not found: {msg}"),
            StoreError::Forbidden(msg) => write!(f, "forbidden: {msg}"),
            StoreError::VersionConflict { current_version } => {
                write!(f, "version conflict (current version: {current_version})")
            }
            StoreError::SessionLocked { locked_by, .. } => {
                write!(f, "session is locked by {locked_by}")
            }
            StoreError::Internal(err) => write!(f, "internal store error: {err}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<anyhow::Error> for StoreError {
    fn from(err: anyhow::Error) -> Self {
        StoreError::Internal(err)
    }
}

#[derive(Clone, Debug, Default)]
pub struct WorkspacePatch {
    pub name: Option<String>,
    pub secret_policy: Option<String>,
    pub auto_publish: Option<String>,
    pub extra_patterns: Option<Vec<CustomRule>>,
    pub embed_model: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct NoteFilter {
    pub topic: Option<String>,
    pub status: Option<String>,
    pub since: Option<DateTime<Utc>>,
    pub q: Option<String>,
    pub limit: usize,
}

#[derive(Clone, Debug)]
pub struct NewNoteInput {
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
    pub supersedes: Vec<String>,
    pub embedding: Option<Vec<f32>>,
    pub embedding_model: Option<String>,
    pub now: DateTime<Utc>,
}

#[derive(Clone, Debug)]
pub struct NoteUpdateInput {
    pub expected_version: Option<i64>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub body: Option<String>,
    pub kind: Option<String>,
    pub topics: Option<Vec<String>>,
    pub tags: Option<Vec<String>>,
    pub projects: Option<Vec<String>>,
    pub status: Option<String>,
    pub embedding: Option<Vec<f32>>,
    pub embedding_model: Option<String>,
    pub now: DateTime<Utc>,
}

#[derive(Clone, Debug)]
pub struct SearchQuery {
    pub query: String,
    pub topic: Option<String>,
    pub project: Option<String>,
    pub limit: usize,
    pub query_embedding: Option<Vec<f32>>,
}

#[derive(Clone, Debug)]
pub struct SessionUpdateInput {
    pub lock_token: Option<String>,
    pub expected_version: Option<i64>,
    pub caller_role: Role,
    pub title: Option<String>,
    pub summary: Option<String>,
    pub topics: Option<Vec<String>>,
    pub turns: Option<Vec<SessionTurn>>,
    pub crew: Option<Value>,
    pub tools_included: Option<bool>,
    pub now: DateTime<Utc>,
}

#[async_trait]
pub trait HubStore: Send + Sync {
    fn db_kind(&self) -> &'static str;
    fn has_pgvector(&self) -> bool;

    async fn is_setup_complete(&self) -> Result<bool, StoreError>;
    async fn create_initial_admin(
        &self,
        admin: AdminUser,
        initial_ws: Option<Workspace>,
    ) -> Result<(), StoreError>;
    async fn get_admin(&self, username: &str) -> Result<Option<AdminUser>, StoreError>;

    async fn create_web_session(&self, session: WebSession) -> Result<(), StoreError>;
    async fn get_web_session(&self, session_hash: &str) -> Result<Option<WebSession>, StoreError>;
    async fn delete_web_session(&self, session_hash: &str) -> Result<(), StoreError>;

    async fn list_workspaces(
        &self,
        scoped_ws: Option<&str>,
    ) -> Result<Vec<WorkspaceSummary>, StoreError>;
    async fn get_workspace(&self, ws_id: &str) -> Result<Option<Workspace>, StoreError>;
    async fn get_workspace_summary(
        &self,
        ws_id: &str,
    ) -> Result<Option<WorkspaceSummary>, StoreError>;
    async fn create_workspace(&self, ws: Workspace) -> Result<WorkspaceSummary, StoreError>;
    async fn patch_workspace(
        &self,
        ws_id: &str,
        patch: WorkspacePatch,
    ) -> Result<WorkspaceSummary, StoreError>;

    async fn list_tokens(&self, ws_id: &str) -> Result<Vec<TokenSummary>, StoreError>;
    async fn create_token(&self, token: TokenRecord) -> Result<TokenSummary, StoreError>;
    async fn find_token_by_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<TokenRecord>, StoreError>;
    async fn touch_token_last_used(
        &self,
        token_id: &str,
        now: DateTime<Utc>,
    ) -> Result<(), StoreError>;
    async fn revoke_token(
        &self,
        ws_id: &str,
        token_id: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError>;

    async fn record_audit(
        &self,
        workspace_id: Option<&str>,
        actor: &str,
        action: &str,
        target_id: Option<&str>,
        detail: Value,
    ) -> Result<(), StoreError>;
    async fn list_audit(
        &self,
        ws_id: &str,
        action: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AuditEvent>, StoreError>;

    async fn system_counts(&self) -> Result<SystemCounts, StoreError>;
    async fn list_notes_for_reindex(&self) -> Result<Vec<(NoteRecord, String)>, StoreError>;
    async fn update_note_embedding(
        &self,
        ws_id: &str,
        note_id: &str,
        embedding: Vec<f32>,
        model: &str,
    ) -> Result<(), StoreError>;

    async fn list_notes(
        &self,
        ws_id: &str,
        filter: NoteFilter,
    ) -> Result<Vec<NoteRecord>, StoreError>;
    async fn get_note(
        &self,
        ws_id: &str,
        note_id: &str,
    ) -> Result<Option<NoteRecord>, StoreError>;
    async fn create_or_dedup_note(
        &self,
        input: NewNoteInput,
    ) -> Result<(NoteRecord, bool), StoreError>;
    async fn update_note(
        &self,
        ws_id: &str,
        note_id: &str,
        patch: NoteUpdateInput,
    ) -> Result<NoteRecord, StoreError>;
    async fn verify_note(
        &self,
        ws_id: &str,
        note_id: &str,
        promote_pending: bool,
        now: DateTime<Utc>,
    ) -> Result<NoteRecord, StoreError>;
    async fn archive_note(
        &self,
        ws_id: &str,
        note_id: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError>;
    async fn search_notes(
        &self,
        ws_id: &str,
        query: SearchQuery,
    ) -> Result<Vec<SearchHit>, StoreError>;
    async fn list_topics(&self, ws_id: &str) -> Result<Vec<TopicSummary>, StoreError>;
    async fn topic_brief(&self, ws_id: &str, slug: &str) -> Result<TopicBrief, StoreError>;

    async fn list_sessions(
        &self,
        ws_id: &str,
        topic: Option<&str>,
    ) -> Result<Vec<SharedSessionSummary>, StoreError>;
    async fn get_session(
        &self,
        ws_id: &str,
        session_id: &str,
    ) -> Result<Option<SharedSessionRecord>, StoreError>;
    async fn create_session(
        &self,
        session: StoredSharedSession,
    ) -> Result<SharedSessionRecord, StoreError>;
    async fn acquire_session_lock(
        &self,
        ws_id: &str,
        session_id: &str,
        actor: &str,
        provided_lock_token: Option<&str>,
        new_lock_token: &str,
        ttl_secs: u64,
    ) -> Result<LockGrant, StoreError>;
    async fn unlock_session(
        &self,
        ws_id: &str,
        session_id: &str,
        actor: &str,
        lock_token: Option<&str>,
        force: bool,
    ) -> Result<(), StoreError>;
    async fn update_session(
        &self,
        ws_id: &str,
        session_id: &str,
        actor: &str,
        update: SessionUpdateInput,
    ) -> Result<SharedSessionRecord, StoreError>;

    async fn get_workspace_assets(&self, ws_id: &str) -> Result<WorkspaceAssetsBundle, StoreError>;
    async fn upsert_workspace_instructions(
        &self,
        ws_id: &str,
        content: String,
        actor: &str,
    ) -> Result<WorkspaceInstructions, StoreError>;
    async fn upsert_workspace_skill(
        &self,
        ws_id: &str,
        name: String,
        description: String,
        files: BTreeMap<String, String>,
        actor: &str,
    ) -> Result<WorkspaceSkill, StoreError>;
    async fn delete_workspace_skill(&self, ws_id: &str, name: &str) -> Result<bool, StoreError>;
}

/// Shared helper: builds a grouped `TopicBrief` from active notes for a topic slug.
pub fn build_topic_brief(slug: &str, mut notes: Vec<NoteRecord>) -> TopicBrief {
    notes.sort_by(|a, b| {
        b.verified_at
            .is_some()
            .cmp(&a.verified_at.is_some())
            .then_with(|| b.confirmations.cmp(&a.confirmations))
            .then_with(|| b.updated_at.cmp(&a.updated_at))
    });

    let mut rules = Vec::new();
    let mut decisions = Vec::new();
    let mut gotchas = Vec::new();
    let mut procedures = Vec::new();
    let mut facts = Vec::new();

    for note in notes {
        match note.kind.to_ascii_lowercase().as_str() {
            "rule" | "convention" | "policy" => rules.push(note),
            "decision" | "adr" => decisions.push(note),
            "gotcha" | "pitfall" | "warning" | "bug" => gotchas.push(note),
            "procedure" | "runbook" | "howto" | "workflow" => procedures.push(note),
            _ => facts.push(note),
        }
    }

    TopicBrief {
        topic: slug.to_string(),
        rules,
        decisions,
        gotchas,
        procedures,
        facts,
    }
}

/// Shared helper: splits a query into lowercase search terms.
pub fn tokenize_query(query: &str) -> Vec<String> {
    query
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(|t| t.to_ascii_lowercase())
        .collect()
}

/// Shared helper: computes a deterministic weighted lexical score for a note.
pub fn lexical_score(note: &NoteRecord, query: &str, terms: &[String]) -> f64 {
    let q_lower = query.trim().to_ascii_lowercase();
    if q_lower.is_empty() {
        return 1.0;
    }

    let title = note.title.to_ascii_lowercase();
    let desc = note.description.to_ascii_lowercase();
    let body = note.body.to_ascii_lowercase();
    let meta = format!(
        "{} {} {}",
        note.topics.join(" ").to_ascii_lowercase(),
        note.tags.join(" ").to_ascii_lowercase(),
        note.projects.join(" ").to_ascii_lowercase(),
    );

    let mut score = 0.0f64;
    if title.contains(&q_lower) {
        score += 6.0;
    }
    if desc.contains(&q_lower) {
        score += 3.5;
    }
    if body.contains(&q_lower) {
        score += 2.0;
    }

    for term in terms {
        if title.contains(term) {
            score += 3.0;
        }
        if desc.contains(term) {
            score += 2.0;
        }
        if meta.contains(term) {
            score += 2.0;
        }
        if body.contains(term) {
            score += 1.0;
        }
    }
    score
}

/// Shared helper: builds a compact <=240-char snippet centered near the first query term match.
pub fn build_snippet(note: &NoteRecord, terms: &[String]) -> String {
    let source = if !note.description.trim().is_empty() {
        format!("{} — {}", note.description.trim(), note.body.trim())
    } else {
        note.body.trim().to_string()
    };
    let clean: String = source
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    const MAX_CHARS: usize = 240;

    if clean.chars().count() <= MAX_CHARS {
        return clean;
    }

    let lower = clean.to_ascii_lowercase();
    let match_byte = terms.iter().filter_map(|t| lower.find(t)).min().unwrap_or(0);
    let match_char = clean[..match_byte.min(clean.len())].chars().count();
    let chars: Vec<char> = clean.chars().collect();
    let start = match_char.saturating_sub(60);
    let end = (start + MAX_CHARS).min(chars.len());
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(&chars[start..end]);
    if end < chars.len() {
        out.push('…');
    }
    out
}

/// Shared helper: fuses lexical rankings and vector rankings via Reciprocal Rank Fusion (RRF).
pub fn fuse_rrf(
    candidates: &[&NoteRecord],
    lexical_ranked: &[String],
    vector_ranked: &[String],
    terms: &[String],
    limit: usize,
) -> Vec<SearchHit> {
    let by_id: HashMap<&str, &NoteRecord> =
        candidates.iter().map(|n| (n.id.as_str(), *n)).collect();
    let mut scores: HashMap<&str, f64> = HashMap::new();

    for (idx, id) in lexical_ranked.iter().enumerate() {
        if by_id.contains_key(id.as_str()) {
            *scores.entry(id.as_str()).or_default() += 1.0 / (RRF_K + (idx as f64) + 1.0);
        }
    }
    for (idx, id) in vector_ranked.iter().enumerate() {
        if by_id.contains_key(id.as_str()) {
            *scores.entry(id.as_str()).or_default() += 1.0 / (RRF_K + (idx as f64) + 1.0);
        }
    }

    let mut ranked: Vec<(&NoteRecord, f64)> = scores
        .into_iter()
        .filter_map(|(id, base)| {
            let note = *by_id.get(id)?;
            // Mild quality prior for verified and repeatedly confirmed knowledge.
            let verify_boost = if note.verified_at.is_some() { 0.002 } else { 0.0 };
            let conf_boost = ((note.confirmations.max(1) - 1) as f64).min(10.0) * 0.0005;
            Some((note, base + verify_boost + conf_boost))
        })
        .collect();

    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.0.updated_at.cmp(&a.0.updated_at))
    });
    ranked.truncate(limit);

    ranked
        .into_iter()
        .map(|(note, score)| SearchHit {
            id: note.id.clone(),
            workspace_id: note.workspace_id.clone(),
            title: note.title.clone(),
            description: note.description.clone(),
            kind: note.kind.clone(),
            topics: note.topics.clone(),
            tags: note.tags.clone(),
            projects: note.projects.clone(),
            author: note.author.clone(),
            confirmations: note.confirmations,
            version: note.version,
            verified_at: note.verified_at,
            score,
            snippet: build_snippet(note, terms),
            updated_at: note.updated_at,
        })
        .collect()
}

/// Deterministic in-memory `HubStore` for `--memory-only` mode and offline tests.
#[derive(Default)]
pub struct InMemoryStore {
    inner: RwLock<MemoryState>,
}

#[derive(Default)]
struct MemoryState {
    admins: HashMap<String, AdminUser>,
    web_sessions: HashMap<String, WebSession>,
    workspaces: BTreeMap<String, Workspace>,
    workspace_instructions: HashMap<String, WorkspaceInstructions>,
    workspace_skills: HashMap<(String, String), WorkspaceSkill>,
    tokens: HashMap<String, TokenRecord>,
    notes: HashMap<String, StoredNote>,
    sessions: HashMap<String, StoredSharedSession>,
    audit: Vec<AuditEvent>,
    next_audit_id: i64,
}

impl InMemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn summarize_workspace(state: &MemoryState, ws: &Workspace, now: DateTime<Utc>) -> WorkspaceSummary {
        let mut note_count = 0u64;
        let mut topics: HashSet<String> = HashSet::new();
        for stored in state.notes.values() {
            if stored.note.workspace_id == ws.id && stored.note.status != "archived" {
                note_count += 1;
                for topic in &stored.note.topics {
                    topics.insert(topic.clone());
                }
            }
        }
        let token_count = state
            .tokens
            .values()
            .filter(|t| t.workspace_id == ws.id && t.is_active(now))
            .count() as u64;
        let cutoff = now - Duration::days(30);
        let blocked_30d = state
            .audit
            .iter()
            .filter(|e| {
                e.workspace_id.as_deref() == Some(ws.id.as_str())
                    && e.action == "secret_rejected"
                    && e.created_at >= cutoff
            })
            .count() as u64;

        WorkspaceSummary {
            id: ws.id.clone(),
            name: ws.name.clone(),
            secret_policy: ws.secret_policy.clone(),
            auto_publish: ws.auto_publish.clone(),
            extra_patterns: ws.extra_patterns.clone(),
            embed_model: ws.embed_model.clone(),
            note_count,
            topic_count: topics.len() as u64,
            token_count,
            blocked_30d,
            created_at: ws.created_at,
            updated_at: ws.updated_at,
        }
    }
}

#[async_trait]
impl HubStore for InMemoryStore {
    fn db_kind(&self) -> &'static str {
        "memory"
    }

    fn has_pgvector(&self) -> bool {
        false
    }

    async fn is_setup_complete(&self) -> Result<bool, StoreError> {
        let state = self.inner.read().await;
        Ok(!state.admins.is_empty())
    }

    async fn create_initial_admin(
        &self,
        admin: AdminUser,
        initial_ws: Option<Workspace>,
    ) -> Result<(), StoreError> {
        let mut state = self.inner.write().await;
        if !state.admins.is_empty() {
            return Err(StoreError::AlreadyExists("setup already complete".into()));
        }
        state.admins.insert(admin.username.clone(), admin);
        if let Some(ws) = initial_ws {
            state.workspaces.insert(ws.id.clone(), ws);
        }
        Ok(())
    }

    async fn get_admin(&self, username: &str) -> Result<Option<AdminUser>, StoreError> {
        let state = self.inner.read().await;
        Ok(state.admins.get(username).cloned())
    }

    async fn create_web_session(&self, session: WebSession) -> Result<(), StoreError> {
        let mut state = self.inner.write().await;
        let now = Utc::now();
        state.web_sessions.retain(|_, s| s.expires_at > now);
        state
            .web_sessions
            .insert(session.session_hash.clone(), session);
        Ok(())
    }

    async fn get_web_session(&self, session_hash: &str) -> Result<Option<WebSession>, StoreError> {
        let state = self.inner.read().await;
        let now = Utc::now();
        Ok(state
            .web_sessions
            .get(session_hash)
            .filter(|s| s.expires_at > now)
            .cloned())
    }

    async fn delete_web_session(&self, session_hash: &str) -> Result<(), StoreError> {
        let mut state = self.inner.write().await;
        state.web_sessions.remove(session_hash);
        Ok(())
    }

    async fn list_workspaces(
        &self,
        scoped_ws: Option<&str>,
    ) -> Result<Vec<WorkspaceSummary>, StoreError> {
        let state = self.inner.read().await;
        let now = Utc::now();
        let out = state
            .workspaces
            .values()
            .filter(|ws| scoped_ws.is_none_or(|s| s == ws.id))
            .map(|ws| Self::summarize_workspace(&state, ws, now))
            .collect();
        Ok(out)
    }

    async fn get_workspace(&self, ws_id: &str) -> Result<Option<Workspace>, StoreError> {
        let state = self.inner.read().await;
        Ok(state.workspaces.get(ws_id).cloned())
    }

    async fn get_workspace_summary(
        &self,
        ws_id: &str,
    ) -> Result<Option<WorkspaceSummary>, StoreError> {
        let state = self.inner.read().await;
        let now = Utc::now();
        Ok(state
            .workspaces
            .get(ws_id)
            .map(|ws| Self::summarize_workspace(&state, ws, now)))
    }

    async fn create_workspace(&self, ws: Workspace) -> Result<WorkspaceSummary, StoreError> {
        let mut state = self.inner.write().await;
        if state.workspaces.contains_key(&ws.id) {
            return Err(StoreError::AlreadyExists(format!(
                "workspace '{}' already exists",
                ws.id
            )));
        }
        let id = ws.id.clone();
        state.workspaces.insert(id.clone(), ws);
        let now = Utc::now();
        Ok(Self::summarize_workspace(&state, &state.workspaces[&id], now))
    }

    async fn patch_workspace(
        &self,
        ws_id: &str,
        patch: WorkspacePatch,
    ) -> Result<WorkspaceSummary, StoreError> {
        let mut state = self.inner.write().await;
        let ws = state
            .workspaces
            .get_mut(ws_id)
            .ok_or_else(|| StoreError::NotFound(format!("workspace '{ws_id}' not found")))?;
        if let Some(name) = patch.name {
            ws.name = name;
        }
        if let Some(policy) = patch.secret_policy {
            ws.secret_policy = policy;
        }
        if let Some(auto_publish) = patch.auto_publish {
            ws.auto_publish = auto_publish;
        }
        if let Some(patterns) = patch.extra_patterns {
            ws.extra_patterns = patterns;
        }
        if let Some(model) = patch.embed_model {
            ws.embed_model = model;
        }
        ws.updated_at = Utc::now();
        let now = Utc::now();
        Ok(Self::summarize_workspace(
            &state,
            &state.workspaces[ws_id],
            now,
        ))
    }

    async fn list_tokens(&self, ws_id: &str) -> Result<Vec<TokenSummary>, StoreError> {
        let state = self.inner.read().await;
        if !state.workspaces.contains_key(ws_id) {
            return Err(StoreError::NotFound(format!("workspace '{ws_id}' not found")));
        }
        let mut list: Vec<&TokenRecord> = state
            .tokens
            .values()
            .filter(|t| t.workspace_id == ws_id)
            .collect();
        list.sort_by_key(|a| std::cmp::Reverse(a.created_at));
        Ok(list.into_iter().map(TokenRecord::to_summary).collect())
    }

    async fn create_token(&self, token: TokenRecord) -> Result<TokenSummary, StoreError> {
        let mut state = self.inner.write().await;
        if !state.workspaces.contains_key(&token.workspace_id) {
            return Err(StoreError::NotFound(format!(
                "workspace '{}' not found",
                token.workspace_id
            )));
        }
        let summary = token.to_summary();
        state.tokens.insert(token.id.clone(), token);
        Ok(summary)
    }

    async fn find_token_by_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<TokenRecord>, StoreError> {
        let state = self.inner.read().await;
        Ok(state
            .tokens
            .values()
            .find(|t| constant_time_eq(&t.token_hash, token_hash))
            .cloned())
    }

    async fn touch_token_last_used(
        &self,
        token_id: &str,
        now: DateTime<Utc>,
    ) -> Result<(), StoreError> {
        let mut state = self.inner.write().await;
        if let Some(tok) = state.tokens.get_mut(token_id) {
            tok.last_used_at = Some(now);
        }
        Ok(())
    }

    async fn revoke_token(
        &self,
        ws_id: &str,
        token_id: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError> {
        let mut state = self.inner.write().await;
        let Some(tok) = state.tokens.get_mut(token_id) else {
            return Ok(false);
        };
        if tok.workspace_id != ws_id {
            return Ok(false);
        }
        if tok.revoked_at.is_none() {
            tok.revoked_at = Some(now);
        }
        state
            .web_sessions
            .retain(|_, s| s.token_id.as_deref() != Some(token_id));
        Ok(true)
    }

    async fn record_audit(
        &self,
        workspace_id: Option<&str>,
        actor: &str,
        action: &str,
        target_id: Option<&str>,
        detail: Value,
    ) -> Result<(), StoreError> {
        let mut state = self.inner.write().await;
        state.next_audit_id += 1;
        let id = state.next_audit_id;
        state.audit.push(AuditEvent {
            id,
            workspace_id: workspace_id.map(str::to_string),
            actor: actor.to_string(),
            action: action.to_string(),
            target_id: target_id.map(str::to_string),
            detail,
            created_at: Utc::now(),
        });
        Ok(())
    }

    async fn list_audit(
        &self,
        ws_id: &str,
        action: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AuditEvent>, StoreError> {
        let state = self.inner.read().await;
        if !state.workspaces.contains_key(ws_id) {
            return Err(StoreError::NotFound(format!("workspace '{ws_id}' not found")));
        }
        let mut events: Vec<AuditEvent> = state
            .audit
            .iter()
            .rev()
            .filter(|e| e.workspace_id.as_deref() == Some(ws_id))
            .filter(|e| action.is_none_or(|a| e.action == a))
            .take(limit)
            .cloned()
            .collect();
        events.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| b.id.cmp(&a.id)));
        Ok(events)
    }

    async fn system_counts(&self) -> Result<SystemCounts, StoreError> {
        let state = self.inner.read().await;
        let total_notes = state
            .notes
            .values()
            .filter(|n| n.note.status != "archived")
            .count() as u64;
        let embedded_notes = state
            .notes
            .values()
            .filter(|n| n.note.status != "archived" && n.embedding.is_some())
            .count() as u64;
        let total_sessions = state.sessions.len() as u64;
        Ok(SystemCounts {
            total_notes,
            embedded_notes,
            total_sessions,
        })
    }

    async fn list_notes_for_reindex(&self) -> Result<Vec<(NoteRecord, String)>, StoreError> {
        let state = self.inner.read().await;
        let out = state
            .notes
            .values()
            .filter(|n| n.note.status != "archived")
            .map(|n| {
                let model = state
                    .workspaces
                    .get(&n.note.workspace_id)
                    .map(|w| w.embed_model.clone())
                    .unwrap_or_default();
                (n.note.clone(), model)
            })
            .collect();
        Ok(out)
    }

    async fn update_note_embedding(
        &self,
        ws_id: &str,
        note_id: &str,
        embedding: Vec<f32>,
        model: &str,
    ) -> Result<(), StoreError> {
        let mut state = self.inner.write().await;
        if let Some(stored) = state.notes.get_mut(note_id)
            && stored.note.workspace_id == ws_id
        {
            stored.embedding = Some(embedding);
            stored.embedding_model = Some(model.to_string());
        }
        Ok(())
    }

    async fn list_notes(
        &self,
        ws_id: &str,
        filter: NoteFilter,
    ) -> Result<Vec<NoteRecord>, StoreError> {
        let state = self.inner.read().await;
        let q_lower = filter
            .q
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let topic_lower = filter
            .topic
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);

        let mut notes: Vec<NoteRecord> = state
            .notes
            .values()
            .map(|s| &s.note)
            .filter(|n| n.workspace_id == ws_id)
            .filter(|n| match filter.status.as_deref() {
                None => n.status != "archived",
                Some("all") => true,
                Some(s) => n.status == s,
            })
            .filter(|n| {
                topic_lower
                    .as_deref()
                    .is_none_or(|t| n.topics.iter().any(|nt| nt.eq_ignore_ascii_case(t)))
            })
            .filter(|n| filter.since.is_none_or(|since| n.updated_at > since))
            .filter(|n| {
                q_lower.as_deref().is_none_or(|q| {
                    n.title.to_ascii_lowercase().contains(q)
                        || n.description.to_ascii_lowercase().contains(q)
                        || n.body.to_ascii_lowercase().contains(q)
                        || n.tags.iter().any(|t| t.to_ascii_lowercase().contains(q))
                        || n.topics.iter().any(|t| t.to_ascii_lowercase().contains(q))
                })
            })
            .cloned()
            .collect();

        if filter.since.is_some() {
            notes.sort_by(|a, b| a.updated_at.cmp(&b.updated_at).then_with(|| a.id.cmp(&b.id)));
        } else {
            notes.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then_with(|| a.id.cmp(&b.id)));
        }
        let effective_limit = if filter.limit == 0 {
            if filter.since.is_some() { 1000 } else { 200 }
        } else {
            filter.limit.min(1000)
        };
        if notes.len() > effective_limit {
            notes.truncate(effective_limit);
        }
        Ok(notes)
    }

    async fn get_note(
        &self,
        ws_id: &str,
        note_id: &str,
    ) -> Result<Option<NoteRecord>, StoreError> {
        let state = self.inner.read().await;
        Ok(state
            .notes
            .get(note_id)
            .filter(|s| s.note.workspace_id == ws_id)
            .map(|s| s.note.clone()))
    }

    async fn create_or_dedup_note(
        &self,
        input: NewNoteInput,
    ) -> Result<(NoteRecord, bool), StoreError> {
        let mut state = self.inner.write().await;
        if !state.workspaces.contains_key(&input.workspace_id) {
            return Err(StoreError::NotFound(format!(
                "workspace '{}' not found",
                input.workspace_id
            )));
        }

        // Check active notes for exact title or semantic vector duplicate (excluding notes being superseded).
        let norm_title = input.title.trim().to_ascii_lowercase();
        let dedup_id = state
            .notes
            .values()
            .filter(|s| {
                s.note.workspace_id == input.workspace_id
                    && s.note.status == "active"
                    && s.note.kind.eq_ignore_ascii_case(&input.kind)
                    && !input.supersedes.contains(&s.note.id)
            })
            .find(|s| {
                if s.note.title.trim().to_ascii_lowercase() == norm_title {
                    return true;
                }
                if let (Some(new_vec), Some(old_vec)) = (&input.embedding, &s.embedding)
                    && let Some(sim) = cosine_similarity(new_vec, old_vec)
                    && sim >= DEDUP_COSINE_THRESHOLD
                {
                    return true;
                }
                false
            })
            .map(|s| s.note.id.clone());

        if let Some(existing_id) = dedup_id {
            let stored = state.notes.get_mut(&existing_id).expect("dedup id exists");
            stored.note.confirmations += 1;
            stored.note.version += 1;
            stored.note.updated_at = input.now;
            for topic in input.topics {
                if !stored.note.topics.contains(&topic) {
                    stored.note.topics.push(topic);
                }
            }
            for tag in input.tags {
                if !stored.note.tags.contains(&tag) {
                    stored.note.tags.push(tag);
                }
            }
            for project in input.projects {
                if !stored.note.projects.contains(&project) {
                    stored.note.projects.push(project);
                }
            }
            return Ok((stored.note.clone(), true));
        }

        // Mark superseded notes in the same workspace.
        for old_id in &input.supersedes {
            if let Some(old) = state.notes.get_mut(old_id)
                && old.note.workspace_id == input.workspace_id
                && old.note.status != "archived"
            {
                old.note.status = "superseded".to_string();
                old.note.version += 1;
                old.note.updated_at = input.now;
            }
        }

        if state.notes.contains_key(&input.id) {
            return Err(StoreError::AlreadyExists(format!(
                "note '{}' already exists",
                input.id
            )));
        }

        let note = NoteRecord {
            id: input.id.clone(),
            workspace_id: input.workspace_id,
            title: input.title,
            description: input.description,
            body: input.body,
            kind: input.kind,
            topics: input.topics,
            tags: input.tags,
            projects: input.projects,
            status: input.status,
            author: input.author,
            confirmations: 1,
            version: 1,
            supersedes: input.supersedes,
            verified_at: None,
            created_at: input.now,
            updated_at: input.now,
        };
        state.notes.insert(
            note.id.clone(),
            StoredNote {
                note: note.clone(),
                embedding: input.embedding,
                embedding_model: input.embedding_model,
            },
        );
        Ok((note, false))
    }

    async fn update_note(
        &self,
        ws_id: &str,
        note_id: &str,
        patch: NoteUpdateInput,
    ) -> Result<NoteRecord, StoreError> {
        let mut state = self.inner.write().await;
        let stored = state
            .notes
            .get_mut(note_id)
            .filter(|s| s.note.workspace_id == ws_id)
            .ok_or_else(|| StoreError::NotFound(format!("note '{note_id}' not found")))?;

        if let Some(expected) = patch.expected_version
            && stored.note.version != expected
        {
            return Err(StoreError::VersionConflict {
                current_version: stored.note.version,
            });
        }

        if let Some(title) = patch.title {
            stored.note.title = title;
        }
        if let Some(description) = patch.description {
            stored.note.description = description;
        }
        if let Some(body) = patch.body {
            stored.note.body = body;
        }
        if let Some(kind) = patch.kind {
            stored.note.kind = kind;
        }
        if let Some(topics) = patch.topics {
            stored.note.topics = topics;
        }
        if let Some(tags) = patch.tags {
            stored.note.tags = tags;
        }
        if let Some(projects) = patch.projects {
            stored.note.projects = projects;
        }
        if let Some(status) = patch.status {
            stored.note.status = status;
        }
        if patch.embedding.is_some() {
            stored.embedding = patch.embedding;
            stored.embedding_model = patch.embedding_model;
        }
        stored.note.version += 1;
        stored.note.updated_at = patch.now;
        Ok(stored.note.clone())
    }

    async fn verify_note(
        &self,
        ws_id: &str,
        note_id: &str,
        promote_pending: bool,
        now: DateTime<Utc>,
    ) -> Result<NoteRecord, StoreError> {
        let mut state = self.inner.write().await;
        let stored = state
            .notes
            .get_mut(note_id)
            .filter(|s| s.note.workspace_id == ws_id)
            .ok_or_else(|| StoreError::NotFound(format!("note '{note_id}' not found")))?;

        stored.note.verified_at = Some(now);
        if promote_pending && stored.note.status == "pending_review" {
            stored.note.status = "active".to_string();
        }
        stored.note.version += 1;
        stored.note.updated_at = now;
        Ok(stored.note.clone())
    }

    async fn archive_note(
        &self,
        ws_id: &str,
        note_id: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError> {
        let mut state = self.inner.write().await;
        let Some(stored) = state
            .notes
            .get_mut(note_id)
            .filter(|s| s.note.workspace_id == ws_id)
        else {
            return Ok(false);
        };
        stored.note.status = "archived".to_string();
        stored.note.version += 1;
        stored.note.updated_at = now;
        Ok(true)
    }

    async fn search_notes(
        &self,
        ws_id: &str,
        query: SearchQuery,
    ) -> Result<Vec<SearchHit>, StoreError> {
        let state = self.inner.read().await;
        let topic_filter = query
            .topic
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let project_filter = query
            .project
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let candidates: Vec<&StoredNote> = state
            .notes
            .values()
            .filter(|s| s.note.workspace_id == ws_id && s.note.status == "active")
            .filter(|s| {
                topic_filter.is_none_or(|t| {
                    s.note.topics.iter().any(|nt| nt.eq_ignore_ascii_case(t))
                })
            })
            .filter(|s| {
                project_filter.is_none_or(|p| {
                    s.note.projects.iter().any(|np| np.eq_ignore_ascii_case(p))
                })
            })
            .collect();

        let terms = tokenize_query(&query.query);
        let mut lex_pairs: Vec<(String, f64)> = candidates
            .iter()
            .filter_map(|s| {
                let score = lexical_score(&s.note, &query.query, &terms);
                (score > 0.0).then(|| (s.note.id.clone(), score))
            })
            .collect();
        lex_pairs.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        let lex_ids: Vec<String> = lex_pairs.into_iter().map(|(id, _)| id).collect();

        let mut vec_ids = Vec::new();
        if let Some(qvec) = &query.query_embedding {
            let mut vec_pairs: Vec<(String, f32)> = candidates
                .iter()
                .filter_map(|s| {
                    let emb = s.embedding.as_ref()?;
                    let sim = cosine_similarity(qvec, emb)?;
                    (sim > 0.0).then(|| (s.note.id.clone(), sim))
                })
                .collect();
            vec_pairs.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            vec_ids = vec_pairs.into_iter().map(|(id, _)| id).collect();
        }

        let note_refs: Vec<&NoteRecord> = candidates.iter().map(|s| &s.note).collect();
        Ok(fuse_rrf(&note_refs, &lex_ids, &vec_ids, &terms, query.limit))
    }

    async fn list_topics(&self, ws_id: &str) -> Result<Vec<TopicSummary>, StoreError> {
        let state = self.inner.read().await;
        let mut map: BTreeMap<String, TopicSummary> = BTreeMap::new();

        for stored in state.notes.values() {
            let n = &stored.note;
            if n.workspace_id != ws_id || n.status != "active" {
                continue;
            }
            for slug in &n.topics {
                let entry = map.entry(slug.clone()).or_insert_with(|| TopicSummary {
                    slug: slug.clone(),
                    note_count: 0,
                    verified_count: 0,
                    session_count: 0,
                    updated_at: None,
                    latest_updated_at: None,
                });
                entry.note_count += 1;
                if n.verified_at.is_some() {
                    entry.verified_count += 1;
                }
                if entry
                    .latest_updated_at
                    .is_none_or(|prev| n.updated_at > prev)
                {
                    entry.latest_updated_at = Some(n.updated_at);
                    entry.updated_at = Some(n.updated_at);
                }
            }
        }

        for sess in state.sessions.values() {
            if sess.workspace_id != ws_id {
                continue;
            }
            for slug in &sess.topics {
                let entry = map.entry(slug.clone()).or_insert_with(|| TopicSummary {
                    slug: slug.clone(),
                    note_count: 0,
                    verified_count: 0,
                    session_count: 0,
                    updated_at: None,
                    latest_updated_at: None,
                });
                entry.session_count += 1;
                if entry
                    .latest_updated_at
                    .is_none_or(|prev| sess.updated_at > prev)
                {
                    entry.latest_updated_at = Some(sess.updated_at);
                    entry.updated_at = Some(sess.updated_at);
                }
            }
        }

        let mut topics: Vec<TopicSummary> = map.into_values().collect();
        topics.sort_by(|a, b| {
            b.note_count
                .cmp(&a.note_count)
                .then_with(|| a.slug.cmp(&b.slug))
        });
        Ok(topics)
    }

    async fn topic_brief(&self, ws_id: &str, slug: &str) -> Result<TopicBrief, StoreError> {
        let state = self.inner.read().await;
        let notes: Vec<NoteRecord> = state
            .notes
            .values()
            .map(|s| &s.note)
            .filter(|n| {
                n.workspace_id == ws_id
                    && n.status == "active"
                    && n.topics.iter().any(|t| t.eq_ignore_ascii_case(slug))
            })
            .cloned()
            .collect();
        Ok(build_topic_brief(slug, notes))
    }

    async fn list_sessions(
        &self,
        ws_id: &str,
        topic: Option<&str>,
    ) -> Result<Vec<SharedSessionSummary>, StoreError> {
        let state = self.inner.read().await;
        let now = Utc::now();
        let topic_filter = topic.map(str::trim).filter(|s| !s.is_empty());

        let mut list: Vec<&StoredSharedSession> = state
            .sessions
            .values()
            .filter(|s| s.workspace_id == ws_id)
            .filter(|s| {
                topic_filter.is_none_or(|t| s.topics.iter().any(|st| st.eq_ignore_ascii_case(t)))
            })
            .collect();
        list.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
        Ok(list.into_iter().map(|s| s.to_summary(now)).collect())
    }

    async fn get_session(
        &self,
        ws_id: &str,
        session_id: &str,
    ) -> Result<Option<SharedSessionRecord>, StoreError> {
        let state = self.inner.read().await;
        let now = Utc::now();
        Ok(state
            .sessions
            .get(session_id)
            .filter(|s| s.workspace_id == ws_id)
            .map(|s| s.to_record(now)))
    }

    async fn create_session(
        &self,
        session: StoredSharedSession,
    ) -> Result<SharedSessionRecord, StoreError> {
        if session.crew.is_some() && session.access_mode != "ro" {
            return Err(StoreError::Forbidden("crew snapshots are read-only".into()));
        }
        let mut state = self.inner.write().await;
        if !state.workspaces.contains_key(&session.workspace_id) {
            return Err(StoreError::NotFound(format!(
                "workspace '{}' not found",
                session.workspace_id
            )));
        }
        if state.sessions.contains_key(&session.id) {
            return Err(StoreError::AlreadyExists(format!(
                "session '{}' already exists",
                session.id
            )));
        }
        let now = Utc::now();
        let rec = session.to_record(now);
        state.sessions.insert(session.id.clone(), session);
        Ok(rec)
    }

    async fn acquire_session_lock(
        &self,
        ws_id: &str,
        session_id: &str,
        actor: &str,
        provided_lock_token: Option<&str>,
        new_lock_token: &str,
        ttl_secs: u64,
    ) -> Result<LockGrant, StoreError> {
        let mut state = self.inner.write().await;
        let sess = state
            .sessions
            .get_mut(session_id)
            .filter(|s| s.workspace_id == ws_id)
            .ok_or_else(|| StoreError::NotFound(format!("session '{session_id}' not found")))?;

        if sess.access_mode != "rw" {
            return Err(StoreError::Forbidden("session is read-only".into()));
        }

        let now = Utc::now();
        let expires_at = now + Duration::seconds(ttl_secs as i64);

        let is_actively_locked = matches!(
            (&sess.locked_by, sess.lock_expires_at),
            (Some(_), Some(exp)) if exp > now
        );

        if is_actively_locked {
            let holder = sess.locked_by.as_deref().unwrap_or("");
            let current_token = sess.lock_token.as_deref().unwrap_or("");
            let is_same_holder_with_valid_token = holder == actor
                && provided_lock_token.is_some_and(|tok| constant_time_eq(tok, current_token));

            if is_same_holder_with_valid_token {
                sess.lock_expires_at = Some(expires_at);
                return Ok(LockGrant {
                    lock_token: current_token.to_string(),
                    locked_by: actor.to_string(),
                    lock_expires_at: expires_at,
                    version: sess.version,
                });
            }

            return Err(StoreError::SessionLocked {
                locked_by: holder.to_string(),
                lock_expires_at: sess.lock_expires_at.unwrap_or(now),
            });
        }

        sess.locked_by = Some(actor.to_string());
        sess.lock_token = Some(new_lock_token.to_string());
        sess.lock_expires_at = Some(expires_at);

        Ok(LockGrant {
            lock_token: new_lock_token.to_string(),
            locked_by: actor.to_string(),
            lock_expires_at: expires_at,
            version: sess.version,
        })
    }

    async fn unlock_session(
        &self,
        ws_id: &str,
        session_id: &str,
        actor: &str,
        lock_token: Option<&str>,
        force: bool,
    ) -> Result<(), StoreError> {
        let mut state = self.inner.write().await;
        let sess = state
            .sessions
            .get_mut(session_id)
            .filter(|s| s.workspace_id == ws_id)
            .ok_or_else(|| StoreError::NotFound(format!("session '{session_id}' not found")))?;

        let now = Utc::now();
        if force {
            sess.locked_by = None;
            sess.lock_token = None;
            sess.lock_expires_at = None;
            return Ok(());
        }

        let is_actively_locked = matches!(
            (&sess.locked_by, sess.lock_expires_at),
            (Some(_), Some(exp)) if exp > now
        );
        if !is_actively_locked {
            sess.locked_by = None;
            sess.lock_token = None;
            sess.lock_expires_at = None;
            return Ok(());
        }

        let holder = sess.locked_by.as_deref().unwrap_or("");
        let current_token = sess.lock_token.as_deref().unwrap_or("");
        let valid = holder == actor
            && lock_token.is_some_and(|tok| constant_time_eq(tok, current_token));
        if !valid {
            return Err(StoreError::Forbidden("invalid or mismatched lock_token".into()));
        }

        sess.locked_by = None;
        sess.lock_token = None;
        sess.lock_expires_at = None;
        Ok(())
    }

    async fn update_session(
        &self,
        ws_id: &str,
        session_id: &str,
        actor: &str,
        update: SessionUpdateInput,
    ) -> Result<SharedSessionRecord, StoreError> {
        let mut state = self.inner.write().await;
        let sess = state
            .sessions
            .get_mut(session_id)
            .filter(|s| s.workspace_id == ws_id)
            .ok_or_else(|| StoreError::NotFound(format!("session '{session_id}' not found")))?;

        if sess.crew.is_some() != update.crew.is_some() {
            return Err(StoreError::Forbidden("session snapshot kind cannot be changed".into()));
        }
        let now = update.now;
        if sess.access_mode == "ro" {
            let allowed = update.caller_role.is_admin()
                || (update.caller_role == Role::Rw && sess.shared_by == actor);
            if !allowed {
                return Err(StoreError::Forbidden(
                    "only the session owner or an admin can update a read-only session".into(),
                ));
            }
            if let Some(expected) = update.expected_version
                && sess.version != expected
            {
                return Err(StoreError::VersionConflict {
                    current_version: sess.version,
                });
            }
        } else if sess.access_mode == "rw" {
            if !update.caller_role.can_write() {
                return Err(StoreError::Forbidden(
                    "write role (rw or admin) required".into(),
                ));
            }
            let active_holder = match (&sess.locked_by, sess.lock_expires_at) {
                (Some(holder), Some(exp)) if exp > now => Some((holder.as_str(), exp)),
                _ => None,
            };

            let Some((holder, exp)) = active_holder else {
                return Err(StoreError::Forbidden(
                    "active session lock required before editing".into(),
                ));
            };

            if holder != actor {
                return Err(StoreError::SessionLocked {
                    locked_by: holder.to_string(),
                    lock_expires_at: exp,
                });
            }

            let token_matches = matches!(
                (update.lock_token.as_deref(), sess.lock_token.as_deref()),
                (Some(provided), Some(stored))
                    if !stored.is_empty() && constant_time_eq(provided, stored)
            );
            if !token_matches {
                return Err(StoreError::Forbidden("invalid lock_token".into()));
            }

            let Some(expected) = update.expected_version else {
                return Err(StoreError::VersionConflict {
                    current_version: sess.version,
                });
            };
            if sess.version != expected {
                return Err(StoreError::VersionConflict {
                    current_version: sess.version,
                });
            }
        } else {
            return Err(StoreError::Forbidden("session is read-only".into()));
        }

        if let Some(title) = update.title {
            sess.title = title;
        }
        if let Some(summary) = update.summary {
            sess.summary = summary;
        }
        if let Some(topics) = update.topics {
            sess.topics = topics;
        }
        if let Some(crew) = update.crew {
            sess.crew = Some(crew);
        }
        if let Some(turns) = update.turns {
            sess.turns = turns;
        }
        if let Some(tools_included) = update.tools_included {
            sess.tools_included = tools_included;
        }
        sess.version += 1;
        sess.updated_at = now;

        Ok(sess.to_record(now))
    }

    async fn get_workspace_assets(&self, ws_id: &str) -> Result<WorkspaceAssetsBundle, StoreError> {
        let state = self.inner.read().await;
        if !state.workspaces.contains_key(ws_id) {
            return Err(StoreError::NotFound(format!("workspace '{ws_id}' not found")));
        }
        let instructions = state
            .workspace_instructions
            .get(ws_id)
            .cloned()
            .unwrap_or_else(|| default_workspace_instructions(ws_id));
        let mut skills: Vec<WorkspaceSkill> = state
            .workspace_skills
            .values()
            .filter(|s| s.workspace_id == ws_id)
            .cloned()
            .collect();
        skills.sort_by(|a, b| a.name.cmp(&b.name));
        let etag = compute_assets_etag(&instructions, &skills);
        Ok(WorkspaceAssetsBundle {
            instructions,
            skills,
            etag,
        })
    }

    async fn upsert_workspace_instructions(
        &self,
        ws_id: &str,
        content: String,
        actor: &str,
    ) -> Result<WorkspaceInstructions, StoreError> {
        let mut state = self.inner.write().await;
        if !state.workspaces.contains_key(ws_id) {
            return Err(StoreError::NotFound(format!("workspace '{ws_id}' not found")));
        }
        let now = Utc::now();
        let entry = state
            .workspace_instructions
            .entry(ws_id.to_string())
            .and_modify(|inst| {
                inst.content = content.clone();
                inst.version += 1;
                inst.updated_by = actor.to_string();
                inst.updated_at = now;
            })
            .or_insert_with(|| WorkspaceInstructions {
                workspace_id: ws_id.to_string(),
                content,
                version: 1,
                updated_by: actor.to_string(),
                updated_at: now,
            });
        Ok(entry.clone())
    }

    async fn upsert_workspace_skill(
        &self,
        ws_id: &str,
        name: String,
        description: String,
        files: BTreeMap<String, String>,
        actor: &str,
    ) -> Result<WorkspaceSkill, StoreError> {
        let mut state = self.inner.write().await;
        if !state.workspaces.contains_key(ws_id) {
            return Err(StoreError::NotFound(format!("workspace '{ws_id}' not found")));
        }
        let now = Utc::now();
        let key = (ws_id.to_string(), name.clone());
        let entry = state
            .workspace_skills
            .entry(key)
            .and_modify(|skill| {
                skill.description = description.clone();
                skill.files = files.clone();
                skill.version += 1;
                skill.updated_by = actor.to_string();
                skill.updated_at = now;
            })
            .or_insert_with(|| WorkspaceSkill {
                workspace_id: ws_id.to_string(),
                name,
                description,
                files,
                version: 1,
                updated_by: actor.to_string(),
                created_at: now,
                updated_at: now,
            });
        Ok(entry.clone())
    }

    async fn delete_workspace_skill(&self, ws_id: &str, name: &str) -> Result<bool, StoreError> {
        let mut state = self.inner.write().await;
        Ok(state
            .workspace_skills
            .remove(&(ws_id.to_string(), name.to_string()))
            .is_some())
    }
}
