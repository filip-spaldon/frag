//! Axum HTTP API router, Gate 2 firewall enforcement, auth middleware helpers,
//! and end-to-end HTTP integration tests.

use crate::auth::{
    LoginRateLimiter, SESSION_COOKIE_NAME, SESSION_TTL_SECS, build_clear_session_cookie,
    build_session_cookie, client_ip_from_request, constant_time_eq, extract_bearer, extract_cookie,
    generate_lock_token, generate_session_token, generate_workspace_token, hash_password,
    sha256_hex, verify_dummy_password, verify_password,
};
use crate::embed::Embedder;
use crate::model::{
    AdminUser, AuthContext, NoteRecord, Role, SessionTurn, StoredSharedSession, TokenRecord,
    WebSession, Workspace, deserialize_extra_patterns, deserialize_opt_extra_patterns,
    normalize_string_list, normalize_workspace_id, validate_auto_publish, validate_extra_patterns,
    validate_secret_policy,
};
use crate::store::{
    HubStore, NewNoteInput, NoteFilter, NoteUpdateInput, SearchQuery, SessionUpdateInput,
    StoreError, WorkspacePatch,
};
use axum::extract::connect_info::MockConnectInfo;
use axum::extract::{ConnectInfo, DefaultBodyLimit, FromRequestParts, Path, Query, State};
use axum::http::header::{
    CONTENT_SECURITY_POLICY, CONTENT_TYPE, HOST, RETRY_AFTER, SET_COOKIE,
    X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use chrono::{DateTime, Duration, Utc};
use frag_privacy::{CustomRule, Finding, Firewall, ScanOptions, ScanPolicy};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::convert::Infallible;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use uuid::Uuid;

const ADMIN_HTML: &str = include_str!("../assets/admin.html");
const DEFAULT_LOCK_TTL_SECS: u64 = 900;
const MIN_LOCK_TTL_SECS: u64 = 1;
const MAX_LOCK_TTL_SECS: u64 = 86_400;
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024; // 8 MiB

/// Shared application state injected into every Axum handler.
#[derive(Clone)]
pub struct AppState {
    pub store: Arc<dyn HubStore>,
    pub embedder: Arc<Embedder>,
    pub rate_limiter: Arc<LoginRateLimiter>,
    pub public_url: Option<String>,
    pub bind_addr: String,
    pub no_admin_ui: bool,
    pub bootstrap_secret: Option<String>,
    pub trust_proxy: bool,
}

struct MaybeConnectInfo(Option<SocketAddr>);

impl<S> FromRequestParts<S> for MaybeConnectInfo
where
    S: Send + Sync,
{
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        if let Some(ConnectInfo(addr)) = parts.extensions.get::<ConnectInfo<SocketAddr>>() {
            return Ok(Self(Some(*addr)));
        }
        if let Some(MockConnectInfo(addr)) = parts.extensions.get::<MockConnectInfo<SocketAddr>>() {
            return Ok(Self(Some(*addr)));
        }
        Ok(Self(None))
    }
}

fn is_valid_port(port: &str) -> bool {
    !port.is_empty()
        && port.len() <= 5
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|p| p > 0)
}

fn is_valid_rfc_hostname(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    if host.parse::<Ipv4Addr>().is_ok() {
        return true;
    }
    for label in host.split('.') {
        if label.is_empty() || label.len() > 63 {
            return false;
        }
        let bytes = label.as_bytes();
        if !bytes[0].is_ascii_alphanumeric() || !bytes[bytes.len() - 1].is_ascii_alphanumeric() {
            return false;
        }
        if !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
        {
            return false;
        }
    }
    true
}

/// Validates an HTTP `Host` header value as strict RFC hostname / IPv4 / `[IPv6]` with optional `:port`.
fn is_valid_host_header(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > 255 {
        return false;
    }
    if !raw.bytes().all(|b| (0x21..=0x7e).contains(&b))
        || raw
            .bytes()
            .any(|b| matches!(b, b'/' | b'\\' | b'@' | b'?' | b'#'))
    {
        return false;
    }

    if let Some(rest) = raw.strip_prefix('[') {
        let Some((addr, after)) = rest.split_once(']') else {
            return false;
        };
        if addr.parse::<Ipv6Addr>().is_err() {
            return false;
        }
        if after.is_empty() {
            return true;
        }
        return after.strip_prefix(':').is_some_and(is_valid_port);
    }

    if raw.contains('[') || raw.contains(']') {
        return false;
    }
    match raw.split_once(':') {
        Some((host, port)) => !port.contains(':') && is_valid_port(port) && is_valid_rfc_hostname(host),
        None => is_valid_rfc_hostname(raw),
    }
}

impl AppState {
    fn secure_cookies(&self, headers: &HeaderMap) -> bool {
        if let Some(url) = &self.public_url
            && url.trim().starts_with("https://")
        {
            return true;
        }
        if self.trust_proxy {
            return headers
                .get_all("x-forwarded-proto")
                .iter()
                .rev()
                .filter_map(|v| v.to_str().ok())
                .flat_map(|v| v.rsplit(','))
                .map(str::trim)
                .find(|s| !s.is_empty())
                .is_some_and(|p| p.eq_ignore_ascii_case("https"));
        }
        false
    }

    fn effective_base_url(&self, headers: &HeaderMap) -> String {
        if let Some(url) = &self.public_url {
            let trimmed = url.trim().trim_end_matches('/');
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        if let Some(host) = headers
            .get(HOST)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|h| is_valid_host_header(h))
        {
            let scheme = if self.secure_cookies(headers) {
                "https"
            } else {
                "http"
            };
            return format!("{scheme}://{host}");
        }
        format!("http://{}", self.bind_addr)
    }
}

/// Builds the full Axum HTTP router for `frag-server`.
pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(admin_ui_handler))
        .route("/admin", get(admin_ui_handler))
        .route("/health", get(health_handler))
        // Admin auth & setup
        .route("/admin/api/setup", post(setup_handler))
        .route("/admin/api/login", post(login_handler))
        .route("/admin/api/token-login", post(token_login_handler))
        .route("/admin/api/logout", post(logout_handler))
        .route("/admin/api/me", get(me_handler))
        // Admin workspaces, tokens, audit, firewall test, system
        .route(
            "/admin/api/workspaces",
            get(list_workspaces_handler).post(create_workspace_handler),
        )
        .route("/admin/api/workspaces/{ws}", patch(patch_workspace_handler))
        .route(
            "/admin/api/workspaces/{ws}/tokens",
            get(list_tokens_handler).post(create_token_handler),
        )
        .route(
            "/admin/api/workspaces/{ws}/tokens/{id}",
            delete(revoke_token_handler),
        )
        .route("/admin/api/workspaces/{ws}/audit", get(list_audit_handler))
        .route(
            "/admin/api/workspaces/{ws}/firewall/test",
            post(firewall_test_handler),
        )
        .route("/admin/api/system", get(system_handler))
        .route("/admin/api/system/reindex", post(reindex_handler))
        // Workspace knowledge API (/v1)
        .route(
            "/v1/workspaces/{ws}/notes",
            get(list_notes_handler).post(create_note_handler),
        )
        .route(
            "/v1/workspaces/{ws}/notes/{id}",
            get(get_note_handler)
                .put(update_note_handler)
                .delete(delete_note_handler),
        )
        .route(
            "/v1/workspaces/{ws}/notes/{id}/verify",
            post(verify_note_handler),
        )
        .route("/v1/workspaces/{ws}/search", post(search_notes_handler))
        .route("/v1/workspaces/{ws}/topics", get(list_topics_handler))
        .route(
            "/v1/workspaces/{ws}/topics/{slug}/brief",
            get(topic_brief_handler),
        )
        // Shared sessions API with exclusive single-editor lease locks
        .route(
            "/v1/workspaces/{ws}/sessions",
            get(list_sessions_handler).post(create_session_handler),
        )
        .route(
            "/v1/workspaces/{ws}/sessions/{id}",
            get(get_session_handler).put(update_session_handler),
        )
        .route(
            "/v1/workspaces/{ws}/sessions/{id}/lock",
            post(lock_session_handler),
        )
        .route(
            "/v1/workspaces/{ws}/sessions/{id}/unlock",
            post(unlock_session_handler),
        )
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state)
}

/* ==================== ERROR HANDLING ==================== */

struct ApiError {
    status: StatusCode,
    body: Value,
    retry_after: Option<u64>,
}

impl ApiError {
    fn simple(status: StatusCode, code: &str, message: impl Into<String>) -> Self {
        Self {
            status,
            body: json!({ "error": code, "message": message.into() }),
            retry_after: None,
        }
    }

    fn bad_request(message: impl Into<String>) -> Self {
        Self::simple(StatusCode::BAD_REQUEST, "bad_request", message)
    }

    fn unauthorized(message: impl Into<String>) -> Self {
        Self::simple(StatusCode::UNAUTHORIZED, "unauthorized", message)
    }

    fn forbidden(message: impl Into<String>) -> Self {
        Self::simple(StatusCode::FORBIDDEN, "forbidden", message)
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self::simple(StatusCode::NOT_FOUND, "not_found", message)
    }

    fn conflict(code: &str, message: impl Into<String>) -> Self {
        Self::simple(StatusCode::CONFLICT, code, message)
    }

    fn rate_limited(retry_after_secs: u64) -> Self {
        Self {
            status: StatusCode::TOO_MANY_REQUESTS,
            body: json!({
                "error": "rate_limited",
                "message": "too many failed authentication attempts",
                "retry_after_secs": retry_after_secs
            }),
            retry_after: Some(retry_after_secs),
        }
    }

    fn secret_detected(findings: Vec<Finding>) -> Self {
        Self {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            body: json!({
                "error": "secret_detected",
                "findings": findings
            }),
            retry_after: None,
        }
    }
}

impl From<StoreError> for ApiError {
    fn from(err: StoreError) -> Self {
        match err {
            StoreError::AlreadyExists(msg) => ApiError::conflict("already_exists", msg),
            StoreError::NotFound(msg) => ApiError::not_found(msg),
            StoreError::Forbidden(msg) => ApiError::forbidden(msg),
            StoreError::VersionConflict { current_version } => Self {
                status: StatusCode::CONFLICT,
                body: json!({
                    "error": "version_conflict",
                    "message": format!("version conflict (current version: {current_version})"),
                    "current_version": current_version
                }),
                retry_after: None,
            },
            StoreError::SessionLocked {
                locked_by,
                lock_expires_at,
            } => Self {
                status: StatusCode::LOCKED,
                body: json!({
                    "error": "session_locked",
                    "locked_by": locked_by,
                    "lock_expires_at": lock_expires_at
                }),
                retry_after: None,
            },
            StoreError::Internal(e) => {
                tracing::error!("internal store error: {e:#}");
                ApiError::simple(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    "internal server error",
                )
            }
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut resp = (self.status, Json(self.body)).into_response();
        if let Some(secs) = self.retry_after
            && let Ok(hv) = HeaderValue::from_str(&secs.to_string())
        {
            resp.headers_mut().insert(RETRY_AFTER, hv);
        }
        resp
    }
}

/* ==================== AUTH HELPERS ==================== */

async fn resolve_auth(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Option<AuthContext>, ApiError> {
    if let Some(bearer) = extract_bearer(headers) {
        let hash = sha256_hex(&bearer);
        let Some(tok) = state.store.find_token_by_hash(&hash).await? else {
            return Err(ApiError::unauthorized("invalid workspace token"));
        };
        let now = Utc::now();
        if !tok.is_active(now) {
            return Err(ApiError::unauthorized("token revoked or expired"));
        }
        let _ = state.store.touch_token_last_used(&tok.id, now).await;
        return Ok(Some(AuthContext {
            actor: tok.actor,
            role: tok.role,
            workspace_id: Some(tok.workspace_id),
        }));
    }

    if let Some(cookie_val) = extract_cookie(headers, SESSION_COOKIE_NAME) {
        let hash = sha256_hex(&cookie_val);
        if let Some(sess) = state.store.get_web_session(&hash).await? {
            return Ok(Some(AuthContext {
                actor: sess.username,
                role: sess.role,
                workspace_id: sess.workspace_id,
            }));
        }
    }

    Ok(None)
}

async fn require_auth(state: &AppState, headers: &HeaderMap) -> Result<AuthContext, ApiError> {
    resolve_auth(state, headers)
        .await?
        .ok_or_else(|| ApiError::unauthorized("authentication required"))
}

fn require_global_admin(auth: &AuthContext) -> Result<(), ApiError> {
    if !auth.is_global_admin() {
        return Err(ApiError::forbidden("global admin privileges required"));
    }
    Ok(())
}

fn require_ws_read(auth: &AuthContext, ws: &str) -> Result<(), ApiError> {
    if !auth.can_access_workspace(ws) {
        return Err(ApiError::forbidden("workspace access denied"));
    }
    Ok(())
}

fn require_ws_write(auth: &AuthContext, ws: &str) -> Result<(), ApiError> {
    if !auth.can_write_workspace(ws) {
        return Err(ApiError::forbidden("write role (rw or admin) required"));
    }
    Ok(())
}

fn require_ws_admin(auth: &AuthContext, ws: &str) -> Result<(), ApiError> {
    if !auth.can_admin_workspace(ws) {
        return Err(ApiError::forbidden("admin role required for workspace"));
    }
    Ok(())
}

async fn load_workspace(state: &AppState, ws_id: &str) -> Result<Workspace, ApiError> {
    state
        .store
        .get_workspace(ws_id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("workspace '{ws_id}' not found")))
}

fn workspace_firewall(ws: &Workspace) -> Firewall {
    Firewall::new(ScanOptions {
        extra_patterns: ws.extra_patterns.clone(),
        detect_high_entropy: true,
        strip_local_paths: true,
        strip_origin_session: true,
    })
}

fn effective_scan_policy(ws: &Workspace, redact_requested: bool) -> ScanPolicy {
    if redact_requested || ws.secret_policy == "redact" {
        ScanPolicy::Redact
    } else {
        ScanPolicy::Strict
    }
}

fn with_cookie(status: StatusCode, body: Value, cookie_header: String) -> Response {
    let mut resp = (status, Json(body)).into_response();
    if let Ok(hv) = HeaderValue::from_str(&cookie_header) {
        resp.headers_mut().insert(SET_COOKIE, hv);
    }
    resp
}

/* ==================== UI & HEALTH ==================== */

async fn admin_ui_handler(State(state): State<AppState>) -> Response {
    if state.no_admin_ui {
        return ApiError::not_found("admin UI disabled").into_response();
    }
    let mut resp = (StatusCode::OK, ADMIN_HTML).into_response();
    resp.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    resp.headers_mut().insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'",
        ),
    );
    resp.headers_mut()
        .insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    resp.headers_mut()
        .insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    resp
}

