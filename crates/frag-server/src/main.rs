//! `frag-server` — self-hosted team knowledge and shared-sessions hub for `frag`.

mod api;
mod auth;
mod crew;
mod embed;
mod model;
mod pg;
mod store;

use crate::api::{AppState, build_router};
use crate::auth::LoginRateLimiter;
use crate::embed::Embedder;
use crate::pg::PgStore;
use crate::store::{HubStore, InMemoryStore};
use anyhow::{Context, Result};
use clap::Parser;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::TcpListener;
use tracing::info;
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(
    name = "frag-server",
    about = "Self-hosted team knowledge and shared-sessions hub for frag"
)]
struct Args {
    /// Address to bind the HTTP server to (e.g. 127.0.0.1:8787 or 0.0.0.0:8787).
    #[arg(long, env = "FRAG_BIND", default_value = "127.0.0.1:8787")]
    bind: String,

    /// PostgreSQL connection URL (omit or pass --memory-only for in-memory mode).
    #[arg(long, env = "FRAG_DATABASE_URL")]
    database_url: Option<String>,

    /// Central embedder endpoint (Ollama base/api/embed or OpenAI /v1/embeddings).
    #[arg(long, env = "FRAG_EMBED_URL")]
    embed_url: Option<String>,

    /// Embedding model name used by the central embedder.
    #[arg(long, env = "FRAG_EMBED_MODEL", default_value = "bge-m3")]
    embed_model: String,

    /// Optional bearer API key for authenticated OpenAI-compatible embedding endpoints.
    #[arg(long, env = "FRAG_EMBED_API_KEY")]
    embed_api_key: Option<String>,

    /// Public base URL advertised in `frag workspace join` commands.
    #[arg(long, env = "FRAG_PUBLIC_URL")]
    public_url: Option<String>,

    /// Optional shared secret required by POST /admin/api/setup before initial admin creation.
    #[arg(long, env = "FRAG_BOOTSTRAP_SECRET")]
    bootstrap_secret: Option<String>,

    /// Trust X-Forwarded-For and X-Forwarded-Proto headers from a reverse proxy.
    #[arg(long, env = "FRAG_TRUST_PROXY", default_value_t = false)]
    trust_proxy: bool,

    /// Disable the built-in Admin Web UI (`GET /` and `GET /admin` return 404).
    #[arg(long, env = "FRAG_NO_ADMIN_UI", default_value_t = false)]
    no_admin_ui: bool,

    /// Run completely in memory without PostgreSQL (ideal for demos and tests).
    #[arg(long, env = "FRAG_MEMORY_ONLY", default_value_t = false)]
    memory_only: bool,

    /// Probe GET /health on the configured bind address and exit 0 if healthy.
    #[arg(long, default_value_t = false)]
    healthcheck: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    if args.healthcheck {
        return run_healthcheck(&args.bind).await;
    }

    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("frag_server=info,tower_http=info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let db_url = args
        .database_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let store: Arc<dyn HubStore> = match (args.memory_only, db_url) {
        (true, _) | (false, None) => {
            info!("starting frag-server with in-memory store (non-persistent)");
            Arc::new(InMemoryStore::new())
        }
        (false, Some(url)) => {
            let pg = PgStore::connect(url)
                .await
                .context("initializing PostgreSQL store")?;
            info!(
                pgvector = pg.has_pgvector(),
                "connected to PostgreSQL and applied migrations"
            );
            Arc::new(pg)
        }
    };

    let embedder = Arc::new(
        Embedder::new(args.embed_url, args.embed_model, args.embed_api_key)
            .context("initializing central embedder")?,
    );
    if embedder.is_configured() {
        let status = embedder.status();
        info!(
            endpoint = %status.endpoint,
            model = %status.model,
            "central embedder enabled"
        );
    } else {
        info!("central embedder not configured; hybrid search running in lexical mode");
    }

    let bootstrap_secret = args
        .bootstrap_secret
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let state = AppState {
        store,
        embedder,
        rate_limiter: Arc::new(LoginRateLimiter::default()),
        public_url: args.public_url,
        bind_addr: args.bind.clone(),
        no_admin_ui: args.no_admin_ui,
        bootstrap_secret,
        trust_proxy: args.trust_proxy,
    };

    let bootstrap_protected = state.bootstrap_secret.is_some();
    let app = build_router(state);
    let listener = TcpListener::bind(&args.bind)
        .await
        .with_context(|| format!("binding TCP listener on {}", args.bind))?;
    info!(
        bind = %args.bind,
        admin_ui = !args.no_admin_ui,
        trust_proxy = args.trust_proxy,
        bootstrap_secret = bootstrap_protected,
        "frag-server listening"
    );

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .context("serving HTTP requests")?;

    info!("frag-server shut down cleanly");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

fn healthcheck_url(bind: &str) -> Result<String> {
    let addr: SocketAddr = bind
        .parse()
        .with_context(|| format!("parsing bind address '{bind}' for healthcheck"))?;
    let host = match addr.ip() {
        std::net::IpAddr::V4(ip) if ip.is_unspecified() => "127.0.0.1".to_string(),
        std::net::IpAddr::V6(ip) if ip.is_unspecified() => "[::1]".to_string(),
        std::net::IpAddr::V4(ip) => ip.to_string(),
        std::net::IpAddr::V6(ip) => format!("[{ip}]"),
    };
    Ok(format!("http://{host}:{}/health", addr.port()))
}

async fn run_healthcheck(bind: &str) -> Result<()> {
    let url = healthcheck_url(bind)?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .context("building healthcheck HTTP client")?;
    let resp = client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("GET {url}"))?;
    if !resp.status().is_success() {
        anyhow::bail!("healthcheck returned HTTP {}", resp.status());
    }
    let body: serde_json::Value = resp
        .json()
        .await
        .context("parsing healthcheck JSON response")?;
    if body.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
        anyhow::bail!("healthcheck response missing ok=true");
    }
    Ok(())
}
