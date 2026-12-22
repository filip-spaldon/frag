//! PostgreSQL 19 + `pgvector` implementation of [`HubStore`].

use crate::auth::constant_time_eq;
use crate::embed::cosine_similarity;
use crate::model::{
    AdminUser, AuditEvent, LockGrant, NoteRecord, Role, SearchHit, SessionDeleteResult,
    SessionSearchHit, SessionTurn, SessionUpsertResult, SharedSessionRecord, SharedSessionSummary,
    StoredSharedSession, SystemCounts, TokenRecord, TokenSummary, TopicBrief, TopicSummary,
    WebSession, Workspace, WorkspaceAssetsBundle, WorkspaceInstructions, WorkspaceSkill,
    WorkspaceSummary, chunk_turn_text, compute_assets_etag, default_workspace_instructions,
};
use crate::store::{
    BriefNotes, BriefSessionRow, DEDUP_COSINE_THRESHOLD, DeleteSessionBySourceInput, HubStore,
    NewNoteInput, NoteFilter, NoteUpdateInput, RRF_K, SearchQuery, SessionSearchQuery,
    SessionUpdateInput, StoreError, UpsertSessionBySourceInput, WorkspacePatch, build_excerpt,
    build_topic_brief, fuse_rrf, lexical_score, normalize_search_text, tokenize_query,
    tokenize_search_text,
};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use deadpool_postgres::{Manager, ManagerConfig, Pool, RecyclingMethod, Runtime};
use frag_privacy::CustomRule;
use rustls::{ClientConfig, RootCertStore};
use rustls_pki_types::ServerName;
use serde_json::Value;
use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_postgres::config::{SslMode, SslNegotiation};
use tokio_postgres::error::SqlState;
use tokio_postgres::tls::{ChannelBinding, MakeTlsConnect, TlsConnect, TlsStream};
use tokio_postgres::{Config as PgConfig, NoTls, Row};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream as RustlsClientStream;

const MIGRATION_001: &str = include_str!("../migrations/001_init.sql");
const MIGRATION_002: &str = include_str!("../migrations/002_workspace_assets.sql");
const MIGRATION_003: &str = include_str!("../migrations/003_crew_snapshots.sql");
const MIGRATION_004: &str = include_str!("../migrations/004_team_sessions.sql");
const PGVECTOR_DIM: usize = 1024;
const POOL_MAX_SIZE: usize = 16;

#[derive(Clone)]
struct MakeRustlsConnect {
    config: Arc<ClientConfig>,
}

impl MakeRustlsConnect {
    fn new(direct_alpn: bool) -> Result<Self> {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let mut config = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        if direct_alpn {
            config.alpn_protocols = vec![b"postgresql".to_vec()];
        }
        Ok(Self {
            config: Arc::new(config),
        })
    }
}

struct RustlsConnect {
    hostname: ServerName<'static>,
    connector: TlsConnector,
}

struct RustlsConnectFuture<S>(tokio_rustls::Connect<S>);

impl<S> Future for RustlsConnectFuture<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    type Output = io::Result<PgRustlsStream<S>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0).poll(cx).map_ok(PgRustlsStream)
    }
}

struct PgRustlsStream<S>(RustlsClientStream<S>);

impl<S> AsyncRead for PgRustlsStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl<S> AsyncWrite for PgRustlsStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

impl<S> TlsStream for PgRustlsStream<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    fn channel_binding(&self) -> ChannelBinding {
        ChannelBinding::none()
    }
}

impl<S> MakeTlsConnect<S> for MakeRustlsConnect
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = PgRustlsStream<S>;
    type TlsConnect = RustlsConnect;
    type Error = rustls_pki_types::InvalidDnsNameError;

    fn make_tls_connect(
        &mut self,
        hostname: &str,
    ) -> std::result::Result<Self::TlsConnect, Self::Error> {
        let server_name = ServerName::try_from(hostname.to_owned())?;
        Ok(RustlsConnect {
            hostname: server_name,
            connector: TlsConnector::from(Arc::clone(&self.config)),
        })
    }
}

impl<S> TlsConnect<S> for RustlsConnect
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    type Stream = PgRustlsStream<S>;
    type Error = io::Error;
    type Future = RustlsConnectFuture<S>;

    fn connect(self, stream: S) -> Self::Future {
        RustlsConnectFuture(self.connector.connect(self.hostname, stream))
    }
}

/// PostgreSQL-backed [`HubStore`] with automatic schema migration and optional `pgvector` HNSW search.
pub struct PgStore {
    pool: Pool,
    pgvector: bool,
}

impl PgStore {
    /// Connects to PostgreSQL, executes SQL migrations idempotently, and probes `pgvector`.
    pub async fn connect(database_url: &str) -> Result<Self> {
        let pg_cfg: PgConfig = database_url
            .parse()
            .context("parsing PostgreSQL connection URL")?;
        let mgr_cfg = ManagerConfig {
            recycling_method: RecyclingMethod::Fast,
        };
        let mgr = if pg_cfg.get_ssl_mode() == SslMode::Disable {
            Manager::from_config(pg_cfg, NoTls, mgr_cfg)
        } else {
            let tls = MakeRustlsConnect::new(pg_cfg.get_ssl_negotiation() == SslNegotiation::Direct)
                .context("initializing PostgreSQL TLS configuration")?;
            Manager::from_config(pg_cfg, tls, mgr_cfg)
        };
        let pool = Pool::builder(mgr)
            .max_size(POOL_MAX_SIZE)
            .runtime(Runtime::Tokio1)
            .build()
            .context("building PostgreSQL connection pool")?;

        let client = pool
            .get()
            .await
            .context("connecting to PostgreSQL for initial migration")?;
        client
            .batch_execute(MIGRATION_001)
            .await
            .context("running 001_init.sql migration")?;
        client
            .batch_execute(MIGRATION_002)
            .await
            .context("running 002_workspace_assets.sql migration")?;
        client
            .batch_execute(MIGRATION_003)
            .await
            .context("running 003_crew_snapshots.sql migration")?;
        client
            .batch_execute(MIGRATION_004)
            .await
            .context("running 004_team_sessions.sql migration")?;

        let row = client
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'vector')
                    AND EXISTS (
                        SELECT 1 FROM information_schema.columns
                        WHERE table_name = 'notes' AND column_name = 'embedding'
                    )",
                &[],
            )
            .await
            .context("probing pgvector availability")?;
        let pgvector: bool = row.get(0);

        Ok(Self { pool, pgvector })
    }

    async fn client(&self) -> Result<deadpool_postgres::Object, StoreError> {
        self.pool
            .get()
            .await
            .map_err(|e| StoreError::Internal(anyhow!("postgres pool error: {e}")))
    }

    fn map_pg_err(err: tokio_postgres::Error) -> StoreError {
        if let Some(db_err) = err.as_db_error() {
            if *db_err.code() == SqlState::UNIQUE_VIOLATION {
                tracing::warn!(
                    code = %db_err.code().code(),
                    constraint = ?db_err.constraint(),
                    "postgres unique violation: {}",
                    db_err.message()
                );
                return StoreError::AlreadyExists("database conflict".into());
            }
            if *db_err.code() == SqlState::FOREIGN_KEY_VIOLATION {
                tracing::warn!(
                    code = %db_err.code().code(),
                    constraint = ?db_err.constraint(),
                    "postgres foreign key violation: {}",
                    db_err.message()
                );
                return StoreError::NotFound("referenced resource not found".into());
            }
            tracing::warn!(
                code = %db_err.code().code(),
                "postgres database error: {}",
                db_err.message()
            );
            return StoreError::Internal(anyhow!("database error"));
        }
        tracing::warn!("postgres driver error: {err}");
        StoreError::Internal(anyhow!("database error"))
    }

    fn format_vector_literal(&self, vec: Option<&[f32]>) -> Option<String> {
        if !self.pgvector {
            return None;
        }
        let v = vec?;
        if v.len() != PGVECTOR_DIM {
            return None;
        }
        let mut s = String::with_capacity(v.len() * 10 + 2);
        s.push('[');
        for (i, val) in v.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            use std::fmt::Write;
            let _ = write!(s, "{val}");
        }
        s.push(']');
        Some(s)
    }

    fn row_to_workspace(row: &Row) -> Result<Workspace, StoreError> {
        let extra_val: Value = row.get("extra_patterns");
        let extra_patterns: Vec<CustomRule> = serde_json::from_value(extra_val)
            .map_err(|e| StoreError::Internal(anyhow!("decoding extra_patterns: {e}")))?;
        Ok(Workspace {
            id: row.get("id"),
            name: row.get("name"),
            secret_policy: row.get("secret_policy"),
            auto_publish: row.get("auto_publish"),
            extra_patterns,
            embed_model: row.get("embed_model"),
            created_at: row.get("created_at"),
            updated_at: row.get("updated_at"),
        })
    }

    fn row_to_workspace_summary(row: &Row) -> Result<WorkspaceSummary, StoreError> {
        let extra_val: Value = row.get("extra_patterns");
        let extra_patterns: Vec<CustomRule> = serde_json::from_value(extra_val)
            .map_err(|e| StoreError::Internal(anyhow!("decoding extra_patterns: {e}")))?;
        let note_count: i64 = row.get("note_count");
        let topic_count: i64 = row.get("topic_count");
        let token_count: i64 = row.get("token_count");
        let blocked_30d: i64 = row.get("blocked_30d");

        Ok(WorkspaceSummary {
            id: row.get("id"),
            name: row.get("name"),
            secret_policy: row.get("secret_policy"),
            auto_publish: row.get("auto_publish"),
            extra_patterns,
            embed_model: row.get("embed_model"),
            note_count: note_count.max(0) as u64,
            topic_count: topic_count.max(0) as u64,
            token_count: token_count.max(0) as u64,
            blocked_30d: blocked_30d.max(0) as u64,
            created_at: row.get("created_at"),
            updated_at: row.get("updated_at"),
        })
    }

    fn row_to_token(row: &Row) -> Result<TokenRecord, StoreError> {
        let role_str: String = row.get("role");
        let role = Role::parse(&role_str)
            .ok_or_else(|| StoreError::Internal(anyhow!("invalid stored role: {role_str}")))?;
        Ok(TokenRecord {
            id: row.get("id"),
            workspace_id: row.get("workspace_id"),
            actor: row.get("actor"),
            role,
            prefix: row.get("prefix"),
            token_hash: row.get("token_hash"),
            expires_at: row.get("expires_at"),
            revoked_at: row.get("revoked_at"),
            last_used_at: row.get("last_used_at"),
            created_at: row.get("created_at"),
        })
    }

    fn row_to_note(row: &Row) -> NoteRecord {
        NoteRecord {
            id: row.get("id"),
            workspace_id: row.get("workspace_id"),
            title: row.get("title"),
            description: row.get("description"),
            body: row.get("body"),
            kind: row.get("kind"),
            topics: row.get("topics"),
            tags: row.get("tags"),
            projects: row.get("projects"),
            status: row.get("status"),
            author: row.get("author"),
            confirmations: row.get("confirmations"),
            version: row.get("version"),
            supersedes: row.get("supersedes"),
            verified_at: row.get("verified_at"),
            created_at: row.get("created_at"),
            updated_at: row.get("updated_at"),
        }
    }

    fn row_to_session(row: &Row) -> Result<StoredSharedSession, StoreError> {
        let turns_val: Value = row.get("turns");
        let turns: Vec<SessionTurn> = serde_json::from_value(turns_val)
            .map_err(|e| StoreError::Internal(anyhow!("decoding session turns: {e}")))?;
        Ok(StoredSharedSession {
            id: row.get("id"),
            workspace_id: row.get("workspace_id"),
            source_id: row.get("source_id"),
            title: row.get("title"),
            summary: row.get("summary"),
            agent: row.get("agent"),
            projects: row.get("projects"),
            topics: row.get("topics"),
            shared_by: row.get("shared_by"),
            access_mode: row.get("access_mode"),
            locked_by: row.get("locked_by"),
            lock_token: row.get("lock_token"),
            lock_expires_at: row.get("lock_expires_at"),
            version: row.get("version"),
            rev: row.get("rev"),
            turns,
            crew: row.get("crew"),
            tools_included: row.get("tools_included"),
            created_at: row.get("created_at"),
            updated_at: row.get("updated_at"),
        })
    }

    fn session_source_lock_key(actor: &str, source_id: &str) -> String {
        format!("{}:{}:{}", actor.len(), actor, source_id)
    }

    async fn replace_session_chunks_tx(
        tx: &tokio_postgres::Transaction<'_>,
        session_id: &str,
        from_turn: usize,
        turns: &[SessionTurn],
    ) -> Result<(), StoreError> {
        let from_turn_i32 = i32::try_from(from_turn)
            .map_err(|_| StoreError::Internal(anyhow!("from_turn overflow")))?;
        tx.execute(
            "DELETE FROM session_chunks WHERE session_id = $1 AND (turn >= $2 OR ord >= $2)",
            &[&session_id, &from_turn_i32],
        )
        .await
        .map_err(Self::map_pg_err)?;

        for (idx, turn) in turns.iter().enumerate().skip(from_turn) {
            let ord = i32::try_from(idx)
                .map_err(|_| StoreError::Internal(anyhow!("turn index overflow")))?;
            let chunk = chunk_turn_text(&turn.text);
            let normalized = normalize_search_text(&chunk);
            tx.execute(
                "INSERT INTO session_chunks (session_id, ord, turn, text, tsv)
                 VALUES ($1, $2, $3, $4, to_tsvector('simple', $5))",
                &[&session_id, &ord, &ord, &chunk, &normalized],
            )
            .await
            .map_err(Self::map_pg_err)?;
        }
        Ok(())
    }

    fn row_to_workspace_instructions(row: &Row) -> WorkspaceInstructions {
        WorkspaceInstructions {
            workspace_id: row.get("workspace_id"),
            content: row.get("content"),
            version: row.get("version"),
            updated_by: row.get("updated_by"),
            updated_at: row.get("updated_at"),
        }
    }

    fn row_to_workspace_skill(row: &Row) -> Result<WorkspaceSkill, StoreError> {
        let files_val: Value = row.get("files");
        let files: BTreeMap<String, String> = serde_json::from_value(files_val)
            .map_err(|e| StoreError::Internal(anyhow!("decoding workspace skill files: {e}")))?;
        Ok(WorkspaceSkill {
            workspace_id: row.get("workspace_id"),
            name: row.get("name"),
            description: row.get("description"),
            files,
            version: row.get("version"),
            updated_by: row.get("updated_by"),
            created_at: row.get("created_at"),
            updated_at: row.get("updated_at"),
        })
    }

    const WORKSPACE_SUMMARY_SQL: &'static str = "
        SELECT
            w.id,
            w.name,
            w.secret_policy,
            w.auto_publish,
            w.extra_patterns,
            w.embed_model,
            w.created_at,
            w.updated_at,
            (SELECT COUNT(*) FROM notes n WHERE n.workspace_id = w.id AND n.status != 'archived') AS note_count,
            (SELECT COUNT(DISTINCT t) FROM notes n, unnest(n.topics) AS t
                WHERE n.workspace_id = w.id AND n.status != 'archived') AS topic_count,
            (SELECT COUNT(*) FROM tokens tk
                WHERE tk.workspace_id = w.id
                  AND tk.revoked_at IS NULL
                  AND (tk.expires_at IS NULL OR tk.expires_at > now())) AS token_count,
            (SELECT COUNT(*) FROM audit_events ae
                WHERE ae.workspace_id = w.id
                  AND ae.action = 'secret_rejected'
                  AND ae.created_at >= now() - INTERVAL '30 days') AS blocked_30d
        FROM workspaces w
    ";
}