async fn health_handler(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let setup_complete = state.store.is_setup_complete().await?;
    let emb = state.embedder.status();
    Ok(Json(json!({
        "ok": true,
        "db": state.store.db_kind(),
        "pgvector": state.store.has_pgvector(),
        "embedder": {
            "configured": emb.configured,
            "model": emb.model
        },
        "setup_complete": setup_complete
    })))
}

/* ==================== ADMIN AUTH & SETUP ==================== */

#[derive(Deserialize)]
struct SetupRequest {
    username: String,
    password: String,
    #[serde(default)]
    bootstrap_secret: Option<String>,
    #[serde(default)]
    workspace_id: Option<String>,
    #[serde(default)]
    workspace_name: Option<String>,
    #[serde(default)]
    secret_policy: Option<String>,
    #[serde(default)]
    auto_publish: Option<String>,
}

async fn setup_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<SetupRequest>,
) -> Result<Response, ApiError> {
    if state.store.is_setup_complete().await? {
        return Err(ApiError::conflict(
            "setup_already_complete",
            "initial setup has already been completed",
        ));
    }

    if let Some(expected) = state.bootstrap_secret.as_deref() {
        let body_ok = req
            .bootstrap_secret
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| constant_time_eq(s, expected));
        let header_ok = headers
            .get("x-frag-bootstrap")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .is_some_and(|s| constant_time_eq(s, expected));
        if !(body_ok | header_ok) {
            return Err(ApiError::forbidden(
                "valid bootstrap secret required for initial setup",
            ));
        }
    }

    let username = req.username.trim().to_string();
    if username.is_empty() || username.len() > 64 {
        return Err(ApiError::bad_request(
            "username must be 1..=64 non-whitespace characters",
        ));
    }
    if req.password.len() < 8 {
        return Err(ApiError::bad_request(
            "password must be at least 8 characters",
        ));
    }

    let now = Utc::now();
    let initial_ws = if let Some(raw_id) = req
        .workspace_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let ws_id = normalize_workspace_id(raw_id).map_err(ApiError::bad_request)?;
        let ws_name = req
            .workspace_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&ws_id)
            .to_string();
        let secret_policy = match req.secret_policy.as_deref() {
            Some(p) if !p.trim().is_empty() => {
                validate_secret_policy(p).map_err(ApiError::bad_request)?
            }
            _ => "strict".to_string(),
        };
        let auto_publish = match req.auto_publish.as_deref() {
            Some(a) if !a.trim().is_empty() => {
                validate_auto_publish(a).map_err(ApiError::bad_request)?
            }
            _ => "live".to_string(),
        };
        Some(Workspace {
            id: ws_id,
            name: ws_name,
            secret_policy,
            auto_publish,
            extra_patterns: Vec::new(),
            embed_model: state.embedder.default_model().to_string(),
            created_at: now,
            updated_at: now,
        })
    } else {
        None
    };

    let password_hash = hash_password(&req.password)
        .map_err(|e| ApiError::from(StoreError::Internal(e)))?;
    let ws_id_out = initial_ws.as_ref().map(|w| w.id.clone());

    state
        .store
        .create_initial_admin(
            AdminUser {
                username: username.clone(),
                password_hash,
                created_at: now,
            },
            initial_ws,
        )
        .await
        .map_err(|e| match e {
            StoreError::AlreadyExists(_) => ApiError::conflict(
                "setup_already_complete",
                "initial setup has already been completed",
            ),
            other => ApiError::from(other),
        })?;

    if let Some(ref ws_id) = ws_id_out {
        let _ = state
            .store
            .record_audit(
                Some(ws_id),
                &username,
                "workspace_created",
                Some(ws_id),
                json!({ "initial_setup": true }),
            )
            .await;
    }

    let (raw_cookie, session_hash) = generate_session_token();
    state
        .store
        .create_web_session(WebSession {
            session_hash,
            username: username.clone(),
            role: Role::Admin,
            workspace_id: None,
            token_id: None,
            expires_at: now + Duration::seconds(SESSION_TTL_SECS as i64),
            created_at: now,
        })
        .await?;

    let cookie = build_session_cookie(&raw_cookie, SESSION_TTL_SECS, state.secure_cookies(&headers));
    Ok(with_cookie(
        StatusCode::CREATED,
        json!({
            "username": username,
            "workspace_id": ws_id_out
        }),
        cookie,
    ))
}

#[derive(Deserialize)]
struct LoginRequest {
    username: String,
    password: String,
}

async fn login_handler(
    State(state): State<AppState>,
    MaybeConnectInfo(peer): MaybeConnectInfo,
    headers: HeaderMap,
    Json(req): Json<LoginRequest>,
) -> Result<Response, ApiError> {
    let ip = client_ip_from_request(&headers, peer, state.trust_proxy);
    let username = req.username.trim();
    let rate_id = format!("user:{}", username.to_ascii_lowercase());
    if let Err(retry) = state.rate_limiter.check(&ip, &rate_id) {
        return Err(ApiError::rate_limited(retry));
    }

    let admin = state.store.get_admin(username).await?;
    let valid = match &admin {
        Some(user) => verify_password(&req.password, &user.password_hash),
        None => {
            verify_dummy_password(&req.password);
            false
        }
    };

    if !valid {
        state.rate_limiter.record_failure(&ip, &rate_id);
        return Err(ApiError::unauthorized("invalid username or password"));
    }

    state.rate_limiter.record_success(&ip, &rate_id);
    let now = Utc::now();
    let (raw_cookie, session_hash) = generate_session_token();
    state
        .store
        .create_web_session(WebSession {
            session_hash,
            username: username.to_string(),
            role: Role::Admin,
            workspace_id: None,
            token_id: None,
            expires_at: now + Duration::seconds(SESSION_TTL_SECS as i64),
            created_at: now,
        })
        .await?;

    let cookie = build_session_cookie(&raw_cookie, SESSION_TTL_SECS, state.secure_cookies(&headers));
    Ok(with_cookie(
        StatusCode::OK,
        json!({
            "username": username,
            "role": "admin"
        }),
        cookie,
    ))
}

#[derive(Deserialize)]
struct TokenLoginRequest {
    token: String,
}

async fn token_login_handler(
    State(state): State<AppState>,
    MaybeConnectInfo(peer): MaybeConnectInfo,
    headers: HeaderMap,
    Json(req): Json<TokenLoginRequest>,
) -> Result<Response, ApiError> {
    let ip = client_ip_from_request(&headers, peer, state.trust_proxy);
    let raw = req.token.trim();
    let tok_prefix: String = raw.chars().take(12).collect();
    let rate_id = if tok_prefix.is_empty() {
        "token:empty".to_string()
    } else {
        format!("token:{}", &sha256_hex(&tok_prefix)[..16])
    };
    if let Err(retry) = state.rate_limiter.check(&ip, &rate_id) {
        return Err(ApiError::rate_limited(retry));
    }

    if raw.is_empty() {
        state.rate_limiter.record_failure(&ip, &rate_id);
        return Err(ApiError::unauthorized("invalid workspace token"));
    }

    let hash = sha256_hex(raw);
    let Some(tok) = state.store.find_token_by_hash(&hash).await? else {
        state.rate_limiter.record_failure(&ip, &rate_id);
        return Err(ApiError::unauthorized("invalid workspace token"));
    };

    let now = Utc::now();
    if !tok.is_active(now) {
        state.rate_limiter.record_failure(&ip, &rate_id);
        return Err(ApiError::unauthorized("token revoked or expired"));
    }

    state.rate_limiter.record_success(&ip, &rate_id);
    let _ = state.store.touch_token_last_used(&tok.id, now).await;

    let session_exp = match tok.expires_at {
        Some(exp) => exp.min(now + Duration::seconds(SESSION_TTL_SECS as i64)),
        None => now + Duration::seconds(SESSION_TTL_SECS as i64),
    };
    let (raw_cookie, session_hash) = generate_session_token();
    state
        .store
        .create_web_session(WebSession {
            session_hash,
            username: tok.actor.clone(),
            role: tok.role,
            workspace_id: Some(tok.workspace_id.clone()),
            token_id: Some(tok.id.clone()),
            expires_at: session_exp,
            created_at: now,
        })
        .await?;

    let cookie = build_session_cookie(&raw_cookie, SESSION_TTL_SECS, state.secure_cookies(&headers));
    Ok(with_cookie(
        StatusCode::OK,
        json!({
            "username": tok.actor,
            "role": tok.role.as_str(),
            "workspace_id": tok.workspace_id
        }),
        cookie,
    ))
}

async fn logout_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    if let Some(cookie_val) = extract_cookie(&headers, SESSION_COOKIE_NAME) {
        let hash = sha256_hex(&cookie_val);
        let _ = state.store.delete_web_session(&hash).await;
    }
    let clear = build_clear_session_cookie(state.secure_cookies(&headers));
    Ok(with_cookie(StatusCode::OK, json!({ "ok": true }), clear))
}

async fn me_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let setup_complete = state.store.is_setup_complete().await?;
    let auth = resolve_auth(&state, &headers).await.ok().flatten();

    let body = match auth {
        Some(ctx) => json!({
            "authenticated": true,
            "username": ctx.actor,
            "role": ctx.role.as_str(),
            "workspace_id": ctx.workspace_id,
            "setup_complete": setup_complete
        }),
        None => json!({
            "authenticated": false,
            "username": null,
            "role": null,
            "workspace_id": null,
            "setup_complete": setup_complete
        }),
    };
    Ok(Json(body))
}

/* ==================== ADMIN WORKSPACES, TOKENS, AUDIT, SYSTEM ==================== */

async fn list_workspaces_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let auth = require_auth(&state, &headers).await?;
    let scoped = if auth.is_global_admin() {
        None
    } else {
        Some(
            auth.workspace_id
                .as_deref()
                .ok_or_else(|| ApiError::forbidden("workspace access denied"))?,
        )
    };
    let workspaces = state.store.list_workspaces(scoped).await?;
    Ok(Json(json!({ "workspaces": workspaces })))
}

#[derive(Deserialize)]
struct CreateWorkspaceRequest {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    secret_policy: Option<String>,
    #[serde(default)]
    auto_publish: Option<String>,
    #[serde(default, deserialize_with = "deserialize_extra_patterns")]
    extra_patterns: Vec<CustomRule>,
    #[serde(default)]
    embed_model: Option<String>,
}

async fn create_workspace_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateWorkspaceRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let auth = require_auth(&state, &headers).await?;
    require_global_admin(&auth)?;

    let id = normalize_workspace_id(&req.id).map_err(ApiError::bad_request)?;
    let name = req
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&id)
        .to_string();
    let secret_policy = match req.secret_policy.as_deref() {
        Some(p) if !p.trim().is_empty() => validate_secret_policy(p).map_err(ApiError::bad_request)?,
        _ => "strict".to_string(),
    };
    let auto_publish = match req.auto_publish.as_deref() {
        Some(a) if !a.trim().is_empty() => validate_auto_publish(a).map_err(ApiError::bad_request)?,
        _ => "live".to_string(),
    };
    validate_extra_patterns(&req.extra_patterns).map_err(ApiError::bad_request)?;

    let embed_model = req
        .embed_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| state.embedder.default_model().to_string());

    let now = Utc::now();
    let summary = state
        .store
        .create_workspace(Workspace {
            id: id.clone(),
            name,
            secret_policy: secret_policy.clone(),
            auto_publish: auto_publish.clone(),
            extra_patterns: req.extra_patterns,
            embed_model,
            created_at: now,
            updated_at: now,
        })
        .await?;

    let _ = state
        .store
        .record_audit(
            Some(&id),
            &auth.actor,
            "workspace_created",
            Some(&id),
            json!({ "secret_policy": secret_policy, "auto_publish": auto_publish }),
        )
        .await;

    Ok((StatusCode::CREATED, Json(json!(summary))))
}

#[derive(Deserialize)]
struct PatchWorkspaceRequest {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    secret_policy: Option<String>,
    #[serde(default)]
    auto_publish: Option<String>,
    #[serde(default, deserialize_with = "deserialize_opt_extra_patterns")]
    extra_patterns: Option<Vec<CustomRule>>,
    #[serde(default)]
    embed_model: Option<String>,
}

async fn patch_workspace_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(ws): Path<String>,
    Json(req): Json<PatchWorkspaceRequest>,
) -> Result<Json<Value>, ApiError> {
    let auth = require_auth(&state, &headers).await?;
    require_ws_admin(&auth, &ws)?;

    let name = match req.name {
        Some(n) => {
            let trimmed = n.trim().to_string();
            if trimmed.is_empty() {
                return Err(ApiError::bad_request("workspace name cannot be empty"));
            }
            Some(trimmed)
        }
        None => None,
    };
    let secret_policy = req
        .secret_policy
        .as_deref()
        .map(validate_secret_policy)
        .transpose()
        .map_err(ApiError::bad_request)?;
    let auto_publish = req
        .auto_publish
        .as_deref()
        .map(validate_auto_publish)
        .transpose()
        .map_err(ApiError::bad_request)?;
    if let Some(ref patterns) = req.extra_patterns {
        validate_extra_patterns(patterns).map_err(ApiError::bad_request)?;
    }

    let summary = state
        .store
        .patch_workspace(
            &ws,
            WorkspacePatch {
                name,
                secret_policy: secret_policy.clone(),
                auto_publish: auto_publish.clone(),
                extra_patterns: req.extra_patterns,
                embed_model: req.embed_model.map(|m| m.trim().to_string()),
            },
        )
        .await?;

    let _ = state
        .store
        .record_audit(
            Some(&ws),
            &auth.actor,
            "workspace_updated",
            Some(&ws),
            json!({
                "secret_policy": summary.secret_policy,
                "auto_publish": summary.auto_publish,
                "extra_pattern_count": summary.extra_patterns.len()
            }),
        )
        .await;

    Ok(Json(json!(summary)))
}

async fn list_tokens_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(ws): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let auth = require_auth(&state, &headers).await?;
    require_ws_admin(&auth, &ws)?;
    let tokens = state.store.list_tokens(&ws).await?;
    Ok(Json(json!({ "tokens": tokens })))
}

#[derive(Deserialize)]
struct CreateTokenRequest {
    #[serde(alias = "username", alias = "label")]
    actor: String,
    role: String,
    #[serde(default)]
    expires_days: Option<u32>,
}

async fn create_token_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(ws): Path<String>,
    Json(req): Json<CreateTokenRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let auth = require_auth(&state, &headers).await?;
    require_ws_admin(&auth, &ws)?;
    let _ = load_workspace(&state, &ws).await?;

    let actor = req.actor.trim().to_string();
    if actor.is_empty() || actor.len() > 64 {
        return Err(ApiError::bad_request("actor must be 1..=64 characters"));
    }
    let role = Role::parse(&req.role)
        .ok_or_else(|| ApiError::bad_request("role must be 'ro', 'rw', or 'admin'"))?;

    let now = Utc::now();
    let expires_at = req
        .expires_days
        .map(|days| now + Duration::days(i64::from(days.max(1))));

    let (raw_token, prefix, token_hash) = generate_workspace_token();
    let id = Uuid::now_v7().to_string();

    let summary = state
        .store
        .create_token(TokenRecord {
            id: id.clone(),
            workspace_id: ws.clone(),
            actor: actor.clone(),
            role,
            prefix: prefix.clone(),
            token_hash,
            expires_at,
            revoked_at: None,
            last_used_at: None,
            created_at: now,
        })
        .await?;

    let base_url = state.effective_base_url(&headers);
    let join_command =
        format!("frag workspace join {base_url} --workspace {ws} --token {raw_token}");

    let _ = state
        .store
        .record_audit(
            Some(&ws),
            &auth.actor,
            "token_created",
            Some(&id),
            json!({
                "target_actor": actor,
                "role": role.as_str(),
                "prefix": prefix
            }),
        )
        .await;

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "token": raw_token,
            "summary": summary,
            "join_command": join_command
        })),
    ))
}

async fn revoke_token_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((ws, id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let auth = require_auth(&state, &headers).await?;
    require_ws_admin(&auth, &ws)?;

    let revoked = state.store.revoke_token(&ws, &id, Utc::now()).await?;
    if !revoked {
        return Err(ApiError::not_found(format!("token '{id}' not found")));
    }

    let _ = state
        .store
        .record_audit(
            Some(&ws),
            &auth.actor,
            "token_revoked",
            Some(&id),
            json!({}),
        )
        .await;

    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct AuditQuery {
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

async fn list_audit_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(ws): Path<String>,
    Query(q): Query<AuditQuery>,
) -> Result<Json<Value>, ApiError> {
    let auth = require_auth(&state, &headers).await?;
    require_ws_admin(&auth, &ws)?;

    let action = q
        .action
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let limit = q.limit.unwrap_or(100).clamp(1, 1000);
    let events = state.store.list_audit(&ws, action, limit).await?;
    Ok(Json(json!({ "events": events })))
}

#[derive(Deserialize)]
struct FirewallTestRequest {
    text: String,
    #[serde(default)]
    redact: bool,
}

async fn firewall_test_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(ws): Path<String>,
    Json(req): Json<FirewallTestRequest>,
) -> Result<Json<Value>, ApiError> {
    let auth = require_auth(&state, &headers).await?;
    require_ws_read(&auth, &ws)?;
    let workspace = load_workspace(&state, &ws).await?;

    let fw = workspace_firewall(&workspace);
    let policy = if req.redact {
        ScanPolicy::Redact
    } else {
        ScanPolicy::Strict
    };
    let report = fw.scan(&req.text, policy);
    Ok(Json(json!(report)))
}

async fn system_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let auth = require_auth(&state, &headers).await?;
    require_global_admin(&auth)?;

    let counts = state.store.system_counts().await?;
    let emb = state.embedder.status();
    let pending = counts.total_notes.saturating_sub(counts.embedded_notes);
    let db = state.store.db_kind();
    let pgvector = state.store.has_pgvector();
    let extensions: Vec<&str> = if pgvector { vec!["pgvector"] } else { vec![] };

    Ok(Json(json!({
        "db": db,
        "database": db,
        "pgvector": pgvector,
        "extensions": extensions,
        "total_notes": counts.total_notes,
        "embedded_notes": counts.embedded_notes,
        "pending_embeddings": pending,
        "total_sessions": counts.total_sessions,
        "embedder": emb,
        "embedder_enabled": emb.configured,
        "embedder_url": emb.endpoint,
        "embedder_model": emb.model
    })))
}

async fn reindex_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let auth = require_auth(&state, &headers).await?;
    require_global_admin(&auth)?;

    if !state.embedder.is_configured() {
        return Ok(Json(json!({ "reindexed": 0 })));
    }

    let items = state.store.list_notes_for_reindex().await?;
    let mut reindexed = 0usize;
    for (note, ws_model) in items {
        let model_override = if ws_model.trim().is_empty() {
            None
        } else {
            Some(ws_model.as_str())
        };
        let text = format!("{}\n{}\n{}", note.title, note.description, note.body);
        if let Some(vec) = state.embedder.embed_best_effort(&text, model_override).await {
            let model_used = model_override.unwrap_or_else(|| state.embedder.default_model());
            state
                .store
                .update_note_embedding(&note.workspace_id, &note.id, vec, model_used)
                .await?;
            reindexed += 1;
        }
    }

    Ok(Json(json!({ "reindexed": reindexed })))
}

/* ==================== WORKSPACE KNOWLEDGE (/v1) ==================== */

#[derive(Deserialize)]
struct ListNotesQuery {
    #[serde(default)]
    topic: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    since: Option<String>,
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

async fn list_notes_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(ws): Path<String>,
    Query(q): Query<ListNotesQuery>,
) -> Result<Json<Value>, ApiError> {
    let auth = require_auth(&state, &headers).await?;
    require_ws_read(&auth, &ws)?;
    let _ = load_workspace(&state, &ws).await?;

    let since = match q.since.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            let parsed = DateTime::parse_from_rfc3339(raw)
                .map(|dt| dt.with_timezone(&Utc))
                .map_err(|_| ApiError::bad_request("invalid RFC3339 'since' timestamp"))?;
            Some(parsed)
        }
        None => None,
    };

    let default_limit = if since.is_some() { 1000 } else { 200 };
    let notes = state
        .store
        .list_notes(
            &ws,
            NoteFilter {
                topic: q.topic,
                status: q.status,
                since,
                q: q.q,
                limit: q.limit.unwrap_or(default_limit).clamp(1, 1000),
            },
        )
        .await?;

    let cursor = notes
        .iter()
        .map(|n| n.updated_at)
        .max()
        .map(|ts| ts.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true))
        .unwrap_or_default();

    Ok(Json(json!({ "notes": notes, "cursor": cursor })))
}

async fn get_note_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((ws, id)): Path<(String, String)>,
) -> Result<Json<NoteRecord>, ApiError> {
    let auth = require_auth(&state, &headers).await?;
    require_ws_read(&auth, &ws)?;
    let _ = load_workspace(&state, &ws).await?;

    let note = state
        .store
        .get_note(&ws, &id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("note '{id}' not found")))?;
    Ok(Json(note))
}

#[derive(Deserialize)]
struct CreateNoteRequest {
    #[serde(default)]
    id: Option<String>,
    title: String,
    #[serde(default)]
    description: Option<String>,
    body: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    topic: Option<String>,
    #[serde(default)]
    topics: Vec<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    projects: Vec<String>,
    #[serde(default)]
    supersedes: Vec<String>,
    #[serde(default)]
    redact: bool,
}

#[derive(Serialize)]
struct AuditFindingRef {
    field: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    turn: Option<usize>,
    rule: String,
    line: usize,
}

struct NoteScanInput<'a> {
    target_id: Option<&'a str>,
    policy: ScanPolicy,
    title: &'a str,
    description: &'a str,
    body: &'a str,
    topics: &'a [String],
    tags: &'a [String],
    projects: &'a [String],
}

struct NoteScanResult {
    title: String,
    description: String,
    body: String,
    topics: Vec<String>,
    tags: Vec<String>,
    projects: Vec<String>,
}

async fn scan_note_fields(
    state: &AppState,
    ws: &Workspace,
    actor: &str,
    input: NoteScanInput<'_>,
) -> Result<NoteScanResult, ApiError> {
    let fw = workspace_firewall(ws);
    let mut all_findings: Vec<Finding> = Vec::new();
    let mut audit_refs: Vec<AuditFindingRef> = Vec::new();
    let mut blocked = false;

    let mut scan_one = |field: &str, text: &str| -> String {
        let rep = fw.scan(text, input.policy);
        if !rep.allowed {
            blocked = true;
            for f in &rep.findings {
                audit_refs.push(AuditFindingRef {
                    field: field.to_string(),
                    turn: None,
                    rule: f.rule.clone(),
                    line: f.line,
                });
            }
            all_findings.extend(rep.findings);
        }
        rep.sanitized
    };

    let s_title = scan_one("title", input.title);
    let s_desc = scan_one("description", input.description);
    let s_body = scan_one("body", input.body);
    let s_topics: Vec<String> = input.topics.iter().map(|t| scan_one("topics", t)).collect();
    let s_tags: Vec<String> = input.tags.iter().map(|t| scan_one("tags", t)).collect();
    let s_projects: Vec<String> = input
        .projects
        .iter()
        .map(|p| scan_one("projects", p))
        .collect();

    if blocked {
        // Strictly log rule + line + field only — never secret text or masked fragments.
        let _ = state
            .store
            .record_audit(
                Some(&ws.id),
                actor,
                "secret_rejected",
                input.target_id,
                json!({
                    "target": "note",
                    "findings": audit_refs
                }),
            )
            .await;
        return Err(ApiError::secret_detected(all_findings));
    }

    Ok(NoteScanResult {
        title: s_title,
        description: s_desc,
        body: s_body,
        topics: normalize_string_list(s_topics, true),
        tags: normalize_string_list(s_tags, true),
        projects: normalize_string_list(s_projects, false),
    })
}