#[async_trait]
impl HubStore for PgStore {
    fn db_kind(&self) -> &'static str {
        "postgres"
    }

    fn has_pgvector(&self) -> bool {
        self.pgvector
    }

    async fn is_setup_complete(&self) -> Result<bool, StoreError> {
        let client = self.client().await?;
        let row = client
            .query_one("SELECT EXISTS (SELECT 1 FROM admin_users)", &[])
            .await
            .map_err(Self::map_pg_err)?;
        Ok(row.get(0))
    }

    async fn create_initial_admin(
        &self,
        admin: AdminUser,
        initial_ws: Option<Workspace>,
    ) -> Result<(), StoreError> {
        let mut client = self.client().await?;
        let tx = client.transaction().await.map_err(Self::map_pg_err)?;
        tx.execute("LOCK TABLE admin_users IN EXCLUSIVE MODE", &[])
            .await
            .map_err(Self::map_pg_err)?;

        let exists: bool = tx
            .query_one("SELECT EXISTS (SELECT 1 FROM admin_users)", &[])
            .await
            .map_err(Self::map_pg_err)?
            .get(0);
        if exists {
            return Err(StoreError::AlreadyExists("setup already complete".into()));
        }

        tx.execute(
            "INSERT INTO admin_users (username, password_hash, created_at) VALUES ($1, $2, $3)",
            &[&admin.username, &admin.password_hash, &admin.created_at],
        )
        .await
        .map_err(Self::map_pg_err)?;

        if let Some(ws) = initial_ws {
            let extra = serde_json::to_value(&ws.extra_patterns)
                .map_err(|e| StoreError::Internal(anyhow!("encoding extra_patterns: {e}")))?;
            tx.execute(
                "INSERT INTO workspaces (id, name, secret_policy, auto_publish, extra_patterns, embed_model, created_at, updated_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
                &[
                    &ws.id,
                    &ws.name,
                    &ws.secret_policy,
                    &ws.auto_publish,
                    &extra,
                    &ws.embed_model,
                    &ws.created_at,
                    &ws.updated_at,
                ],
            )
            .await
            .map_err(Self::map_pg_err)?;
        }

        tx.commit().await.map_err(Self::map_pg_err)?;
        Ok(())
    }

    async fn get_admin(&self, username: &str) -> Result<Option<AdminUser>, StoreError> {
        let client = self.client().await?;
        let row = client
            .query_opt(
                "SELECT username, password_hash, created_at FROM admin_users WHERE username = $1",
                &[&username],
            )
            .await
            .map_err(Self::map_pg_err)?;
        Ok(row.map(|r| AdminUser {
            username: r.get("username"),
            password_hash: r.get("password_hash"),
            created_at: r.get("created_at"),
        }))
    }

    async fn create_web_session(&self, session: WebSession) -> Result<(), StoreError> {
        let client = self.client().await?;
        let role = session.role.as_str();
        let _ = client
            .execute("DELETE FROM web_sessions WHERE expires_at <= now()", &[])
            .await;
        client
            .execute(
                "INSERT INTO web_sessions (session_hash, username, role, workspace_id, token_id, expires_at, created_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
                &[
                    &session.session_hash,
                    &session.username,
                    &role,
                    &session.workspace_id,
                    &session.token_id,
                    &session.expires_at,
                    &session.created_at,
                ],
            )
            .await
            .map_err(Self::map_pg_err)?;
        Ok(())
    }

    async fn get_web_session(&self, session_hash: &str) -> Result<Option<WebSession>, StoreError> {
        let client = self.client().await?;
        let row = client
            .query_opt(
                "SELECT session_hash, username, role, workspace_id, token_id, expires_at, created_at
                 FROM web_sessions
                 WHERE session_hash = $1 AND expires_at > now()",
                &[&session_hash],
            )
            .await
            .map_err(Self::map_pg_err)?;
        let Some(r) = row else {
            return Ok(None);
        };
        let role_str: String = r.get("role");
        let role = Role::parse(&role_str)
            .ok_or_else(|| StoreError::Internal(anyhow!("invalid session role: {role_str}")))?;
        Ok(Some(WebSession {
            session_hash: r.get("session_hash"),
            username: r.get("username"),
            role,
            workspace_id: r.get("workspace_id"),
            token_id: r.get("token_id"),
            expires_at: r.get("expires_at"),
            created_at: r.get("created_at"),
        }))
    }

    async fn delete_web_session(&self, session_hash: &str) -> Result<(), StoreError> {
        let client = self.client().await?;
        client
            .execute(
                "DELETE FROM web_sessions WHERE session_hash = $1",
                &[&session_hash],
            )
            .await
            .map_err(Self::map_pg_err)?;
        Ok(())
    }

    async fn list_workspaces(
        &self,
        scoped_ws: Option<&str>,
    ) -> Result<Vec<WorkspaceSummary>, StoreError> {
        let client = self.client().await?;
        let rows = if let Some(ws) = scoped_ws {
            let sql = format!("{} WHERE w.id = $1 ORDER BY w.id ASC", Self::WORKSPACE_SUMMARY_SQL);
            client
                .query(&sql, &[&ws])
                .await
                .map_err(Self::map_pg_err)?
        } else {
            let sql = format!("{} ORDER BY w.id ASC", Self::WORKSPACE_SUMMARY_SQL);
            client.query(&sql, &[]).await.map_err(Self::map_pg_err)?
        };
        rows.iter().map(Self::row_to_workspace_summary).collect()
    }

    async fn get_workspace(&self, ws_id: &str) -> Result<Option<Workspace>, StoreError> {
        let client = self.client().await?;
        let row = client
            .query_opt(
                "SELECT id, name, secret_policy, auto_publish, extra_patterns, embed_model, created_at, updated_at
                 FROM workspaces WHERE id = $1",
                &[&ws_id],
            )
            .await
            .map_err(Self::map_pg_err)?;
        row.as_ref().map(Self::row_to_workspace).transpose()
    }

    async fn get_workspace_summary(
        &self,
        ws_id: &str,
    ) -> Result<Option<WorkspaceSummary>, StoreError> {
        let client = self.client().await?;
        let sql = format!("{} WHERE w.id = $1", Self::WORKSPACE_SUMMARY_SQL);
        let row = client
            .query_opt(&sql, &[&ws_id])
            .await
            .map_err(Self::map_pg_err)?;
        row.as_ref().map(Self::row_to_workspace_summary).transpose()
    }

    async fn create_workspace(&self, ws: Workspace) -> Result<WorkspaceSummary, StoreError> {
        let client = self.client().await?;
        let extra = serde_json::to_value(&ws.extra_patterns)
            .map_err(|e| StoreError::Internal(anyhow!("encoding extra_patterns: {e}")))?;
        client
            .execute(
                "INSERT INTO workspaces (id, name, secret_policy, auto_publish, extra_patterns, embed_model, created_at, updated_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
                &[
                    &ws.id,
                    &ws.name,
                    &ws.secret_policy,
                    &ws.auto_publish,
                    &extra,
                    &ws.embed_model,
                    &ws.created_at,
                    &ws.updated_at,
                ],
            )
            .await
            .map_err(Self::map_pg_err)?;
        self.get_workspace_summary(&ws.id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("workspace '{}' not found", ws.id)))
    }

    async fn patch_workspace(
        &self,
        ws_id: &str,
        patch: WorkspacePatch,
    ) -> Result<WorkspaceSummary, StoreError> {
        let client = self.client().await?;
        let extra = patch
            .extra_patterns
            .map(|p| {
                serde_json::to_value(p)
                    .map_err(|e| StoreError::Internal(anyhow!("encoding extra_patterns: {e}")))
            })
            .transpose()?;
        let now = Utc::now();
        let affected = client
            .execute(
                "UPDATE workspaces
                 SET name = COALESCE($1, name),
                     secret_policy = COALESCE($2, secret_policy),
                     auto_publish = COALESCE($3, auto_publish),
                     extra_patterns = COALESCE($4, extra_patterns),
                     embed_model = COALESCE($5, embed_model),
                     updated_at = $6
                 WHERE id = $7",
                &[
                    &patch.name,
                    &patch.secret_policy,
                    &patch.auto_publish,
                    &extra,
                    &patch.embed_model,
                    &now,
                    &ws_id,
                ],
            )
            .await
            .map_err(Self::map_pg_err)?;
        if affected == 0 {
            return Err(StoreError::NotFound(format!("workspace '{ws_id}' not found")));
        }
        self.get_workspace_summary(ws_id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("workspace '{ws_id}' not found")))
    }

    async fn list_tokens(&self, ws_id: &str) -> Result<Vec<TokenSummary>, StoreError> {
        if self.get_workspace(ws_id).await?.is_none() {
            return Err(StoreError::NotFound(format!("workspace '{ws_id}' not found")));
        }
        let client = self.client().await?;
        let rows = client
            .query(
                "SELECT id, workspace_id, actor, role, prefix, token_hash, expires_at, revoked_at, last_used_at, created_at
                 FROM tokens WHERE workspace_id = $1 ORDER BY created_at DESC",
                &[&ws_id],
            )
            .await
            .map_err(Self::map_pg_err)?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(Self::row_to_token(row)?.to_summary());
        }
        Ok(out)
    }

    async fn create_token(&self, token: TokenRecord) -> Result<TokenSummary, StoreError> {
        let client = self.client().await?;
        let role = token.role.as_str();
        let summary = token.to_summary();
        client
            .execute(
                "INSERT INTO tokens (id, workspace_id, actor, role, prefix, token_hash, expires_at, revoked_at, last_used_at, created_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
                &[
                    &token.id,
                    &token.workspace_id,
                    &token.actor,
                    &role,
                    &token.prefix,
                    &token.token_hash,
                    &token.expires_at,
                    &token.revoked_at,
                    &token.last_used_at,
                    &token.created_at,
                ],
            )
            .await
            .map_err(Self::map_pg_err)?;
        Ok(summary)
    }

    async fn find_token_by_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<TokenRecord>, StoreError> {
        let client = self.client().await?;
        let row = client
            .query_opt(
                "SELECT id, workspace_id, actor, role, prefix, token_hash, expires_at, revoked_at, last_used_at, created_at
                 FROM tokens WHERE token_hash = $1",
                &[&token_hash],
            )
            .await
            .map_err(Self::map_pg_err)?;
        row.as_ref().map(Self::row_to_token).transpose()
    }

    async fn touch_token_last_used(
        &self,
        token_id: &str,
        now: DateTime<Utc>,
    ) -> Result<(), StoreError> {
        let client = self.client().await?;
        client
            .execute(
                "UPDATE tokens SET last_used_at = $1 WHERE id = $2",
                &[&now, &token_id],
            )
            .await
            .map_err(Self::map_pg_err)?;
        Ok(())
    }

    async fn revoke_token(
        &self,
        ws_id: &str,
        token_id: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError> {
        let mut client = self.client().await?;
        let tx = client.transaction().await.map_err(Self::map_pg_err)?;
        let affected = tx
            .execute(
                "UPDATE tokens SET revoked_at = COALESCE(revoked_at, $1)
                 WHERE id = $2 AND workspace_id = $3",
                &[&now, &token_id, &ws_id],
            )
            .await
            .map_err(Self::map_pg_err)?;
        if affected > 0 {
            tx.execute("DELETE FROM web_sessions WHERE token_id = $1", &[&token_id])
                .await
                .map_err(Self::map_pg_err)?;
        }
        tx.commit().await.map_err(Self::map_pg_err)?;
        Ok(affected > 0)
    }

    async fn record_audit(
        &self,
        workspace_id: Option<&str>,
        actor: &str,
        action: &str,
        target_id: Option<&str>,
        detail: Value,
    ) -> Result<(), StoreError> {
        let client = self.client().await?;
        client
            .execute(
                "INSERT INTO audit_events (workspace_id, actor, action, target_id, detail)
                 VALUES ($1, $2, $3, $4, $5)",
                &[&workspace_id, &actor, &action, &target_id, &detail],
            )
            .await
            .map_err(Self::map_pg_err)?;
        Ok(())
    }

    async fn list_audit(
        &self,
        ws_id: &str,
        action: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AuditEvent>, StoreError> {
        if self.get_workspace(ws_id).await?.is_none() {
            return Err(StoreError::NotFound(format!("workspace '{ws_id}' not found")));
        }
        let client = self.client().await?;
        let limit_i64 = limit as i64;
        let rows = client
            .query(
                "SELECT id, workspace_id, actor, action, target_id, detail, created_at
                 FROM audit_events
                 WHERE workspace_id = $1
                   AND ($2::text IS NULL OR action = $2)
                 ORDER BY created_at DESC, id DESC
                 LIMIT $3",
                &[&ws_id, &action, &limit_i64],
            )
            .await
            .map_err(Self::map_pg_err)?;
        Ok(rows
            .into_iter()
            .map(|r| AuditEvent {
                id: r.get("id"),
                workspace_id: r.get("workspace_id"),
                actor: r.get("actor"),
                action: r.get("action"),
                target_id: r.get("target_id"),
                detail: r.get("detail"),
                created_at: r.get("created_at"),
            })
            .collect())
    }

    async fn system_counts(&self) -> Result<SystemCounts, StoreError> {
        let client = self.client().await?;
        let row = client
            .query_one(
                "SELECT
                    (SELECT COUNT(*) FROM notes WHERE status != 'archived') AS total_notes,
                    (SELECT COUNT(*) FROM notes WHERE status != 'archived' AND embedding_raw IS NOT NULL) AS embedded_notes,
                    (SELECT COUNT(*) FROM shared_sessions) AS total_sessions",
                &[],
            )
            .await
            .map_err(Self::map_pg_err)?;
        let total_notes: i64 = row.get("total_notes");
        let embedded_notes: i64 = row.get("embedded_notes");
        let total_sessions: i64 = row.get("total_sessions");
        Ok(SystemCounts {
            total_notes: total_notes.max(0) as u64,
            embedded_notes: embedded_notes.max(0) as u64,
            total_sessions: total_sessions.max(0) as u64,
        })
    }

    async fn list_notes_for_reindex(&self) -> Result<Vec<(NoteRecord, String)>, StoreError> {
        let client = self.client().await?;
        let rows = client
            .query(
                "SELECT n.id, n.workspace_id, n.title, n.description, n.body, n.kind,
                        n.topics, n.tags, n.projects, n.status, n.author, n.confirmations,
                        n.version, n.supersedes, n.verified_at, n.created_at, n.updated_at,
                        w.embed_model AS ws_embed_model
                 FROM notes n
                 JOIN workspaces w ON w.id = n.workspace_id
                 WHERE n.status != 'archived'",
                &[],
            )
            .await
            .map_err(Self::map_pg_err)?;
        Ok(rows
            .iter()
            .map(|r| (Self::row_to_note(r), r.get::<_, String>("ws_embed_model")))
            .collect())
    }

    async fn update_note_embedding(
        &self,
        ws_id: &str,
        note_id: &str,
        embedding: Vec<f32>,
        model: &str,
    ) -> Result<(), StoreError> {
        let client = self.client().await?;
        let vec_lit = self.format_vector_literal(Some(&embedding));
        if self.pgvector {
            client
                .execute(
                    "UPDATE notes
                     SET embedding_raw = $1,
                         embedding_model = $2,
                         embedding = $3::text::vector
                     WHERE id = $4 AND workspace_id = $5",
                    &[&embedding, &model, &vec_lit, &note_id, &ws_id],
                )
                .await
                .map_err(Self::map_pg_err)?;
        } else {
            client
                .execute(
                    "UPDATE notes
                     SET embedding_raw = $1,
                         embedding_model = $2
                     WHERE id = $3 AND workspace_id = $4",
                    &[&embedding, &model, &note_id, &ws_id],
                )
                .await
                .map_err(Self::map_pg_err)?;
        }
        Ok(())
    }

    async fn list_notes(
        &self,
        ws_id: &str,
        filter: NoteFilter,
    ) -> Result<Vec<NoteRecord>, StoreError> {
        let client = self.client().await?;
        let status_mode = filter.status.as_deref();
        let topic = filter
            .topic
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let q_like = filter
            .q
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|q| format!("%{q}%"));
        let limit_i64 = if filter.limit == 0 {
            if filter.since.is_some() { 1000i64 } else { 200i64 }
        } else {
            (filter.limit as i64).clamp(1, 1000)
        };
        let order_clause = if filter.since.is_some() {
            "ORDER BY updated_at ASC, id ASC"
        } else {
            "ORDER BY updated_at DESC, id ASC"
        };
        let sql = format!(
            "SELECT id, workspace_id, title, description, body, kind, topics, tags, projects,
                    status, author, confirmations, version, supersedes, verified_at, created_at, updated_at
             FROM notes
             WHERE workspace_id = $1
               AND (
                   ($2::text IS NULL AND status != 'archived')
                   OR $2 = 'all'
                   OR status = $2
               )
               AND ($3::text IS NULL OR $3 = ANY(topics))
               AND ($4::timestamptz IS NULL OR updated_at > $4)
               AND (
                   $5::text IS NULL
                   OR title ILIKE $5
                   OR description ILIKE $5
                   OR body ILIKE $5
                   OR array_to_string(tags, ' ') ILIKE $5
                   OR array_to_string(topics, ' ') ILIKE $5
               )
             {order_clause}
             LIMIT $6"
        );

        let rows = client
            .query(
                &sql,
                &[&ws_id, &status_mode, &topic, &filter.since, &q_like, &limit_i64],
            )
            .await
            .map_err(Self::map_pg_err)?;
        Ok(rows.iter().map(Self::row_to_note).collect())
    }

    async fn get_note(
        &self,
        ws_id: &str,
        note_id: &str,
    ) -> Result<Option<NoteRecord>, StoreError> {
        let client = self.client().await?;
        let row = client
            .query_opt(
                "SELECT id, workspace_id, title, description, body, kind, topics, tags, projects,
                        status, author, confirmations, version, supersedes, verified_at, created_at, updated_at
                 FROM notes WHERE workspace_id = $1 AND id = $2",
                &[&ws_id, &note_id],
            )
            .await
            .map_err(Self::map_pg_err)?;
        Ok(row.as_ref().map(Self::row_to_note))
    }

    async fn create_or_dedup_note(
        &self,
        input: NewNoteInput,
    ) -> Result<(NoteRecord, bool), StoreError> {
        let mut client = self.client().await?;
        let tx = client.transaction().await.map_err(Self::map_pg_err)?;

        // Serialize dedup SELECT + INSERT per workspace so concurrent requests cannot insert duplicates.
        tx.execute(
            "SELECT pg_advisory_xact_lock(hashtext($1))",
            &[&input.workspace_id],
        )
        .await
        .map_err(Self::map_pg_err)?;

        // 1. Exact normalized title dedup (active notes of same kind not superseded here).
        let title_match = tx
            .query_opt(
                "SELECT id, topics, tags, projects
                 FROM notes
                 WHERE workspace_id = $1
                   AND status = 'active'
                   AND lower(kind) = lower($2)
                   AND lower(trim(title)) = lower(trim($3))
                   AND NOT (id = ANY($4))
                 LIMIT 1",
                &[
                    &input.workspace_id,
                    &input.kind,
                    &input.title,
                    &input.supersedes,
                ],
            )
            .await
            .map_err(Self::map_pg_err)?;

        // 2. Semantic dedup via pgvector or embedding_raw cosine similarity >= DEDUP_COSINE_THRESHOLD.
        let mut dedup_target: Option<(String, Vec<String>, Vec<String>, Vec<String>)> =
            title_match.map(|r| (r.get("id"), r.get("topics"), r.get("tags"), r.get("projects")));

        if dedup_target.is_none()
            && let Some(new_vec) = &input.embedding
        {
            if let Some(vec_lit) = self.format_vector_literal(Some(new_vec)) {
                let max_dist = f64::from(1.0 - DEDUP_COSINE_THRESHOLD);
                let row = tx
                    .query_opt(
                        "SELECT id, topics, tags, projects
                         FROM notes
                         WHERE workspace_id = $1
                           AND status = 'active'
                           AND lower(kind) = lower($2)
                           AND embedding IS NOT NULL
                           AND NOT (id = ANY($3))
                           AND (embedding <=> $4::text::vector) <= $5
                         ORDER BY embedding <=> $4::text::vector ASC
                         LIMIT 1",
                        &[
                            &input.workspace_id,
                            &input.kind,
                            &input.supersedes,
                            &vec_lit,
                            &max_dist,
                        ],
                    )
                    .await
                    .map_err(Self::map_pg_err)?;
                dedup_target = row.map(|r| {
                    (r.get("id"), r.get("topics"), r.get("tags"), r.get("projects"))
                });
            } else {
                let rows = tx
                    .query(
                        "SELECT id, topics, tags, projects, embedding_raw
                         FROM notes
                         WHERE workspace_id = $1
                           AND status = 'active'
                           AND lower(kind) = lower($2)
                           AND embedding_raw IS NOT NULL
                           AND NOT (id = ANY($3))",
                        &[&input.workspace_id, &input.kind, &input.supersedes],
                    )
                    .await
                    .map_err(Self::map_pg_err)?;
                for r in rows {
                    let old_vec: Option<Vec<f32>> = r.get("embedding_raw");
                    if let Some(ov) = old_vec
                        && let Some(sim) = cosine_similarity(new_vec, &ov)
                        && sim >= DEDUP_COSINE_THRESHOLD
                    {
                        dedup_target = Some((
                            r.get("id"),
                            r.get("topics"),
                            r.get("tags"),
                            r.get("projects"),
                        ));
                        break;
                    }
                }
            }
        }

        if let Some((existing_id, mut topics, mut tags, mut projects)) = dedup_target {
            for t in input.topics {
                if !topics.contains(&t) {
                    topics.push(t);
                }
            }
            for t in input.tags {
                if !tags.contains(&t) {
                    tags.push(t);
                }
            }
            for p in input.projects {
                if !projects.contains(&p) {
                    projects.push(p);
                }
            }
            let row = tx
                .query_one(
                    "UPDATE notes
                     SET confirmations = confirmations + 1,
                         version = version + 1,
                         topics = $1,
                         tags = $2,
                         projects = $3,
                         updated_at = $4
                     WHERE workspace_id = $5 AND id = $6
                     RETURNING id, workspace_id, title, description, body, kind, topics, tags, projects,
                               status, author, confirmations, version, supersedes, verified_at, created_at, updated_at",
                    &[&topics, &tags, &projects, &input.now, &input.workspace_id, &existing_id],
                )
                .await
                .map_err(Self::map_pg_err)?;
            tx.commit().await.map_err(Self::map_pg_err)?;
            return Ok((Self::row_to_note(&row), true));
        }

        if !input.supersedes.is_empty() {
            tx.execute(
                "UPDATE notes
                 SET status = 'superseded',
                     version = version + 1,
                     updated_at = $1
                 WHERE workspace_id = $2
                   AND id = ANY($3)
                   AND status != 'archived'",
                &[&input.now, &input.workspace_id, &input.supersedes],
            )
            .await
            .map_err(Self::map_pg_err)?;
        }

        let vec_lit = self.format_vector_literal(input.embedding.as_deref());
        let row = if self.pgvector {
            tx.query_one(
                "INSERT INTO notes (
                    id, workspace_id, title, description, body, kind, topics, tags, projects,
                    status, author, confirmations, version, supersedes, verified_at,
                    embedding_raw, embedding_model, embedding, created_at, updated_at
                 ) VALUES (
                    $1, $2, $3, $4, $5, $6, $7, $8, $9,
                    $10, $11, 1, 1, $12, NULL,
                    $13, $14, $15::text::vector, $16, $16
                 )
                 RETURNING id, workspace_id, title, description, body, kind, topics, tags, projects,
                           status, author, confirmations, version, supersedes, verified_at, created_at, updated_at",
                &[
                    &input.id,
                    &input.workspace_id,
                    &input.title,
                    &input.description,
                    &input.body,
                    &input.kind,
                    &input.topics,
                    &input.tags,
                    &input.projects,
                    &input.status,
                    &input.author,
                    &input.supersedes,
                    &input.embedding,
                    &input.embedding_model,
                    &vec_lit,
                    &input.now,
                ],
            )
            .await
            .map_err(Self::map_pg_err)?
        } else {
            tx.query_one(
                "INSERT INTO notes (
                    id, workspace_id, title, description, body, kind, topics, tags, projects,
                    status, author, confirmations, version, supersedes, verified_at,
                    embedding_raw, embedding_model, created_at, updated_at
                 ) VALUES (
                    $1, $2, $3, $4, $5, $6, $7, $8, $9,
                    $10, $11, 1, 1, $12, NULL,
                    $13, $14, $15, $15
                 )
                 RETURNING id, workspace_id, title, description, body, kind, topics, tags, projects,
                           status, author, confirmations, version, supersedes, verified_at, created_at, updated_at",
                &[
                    &input.id,
                    &input.workspace_id,
                    &input.title,
                    &input.description,
                    &input.body,
                    &input.kind,
                    &input.topics,
                    &input.tags,
                    &input.projects,
                    &input.status,
                    &input.author,
                    &input.supersedes,
                    &input.embedding,
                    &input.embedding_model,
                    &input.now,
                ],
            )
            .await
            .map_err(Self::map_pg_err)?
        };

        tx.commit().await.map_err(Self::map_pg_err)?;
        Ok((Self::row_to_note(&row), false))
    }

    async fn update_note(
        &self,
        ws_id: &str,
        note_id: &str,
        patch: NoteUpdateInput,
    ) -> Result<NoteRecord, StoreError> {
        let client = self.client().await?;
        let vec_lit = self.format_vector_literal(patch.embedding.as_deref());
        let update_emb = patch.embedding.is_some();

        let row = if self.pgvector {
            client
                .query_opt(
                    "UPDATE notes
                     SET title = COALESCE($1, title),
                         description = COALESCE($2, description),
                         body = COALESCE($3, body),
                         kind = COALESCE($4, kind),
                         topics = COALESCE($5, topics),
                         tags = COALESCE($6, tags),
                         projects = COALESCE($7, projects),
                         status = COALESCE($8, status),
                         embedding_raw = CASE WHEN $9 THEN $10 ELSE embedding_raw END,
                         embedding_model = CASE WHEN $9 THEN $11 ELSE embedding_model END,
                         embedding = CASE WHEN $9 THEN $12::text::vector ELSE embedding END,
                         version = version + 1,
                         updated_at = $13
                     WHERE workspace_id = $14
                       AND id = $15
                       AND ($16::bigint IS NULL OR version = $16)
                     RETURNING id, workspace_id, title, description, body, kind, topics, tags, projects,
                               status, author, confirmations, version, supersedes, verified_at, created_at, updated_at",
                    &[
                        &patch.title,
                        &patch.description,
                        &patch.body,
                        &patch.kind,
                        &patch.topics,
                        &patch.tags,
                        &patch.projects,
                        &patch.status,
                        &update_emb,
                        &patch.embedding,
                        &patch.embedding_model,
                        &vec_lit,
                        &patch.now,
                        &ws_id,
                        &note_id,
                        &patch.expected_version,
                    ],
                )
                .await
                .map_err(Self::map_pg_err)?
        } else {
            client
                .query_opt(
                    "UPDATE notes
                     SET title = COALESCE($1, title),
                         description = COALESCE($2, description),
                         body = COALESCE($3, body),
                         kind = COALESCE($4, kind),
                         topics = COALESCE($5, topics),
                         tags = COALESCE($6, tags),
                         projects = COALESCE($7, projects),
                         status = COALESCE($8, status),
                         embedding_raw = CASE WHEN $9 THEN $10 ELSE embedding_raw END,
                         embedding_model = CASE WHEN $9 THEN $11 ELSE embedding_model END,
                         version = version + 1,
                         updated_at = $12
                     WHERE workspace_id = $13
                       AND id = $14
                       AND ($15::bigint IS NULL OR version = $15)
                     RETURNING id, workspace_id, title, description, body, kind, topics, tags, projects,
                               status, author, confirmations, version, supersedes, verified_at, created_at, updated_at",
                    &[
                        &patch.title,
                        &patch.description,
                        &patch.body,
                        &patch.kind,
                        &patch.topics,
                        &patch.tags,
                        &patch.projects,
                        &patch.status,
                        &update_emb,
                        &patch.embedding,
                        &patch.embedding_model,
                        &patch.now,
                        &ws_id,
                        &note_id,
                        &patch.expected_version,
                    ],
                )
                .await
                .map_err(Self::map_pg_err)?
        };

        if let Some(r) = row {
            return Ok(Self::row_to_note(&r));
        }

        // Distinguish missing note from optimistic concurrency conflict.
        let existing = client
            .query_opt(
                "SELECT version FROM notes WHERE workspace_id = $1 AND id = $2",
                &[&ws_id, &note_id],
            )
            .await
            .map_err(Self::map_pg_err)?;
        match existing {
            None => Err(StoreError::NotFound(format!("note '{note_id}' not found"))),
            Some(r) => Err(StoreError::VersionConflict {
                current_version: r.get("version"),
            }),
        }
    }

    async fn verify_note(
        &self,
        ws_id: &str,
        note_id: &str,
        promote_pending: bool,
        now: DateTime<Utc>,
    ) -> Result<NoteRecord, StoreError> {
        let client = self.client().await?;
        let row = client
            .query_opt(
                "UPDATE notes
                 SET verified_at = $1,
                     status = CASE WHEN $2 AND status = 'pending_review' THEN 'active' ELSE status END,
                     version = version + 1,
                     updated_at = $1
                 WHERE workspace_id = $3 AND id = $4
                 RETURNING id, workspace_id, title, description, body, kind, topics, tags, projects,
                           status, author, confirmations, version, supersedes, verified_at, created_at, updated_at",
                &[&now, &promote_pending, &ws_id, &note_id],
            )
            .await
            .map_err(Self::map_pg_err)?;
        row.as_ref()
            .map(Self::row_to_note)
            .ok_or_else(|| StoreError::NotFound(format!("note '{note_id}' not found")))
    }

    async fn archive_note(
        &self,
        ws_id: &str,
        note_id: &str,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError> {
        let client = self.client().await?;
        let affected = client
            .execute(
                "UPDATE notes
                 SET status = 'archived', version = version + 1, updated_at = $1
                 WHERE workspace_id = $2 AND id = $3",
                &[&now, &ws_id, &note_id],
            )
            .await
            .map_err(Self::map_pg_err)?;
        Ok(affected > 0)
    }

    async fn search_notes(
        &self,
        ws_id: &str,
        query: SearchQuery,
    ) -> Result<Vec<SearchHit>, StoreError> {
        let client = self.client().await?;
        let topic = query
            .topic
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let project = query
            .project
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let candidate_limit = (query.limit * 4).clamp(50, 400) as i64;

        // 1. PostgreSQL full-text lexical ranking.
        let mut lex_ids: Vec<String> = if !query.query.trim().is_empty() {
            let rows = client
                .query(
                    "SELECT id
                     FROM notes
                     WHERE workspace_id = $1
                       AND status = 'active'
                       AND ($2::text IS NULL OR EXISTS (SELECT 1 FROM unnest(topics) AS t WHERE lower(t) = lower($2)))
                       AND ($3::text IS NULL OR EXISTS (SELECT 1 FROM unnest(projects) AS p WHERE lower(p) = lower($3)))
                       AND search_tsv @@ plainto_tsquery('simple', $4)
                     ORDER BY ts_rank_cd(search_tsv, plainto_tsquery('simple', $4)) DESC, updated_at DESC
                     LIMIT $5",
                    &[&ws_id, &topic, &project, &query.query, &candidate_limit],
                )
                .await
                .map_err(Self::map_pg_err)?;
            rows.into_iter().map(|r| r.get("id")).collect()
        } else {
            Vec::new()
        };

        // 2. Vector cosine ranking via pgvector HNSW when available and dimensions match.
        let mut vec_ids: Vec<String> = Vec::new();
        let mut used_pgvector = false;
        if let Some(qvec) = &query.query_embedding
            && let Some(vec_lit) = self.format_vector_literal(Some(qvec))
        {
            used_pgvector = true;
            let rows = client
                .query(
                    "SELECT id
                     FROM notes
                     WHERE workspace_id = $1
                       AND status = 'active'
                       AND embedding IS NOT NULL
                       AND ($2::text IS NULL OR EXISTS (SELECT 1 FROM unnest(topics) AS t WHERE lower(t) = lower($2)))
                       AND ($3::text IS NULL OR EXISTS (SELECT 1 FROM unnest(projects) AS p WHERE lower(p) = lower($3)))
                     ORDER BY embedding <=> $4::text::vector ASC
                     LIMIT $5",
                    &[&ws_id, &topic, &project, &vec_lit, &candidate_limit],
                )
                .await
                .map_err(Self::map_pg_err)?;
            vec_ids = rows.into_iter().map(|r| r.get("id")).collect();
        }

        // 3. Load candidate notes (falling back to lexical/cosine scan when FTS or pgvector didn't cover).
        let rows = if !lex_ids.is_empty() && (used_pgvector || query.query_embedding.is_none()) {
            let mut combined: Vec<String> = Vec::with_capacity(lex_ids.len() + vec_ids.len());
            for id in lex_ids.iter().chain(vec_ids.iter()) {
                if !combined.contains(id) {
                    combined.push(id.clone());
                }
            }
            client
                .query(
                    "SELECT id, workspace_id, title, description, body, kind, topics, tags, projects,
                            status, author, confirmations, version, supersedes, verified_at,
                            embedding_raw, created_at, updated_at
                     FROM notes
                     WHERE workspace_id = $1 AND id = ANY($2)",
                    &[&ws_id, &combined],
                )
                .await
                .map_err(Self::map_pg_err)?
        } else {
            client
                .query(
                    "SELECT id, workspace_id, title, description, body, kind, topics, tags, projects,
                            status, author, confirmations, version, supersedes, verified_at,
                            embedding_raw, created_at, updated_at
                     FROM notes
                     WHERE workspace_id = $1
                       AND status = 'active'
                       AND ($2::text IS NULL OR EXISTS (SELECT 1 FROM unnest(topics) AS t WHERE lower(t) = lower($2)))
                       AND ($3::text IS NULL OR EXISTS (SELECT 1 FROM unnest(projects) AS p WHERE lower(p) = lower($3)))
                     ORDER BY updated_at DESC
                     LIMIT 500",
                    &[&ws_id, &topic, &project],
                )
                .await
                .map_err(Self::map_pg_err)?
        };

        let notes_with_emb: Vec<(NoteRecord, Option<Vec<f32>>)> = rows
            .iter()
            .map(|r| (Self::row_to_note(r), r.get("embedding_raw")))
            .collect();
        let terms = tokenize_query(&query.query);

        if lex_ids.is_empty() {
            let mut lex_pairs: Vec<(String, f64)> = notes_with_emb
                .iter()
                .filter_map(|(n, _)| {
                    let s = lexical_score(n, &query.query, &terms);
                    (s > 0.0).then(|| (n.id.clone(), s))
                })
                .collect();
            lex_pairs.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            lex_ids = lex_pairs.into_iter().map(|(id, _)| id).collect();
        }

        if !used_pgvector
            && let Some(qvec) = &query.query_embedding
        {
            let mut vec_pairs: Vec<(String, f32)> = notes_with_emb
                .iter()
                .filter_map(|(n, emb)| {
                    let sim = cosine_similarity(qvec, emb.as_deref()?)?;
                    (sim > 0.0).then(|| (n.id.clone(), sim))
                })
                .collect();
            vec_pairs.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            vec_ids = vec_pairs.into_iter().map(|(id, _)| id).collect();
        }

        let refs: Vec<&NoteRecord> = notes_with_emb.iter().map(|(n, _)| n).collect();
        Ok(fuse_rrf(&refs, &lex_ids, &vec_ids, &terms, query.limit))
    }

    async fn list_topics(&self, ws_id: &str) -> Result<Vec<TopicSummary>, StoreError> {
        let client = self.client().await?;
        let note_rows = client
            .query(
                "SELECT t AS slug,
                        COUNT(*) AS note_count,
                        COUNT(*) FILTER (WHERE n.verified_at IS NOT NULL) AS verified_count,
                        MAX(n.updated_at) AS latest_updated_at
                 FROM notes n, unnest(n.topics) AS t
                 WHERE n.workspace_id = $1 AND n.status = 'active'
                 GROUP BY t",
                &[&ws_id],
            )
            .await
            .map_err(Self::map_pg_err)?;

        let sess_rows = client
            .query(
                "SELECT t AS slug,
                        COUNT(*) AS session_count,
                        MAX(s.updated_at) AS latest_updated_at
                 FROM shared_sessions s, unnest(s.topics) AS t
                 WHERE s.workspace_id = $1
                 GROUP BY t",
                &[&ws_id],
            )
            .await
            .map_err(Self::map_pg_err)?;

        let mut map: BTreeMap<String, TopicSummary> = BTreeMap::new();
        for r in note_rows {
            let slug: String = r.get("slug");
            let note_count: i64 = r.get("note_count");
            let verified_count: i64 = r.get("verified_count");
            let latest: Option<DateTime<Utc>> = r.get("latest_updated_at");
            map.insert(
                slug.clone(),
                TopicSummary {
                    slug,
                    note_count: note_count.max(0) as u64,
                    verified_count: verified_count.max(0) as u64,
                    session_count: 0,
                    updated_at: latest,
                    latest_updated_at: latest,
                },
            );
        }
        for r in sess_rows {
            let slug: String = r.get("slug");
            let session_count: i64 = r.get("session_count");
            let latest: Option<DateTime<Utc>> = r.get("latest_updated_at");
            let entry = map.entry(slug.clone()).or_insert_with(|| TopicSummary {
                slug,
                note_count: 0,
                verified_count: 0,
                session_count: 0,
                updated_at: None,
                latest_updated_at: None,
            });
            entry.session_count = session_count.max(0) as u64;
            if let Some(ts) = latest
                && entry.latest_updated_at.is_none_or(|prev| ts > prev)
            {
                entry.latest_updated_at = Some(ts);
                entry.updated_at = Some(ts);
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
        let client = self.client().await?;
        let rows = client
            .query(
                "SELECT id, workspace_id, title, description, body, kind, topics, tags, projects,
                        status, author, confirmations, version, supersedes, verified_at, created_at, updated_at
                 FROM notes
                 WHERE workspace_id = $1
                   AND status = 'active'
                   AND $2 = ANY(topics)",
                &[&ws_id, &slug],
            )
            .await
            .map_err(Self::map_pg_err)?;
        let notes: Vec<NoteRecord> = rows.iter().map(Self::row_to_note).collect();
        Ok(build_topic_brief(slug, notes))
    }

    async fn list_sessions(
        &self,
        ws_id: &str,
        topic: Option<&str>,
    ) -> Result<Vec<SharedSessionSummary>, StoreError> {
        let client = self.client().await?;
        let topic = topic.map(str::trim).filter(|s| !s.is_empty());
        let rows = client
            .query(
                "SELECT id, workspace_id, source_id, title, summary, agent, projects,
                        topics, shared_by, access_mode,
                        locked_by, lock_expires_at, version, rev, tools_included,
                        jsonb_array_length(turns)::bigint AS turn_count,
                        (crew IS NOT NULL) AS is_crew,
                        created_at, updated_at, now() AS db_now
                 FROM shared_sessions
                 WHERE workspace_id = $1
                   AND ($2::text IS NULL OR $2 = ANY(topics))
                 ORDER BY updated_at DESC",
                &[&ws_id, &topic],
            )
            .await
            .map_err(Self::map_pg_err)?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let db_now: DateTime<Utc> = row.get("db_now");
            let locked_by: Option<String> = row.get("locked_by");
            let lock_expires_at: Option<DateTime<Utc>> = row.get("lock_expires_at");
            let (locked_by, lock_expires_at) = match (locked_by, lock_expires_at) {
                (Some(holder), Some(exp)) if exp > db_now => (Some(holder), Some(exp)),
                _ => (None, None),
            };
            let turn_count: i64 = row.get("turn_count");
            out.push(SharedSessionSummary {
                id: row.get("id"),
                workspace_id: row.get("workspace_id"),
                source_id: row.get("source_id"),
                title: row.get("title"),
                summary: row.get("summary"),
                agent: row.get("agent"),
                projects: row.get("projects"),
                topics: row.get("topics"),
                shared_by: row.get("shared_by"),
                access_mode: row.get("access_mode"),
                locked_by,
                lock_expires_at,
                version: row.get("version"),
                rev: row.get("rev"),
                turn_count: usize::try_from(turn_count).unwrap_or(0),
                is_crew: row.get("is_crew"),
                tools_included: row.get("tools_included"),
                created_at: row.get("created_at"),
                updated_at: row.get("updated_at"),
            });
        }
        Ok(out)
    }

    async fn get_session(
        &self,
        ws_id: &str,
        session_id: &str,
    ) -> Result<Option<SharedSessionRecord>, StoreError> {
        let client = self.client().await?;
        let row = client
            .query_opt(
                "SELECT id, workspace_id, source_id, title, summary, agent, projects,
                        topics, shared_by, access_mode,
                        locked_by, lock_token, lock_expires_at, version, rev, turns, tools_included, crew,
                        created_at, updated_at, now() AS db_now
                 FROM shared_sessions
                 WHERE workspace_id = $1 AND id = $2",
                &[&ws_id, &session_id],
            )
            .await
            .map_err(Self::map_pg_err)?;
        match row {
            None => Ok(None),
            Some(r) => {
                let db_now: DateTime<Utc> = r.get("db_now");
                Ok(Some(Self::row_to_session(&r)?.to_record(db_now)))
            }
        }
    }

    async fn create_session(
        &self,
        session: StoredSharedSession,
    ) -> Result<SharedSessionRecord, StoreError> {
        let mut client = self.client().await?;
        let tx = client.transaction().await.map_err(Self::map_pg_err)?;
        let turns_val = serde_json::to_value(&session.turns)
            .map_err(|e| StoreError::Internal(anyhow!("encoding turns: {e}")))?;
        let row = tx
            .query_one(
                "INSERT INTO shared_sessions (
                    id, workspace_id, source_id, title, summary, agent, projects,
                    topics, shared_by, access_mode,
                    locked_by, lock_token, lock_expires_at, version, rev, turns, tools_included, crew,
                    created_at, updated_at
                 ) VALUES (
                    $1, $2, $13, $3, $4, $14, $15,
                    $5, $6, $7,
                    NULL, NULL, NULL, 1, $16, $8, $9, $12,
                    $10, $11
                 )
                 RETURNING id, workspace_id, source_id, title, summary, agent, projects,
                           topics, shared_by, access_mode,
                           locked_by, lock_token, lock_expires_at, version, rev, turns, tools_included, crew,
                           created_at, updated_at, now() AS db_now",
                &[
                    &session.id,
                    &session.workspace_id,
                    &session.title,
                    &session.summary,
                    &session.topics,
                    &session.shared_by,
                    &session.access_mode,
                    &turns_val,
                    &session.tools_included,
                    &session.created_at,
                    &session.updated_at,
                    &session.crew,
                    &session.source_id,
                    &session.agent,
                    &session.projects,
                    &session.rev,
                ],
            )
            .await
            .map_err(Self::map_pg_err)?;
        Self::replace_session_chunks_tx(&tx, &session.id, 0, &session.turns).await?;
        tx.commit().await.map_err(Self::map_pg_err)?;
        let db_now: DateTime<Utc> = row.get("db_now");
        Ok(Self::row_to_session(&row)?.to_record(db_now))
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
        let client = self.client().await?;
        let ttl_secs_f64 = ttl_secs as f64;

        // Atomic single-statement exclusive lease acquisition / renewal using PostgreSQL clock.
        let row = client
            .query_opt(
                "UPDATE shared_sessions
                 SET locked_by = $1,
                     lock_token = CASE
                         WHEN locked_by = $1 AND lock_token = $6 THEN lock_token
                         ELSE $2
                     END,
                     lock_expires_at = now() + make_interval(secs => $3::double precision)
                 WHERE id = $4
                   AND workspace_id = $5
                   AND access_mode = 'rw'
                   AND (
                       locked_by IS NULL
                       OR lock_expires_at <= now()
                       OR (locked_by = $1 AND lock_token = $6)
                   )
                 RETURNING locked_by, lock_token, lock_expires_at, version",
                &[
                    &actor,
                    &new_lock_token,
                    &ttl_secs_f64,
                    &session_id,
                    &ws_id,
                    &provided_lock_token,
                ],
            )
            .await
            .map_err(Self::map_pg_err)?;

        if let Some(r) = row {
            return Ok(LockGrant {
                locked_by: r.get("locked_by"),
                lock_token: r.get("lock_token"),
                lock_expires_at: r.get("lock_expires_at"),
                version: r.get("version"),
            });
        }

        let current = client
            .query_opt(
                "SELECT access_mode, locked_by, lock_expires_at, now() AS db_now
                 FROM shared_sessions
                 WHERE id = $1 AND workspace_id = $2",
                &[&session_id, &ws_id],
            )
            .await
            .map_err(Self::map_pg_err)?;
        let Some(r) = current else {
            return Err(StoreError::NotFound(format!(
                "session '{session_id}' not found"
            )));
        };
        let mode: String = r.get("access_mode");
        if mode != "rw" {
            return Err(StoreError::Forbidden("session is read-only".into()));
        }
        let holder: String = r.get::<_, Option<String>>("locked_by").unwrap_or_default();
        let db_now: DateTime<Utc> = r.get("db_now");
        let exp: DateTime<Utc> = r
            .get::<_, Option<DateTime<Utc>>>("lock_expires_at")
            .unwrap_or(db_now);
        Err(StoreError::SessionLocked {
            locked_by: holder,
            lock_expires_at: exp,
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
        let client = self.client().await?;
        if force {
            let affected = client
                .execute(
                    "UPDATE shared_sessions
                     SET locked_by = NULL, lock_token = NULL, lock_expires_at = NULL
                     WHERE id = $1 AND workspace_id = $2",
                    &[&session_id, &ws_id],
                )
                .await
                .map_err(Self::map_pg_err)?;
            if affected == 0 {
                return Err(StoreError::NotFound(format!(
                    "session '{session_id}' not found"
                )));
            }
            return Ok(());
        }

        let affected = client
            .execute(
                "UPDATE shared_sessions
                 SET locked_by = NULL, lock_token = NULL, lock_expires_at = NULL
                 WHERE id = $1
                   AND workspace_id = $2
                   AND (
                       locked_by IS NULL
                       OR lock_expires_at <= now()
                       OR (locked_by = $3 AND lock_token = $4)
                   )",
                &[&session_id, &ws_id, &actor, &lock_token],
            )
            .await
            .map_err(Self::map_pg_err)?;
        if affected > 0 {
            return Ok(());
        }

        let exists = client
            .query_opt(
                "SELECT 1 FROM shared_sessions WHERE id = $1 AND workspace_id = $2",
                &[&session_id, &ws_id],
            )
            .await
            .map_err(Self::map_pg_err)?;
        if exists.is_none() {
            Err(StoreError::NotFound(format!(
                "session '{session_id}' not found"
            )))
        } else {
            Err(StoreError::Forbidden(
                "invalid or mismatched lock_token".into(),
            ))
        }
    }

    async fn update_session(
        &self,
        ws_id: &str,
        session_id: &str,
        actor: &str,
        update: SessionUpdateInput,
    ) -> Result<SharedSessionRecord, StoreError> {
        let mut client = self.client().await?;
        let tx = client.transaction().await.map_err(Self::map_pg_err)?;
        let turns_for_chunks = update.turns.clone();
        let turns_val = update
            .turns
            .map(|t| {
                serde_json::to_value(t)
                    .map_err(|e| StoreError::Internal(anyhow!("encoding turns: {e}")))
            })
            .transpose()?;
        let can_write = update.caller_role.can_write();
        let is_admin = update.caller_role.is_admin();

        let row = tx
            .query_opt(
                "UPDATE shared_sessions
                 SET title = COALESCE($1, title),
                     summary = COALESCE($2, summary),
                     topics = COALESCE($3, topics),
                     turns = COALESCE($4, turns),
                     tools_included = COALESCE($5, tools_included),
                     crew = $13::jsonb,
                     version = version + 1,
                     updated_at = now()
                 WHERE id = $6
                   AND workspace_id = $7
                   AND (crew IS NULL) = ($13::jsonb IS NULL)
                   AND (
                       (
                           access_mode = 'rw'
                           AND $11::boolean = TRUE
                           AND locked_by = $8
                           AND lock_token = $9
                           AND lock_expires_at > now()
                           AND $10::bigint IS NOT NULL
                           AND version = $10
                       )
                       OR (
                           access_mode = 'ro'
                           AND ($12::boolean = TRUE OR ($11::boolean = TRUE AND shared_by = $8))
                           AND ($10::bigint IS NULL OR version = $10)
                       )
                   )
                 RETURNING id, workspace_id, source_id, title, summary, agent, projects,
                           topics, shared_by, access_mode,
                           locked_by, lock_token, lock_expires_at, version, rev, turns, tools_included, crew,
                           created_at, updated_at, now() AS db_now",
                &[
                    &update.title,
                    &update.summary,
                    &update.topics,
                    &turns_val,
                    &update.tools_included,
                    &session_id,
                    &ws_id,
                    &actor,
                    &update.lock_token,
                    &update.expected_version,
                    &can_write,
                    &is_admin,
                    &update.crew,
                ],
            )
            .await
            .map_err(Self::map_pg_err)?;

        if let Some(r) = row {
            if let Some(ref turns) = turns_for_chunks {
                Self::replace_session_chunks_tx(&tx, session_id, 0, turns).await?;
            }
            tx.commit().await.map_err(Self::map_pg_err)?;
            let db_now: DateTime<Utc> = r.get("db_now");
            return Ok(Self::row_to_session(&r)?.to_record(db_now));
        }

        let current = tx
            .query_opt(
                "SELECT access_mode, shared_by, locked_by, lock_token, lock_expires_at, version,
                        (lock_expires_at IS NOT NULL AND lock_expires_at > now()) AS lock_active
                 FROM shared_sessions
                 WHERE id = $1 AND workspace_id = $2",
                &[&session_id, &ws_id],
            )
            .await
            .map_err(Self::map_pg_err)?;
        let Some(r) = current else {
            return Err(StoreError::NotFound(format!(
                "session '{session_id}' not found"
            )));
        };

        let mode: String = r.get("access_mode");
        let shared_by: String = r.get("shared_by");
        let version: i64 = r.get("version");

        if mode == "ro" {
            let allowed = is_admin || (can_write && shared_by == actor);
            if !allowed {
                return Err(StoreError::Forbidden(
                    "only the session owner or an admin can update a read-only session".into(),
                ));
            }
            return Err(StoreError::VersionConflict {
                current_version: version,
            });
        }
        if mode != "rw" {
            return Err(StoreError::Forbidden("session is read-only".into()));
        }
        if !can_write {
            return Err(StoreError::Forbidden(
                "write role (rw or admin) required".into(),
            ));
        }

        let locked_by: Option<String> = r.get("locked_by");
        let lock_token: Option<String> = r.get("lock_token");
        let lock_expires_at: Option<DateTime<Utc>> = r.get("lock_expires_at");
        let lock_active: bool = r.get("lock_active");

        match (locked_by, lock_expires_at) {
            (Some(holder), Some(exp)) if lock_active => {
                let token_matches = matches!(
                    (update.lock_token.as_deref(), lock_token.as_deref()),
                    (Some(provided), Some(stored))
                        if !stored.is_empty() && constant_time_eq(provided, stored)
                );
                if holder != actor {
                    Err(StoreError::SessionLocked {
                        locked_by: holder,
                        lock_expires_at: exp,
                    })
                } else if !token_matches {
                    Err(StoreError::Forbidden("invalid lock_token".into()))
                } else {
                    Err(StoreError::VersionConflict {
                        current_version: version,
                    })
                }
            }
            _ => Err(StoreError::Forbidden(
                "active session lock required before editing".into(),
            )),
        }
    }

    async fn upsert_session_by_source(
        &self,
        input: UpsertSessionBySourceInput,
    ) -> Result<SessionUpsertResult, StoreError> {
        let mut client = self.client().await?;
        let tx = client.transaction().await.map_err(Self::map_pg_err)?;

        let lock_key = Self::session_source_lock_key(&input.actor, &input.source_id);
        tx.execute(
            "SELECT pg_advisory_xact_lock(hashtext($1), hashtext($2))",
            &[&input.workspace_id, &lock_key],
        )
        .await
        .map_err(Self::map_pg_err)?;

        let ws_exists = tx
            .query_opt(
                "SELECT 1 FROM workspaces WHERE id = $1",
                &[&input.workspace_id],
            )
            .await
            .map_err(Self::map_pg_err)?;
        if ws_exists.is_none() {
            return Err(StoreError::NotFound(format!(
                "workspace '{}' not found",
                input.workspace_id
            )));
        }

        let tomb = tx
            .query_opt(
                "SELECT rev FROM session_tombstones
                 WHERE workspace_id = $1 AND actor = $2 AND source_id = $3",
                &[&input.workspace_id, &input.actor, &input.source_id],
            )
            .await
            .map_err(Self::map_pg_err)?;
        if let Some(row) = tomb {
            let tomb_rev: i64 = row.get("rev");
            if input.rev <= tomb_rev {
                return Err(StoreError::StaleRev {
                    current_rev: tomb_rev,
                    deleted: true,
                });
            }
        }

        let existing = tx
            .query_opt(
                "SELECT id, rev, version, turns
                 FROM shared_sessions
                 WHERE workspace_id = $1 AND shared_by = $2 AND source_id = $3",
                &[&input.workspace_id, &input.actor, &input.source_id],
            )
            .await
            .map_err(Self::map_pg_err)?;

        if let Some(row) = existing {
            let sid: String = row.get("id");
            let existing_rev: i64 = row.get("rev");
            let existing_version: i64 = row.get("version");
            let turns_val: Value = row.get("turns");
            let mut merged_turns: Vec<SessionTurn> = serde_json::from_value(turns_val)
                .map_err(|e| StoreError::Internal(anyhow!("decoding session turns: {e}")))?;
            if input.rev == existing_rev {
                return Ok(SessionUpsertResult {
                    id: sid,
                    version: existing_version,
                    turns: merged_turns.len(),
                });
            }
            if input.rev < existing_rev {
                return Err(StoreError::StaleRev {
                    current_rev: existing_rev,
                    deleted: false,
                });
            }
            if input.from_turn > merged_turns.len() {
                return Err(StoreError::TurnGap {
                    have: merged_turns.len(),
                });
            }

            merged_turns.truncate(input.from_turn);
            merged_turns.extend(input.turns);
            let new_turns_val = serde_json::to_value(&merged_turns)
                .map_err(|e| StoreError::Internal(anyhow!("encoding turns: {e}")))?;

            let updated = tx
                .query_one(
                    "UPDATE shared_sessions
                     SET title = $1,
                         summary = $2,
                         agent = $3,
                         projects = $4,
                         turns = $5,
                         crew = $6::jsonb,
                         rev = $7,
                         version = version + 1,
                         updated_at = $8
                     WHERE id = $9 AND workspace_id = $10
                     RETURNING version",
                    &[
                        &input.title,
                        &input.summary,
                        &input.agent,
                        &input.projects,
                        &new_turns_val,
                        &input.crew,
                        &input.rev,
                        &input.now,
                        &sid,
                        &input.workspace_id,
                    ],
                )
                .await
                .map_err(Self::map_pg_err)?;
            let new_version: i64 = updated.get("version");

            Self::replace_session_chunks_tx(&tx, &sid, input.from_turn, &merged_turns).await?;
            tx.execute(
                "DELETE FROM session_tombstones
                 WHERE workspace_id = $1 AND actor = $2 AND source_id = $3",
                &[&input.workspace_id, &input.actor, &input.source_id],
            )
            .await
            .map_err(Self::map_pg_err)?;

            tx.commit().await.map_err(Self::map_pg_err)?;
            return Ok(SessionUpsertResult {
                id: sid,
                version: new_version,
                turns: merged_turns.len(),
            });
        }

        if input.from_turn > 0 {
            return Err(StoreError::TurnGap { have: 0 });
        }

        tx.execute(
            "DELETE FROM session_tombstones
             WHERE workspace_id = $1 AND actor = $2 AND source_id = $3",
            &[&input.workspace_id, &input.actor, &input.source_id],
        )
        .await
        .map_err(Self::map_pg_err)?;

        let empty_topics: Vec<String> = Vec::new();
        let turns_val = serde_json::to_value(&input.turns)
            .map_err(|e| StoreError::Internal(anyhow!("encoding turns: {e}")))?;
        tx.execute(
            "INSERT INTO shared_sessions (
                id, workspace_id, source_id, title, summary, agent, projects,
                topics, shared_by, access_mode,
                locked_by, lock_token, lock_expires_at, version, rev, turns,
                tools_included, crew, created_at, updated_at
             ) VALUES (
                $1, $2, $3, $4, $5, $6, $7,
                $8, $9, 'ro',
                NULL, NULL, NULL, 1, $10, $11,
                FALSE, $12::jsonb, $13, $13
             )",
            &[
                &input.id,
                &input.workspace_id,
                &input.source_id,
                &input.title,
                &input.summary,
                &input.agent,
                &input.projects,
                &empty_topics,
                &input.actor,
                &input.rev,
                &turns_val,
                &input.crew,
                &input.now,
            ],
        )
        .await
        .map_err(Self::map_pg_err)?;

        Self::replace_session_chunks_tx(&tx, &input.id, 0, &input.turns).await?;
        tx.commit().await.map_err(Self::map_pg_err)?;

        Ok(SessionUpsertResult {
            id: input.id,
            version: 1,
            turns: input.turns.len(),
        })
    }

    async fn delete_session_by_source(
        &self,
        input: DeleteSessionBySourceInput,
    ) -> Result<SessionDeleteResult, StoreError> {
        let mut client = self.client().await?;
        let tx = client.transaction().await.map_err(Self::map_pg_err)?;

        let ws_exists = tx
            .query_opt(
                "SELECT 1 FROM workspaces WHERE id = $1",
                &[&input.workspace_id],
            )
            .await
            .map_err(Self::map_pg_err)?;
        if ws_exists.is_none() {
            return Err(StoreError::NotFound(format!(
                "workspace '{}' not found",
                input.workspace_id
            )));
        }

        let target_actor = match input.target_actor {
            Some(ref actor) => {
                if actor != &input.caller_actor && !input.caller_role.is_admin() {
                    return Err(StoreError::Forbidden(
                        "only the session owner or an admin can delete a session".into(),
                    ));
                }
                actor.clone()
            }
            None if input.caller_role.is_admin() => {
                let own = tx
                    .query_opt(
                        "SELECT 1 FROM shared_sessions
                         WHERE workspace_id = $1 AND shared_by = $2 AND source_id = $3",
                        &[&input.workspace_id, &input.caller_actor, &input.source_id],
                    )
                    .await
                    .map_err(Self::map_pg_err)?;
                if own.is_some() {
                    input.caller_actor.clone()
                } else {
                    let owners = tx
                        .query(
                            "SELECT shared_by FROM shared_sessions
                             WHERE workspace_id = $1 AND source_id = $2",
                            &[&input.workspace_id, &input.source_id],
                        )
                        .await
                        .map_err(Self::map_pg_err)?;
                    match owners.len() {
                        0 => input.caller_actor.clone(),
                        1 => owners[0].get("shared_by"),
                        _ => {
                            return Err(StoreError::AmbiguousSource(
                                "multiple members own this source_id; specify actor".into(),
                            ));
                        }
                    }
                }
            }
            None => input.caller_actor.clone(),
        };

        let lock_key = Self::session_source_lock_key(&target_actor, &input.source_id);
        tx.execute(
            "SELECT pg_advisory_xact_lock(hashtext($1), hashtext($2))",
            &[&input.workspace_id, &lock_key],
        )
        .await
        .map_err(Self::map_pg_err)?;

        let existing = tx
            .query_opt(
                "SELECT id, rev FROM shared_sessions
                 WHERE workspace_id = $1 AND shared_by = $2 AND source_id = $3",
                &[&input.workspace_id, &target_actor, &input.source_id],
            )
            .await
            .map_err(Self::map_pg_err)?;

        let deleted = if let Some(row) = existing {
            let sid: String = row.get("id");
            let existing_rev: i64 = row.get("rev");
            if existing_rev > input.rev {
                return Err(StoreError::StaleRev {
                    current_rev: existing_rev,
                    deleted: false,
                });
            }
            tx.execute(
                "DELETE FROM shared_sessions WHERE id = $1 AND workspace_id = $2",
                &[&sid, &input.workspace_id],
            )
            .await
            .map_err(Self::map_pg_err)?;
            true
        } else {
            false
        };

        let tomb_row = tx
            .query_one(
                "INSERT INTO session_tombstones (workspace_id, actor, source_id, rev, deleted_at)
                 VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (workspace_id, actor, source_id) DO UPDATE
                 SET rev = GREATEST(session_tombstones.rev, EXCLUDED.rev),
                     deleted_at = CASE WHEN EXCLUDED.rev >= session_tombstones.rev
                                       THEN EXCLUDED.deleted_at
                                       ELSE session_tombstones.deleted_at END
                 RETURNING rev",
                &[
                    &input.workspace_id,
                    &target_actor,
                    &input.source_id,
                    &input.rev,
                    &input.now,
                ],
            )
            .await
            .map_err(Self::map_pg_err)?;
        let stored_rev: i64 = tomb_row.get("rev");

        tx.commit().await.map_err(Self::map_pg_err)?;
        Ok(SessionDeleteResult {
            ok: true,
            deleted,
            rev: stored_rev,
        })
    }

    async fn search_sessions(
        &self,
        ws_id: &str,
        query: SessionSearchQuery,
    ) -> Result<Vec<SessionSearchHit>, StoreError> {
        let terms = tokenize_search_text(&query.query);
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let normalized_query = terms.join(" ");
        let client = self.client().await?;
        let topic = query
            .topic
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let project = query
            .project
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let limit_i64 = query.limit.clamp(1, 100) as i64;

        let rows = client
            .query(
                "SELECT id, workspace_id, title, shared_by, agent, projects, updated_at, turn, text, rank
                 FROM (
                     SELECT DISTINCT ON (s.id)
                         s.id,
                         s.workspace_id,
                         s.title,
                         s.shared_by,
                         s.agent,
                         s.projects,
                         s.updated_at,
                         c.turn,
                         c.text,
                         ts_rank_cd(c.tsv, plainto_tsquery('simple', $4))::double precision AS rank
                     FROM session_chunks c
                     JOIN shared_sessions s ON s.id = c.session_id
                     WHERE s.workspace_id = $1
                       AND ($2::text IS NULL OR EXISTS (SELECT 1 FROM unnest(s.topics) AS t WHERE lower(t) = lower($2)))
                       AND ($3::text IS NULL OR EXISTS (SELECT 1 FROM unnest(s.projects) AS p WHERE lower(p) = lower($3)))
                       AND c.tsv @@ plainto_tsquery('simple', $4)
                     ORDER BY s.id, rank DESC, c.turn ASC
                 ) best
                 ORDER BY rank DESC, updated_at DESC, id ASC
                 LIMIT $5",
                &[&ws_id, &topic, &project, &normalized_query, &limit_i64],
            )
            .await
            .map_err(Self::map_pg_err)?;

        Ok(rows
            .into_iter()
            .enumerate()
            .map(|(idx, r)| {
                let text: String = r.get("text");
                SessionSearchHit {
                    id: r.get("id"),
                    workspace_id: r.get("workspace_id"),
                    title: r.get("title"),
                    kind: "session".to_string(),
                    author: r.get("shared_by"),
                    date: r.get("updated_at"),
                    turn: r.get("turn"),
                    excerpt: build_excerpt(&text, &terms),
                    agent: r.get("agent"),
                    projects: r.get("projects"),
                    score: 1.0 / (RRF_K + (idx as f64) + 1.0),
                }
            })
            .collect())
    }

    async fn list_brief_notes(
        &self,
        ws_id: &str,
        project: Option<&str>,
        per_category_limit: usize,
    ) -> Result<BriefNotes, StoreError> {
        let client = self.client().await?;
        let project = project.map(str::trim).filter(|s| !s.is_empty());
        let limit_i64 = per_category_limit.clamp(1, 200) as i64;
        let rows = client
            .query(
                "WITH categorized AS (
                     SELECT id, workspace_id, title, description, body, kind, topics, tags, projects,
                            status, author, confirmations, version, supersedes, verified_at, created_at, updated_at,
                            CASE
                                WHEN lower(kind) IN ('rule', 'convention', 'policy') THEN 'rule'
                                WHEN lower(kind) IN ('decision', 'adr') THEN 'decision'
                                WHEN lower(kind) IN ('gotcha', 'pitfall', 'warning', 'bug', 'problem', 'known_problem') THEN 'problem'
                            END AS brief_cat,
                            ($2::text IS NOT NULL AND EXISTS (
                                SELECT 1 FROM unnest(projects) AS p WHERE lower(p) = lower($2)
                            )) AS proj_match
                     FROM notes
                     WHERE workspace_id = $1
                       AND status = 'active'
                       AND lower(kind) IN (
                           'rule', 'convention', 'policy',
                           'decision', 'adr',
                           'gotcha', 'pitfall', 'warning', 'bug', 'problem', 'known_problem'
                       )
                       AND (
                           $2::text IS NULL
                           OR cardinality(projects) = 0
                           OR EXISTS (SELECT 1 FROM unnest(projects) AS p WHERE lower(p) = lower($2))
                       )
                 ),
                 ranked AS (
                     SELECT *,
                            ROW_NUMBER() OVER (
                                PARTITION BY brief_cat
                                ORDER BY proj_match DESC,
                                         (verified_at IS NOT NULL) DESC,
                                         confirmations DESC,
                                         updated_at DESC,
                                         id ASC
                            ) AS rn
                     FROM categorized
                 )
                 SELECT id, workspace_id, title, description, body, kind, topics, tags, projects,
                        status, author, confirmations, version, supersedes, verified_at, created_at, updated_at,
                        brief_cat
                 FROM ranked
                 WHERE rn <= $3
                 ORDER BY brief_cat ASC, rn ASC",
                &[&ws_id, &project, &limit_i64],
            )
            .await
            .map_err(Self::map_pg_err)?;

        let mut out = BriefNotes::default();
        for row in &rows {
            let cat: String = row.get("brief_cat");
            let note = Self::row_to_note(row);
            match cat.as_str() {
                "rule" => out.rules.push(note),
                "decision" => out.decisions.push(note),
                "problem" => out.problems.push(note),
                _ => {}
            }
        }
        Ok(out)
    }

    async fn list_recent_sessions(
        &self,
        ws_id: &str,
        project: Option<&str>,
        limit: usize,
    ) -> Result<Vec<BriefSessionRow>, StoreError> {
        let client = self.client().await?;
        let project = project.map(str::trim).filter(|s| !s.is_empty());
        let limit_i64 = limit.clamp(1, 50) as i64;
        let rows = client
            .query(
                "SELECT id, title, summary, shared_by, agent, updated_at,
                        (turns -> -1 ->> 'text') AS last_turn_text
                 FROM shared_sessions
                 WHERE workspace_id = $1
                   AND ($2::text IS NULL OR EXISTS (SELECT 1 FROM unnest(projects) AS p WHERE lower(p) = lower($2)))
                 ORDER BY updated_at DESC, id DESC
                 LIMIT $3",
                &[&ws_id, &project, &limit_i64],
            )
            .await
            .map_err(Self::map_pg_err)?;
        Ok(rows
            .into_iter()
            .map(|r| BriefSessionRow {
                id: r.get("id"),
                title: r.get("title"),
                summary: r.get("summary"),
                author: r.get("shared_by"),
                agent: r.get("agent"),
                updated_at: r.get("updated_at"),
                last_turn_text: r.get("last_turn_text"),
            })
            .collect())
    }

    async fn get_workspace_assets(&self, ws_id: &str) -> Result<WorkspaceAssetsBundle, StoreError> {
        if self.get_workspace(ws_id).await?.is_none() {
            return Err(StoreError::NotFound(format!("workspace '{ws_id}' not found")));
        }
        let client = self.client().await?;
        let inst_row = client
            .query_opt(
                "SELECT workspace_id, content, version, updated_by, updated_at
                 FROM workspace_instructions
                 WHERE workspace_id = $1",
                &[&ws_id],
            )
            .await
            .map_err(Self::map_pg_err)?;
        let instructions = inst_row
            .as_ref()
            .map(Self::row_to_workspace_instructions)
            .unwrap_or_else(|| default_workspace_instructions(ws_id));

        let skill_rows = client
            .query(
                "SELECT workspace_id, name, description, files, version, updated_by, created_at, updated_at
                 FROM workspace_skills
                 WHERE workspace_id = $1
                 ORDER BY name ASC",
                &[&ws_id],
            )
            .await
            .map_err(Self::map_pg_err)?;
        let mut skills = Vec::with_capacity(skill_rows.len());
        for row in &skill_rows {
            skills.push(Self::row_to_workspace_skill(row)?);
        }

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
        let client = self.client().await?;
        let row = client
            .query_one(
                "INSERT INTO workspace_instructions (workspace_id, content, version, updated_by, updated_at)
                 VALUES ($1, $2, 1, $3, now())
                 ON CONFLICT (workspace_id) DO UPDATE
                 SET content = EXCLUDED.content,
                     version = workspace_instructions.version + 1,
                     updated_by = EXCLUDED.updated_by,
                     updated_at = now()
                 RETURNING workspace_id, content, version, updated_by, updated_at",
                &[&ws_id, &content, &actor],
            )
            .await
            .map_err(Self::map_pg_err)?;
        Ok(Self::row_to_workspace_instructions(&row))
    }

    async fn upsert_workspace_skill(
        &self,
        ws_id: &str,
        name: String,
        description: String,
        files: BTreeMap<String, String>,
        actor: &str,
    ) -> Result<WorkspaceSkill, StoreError> {
        let client = self.client().await?;
        let files_val = serde_json::to_value(&files)
            .map_err(|e| StoreError::Internal(anyhow!("encoding workspace skill files: {e}")))?;
        let row = client
            .query_one(
                "INSERT INTO workspace_skills (workspace_id, name, description, files, version, updated_by, created_at, updated_at)
                 VALUES ($1, $2, $3, $4, 1, $5, now(), now())
                 ON CONFLICT (workspace_id, name) DO UPDATE
                 SET description = EXCLUDED.description,
                     files = EXCLUDED.files,
                     version = workspace_skills.version + 1,
                     updated_by = EXCLUDED.updated_by,
                     updated_at = now()
                 RETURNING workspace_id, name, description, files, version, updated_by, created_at, updated_at",
                &[&ws_id, &name, &description, &files_val, &actor],
            )
            .await
            .map_err(Self::map_pg_err)?;
        Self::row_to_workspace_skill(&row)
    }

    async fn delete_workspace_skill(&self, ws_id: &str, name: &str) -> Result<bool, StoreError> {
        let client = self.client().await?;
        let affected = client
            .execute(
                "DELETE FROM workspace_skills WHERE workspace_id = $1 AND name = $2",
                &[&ws_id, &name],
            )
            .await
            .map_err(Self::map_pg_err)?;
        Ok(affected > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rustls_connector_builds_and_accepts_dns_and_ip() {
        let mut tls = MakeRustlsConnect::new(false).expect("build rustls connector");
        assert!(
            <MakeRustlsConnect as MakeTlsConnect<tokio::net::TcpStream>>::make_tls_connect(
                &mut tls,
                "db.example.com"
            )
            .is_ok()
        );
        assert!(
            <MakeRustlsConnect as MakeTlsConnect<tokio::net::TcpStream>>::make_tls_connect(
                &mut tls,
                "127.0.0.1"
            )
            .is_ok()
        );

        let direct = MakeRustlsConnect::new(true).expect("build direct ALPN rustls connector");
        assert_eq!(direct.config.alpn_protocols, vec![b"postgresql".to_vec()]);
    }

    #[test]
    fn dsn_parses_sslmode_require() {
        let cfg: PgConfig = "postgres://frag:pass@db.example.com:5432/frag?sslmode=require"
            .parse()
            .expect("valid pg dsn");
        assert_eq!(cfg.get_ssl_mode(), SslMode::Require);
    }
}