async fn create_note_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(ws): Path<String>,
    Json(req): Json<CreateNoteRequest>,
) -> Result<(StatusCode, Json<NoteRecord>), ApiError> {
    let auth = require_auth(&state, &headers).await?;
    require_ws_write(&auth, &ws)?;
    let workspace = load_workspace(&state, &ws).await?;

    if req.title.trim().is_empty() || req.body.trim().is_empty() {
        return Err(ApiError::bad_request("title and body are required"));
    }

    let mut raw_topics = req.topics;
    if let Some(single) = req.topic
        && !single.trim().is_empty()
    {
        raw_topics.push(single);
    }

    let policy = effective_scan_policy(&workspace, req.redact);
    let scanned = scan_note_fields(
        &state,
        &workspace,
        &auth.actor,
        NoteScanInput {
            target_id: req.id.as_deref(),
            policy,
            title: req.title.trim(),
            description: req.description.as_deref().unwrap_or(""),
            body: &req.body,
            topics: &raw_topics,
            tags: &req.tags,
            projects: &req.projects,
        },
    )
    .await?;

    let kind = req
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("fact")
        .to_ascii_lowercase();

    let status = if workspace.auto_publish == "review" && !auth.role.is_admin() {
        "pending_review".to_string()
    } else {
        "active".to_string()
    };

    let embed_text = format!("{}\n{}\n{}", scanned.title, scanned.description, scanned.body);
    let model_override = if workspace.embed_model.trim().is_empty() {
        None
    } else {
        Some(workspace.embed_model.as_str())
    };
    let embedding = state
        .embedder
        .embed_best_effort(&embed_text, model_override)
        .await;
    let embedding_model = embedding.as_ref().map(|_| {
        model_override
            .unwrap_or_else(|| state.embedder.default_model())
            .to_string()
    });

    let id = req
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| Uuid::now_v7().to_string());

    let (note, was_deduped) = state
        .store
        .create_or_dedup_note(NewNoteInput {
            id,
            workspace_id: ws.clone(),
            title: scanned.title,
            description: scanned.description,
            body: scanned.body,
            kind,
            topics: scanned.topics,
            tags: scanned.tags,
            projects: scanned.projects,
            status,
            author: auth.actor.clone(),
            supersedes: normalize_string_list(req.supersedes, false),
            embedding,
            embedding_model,
            now: Utc::now(),
        })
        .await?;

    let action = if was_deduped {
        "note_confirmed"
    } else {
        "note_created"
    };
    let _ = state
        .store
        .record_audit(
            Some(&ws),
            &auth.actor,
            action,
            Some(&note.id),
            json!({
                "status": note.status,
                "version": note.version,
                "confirmations": note.confirmations
            }),
        )
        .await;

    Ok((StatusCode::CREATED, Json(note)))
}

#[derive(Deserialize)]
struct UpdateNoteRequest {
    #[serde(default)]
    expected_version: Option<i64>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    topic: Option<String>,
    #[serde(default)]
    topics: Option<Vec<String>>,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    projects: Option<Vec<String>>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    redact: bool,
}

async fn update_note_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((ws, id)): Path<(String, String)>,
    Json(req): Json<UpdateNoteRequest>,
) -> Result<Json<NoteRecord>, ApiError> {
    let auth = require_auth(&state, &headers).await?;
    require_ws_write(&auth, &ws)?;
    let workspace = load_workspace(&state, &ws).await?;

    let existing = state
        .store
        .get_note(&ws, &id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("note '{id}' not found")))?;

    if let Some(ref st) = req.status {
        if !auth.role.is_admin() {
            return Err(ApiError::forbidden(
                "admin role required to change note status",
            ));
        }
        if !matches!(
            st.as_str(),
            "active" | "pending_review" | "superseded" | "archived"
        ) {
            return Err(ApiError::bad_request(
                "status must be 'active', 'pending_review', 'superseded', or 'archived'",
            ));
        }
    }

    let merged_topics = match (req.topics, req.topic) {
        (Some(mut list), Some(single)) => {
            if !single.trim().is_empty() {
                list.push(single);
            }
            Some(list)
        }
        (Some(list), None) => Some(list),
        (None, Some(single)) if !single.trim().is_empty() => Some(vec![single]),
        (None, _) => None,
    };

    let policy = effective_scan_policy(&workspace, req.redact);
    let scanned = scan_note_fields(
        &state,
        &workspace,
        &auth.actor,
        NoteScanInput {
            target_id: Some(&id),
            policy,
            title: req.title.as_deref().unwrap_or(&existing.title),
            description: req.description.as_deref().unwrap_or(&existing.description),
            body: req.body.as_deref().unwrap_or(&existing.body),
            topics: merged_topics.as_deref().unwrap_or(&existing.topics),
            tags: req.tags.as_deref().unwrap_or(&existing.tags),
            projects: req.projects.as_deref().unwrap_or(&existing.projects),
        },
    )
    .await?;

    let content_changed = req.title.is_some() || req.description.is_some() || req.body.is_some();
    let (embedding, embedding_model) = if content_changed && state.embedder.is_configured() {
        let embed_text = format!("{}\n{}\n{}", scanned.title, scanned.description, scanned.body);
        let model_override = if workspace.embed_model.trim().is_empty() {
            None
        } else {
            Some(workspace.embed_model.as_str())
        };
        let vec = state
            .embedder
            .embed_best_effort(&embed_text, model_override)
            .await;
        let model = vec.as_ref().map(|_| {
            model_override
                .unwrap_or_else(|| state.embedder.default_model())
                .to_string()
        });
        (vec, model)
    } else {
        (None, None)
    };

    let updated = state
        .store
        .update_note(
            &ws,
            &id,
            NoteUpdateInput {
                expected_version: req.expected_version,
                title: req.title.map(|_| scanned.title),
                description: req.description.map(|_| scanned.description),
                body: req.body.map(|_| scanned.body),
                kind: req.kind.map(|k| k.trim().to_ascii_lowercase()),
                topics: merged_topics.map(|_| scanned.topics),
                tags: req.tags.map(|_| scanned.tags),
                projects: req.projects.map(|_| scanned.projects),
                status: req.status,
                embedding,
                embedding_model,
                now: Utc::now(),
            },
        )
        .await?;

    let _ = state
        .store
        .record_audit(
            Some(&ws),
            &auth.actor,
            "note_updated",
            Some(&updated.id),
            json!({ "version": updated.version }),
        )
        .await;

    Ok(Json(updated))
}

async fn verify_note_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((ws, id)): Path<(String, String)>,
) -> Result<Json<NoteRecord>, ApiError> {
    let auth = require_auth(&state, &headers).await?;
    require_ws_write(&auth, &ws)?;
    let _ = load_workspace(&state, &ws).await?;

    let note = state
        .store
        .verify_note(&ws, &id, auth.role.is_admin(), Utc::now())
        .await?;

    let _ = state
        .store
        .record_audit(
            Some(&ws),
            &auth.actor,
            "note_verified",
            Some(&note.id),
            json!({ "status": note.status, "version": note.version }),
        )
        .await;

    Ok(Json(note))
}

async fn delete_note_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((ws, id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let auth = require_auth(&state, &headers).await?;
    require_ws_write(&auth, &ws)?;
    let _ = load_workspace(&state, &ws).await?;

    let archived = state.store.archive_note(&ws, &id, Utc::now()).await?;
    if !archived {
        return Err(ApiError::not_found(format!("note '{id}' not found")));
    }

    let _ = state
        .store
        .record_audit(
            Some(&ws),
            &auth.actor,
            "note_archived",
            Some(&id),
            json!({}),
        )
        .await;

    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct SearchRequest {
    query: String,
    #[serde(default)]
    topic: Option<String>,
    #[serde(default)]
    project: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

async fn search_notes_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(ws): Path<String>,
    Json(req): Json<SearchRequest>,
) -> Result<Json<Value>, ApiError> {
    let auth = require_auth(&state, &headers).await?;
    require_ws_read(&auth, &ws)?;
    let workspace = load_workspace(&state, &ws).await?;

    let model_override = if workspace.embed_model.trim().is_empty() {
        None
    } else {
        Some(workspace.embed_model.as_str())
    };
    let query_embedding = if req.query.trim().is_empty() {
        None
    } else {
        state
            .embedder
            .embed_best_effort(&req.query, model_override)
            .await
    };

    let hits = state
        .store
        .search_notes(
            &ws,
            SearchQuery {
                query: req.query,
                topic: req.topic,
                project: req.project,
                limit: req.limit.unwrap_or(20).clamp(1, 100),
                query_embedding,
            },
        )
        .await?;

    Ok(Json(json!({ "hits": hits })))
}

async fn list_topics_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(ws): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let auth = require_auth(&state, &headers).await?;
    require_ws_read(&auth, &ws)?;
    let _ = load_workspace(&state, &ws).await?;

    let topics = state.store.list_topics(&ws).await?;
    Ok(Json(json!({ "topics": topics })))
}

async fn topic_brief_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((ws, slug)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let auth = require_auth(&state, &headers).await?;
    require_ws_read(&auth, &ws)?;
    let _ = load_workspace(&state, &ws).await?;

    let brief = state.store.topic_brief(&ws, &slug).await?;
    Ok(Json(json!(brief)))
}

/* ==================== SHARED SESSIONS WITH EXCLUSIVE LOCK ==================== */

#[derive(Deserialize)]
struct ListSessionsQuery {
    #[serde(default)]
    topic: Option<String>,
}

async fn list_sessions_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(ws): Path<String>,
    Query(q): Query<ListSessionsQuery>,
) -> Result<Json<Value>, ApiError> {
    let auth = require_auth(&state, &headers).await?;
    require_ws_read(&auth, &ws)?;
    let _ = load_workspace(&state, &ws).await?;

    let sessions = state.store.list_sessions(&ws, q.topic.as_deref()).await?;
    Ok(Json(json!({ "sessions": sessions })))
}

async fn get_session_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((ws, id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let auth = require_auth(&state, &headers).await?;
    require_ws_read(&auth, &ws)?;
    let _ = load_workspace(&state, &ws).await?;

    let session = state
        .store
        .get_session(&ws, &id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("session '{id}' not found")))?;
    Ok(Json(json!(session)))
}

#[derive(Deserialize)]
struct CreateSessionRequest {
    #[serde(default)]
    id: Option<String>,
    title: String,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    topics: Vec<String>,
    #[serde(default)]
    access_mode: Option<String>,
    #[serde(default)]
    turns: Vec<SessionTurn>,
    #[serde(default)]
    tools_included: bool,
    #[serde(default)]
    redact: bool,
}

struct SessionScanInput<'a> {
    target_id: Option<&'a str>,
    policy: ScanPolicy,
    title: &'a str,
    summary: &'a str,
    topics: &'a [String],
    turns: &'a [SessionTurn],
}

struct SessionScanResult {
    title: String,
    summary: String,
    topics: Vec<String>,
    turns: Vec<SessionTurn>,
}

async fn scan_session_fields(
    state: &AppState,
    ws: &Workspace,
    actor: &str,
    input: SessionScanInput<'_>,
) -> Result<SessionScanResult, ApiError> {
    let fw = workspace_firewall(ws);
    let mut all_findings: Vec<Finding> = Vec::new();
    let mut audit_refs: Vec<AuditFindingRef> = Vec::new();
    let mut blocked = false;

    let mut scan_field = |field: &str, turn_idx: Option<usize>, text: &str| -> String {
        let rep = fw.scan(text, input.policy);
        if !rep.allowed {
            blocked = true;
            for f in &rep.findings {
                audit_refs.push(AuditFindingRef {
                    field: field.to_string(),
                    turn: turn_idx,
                    rule: f.rule.clone(),
                    line: f.line,
                });
            }
            all_findings.extend(rep.findings);
        }
        rep.sanitized
    };

    let s_title = scan_field("title", None, input.title);
    let s_summary = scan_field("summary", None, input.summary);
    let s_topics: Vec<String> = input
        .topics
        .iter()
        .map(|t| scan_field("topics", None, t))
        .collect();

    let mut s_turns = Vec::with_capacity(input.turns.len());
    for (idx, turn) in input.turns.iter().enumerate() {
        let s_text = scan_field("turn", Some(idx), &turn.text);
        s_turns.push(SessionTurn {
            role: turn.role.clone(),
            text: s_text,
            ts: turn.ts.clone(),
        });
    }

    if blocked {
        // Strictly log rule + turn index + line only — never secret text or masked fragments.
        let _ = state
            .store
            .record_audit(
                Some(&ws.id),
                actor,
                "secret_rejected",
                input.target_id,
                json!({
                    "target": "session",
                    "findings": audit_refs
                }),
            )
            .await;
        return Err(ApiError::secret_detected(all_findings));
    }

    Ok(SessionScanResult {
        title: s_title,
        summary: s_summary,
        topics: normalize_string_list(s_topics, true),
        turns: s_turns,
    })
}

async fn create_session_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(ws): Path<String>,
    Json(req): Json<CreateSessionRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let auth = require_auth(&state, &headers).await?;
    require_ws_write(&auth, &ws)?;
    let workspace = load_workspace(&state, &ws).await?;

    if req.title.trim().is_empty() {
        return Err(ApiError::bad_request("title is required"));
    }

    let access_mode = match req.access_mode.as_deref().map(str::trim) {
        None | Some("") | Some("ro") => "ro".to_string(),
        Some("rw") => "rw".to_string(),
        Some(_) => return Err(ApiError::bad_request("access_mode must be 'ro' or 'rw'")),
    };

    let policy = effective_scan_policy(&workspace, req.redact);
    let scanned = scan_session_fields(
        &state,
        &workspace,
        &auth.actor,
        SessionScanInput {
            target_id: req.id.as_deref(),
            policy,
            title: req.title.trim(),
            summary: req.summary.as_deref().unwrap_or(""),
            topics: &req.topics,
            turns: &req.turns,
        },
    )
    .await?;

    let now = Utc::now();
    let id = req
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| Uuid::now_v7().to_string());

    let record = state
        .store
        .create_session(StoredSharedSession {
            id: id.clone(),
            workspace_id: ws.clone(),
            title: scanned.title,
            summary: scanned.summary,
            topics: scanned.topics,
            shared_by: auth.actor.clone(),
            access_mode: access_mode.clone(),
            locked_by: None,
            lock_token: None,
            lock_expires_at: None,
            version: 1,
            turns: scanned.turns,
            tools_included: req.tools_included,
            created_at: now,
            updated_at: now,
        })
        .await?;

    let _ = state
        .store
        .record_audit(
            Some(&ws),
            &auth.actor,
            "session_shared",
            Some(&record.id),
            json!({
                "access_mode": access_mode,
                "turn_count": record.turns.len()
            }),
        )
        .await;

    Ok((StatusCode::CREATED, Json(json!(record))))
}

#[derive(Deserialize, Default)]
struct LockSessionRequest {
    #[serde(default)]
    ttl_secs: Option<u64>,
    #[serde(default)]
    lock_token: Option<String>,
}

async fn lock_session_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((ws, id)): Path<(String, String)>,
    body: Option<Json<LockSessionRequest>>,
) -> Result<Json<Value>, ApiError> {
    let auth = require_auth(&state, &headers).await?;
    require_ws_write(&auth, &ws)?;
    let _ = load_workspace(&state, &ws).await?;

    let req = body.map(|Json(b)| b).unwrap_or_default();
    let ttl_secs = req
        .ttl_secs
        .unwrap_or(DEFAULT_LOCK_TTL_SECS)
        .clamp(MIN_LOCK_TTL_SECS, MAX_LOCK_TTL_SECS);
    let new_token = generate_lock_token();

    let grant = state
        .store
        .acquire_session_lock(
            &ws,
            &id,
            &auth.actor,
            req.lock_token.as_deref(),
            &new_token,
            ttl_secs,
        )
        .await?;

    let _ = state
        .store
        .record_audit(
            Some(&ws),
            &auth.actor,
            "session_locked",
            Some(&id),
            json!({ "ttl_secs": ttl_secs, "version": grant.version }),
        )
        .await;

    Ok(Json(json!(grant)))
}

#[derive(Deserialize, Default)]
struct UnlockSessionRequest {
    #[serde(default)]
    lock_token: Option<String>,
    #[serde(default)]
    force: bool,
}

async fn unlock_session_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((ws, id)): Path<(String, String)>,
    body: Option<Json<UnlockSessionRequest>>,
) -> Result<Json<Value>, ApiError> {
    let auth = require_auth(&state, &headers).await?;
    require_ws_write(&auth, &ws)?;
    let _ = load_workspace(&state, &ws).await?;

    let req = body.map(|Json(b)| b).unwrap_or_default();
    if req.force && !auth.role.is_admin() {
        return Err(ApiError::forbidden("admin role required for force unlock"));
    }

    state
        .store
        .unlock_session(
            &ws,
            &id,
            &auth.actor,
            req.lock_token.as_deref(),
            req.force,
        )
        .await?;

    let action = if req.force {
        "session_force_unlocked"
    } else {
        "session_unlocked"
    };
    let _ = state
        .store
        .record_audit(Some(&ws), &auth.actor, action, Some(&id), json!({}))
        .await;

    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct UpdateSessionRequest {
    lock_token: String,
    expected_version: i64,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    topics: Option<Vec<String>>,
    #[serde(default)]
    turns: Option<Vec<SessionTurn>>,
    #[serde(default)]
    tools_included: Option<bool>,
    #[serde(default)]
    redact: bool,
}

async fn update_session_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((ws, id)): Path<(String, String)>,
    Json(req): Json<UpdateSessionRequest>,
) -> Result<Json<Value>, ApiError> {
    let auth = require_auth(&state, &headers).await?;
    require_ws_write(&auth, &ws)?;
    let workspace = load_workspace(&state, &ws).await?;

    let existing = state
        .store
        .get_session(&ws, &id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("session '{id}' not found")))?;

    // Check access_mode and lock ownership before running firewall scans so unauthorized
    // actors receive 403/423 cleanly without generating spurious firewall audit noise.
    if existing.access_mode != "rw" {
        return Err(ApiError::forbidden("session is read-only"));
    }
    match (&existing.locked_by, existing.lock_expires_at) {
        (Some(holder), Some(exp)) if holder != &auth.actor => {
            return Err(ApiError::from(StoreError::SessionLocked {
                locked_by: holder.clone(),
                lock_expires_at: exp,
            }));
        }
        (None, _) => {
            return Err(ApiError::forbidden(
                "active session lock required before editing",
            ));
        }
        _ => {}
    }

    let policy = effective_scan_policy(&workspace, req.redact);
    let scanned = scan_session_fields(
        &state,
        &workspace,
        &auth.actor,
        SessionScanInput {
            target_id: Some(&id),
            policy,
            title: req.title.as_deref().unwrap_or(&existing.title),
            summary: req.summary.as_deref().unwrap_or(&existing.summary),
            topics: req.topics.as_deref().unwrap_or(&existing.topics),
            turns: req.turns.as_deref().unwrap_or(&existing.turns),
        },
    )
    .await?;

    let updated = state
        .store
        .update_session(
            &ws,
            &id,
            &auth.actor,
            SessionUpdateInput {
                lock_token: req.lock_token,
                expected_version: req.expected_version,
                title: req.title.map(|_| scanned.title),
                summary: req.summary.map(|_| scanned.summary),
                topics: req.topics.map(|_| scanned.topics),
                turns: req.turns.map(|_| scanned.turns),
                tools_included: req.tools_included,
                now: Utc::now(),
            },
        )
        .await?;

    let _ = state
        .store
        .record_audit(
            Some(&ws),
            &auth.actor,
            "session_updated",
            Some(&updated.id),
            json!({
                "version": updated.version,
                "turn_count": updated.turns.len()
            }),
        )
        .await;

    Ok(Json(json!(updated)))
}

/* ==================== HTTP INTEGRATION TESTS ==================== */

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::InMemoryStore;
    use axum::body::Body;
    use axum::http::{Method, Request};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn test_state(no_admin_ui: bool) -> AppState {
        AppState {
            store: Arc::new(InMemoryStore::new()),
            embedder: Arc::new(Embedder::disabled("bge-m3")),
            rate_limiter: Arc::new(LoginRateLimiter::new(
                3,
                std::time::Duration::from_secs(60),
            )),
            public_url: Some("https://hub.example.test".to_string()),
            bind_addr: "127.0.0.1:8787".to_string(),
            no_admin_ui,
            bootstrap_secret: None,
            trust_proxy: false,
        }
    }

    fn test_app(no_admin_ui: bool) -> Router {
        build_router(test_state(no_admin_ui))
    }

    async fn send(
        app: &Router,
        method: Method,
        uri: &str,
        auth_header: Option<&str>,
        cookie: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(a) = auth_header {
            builder = builder.header("authorization", a);
        }
        if let Some(c) = cookie {
            builder = builder.header("cookie", c);
        }
        let req = match body {
            Some(v) => builder
                .header("content-type", "application/json")
                .body(Body::from(v.to_string()))
                .unwrap(),
            None => builder.body(Body::empty()).unwrap(),
        };
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            json!({ "_raw": String::from_utf8_lossy(&bytes).to_string() })
        });
        (status, headers, json)
    }

    fn extract_session_cookie(headers: &HeaderMap) -> String {
        let set_cookie = headers
            .get(SET_COOKIE)
            .expect("Set-Cookie header present")
            .to_str()
            .unwrap();
        set_cookie.split(';').next().unwrap().to_string()
    }

    async fn setup_admin_and_ws(app: &Router, ws_id: &str) -> String {
        let (status, headers, body) = send(
            app,
            Method::POST,
            "/admin/api/setup",
            None,
            None,
            Some(json!({
                "username": "root",
                "password": "supersecretpassword",
                "workspace_id": ws_id,
                "workspace_name": "Engineering",
                "secret_policy": "strict",
                "auto_publish": "live"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "setup body: {body}");
        assert_eq!(body["username"], "root");
        assert_eq!(body["workspace_id"], ws_id);
        extract_session_cookie(&headers)
    }

    async fn create_token(
        app: &Router,
        admin_cookie: &str,
        ws_id: &str,
        actor: &str,
        role: &str,
    ) -> (String, String) {
        let (status, _, body) = send(
            app,
            Method::POST,
            &format!("/admin/api/workspaces/{ws_id}/tokens"),
            None,
            Some(admin_cookie),
            Some(json!({ "actor": actor, "role": role, "expires_days": 30 })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "token body: {body}");
        let raw = body["token"].as_str().unwrap().to_string();
        let id = body["summary"]["id"].as_str().unwrap().to_string();
        (raw, id)
    }

    #[tokio::test]
    async fn test_1_setup_login_rate_limit_logout_and_ui() {
        let app = test_app(false);

        // Health before setup
        let (st, _, h) = send(&app, Method::GET, "/health", None, None, None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(h["ok"], true);
        assert_eq!(h["db"], "memory");
        assert_eq!(h["setup_complete"], false);

        // Admin HTML served on / and /admin
        let (st, hdrs, _) = send(&app, Method::GET, "/", None, None, None).await;
        assert_eq!(st, StatusCode::OK);
        assert!(
            hdrs.get(CONTENT_TYPE)
                .unwrap()
                .to_str()
                .unwrap()
                .contains("text/html")
        );
        let (st, _, _) = send(&app, Method::GET, "/admin", None, None, None).await;
        assert_eq!(st, StatusCode::OK);

        // --no-admin-ui returns 404
        let headless = test_app(true);
        let (st, _, _) = send(&headless, Method::GET, "/", None, None, None).await;
        assert_eq!(st, StatusCode::NOT_FOUND);

        // Initial setup succeeds and sets HttpOnly SameSite=Strict cookie
        let (st, hdrs, body) = send(
            &app,
            Method::POST,
            "/admin/api/setup",
            None,
            None,
            Some(json!({
                "username": "admin",
                "password": "strongpassword123",
                "workspace_id": "core"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        assert_eq!(body["username"], "admin");
        let set_cookie = hdrs.get(SET_COOKIE).unwrap().to_str().unwrap();
        assert!(set_cookie.contains("frag_session="));
        assert!(set_cookie.contains("HttpOnly"));
        assert!(set_cookie.contains("SameSite=Strict"));
        let cookie = extract_session_cookie(&hdrs);

        // Second setup must return 409 Conflict
        let (st, _, _) = send(
            &app,
            Method::POST,
            "/admin/api/setup",
            None,
            None,
            Some(json!({ "username": "other", "password": "strongpassword123" })),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT);

        // /admin/api/me reflects authenticated admin
        let (st, _, me) = send(&app, Method::GET, "/admin/api/me", None, Some(&cookie), None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(me["authenticated"], true);
        assert_eq!(me["username"], "admin");
        assert_eq!(me["role"], "admin");
        assert_eq!(me["setup_complete"], true);

        // Logout invalidates cookie
        let (st, _, _) = send(&app, Method::POST, "/admin/api/logout", None, Some(&cookie), None).await;
        assert_eq!(st, StatusCode::OK);
        let (st, _, me) = send(&app, Method::GET, "/admin/api/me", None, Some(&cookie), None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(me["authenticated"], false);

        // Wrong passwords hit rate limit (limit=3 -> 4th returns 429)
        for _ in 0..3 {
            let (st, _, _) = send(
                &app,
                Method::POST,
                "/admin/api/login",
                None,
                None,
                Some(json!({ "username": "admin", "password": "wrong-password" })),
            )
            .await;
            assert_eq!(st, StatusCode::UNAUTHORIZED);
        }
        let (st, hdrs, _) = send(
            &app,
            Method::POST,
            "/admin/api/login",
            None,
            None,
            Some(json!({ "username": "admin", "password": "strongpassword123" })),
        )
        .await;
        assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
        assert!(hdrs.contains_key(RETRY_AFTER));
    }

    #[tokio::test]
    async fn test_2_workspaces_tokens_and_revocation() {
        let app = test_app(false);
        let admin_cookie = setup_admin_and_ws(&app, "alpha").await;

        // Create second workspace via admin API
        let (st, _, ws) = send(
            &app,
            Method::POST,
            "/admin/api/workspaces",
            None,
            Some(&admin_cookie),
            Some(json!({
                "id": "beta",
                "name": "Beta Team",
                "secret_policy": "strict",
                "auto_publish": "review",
                "extra_patterns": [{ "name": "corp_id", "pattern": "CORP-[0-9]{6}" }]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        assert_eq!(ws["id"], "beta");
        assert_eq!(ws["auto_publish"], "review");

        // Create ro, rw, admin tokens
        let (st, _, created) = send(
            &app,
            Method::POST,
            "/admin/api/workspaces/alpha/tokens",
            None,
            Some(&admin_cookie),
            Some(json!({ "actor": "alice", "role": "rw", "expires_days": 7 })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        let raw_tok = created["token"].as_str().unwrap().to_string();
        let tok_id = created["summary"]["id"].as_str().unwrap().to_string();
        assert!(raw_tok.starts_with("frag_ws_"));
        assert!(
            created["join_command"]
                .as_str()
                .unwrap()
                .contains(&format!(
                    "frag workspace join https://hub.example.test --workspace alpha --token {raw_tok}"
                ))
        );

        // Listing tokens NEVER exposes raw token or hash
        let (st, _, list) = send(
            &app,
            Method::GET,
            "/admin/api/workspaces/alpha/tokens",
            None,
            Some(&admin_cookie),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let list_json = list.to_string();
        assert!(!list_json.contains(&raw_tok));
        assert!(!list_json.contains(&sha256_hex(&raw_tok)));

        // Token login creates a scoped session cookie
        let (st, hdrs, tl) = send(
            &app,
            Method::POST,
            "/admin/api/token-login",
            None,
            None,
            Some(json!({ "token": raw_tok })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(tl["username"], "alice");
        assert_eq!(tl["role"], "rw");
        assert_eq!(tl["workspace_id"], "alpha");
        let tok_cookie = extract_session_cookie(&hdrs);

        // Revoke token immediately invalidates BOTH Bearer AND token-login cookie
        let (st, _, _) = send(
            &app,
            Method::DELETE,
            &format!("/admin/api/workspaces/alpha/tokens/{tok_id}"),
            None,
            Some(&admin_cookie),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let bearer = format!("Bearer {raw_tok}");
        let (st, _, _) = send(
            &app,
            Method::GET,
            "/v1/workspaces/alpha/notes",
            Some(&bearer),
            None,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);

        let (st, _, _) = send(
            &app,
            Method::GET,
            "/v1/workspaces/alpha/notes",
            None,
            Some(&tok_cookie),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_3_ro_token_permissions() {
        let app = test_app(false);
        let admin_cookie = setup_admin_and_ws(&app, "eng").await;
        let (ro_tok, _) = create_token(&app, &admin_cookie, "eng", "viewer", "ro").await;
        let (rw_tok, _) = create_token(&app, &admin_cookie, "eng", "editor", "rw").await;
        let ro_auth = format!("Bearer {ro_tok}");
        let rw_auth = format!("Bearer {rw_tok}");

        // Editor creates a note and an rw shared session
        let (st, _, note) = send(
            &app,
            Method::POST,
            "/v1/workspaces/eng/notes",
            Some(&rw_auth),
            None,
            Some(json!({
                "title": "PostgreSQL connection pooling",
                "description": "Use deadpool-postgres with max_size=16",
                "body": "Keep max_size bounded to avoid exhausting pg max_connections.",
                "kind": "rule",
                "topics": ["database"]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        let note_id = note["id"].as_str().unwrap();

        let (st, _, sess) = send(
            &app,
            Method::POST,
            "/v1/workspaces/eng/sessions",
            Some(&rw_auth),
            None,
            Some(json!({
                "title": "Migration debugging",
                "summary": "Tracked down pool timeouts",
                "topics": ["database"],
                "access_mode": "rw",
                "turns": [{ "role": "user", "text": "Why did pool time out?", "ts": 1700000000 }]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        let sess_id = sess["id"].as_str().unwrap();

        // ro CAN read notes, search, topics, brief, sessions, firewall/test
        assert_eq!(
            send(&app, Method::GET, "/v1/workspaces/eng/notes", Some(&ro_auth), None, None).await.0,
            StatusCode::OK
        );
        assert_eq!(
            send(
                &app,
                Method::GET,
                &format!("/v1/workspaces/eng/notes/{note_id}"),
                Some(&ro_auth),
                None,
                None
            )
            .await
            .0,
            StatusCode::OK
        );
        let (st, _, search) = send(
            &app,
            Method::POST,
            "/v1/workspaces/eng/search",
            Some(&ro_auth),
            None,
            Some(json!({ "query": "deadpool", "topic": "database" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(search["hits"].as_array().unwrap().len(), 1);
        assert_eq!(
            send(&app, Method::GET, "/v1/workspaces/eng/topics", Some(&ro_auth), None, None)
                .await
                .0,
            StatusCode::OK
        );
        let (st, _, brief) = send(
            &app,
            Method::GET,
            "/v1/workspaces/eng/topics/database/brief",
            Some(&ro_auth),
            None,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(brief["rules"].as_array().unwrap().len(), 1);
        assert_eq!(
            send(&app, Method::GET, "/v1/workspaces/eng/sessions", Some(&ro_auth), None, None)
                .await
                .0,
            StatusCode::OK
        );
        assert_eq!(
            send(
                &app,
                Method::GET,
                &format!("/v1/workspaces/eng/sessions/{sess_id}"),
                Some(&ro_auth),
                None,
                None
            )
            .await
            .0,
            StatusCode::OK
        );
        assert_eq!(
            send(
                &app,
                Method::POST,
                "/admin/api/workspaces/eng/firewall/test",
                Some(&ro_auth),
                None,
                Some(json!({ "text": "clean note", "redact": false }))
            )
            .await
            .0,
            StatusCode::OK
        );

        // ro CANNOT POST/PUT/DELETE notes, verify, POST sessions, or acquire session locks
        assert_eq!(
            send(
                &app,
                Method::POST,
                "/v1/workspaces/eng/notes",
                Some(&ro_auth),
                None,
                Some(json!({ "title": "blocked", "body": "no write" }))
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            send(
                &app,
                Method::PUT,
                &format!("/v1/workspaces/eng/notes/{note_id}"),
                Some(&ro_auth),
                None,
                Some(json!({ "expected_version": 1, "body": "mutated" }))
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            send(
                &app,
                Method::DELETE,
                &format!("/v1/workspaces/eng/notes/{note_id}"),
                Some(&ro_auth),
                None,
                None
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            send(
                &app,
                Method::POST,
                &format!("/v1/workspaces/eng/sessions/{sess_id}/lock"),
                Some(&ro_auth),
                None,
                Some(json!({}))
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
    }

    #[tokio::test]
    async fn test_4_and_5_gate2_firewall_blocks_and_redacts_without_logging_secrets() {
        let app = test_app(false);
        let admin_cookie = setup_admin_and_ws(&app, "sec").await;
        let (rw_tok, _) = create_token(&app, &admin_cookie, "sec", "alice", "rw").await;
        let rw_auth = format!("Bearer {rw_tok}");

        let anthropic_secret = "sk-ant-api03-SuperSecretKey9876543210";
        let pg_dsn_pass = "UltraSecretPgPass42";
        let pg_dsn = format!("postgres://frag:{pg_dsn_pass}@db.internal:5432/prod");

        // 4a. Note with Anthropic key -> 422 secret_detected
        let (st, _, resp) = send(
            &app,
            Method::POST,
            "/v1/workspaces/sec/notes",
            Some(&rw_auth),
            None,
            Some(json!({
                "title": "API Setup",
                "body": format!("Key is {anthropic_secret} on /home/alice/work")
            })),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(resp["error"], "secret_detected");
        assert!(!resp["findings"].as_array().unwrap().is_empty());

        // 4b. Shared session turn with Postgres DSN -> 422 secret_detected
        let (st, _, resp) = send(
            &app,
            Method::POST,
            "/v1/workspaces/sec/sessions",
            Some(&rw_auth),
            None,
            Some(json!({
                "title": "DB debug",
                "access_mode": "ro",
                "turns": [
                    { "role": "user", "text": "Connecting to DB", "ts": 1 },
                    { "role": "assistant", "text": format!("Used {pg_dsn}"), "ts": 2 }
                ]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(resp["error"], "secret_detected");

        // Audit log has 2 secret_rejected events AND NEVER contains any secret text!
        let (st, _, audit) = send(
            &app,
            Method::GET,
            "/admin/api/workspaces/sec/audit?action=secret_rejected",
            None,
            Some(&admin_cookie),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let events = audit["events"].as_array().unwrap();
        assert_eq!(events.len(), 2);
        let audit_str = audit.to_string();
        assert!(!audit_str.contains(anthropic_secret));
        assert!(!audit_str.contains("SuperSecretKey"));
        assert!(!audit_str.contains(pg_dsn_pass));
        assert!(audit_str.contains("anthropic_key"));
        assert!(audit_str.contains("credentialed_url"));

        // 5. redact: true succeeds with [REDACTED:...] and strips /home/alice paths
        let (st, _, note) = send(
            &app,
            Method::POST,
            "/v1/workspaces/sec/notes",
            Some(&rw_auth),
            None,
            Some(json!({
                "title": "Sanitized Note",
                "body": format!("origin_session: abc123\nUsing {anthropic_secret} at /home/alice/repo"),
                "redact": true
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        let saved_body = note["body"].as_str().unwrap();
        assert!(saved_body.contains("[REDACTED:anthropic_key]"));
        assert!(!saved_body.contains(anthropic_secret));
        assert!(!saved_body.contains("/home/alice"));
        assert!(saved_body.contains("<home>/repo"));
        assert!(!saved_body.contains("origin_session"));

        // Session with redact: true also sanitizes turns and paths
        let (st, _, sess) = send(
            &app,
            Method::POST,
            "/v1/workspaces/sec/sessions",
            Some(&rw_auth),
            None,
            Some(json!({
                "title": "Sanitized Session",
                "access_mode": "ro",
                "turns": [
                    { "role": "user", "text": format!("DSN {pg_dsn} in /home/alice/app") }
                ],
                "redact": true
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        let turn_text = sess["turns"][0]["text"].as_str().unwrap();
        assert!(turn_text.contains("[REDACTED:credentialed_url]"));
        assert!(!turn_text.contains(pg_dsn_pass));
        assert!(!turn_text.contains("/home/alice"));
        assert!(turn_text.contains("<home>/app"));
    }

    #[tokio::test]
    async fn test_6_exclusive_single_editor_session_locks() {
        let app = test_app(false);
        let admin_cookie = setup_admin_and_ws(&app, "team").await;
        let (tok_a, _) = create_token(&app, &admin_cookie, "team", "alice", "rw").await;
        let (tok_b, _) = create_token(&app, &admin_cookie, "team", "bob", "rw").await;
        let (tok_admin, _) = create_token(&app, &admin_cookie, "team", "carol", "admin").await;
        let auth_a = format!("Bearer {tok_a}");
        let auth_b = format!("Bearer {tok_b}");
        let auth_admin = format!("Bearer {tok_admin}");

        // Create rw session and ro session
        let (st, _, rw_sess) = send(
            &app,
            Method::POST,
            "/v1/workspaces/team/sessions",
            Some(&auth_a),
            None,
            Some(json!({
                "title": "Pair debug",
                "summary": "Initial",
                "access_mode": "rw",
                "turns": [{ "role": "user", "text": "Start", "ts": 1 }]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        let rw_id = rw_sess["id"].as_str().unwrap();

        let (st, _, ro_sess) = send(
            &app,
            Method::POST,
            "/v1/workspaces/team/sessions",
            Some(&auth_a),
            None,
            Some(json!({
                "title": "Readonly snapshot",
                "access_mode": "ro",
                "turns": []
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        let ro_id = ro_sess["id"].as_str().unwrap();

        // ro session rejects lock with 403
        let (st, _, _) = send(
            &app,
            Method::POST,
            &format!("/v1/workspaces/team/sessions/{ro_id}/lock"),
            Some(&auth_a),
            None,
            Some(json!({})),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // User A acquires lock
        let (st, _, grant_a) = send(
            &app,
            Method::POST,
            &format!("/v1/workspaces/team/sessions/{rw_id}/lock"),
            Some(&auth_a),
            None,
            Some(json!({ "ttl_secs": 300 })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let lock_token_a = grant_a["lock_token"].as_str().unwrap().to_string();
        assert_eq!(grant_a["locked_by"], "alice");
        assert_eq!(grant_a["version"], 1);

        // User B gets 423 Locked
        let (st, _, locked_resp) = send(
            &app,
            Method::POST,
            &format!("/v1/workspaces/team/sessions/{rw_id}/lock"),
            Some(&auth_b),
            None,
            Some(json!({ "ttl_secs": 300 })),
        )
        .await;
        assert_eq!(st, StatusCode::LOCKED);
        assert_eq!(locked_resp["error"], "session_locked");
        assert_eq!(locked_resp["locked_by"], "alice");

        // User B cannot PUT
        let (st, _, _) = send(
            &app,
            Method::PUT,
            &format!("/v1/workspaces/team/sessions/{rw_id}"),
            Some(&auth_b),
            None,
            Some(json!({
                "lock_token": lock_token_a,
                "expected_version": 1,
                "title": "Hijacked"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::LOCKED);

        // User A PUTs with valid lock_token + expected_version -> bumps version to 2
        let (st, _, updated) = send(
            &app,
            Method::PUT,
            &format!("/v1/workspaces/team/sessions/{rw_id}"),
            Some(&auth_a),
            None,
            Some(json!({
                "lock_token": lock_token_a,
                "expected_version": 1,
                "title": "Pair debug (updated)",
                "summary": "Found root cause",
                "turns": [
                    { "role": "user", "text": "Start", "ts": 1 },
                    { "role": "assistant", "text": "Fixed", "ts": 2 }
                ]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(updated["version"], 2);
        assert_eq!(updated["turns"].as_array().unwrap().len(), 2);

        // Stale expected_version returns 409 Conflict
        let (st, _, conflict) = send(
            &app,
            Method::PUT,
            &format!("/v1/workspaces/team/sessions/{rw_id}"),
            Some(&auth_a),
            None,
            Some(json!({
                "lock_token": lock_token_a,
                "expected_version": 1,
                "title": "Stale"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert_eq!(conflict["current_version"], 2);

        // User B cannot unlock User A's lock (403)
        let (st, _, _) = send(
            &app,
            Method::POST,
            &format!("/v1/workspaces/team/sessions/{rw_id}/unlock"),
            Some(&auth_b),
            None,
            Some(json!({ "lock_token": "wrong", "force": false })),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // User A unlocks with valid lock_token -> 200
        let (st, _, _) = send(
            &app,
            Method::POST,
            &format!("/v1/workspaces/team/sessions/{rw_id}/unlock"),
            Some(&auth_a),
            None,
            Some(json!({ "lock_token": lock_token_a, "force": false })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        // User B now acquires lock -> 200
        let (st, _, grant_b) = send(
            &app,
            Method::POST,
            &format!("/v1/workspaces/team/sessions/{rw_id}/lock"),
            Some(&auth_b),
            None,
            Some(json!({ "ttl_secs": 300 })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(grant_b["locked_by"], "bob");

        // Non-admin cannot force unlock -> 403
        let (st, _, _) = send(
            &app,
            Method::POST,
            &format!("/v1/workspaces/team/sessions/{rw_id}/unlock"),
            Some(&auth_a),
            None,
            Some(json!({ "force": true })),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // Admin force unlock works -> 200
        let (st, _, _) = send(
            &app,
            Method::POST,
            &format!("/v1/workspaces/team/sessions/{rw_id}/unlock"),
            Some(&auth_admin),
            None,
            Some(json!({ "force": true })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        // User A can acquire again after admin force unlock
        let (st, _, _) = send(
            &app,
            Method::POST,
            &format!("/v1/workspaces/team/sessions/{rw_id}/lock"),
            Some(&auth_a),
            None,
            Some(json!({})),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
    }

    #[tokio::test]
    async fn test_7_workspace_isolation_and_note_lifecycle() {
        let app = test_app(false);
        let admin_cookie = setup_admin_and_ws(&app, "ws-a").await;
        let (st, _, _) = send(
            &app,
            Method::POST,
            "/admin/api/workspaces",
            None,
            Some(&admin_cookie),
            Some(json!({ "id": "ws-b", "name": "Workspace B", "auto_publish": "review" })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);

        let (tok_a, _) = create_token(&app, &admin_cookie, "ws-a", "alice", "admin").await;
        let (tok_b, _) = create_token(&app, &admin_cookie, "ws-b", "bob", "rw").await;
        let auth_a = format!("Bearer {tok_a}");
        let auth_b = format!("Bearer {tok_b}");

        // Workspace A token gets 403 on Workspace B across all endpoints
        assert_eq!(
            send(&app, Method::GET, "/v1/workspaces/ws-b/notes", Some(&auth_a), None, None)
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            send(&app, Method::GET, "/v1/workspaces/ws-b/sessions", Some(&auth_a), None, None)
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            send(
                &app,
                Method::POST,
                "/admin/api/workspaces/ws-b/firewall/test",
                Some(&auth_a),
                None,
                Some(json!({ "text": "hello", "redact": false }))
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            send(
                &app,
                Method::GET,
                "/admin/api/workspaces/ws-b/tokens",
                Some(&auth_a),
                None,
                None
            )
            .await
            .0,
            StatusCode::FORBIDDEN
        );

        // Scoped token sees ONLY its own workspace in GET /admin/api/workspaces
        let (st, _, ws_list) = send(
            &app,
            Method::GET,
            "/admin/api/workspaces",
            Some(&auth_a),
            None,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let arr = ws_list["workspaces"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["id"], "ws-a");

        // Workspace B has auto_publish=review -> non-admin note starts as pending_review
        let (st, _, pending) = send(
            &app,
            Method::POST,
            "/v1/workspaces/ws-b/notes",
            Some(&auth_b),
            None,
            Some(json!({ "title": "Deploy checklist", "body": "Run migrations first." })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        assert_eq!(pending["status"], "pending_review");
        let pending_id = pending["id"].as_str().unwrap();

        // Admin verify promotes pending_review -> active
        let (st, _, verified) = send(
            &app,
            Method::POST,
            &format!("/v1/workspaces/ws-b/notes/{pending_id}/verify"),
            None,
            Some(&admin_cookie),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(verified["status"], "active");
        assert!(verified["verified_at"].is_string());

        // Duplicate title bumps confirmations
        let (st, _, deduped) = send(
            &app,
            Method::POST,
            "/v1/workspaces/ws-b/notes",
            Some(&auth_b),
            None,
            Some(json!({ "title": "deploy checklist", "body": "Same note again." })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        assert_eq!(deduped["id"], pending_id);
        assert_eq!(deduped["confirmations"], 2);

        // Superseding marks old note superseded
        let (st, _, replacement) = send(
            &app,
            Method::POST,
            "/v1/workspaces/ws-b/notes",
            None,
            Some(&admin_cookie),
            Some(json!({
                "title": "Deploy checklist v2",
                "body": "Run migrations and smoke checks.",
                "supersedes": [pending_id]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        assert_ne!(replacement["id"], pending_id);

        let (st, _, old_note) = send(
            &app,
            Method::GET,
            &format!("/v1/workspaces/ws-b/notes/{pending_id}"),
            Some(&auth_b),
            None,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(old_note["status"], "superseded");
    }

    #[tokio::test]
    async fn test_8_workspace_patch_custom_patterns_note_put_delete_and_system() {
        let app = test_app(false);
        let admin_cookie = setup_admin_and_ws(&app, "ops").await;
        let (rw_tok, _) = create_token(&app, &admin_cookie, "ops", "dev", "rw").await;
        let rw_auth = format!("Bearer {rw_tok}");

        // PATCH workspace adds custom secret regex pattern; invalid regex returns 400
        let (st, _, _) = send(
            &app,
            Method::PATCH,
            "/admin/api/workspaces/ops",
            None,
            Some(&admin_cookie),
            Some(json!({ "extra_patterns": [{ "name": "broken", "pattern": "[unclosed" }] })),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);

        let (st, _, patched) = send(
            &app,
            Method::PATCH,
            "/admin/api/workspaces/ops",
            None,
            Some(&admin_cookie),
            Some(json!({
                "name": "Ops Team",
                "extra_patterns": [{ "name": "internal_ticket", "pattern": "ACME-SECRET-[0-9]{4}" }]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(patched["name"], "Ops Team");
        assert_eq!(patched["extra_patterns"].as_array().unwrap().len(), 1);

        // Custom pattern blocks note with 422
        let (st, _, blocked) = send(
            &app,
            Method::POST,
            "/v1/workspaces/ops/notes",
            Some(&rw_auth),
            None,
            Some(json!({ "title": "Ticket", "body": "See ACME-SECRET-9999 for details" })),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(blocked["findings"][0]["rule"], "internal_ticket");

        // Create clean note, PUT with valid version, reject stale version with 409, archive via DELETE
        let (st, _, created) = send(
            &app,
            Method::POST,
            "/v1/workspaces/ops/notes",
            Some(&rw_auth),
            None,
            Some(json!({ "title": "Runbook", "body": "Step 1: check logs", "topics": ["sre"] })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        let note_id = created["id"].as_str().unwrap();

        let (st, _, updated) = send(
            &app,
            Method::PUT,
            &format!("/v1/workspaces/ops/notes/{note_id}"),
            Some(&rw_auth),
            None,
            Some(json!({ "expected_version": 1, "body": "Step 1: check metrics" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(updated["version"], 2);

        let (st, _, _) = send(
            &app,
            Method::PUT,
            &format!("/v1/workspaces/ops/notes/{note_id}"),
            Some(&rw_auth),
            None,
            Some(json!({ "expected_version": 1, "body": "Stale write" })),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT);

        // PUT session blocks secret in updated turn with 422 without leaking secret in audit
        let (st, _, sess) = send(
            &app,
            Method::POST,
            "/v1/workspaces/ops/sessions",
            Some(&rw_auth),
            None,
            Some(json!({ "title": "Live debug", "access_mode": "rw", "turns": [] })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        let sess_id = sess["id"].as_str().unwrap();

        let (st, _, lock) = send(
            &app,
            Method::POST,
            &format!("/v1/workspaces/ops/sessions/{sess_id}/lock"),
            Some(&rw_auth),
            None,
            Some(json!({ "ttl_secs": 300 })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let lock_tok = lock["lock_token"].as_str().unwrap().to_string();

        // Renewing lock with same lock_token preserves token
        let (st, _, renewed) = send(
            &app,
            Method::POST,
            &format!("/v1/workspaces/ops/sessions/{sess_id}/lock"),
            Some(&rw_auth),
            None,
            Some(json!({ "ttl_secs": 600, "lock_token": lock_tok })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(renewed["lock_token"], lock_tok);

        // GET session detail NEVER leaks lock_token
        let (st, _, detail) = send(
            &app,
            Method::GET,
            &format!("/v1/workspaces/ops/sessions/{sess_id}"),
            Some(&rw_auth),
            None,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(!detail.to_string().contains(&lock_tok));

        // PUT with secret in updated turn -> 422
        let (st, _, _) = send(
            &app,
            Method::PUT,
            &format!("/v1/workspaces/ops/sessions/{sess_id}"),
            Some(&rw_auth),
            None,
            Some(json!({
                "lock_token": lock_tok,
                "expected_version": 1,
                "turns": [{ "role": "user", "text": "ACME-SECRET-1234" }]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

        // DELETE archives note and hides it from default list
        let (st, _, _) = send(
            &app,
            Method::DELETE,
            &format!("/v1/workspaces/ops/notes/{note_id}"),
            Some(&rw_auth),
            None,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let (st, _, listed) = send(
            &app,
            Method::GET,
            "/v1/workspaces/ops/notes",
            Some(&rw_auth),
            None,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(listed["notes"].as_array().unwrap().is_empty());

        // /admin/api/system and /admin/api/system/reindex require global admin
        assert_eq!(
            send(&app, Method::GET, "/admin/api/system", Some(&rw_auth), None, None)
                .await
                .0,
            StatusCode::FORBIDDEN
        );
        let (st, _, sys) = send(
            &app,
            Method::GET,
            "/admin/api/system",
            None,
            Some(&admin_cookie),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(sys["db"], "memory");
        assert_eq!(sys["total_sessions"], 1);

        let (st, _, reidx) = send(
            &app,
            Method::POST,
            "/admin/api/system/reindex",
            None,
            Some(&admin_cookie),
            Some(json!({})),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(reidx["reindexed"], 0);
    }

    async fn send_custom(
        app: &Router,
        method: Method,
        uri: &str,
        extra_headers: &[(&str, &str)],
        peer: Option<SocketAddr>,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        for (k, v) in extra_headers {
            builder = builder.header(*k, *v);
        }
        let mut req = match body {
            Some(v) => builder
                .header("content-type", "application/json")
                .body(Body::from(v.to_string()))
                .unwrap(),
            None => builder.body(Body::empty()).unwrap(),
        };
        if let Some(addr) = peer {
            req.extensions_mut().insert(ConnectInfo(addr));
        }
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            json!({ "_raw": String::from_utf8_lossy(&bytes).to_string() })
        });
        (status, headers, json)
    }

    #[tokio::test]
    async fn test_9_rbac_rw_cannot_change_note_status_via_put() {
        let app = test_app(false);
        let admin_cookie = setup_admin_and_ws(&app, "review-ws").await;
        let (st, _, _) = send(
            &app,
            Method::PATCH,
            "/admin/api/workspaces/review-ws",
            None,
            Some(&admin_cookie),
            Some(json!({ "auto_publish": "review" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let (rw_tok, _) = create_token(&app, &admin_cookie, "review-ws", "dev", "rw").await;
        let rw_auth = format!("Bearer {rw_tok}");

        // Non-admin rw creates a note -> starts as pending_review
        let (st, _, note) = send(
            &app,
            Method::POST,
            "/v1/workspaces/review-ws/notes",
            Some(&rw_auth),
            None,
            Some(json!({ "title": "Pending draft", "body": "Needs review." })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        assert_eq!(note["status"], "pending_review");
        let note_id = note["id"].as_str().unwrap();

        // Regression: rw MUST NOT promote pending_review -> active via PUT (403 Forbidden)
        let (st, _, _) = send(
            &app,
            Method::PUT,
            &format!("/v1/workspaces/review-ws/notes/{note_id}"),
            Some(&rw_auth),
            None,
            Some(json!({ "expected_version": 1, "status": "active" })),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // rw MUST NOT set status to any value via PUT (even pending_review or archived)
        let (st, _, _) = send(
            &app,
            Method::PUT,
            &format!("/v1/workspaces/review-ws/notes/{note_id}"),
            Some(&rw_auth),
            None,
            Some(json!({ "expected_version": 1, "status": "archived" })),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // Verify note remained pending_review at version 1
        let (st, _, current) = send(
            &app,
            Method::GET,
            &format!("/v1/workspaces/review-ws/notes/{note_id}"),
            Some(&rw_auth),
            None,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(current["status"], "pending_review");
        assert_eq!(current["version"], 1);

        // rw CAN still edit content without supplying status (status stays pending_review)
        let (st, _, edited) = send(
            &app,
            Method::PUT,
            &format!("/v1/workspaces/review-ws/notes/{note_id}"),
            Some(&rw_auth),
            None,
            Some(json!({ "expected_version": 1, "body": "Revised draft." })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(edited["status"], "pending_review");
        assert_eq!(edited["version"], 2);

        // Admin CAN transition status via PUT
        let (st, _, promoted) = send(
            &app,
            Method::PUT,
            &format!("/v1/workspaces/review-ws/notes/{note_id}"),
            None,
            Some(&admin_cookie),
            Some(json!({ "expected_version": 2, "status": "active" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(promoted["status"], "active");
        assert_eq!(promoted["version"], 3);
    }

    #[tokio::test]
    async fn test_10_bootstrap_secret_enforced_on_setup() {
        let mut st_body = test_state(false);
        st_body.bootstrap_secret = Some("top-secret-bootstrap-42".to_string());
        let app_body = build_router(st_body);

        // Missing secret -> 403 Forbidden
        let (st, _, _) = send(
            &app_body,
            Method::POST,
            "/admin/api/setup",
            None,
            None,
            Some(json!({ "username": "root", "password": "strongpassword123" })),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // Wrong secret in JSON body -> 403 Forbidden
        let (st, _, _) = send(
            &app_body,
            Method::POST,
            "/admin/api/setup",
            None,
            None,
            Some(json!({
                "username": "root",
                "password": "strongpassword123",
                "bootstrap_secret": "wrong-secret"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // Wrong secret in header -> 403 Forbidden
        let (st, _, _) = send_custom(
            &app_body,
            Method::POST,
            "/admin/api/setup",
            &[("x-frag-bootstrap", "wrong-secret")],
            None,
            Some(json!({ "username": "root", "password": "strongpassword123" })),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // Matching secret in JSON body -> 201 Created
        let (st, _, body) = send(
            &app_body,
            Method::POST,
            "/admin/api/setup",
            None,
            None,
            Some(json!({
                "username": "root",
                "password": "strongpassword123",
                "bootstrap_secret": "top-secret-bootstrap-42"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        assert_eq!(body["username"], "root");

        // Matching secret in X-Frag-Bootstrap header -> 201 Created on fresh server
        let mut st_hdr = test_state(false);
        st_hdr.bootstrap_secret = Some("header-secret-99".to_string());
        let app_hdr = build_router(st_hdr);

        let (st, _, body) = send_custom(
            &app_hdr,
            Method::POST,
            "/admin/api/setup",
            &[("x-frag-bootstrap", "header-secret-99")],
            None,
            Some(json!({ "username": "admin", "password": "strongpassword123" })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        assert_eq!(body["username"], "admin");
    }

    #[tokio::test]
    async fn test_11_rate_limit_proxy_trust_and_global_buckets() {
        // trust_proxy=false ignores spoofed X-Forwarded-For headers
        let mut st_untrusted = test_state(false);
        st_untrusted.rate_limiter = Arc::new(LoginRateLimiter::new(
            2,
            std::time::Duration::from_secs(60),
        ));
        st_untrusted.trust_proxy = false;
        let app_untrusted = build_router(st_untrusted);
        let _ = setup_admin_and_ws(&app_untrusted, "rl").await;
        let peer: SocketAddr = "10.10.0.5:50000".parse().unwrap();

        for i in 0..2 {
            let xff = format!("198.51.100.{i}");
            let (st, _, _) = send_custom(
                &app_untrusted,
                Method::POST,
                "/admin/api/login",
                &[("x-forwarded-for", &xff)],
                Some(peer),
                Some(json!({ "username": "root", "password": "bad-password" })),
            )
            .await;
            assert_eq!(st, StatusCode::UNAUTHORIZED);
        }
        // 3rd attempt with a new spoofed XFF still hits rate limit on real peer IP
        let (st, _, _) = send_custom(
            &app_untrusted,
            Method::POST,
            "/admin/api/login",
            &[("x-forwarded-for", "203.0.113.77")],
            Some(peer),
            Some(json!({ "username": "root", "password": "supersecretpassword" })),
        )
        .await;
        assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);

        // trust_proxy=true uses rightmost XFF IP AND enforces global username + token-prefix buckets
        let mut st_trusted = test_state(false);
        st_trusted.rate_limiter = Arc::new(LoginRateLimiter::new(
            2,
            std::time::Duration::from_secs(60),
        ));
        st_trusted.trust_proxy = true;
        let app_trusted = build_router(st_trusted);
        let _ = setup_admin_and_ws(&app_trusted, "rl2").await;

        // Distributed brute force on username "root" across 6 distinct IPs (global limit = 2 * 3 = 6)
        for i in 1..=6 {
            let xff = format!("1.1.1.{i}, 203.0.113.{i}");
            let (st, _, _) = send_custom(
                &app_trusted,
                Method::POST,
                "/admin/api/login",
                &[("x-forwarded-for", &xff)],
                Some(peer),
                Some(json!({ "username": "root", "password": "bad-password" })),
            )
            .await;
            assert_eq!(st, StatusCode::UNAUTHORIZED);
        }
        // 7th distinct IP targeting same username is blocked by global username bucket
        let (st, _, _) = send_custom(
            &app_trusted,
            Method::POST,
            "/admin/api/login",
            &[("x-forwarded-for", "203.0.113.99")],
            Some(peer),
            Some(json!({ "username": "root", "password": "supersecretpassword" })),
        )
        .await;
        assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);

        // Distributed brute force on same token prefix across 6 distinct IPs
        for i in 10..16 {
            let xff = format!("198.51.100.{i}");
            let tok = format!("frag_ws_abcd_guess_{i:04}");
            let (st, _, _) = send_custom(
                &app_trusted,
                Method::POST,
                "/admin/api/token-login",
                &[("x-forwarded-for", &xff)],
                Some(peer),
                Some(json!({ "token": tok })),
            )
            .await;
            assert_eq!(st, StatusCode::UNAUTHORIZED);
        }
        // 7th distinct IP targeting same token prefix is blocked globally
        let (st, _, _) = send_custom(
            &app_trusted,
            Method::POST,
            "/admin/api/token-login",
            &[("x-forwarded-for", "198.51.100.99")],
            Some(peer),
            Some(json!({ "token": "frag_ws_abcd_guess_9999" })),
        )
        .await;
        assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn test_12_health_hides_embedder_endpoint_csp_and_host_validation() {
        let mut st_cfg = test_state(false);
        st_cfg.embedder = Arc::new(
            Embedder::new(
                Some("http://ollama.internal:11434".to_string()),
                "bge-m3".to_string(),
                None,
            )
            .unwrap(),
        );
        st_cfg.public_url = None;
        st_cfg.trust_proxy = false;
        let app = build_router(st_cfg.clone());

        // /health must NEVER expose embedder.endpoint
        let (st, _, health) = send(&app, Method::GET, "/health", None, None, None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(health["embedder"]["configured"], true);
        assert_eq!(health["embedder"]["model"], "bge-m3");
        assert!(
            health["embedder"].get("endpoint").is_none(),
            "/health leaked embedder.endpoint: {health}"
        );

        // / and /admin serve exact CSP, X-Frame-Options, and X-Content-Type-Options
        for path in ["/", "/admin"] {
            let (st, hdrs, _) = send(&app, Method::GET, path, None, None, None).await;
            assert_eq!(st, StatusCode::OK);
            assert_eq!(
                hdrs.get(CONTENT_SECURITY_POLICY).unwrap().to_str().unwrap(),
                "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'"
            );
            assert_eq!(hdrs.get(X_FRAME_OPTIONS).unwrap(), "DENY");
            assert_eq!(hdrs.get(X_CONTENT_TYPE_OPTIONS).unwrap(), "nosniff");
        }

        // Host header validation and X-Forwarded-Proto trust checks
        assert!(is_valid_host_header("hub.example.com"));
        assert!(is_valid_host_header("hub.example.com:8787"));
        assert!(is_valid_host_header("127.0.0.1:8787"));
        assert!(is_valid_host_header("[::1]:8787"));
        assert!(!is_valid_host_header("evil.com/path"));
        assert!(!is_valid_host_header("user@evil.com"));
        assert!(!is_valid_host_header("evil.com; rm -rf /"));
        assert!(!is_valid_host_header("evil.com:99999"));
        assert!(!is_valid_host_header("evil.com:0"));
        assert!(!is_valid_host_header("-bad.example.com"));

        let mut hdrs = HeaderMap::new();
        hdrs.insert(HOST, HeaderValue::from_static("team.example.com:8443"));
        hdrs.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        // trust_proxy=false ignores X-Forwarded-Proto
        assert_eq!(
            st_cfg.effective_base_url(&hdrs),
            "http://team.example.com:8443"
        );
        // Malicious Host falls back to bind_addr
        let mut bad_hdrs = HeaderMap::new();
        bad_hdrs.insert(HOST, HeaderValue::from_static("evil.com/inject@foo"));
        assert_eq!(st_cfg.effective_base_url(&bad_hdrs), "http://127.0.0.1:8787");

        // trust_proxy=true honors X-Forwarded-Proto
        let mut st_trusted = st_cfg;
        st_trusted.trust_proxy = true;
        assert_eq!(
            st_trusted.effective_base_url(&hdrs),
            "https://team.example.com:8443"
        );
    }

    #[tokio::test]
    async fn test_13_list_notes_since_paginates_ascending_without_skips() {
        let state = test_state(false);
        let store = Arc::clone(&state.store);
        let app = build_router(state);
        let admin_cookie = setup_admin_and_ws(&app, "sync").await;
        let (ro_tok, _) = create_token(&app, &admin_cookie, "sync", "reader", "ro").await;
        let ro_auth = format!("Bearer {ro_tok}");

        let base = Utc::now() - Duration::seconds(30);
        let t1 = base + Duration::milliseconds(100);
        let t2 = base + Duration::milliseconds(200);
        let t3 = base + Duration::milliseconds(300);

        for (id, title, ts) in [("n1", "First", t1), ("n2", "Second", t2), ("n3", "Third", t3)] {
            store
                .create_or_dedup_note(NewNoteInput {
                    id: id.to_string(),
                    workspace_id: "sync".to_string(),
                    title: title.to_string(),
                    description: String::new(),
                    body: format!("Body {title}"),
                    kind: "fact".to_string(),
                    topics: vec!["ops".to_string()],
                    tags: Vec::new(),
                    projects: Vec::new(),
                    status: "active".to_string(),
                    author: "root".to_string(),
                    supersedes: Vec::new(),
                    embedding: None,
                    embedding_model: None,
                    now: ts,
                })
                .await
                .unwrap();
        }

        // Page 1 with since=base & limit=2 returns oldest two (n1, n2) in ASC order
        let url1 = format!(
            "/v1/workspaces/sync/notes?since={}&limit=2",
            base.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)
        );
        let (st, _, page1) = send(&app, Method::GET, &url1, Some(&ro_auth), None, None).await;
        assert_eq!(st, StatusCode::OK);
        let ids1: Vec<&str> = page1["notes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids1, vec!["n1", "n2"]);
        let cursor1 = page1["cursor"].as_str().unwrap();

        // Page 2 with since=cursor1 returns remaining note (n3) without skipping anything
        let url2 = format!("/v1/workspaces/sync/notes?since={cursor1}&limit=2");
        let (st, _, page2) = send(&app, Method::GET, &url2, Some(&ro_auth), None, None).await;
        assert_eq!(st, StatusCode::OK);
        let ids2: Vec<&str> = page2["notes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids2, vec!["n3"]);
    }
}
