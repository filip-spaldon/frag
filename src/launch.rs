//! Launching an agent for a frag session (SPEC §8, §9, §12). Used by the CLI and later the TUI.

use crate::adapters::{self, Adapter, Injection, LaunchRequest};
use crate::cli::Ctx;
use crate::config::Paths;
use crate::ingest;
use crate::model::{AgentKind, now_ms};
use crate::noise;
use crate::render;
use crate::store;
use anyhow::{Context, Result, bail};
use rusqlite::params;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const TURN_PUSH_DEBOUNCE: Duration = Duration::from_secs(20);
const TURN_PUSH_MAX_LAG: Duration = Duration::from_secs(60);
const CAPTURE_DEBOUNCE: Duration = Duration::from_secs(30);
const LOCK_RENEW_INTERVAL: Duration = Duration::from_secs(5 * 60);
const LOCK_RENEW_RETRY_BACKOFF: Duration = Duration::from_secs(30);
const LOCK_IDLE_CUTOFF: Duration = Duration::from_secs(30 * 60);
const LOCK_TTL_SECS: u64 = 900;
const WORKER_TICK_INTERVAL: Duration = Duration::from_secs(2);

/// Title of a frag-origin session until its first segment provides one.
pub const PLACEHOLDER_TITLE: &str = "new session";

#[derive(Clone, Debug)]
pub struct LaunchSpec {
    pub session_id: String,
    pub agent: AgentKind,
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Native session id to resume; `None` starts a new native session.
    pub resume_native: Option<String>,
    pub prompt: Option<String>,
    /// Non-interactive: capture stdout (`claude -p` / `codex exec`).
    pub print: bool,
}

#[derive(Debug, Default)]
pub struct LaunchOutcome {
    pub native_id: Option<String>,
    pub segment_id: Option<String>,
    /// Captured stdout in print mode.
    pub stdout: Option<String>,
    pub success: bool,
    /// Nothing was said, so the agent wrote no transcript and frag kept no session.
    pub discarded: bool,
}

pub fn build_injection(ctx: &Ctx, agent: AgentKind, cwd: &Path) -> Result<Injection> {
    shared_injection(&ctx.paths, &ctx.cfg, agent, cwd)
}

pub(crate) fn shared_injection(paths: &Paths, cfg: &crate::config::Config, agent: AgentKind, cwd: &Path) -> Result<Injection> {
    if !cfg.agent_enabled(agent) {
        bail!("{} is not set up in frag (frag setup)", agent.name());
    }
    // Every launch: settings, skills and subagents of frag's agent home follow the shared layer
    // (render_if_stale syncs the homes when it renders).
    if !render::render_if_stale(paths, cfg)? {
        crate::env::sync(paths, cfg)?;
    }
    let g = &paths.generated;
    let mut inj = Injection {
        mcp: crate::settings::launch_mcp(paths, agent, cwd)?,
        memory_dir: None,
        frag_bin: Some(frag_exe()?),
        ..Default::default()
    };
    // Claude: instructions per launch; memory, skills and subagents come from its home. Codex
    // reads everything from its home (AGENTS.md, config.toml, skills).
    if agent == AgentKind::Claude {
        inj.instructions_file = Some(g.join("claude/instructions.md"));
    }
    Ok(inj)
}

fn claimed_ids(ctx: &Ctx) -> Result<Vec<String>> {
    let mut st = ctx.store.conn.prepare("SELECT native_id FROM launches WHERE native_id IS NOT NULL")?;
    Ok(st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
}

/// Finds the native transcript of this launch.
fn find_native(ctx: &Ctx, ad: &dyn Adapter, spec: &LaunchSpec, new_id: &Option<String>, since_ms: i64, agy_log: Option<&Path>) -> Result<Option<(String, PathBuf)>> {
    if let Some(id) = spec.resume_native.as_ref().or(new_id.as_ref()) {
        let seg = ctx.store.segment(&store::segment_id(spec.agent, id))?;
        let path = seg.map(|s| PathBuf::from(s.transcript_path)).or_else(|| ad.transcript_path(&spec.cwd, id));
        return Ok(path.filter(|p| p.exists()).map(|p| (id.clone(), p)));
    }
    if let Some(log) = agy_log {
        return adapters::agy::created_conversation(log, &ctx.paths.agy_root());
    }
    ad.identify_new(&spec.cwd, since_ms, &claimed_ids(ctx)?)
}

fn ingest_and_attach(
    ctx: &Ctx,
    ad: &dyn Adapter,
    spec: &LaunchSpec,
    native: &(String, PathBuf),
    agy_log: Option<&Path>,
    launched_model: Option<&str>,
    launched_effort: Option<&str>,
) -> Result<String> {
    let noise_res = noise::compile(&ctx.cfg.noise.extra_patterns);
    let ingested = ingest::ingest_file_with(&ctx.store, ad, &native.1, &noise_res)?;
    if spec.agent == AgentKind::Claude {
        // `/btw` questions are only in Claude Code's prompt history; not fatal.
        let _ = ingest::sync_claude_btw(&ctx.store, &ctx.paths.claude_root());
    }
    let seg_id = store::segment_id(spec.agent, &native.0);
    let seg = ctx.store.segment(&seg_id)?.context("segment missing after ingest")?;
    if spec.agent == AgentKind::Agy && seg.cwd.is_empty() && !spec.cwd.as_os_str().is_empty() {
        ctx.store.conn.execute("UPDATE segments SET cwd=?2 WHERE id=?1", params![seg_id, spec.cwd.to_string_lossy()])?;
    }
    if spec.agent == AgentKind::Agy
        && let Some((model, effort)) = agy_log.and_then(|log| adapters::agy::selected_model(log, &ctx.paths.agy_root()))
    {
        ctx.store.set_segment_choice(&seg_id, Some(&model), effort.as_deref())?;
    } else if seg.model.is_none()
        && let Some(m) = launched_model.filter(|m| !m.is_empty())
    {
        ctx.store.set_segment_choice(&seg_id, Some(m), launched_effort.filter(|e| !e.is_empty()))?;
    }
    if seg.session_id.as_deref() != Some(spec.session_id.as_str()) {
        ctx.store.attach_segment(&seg_id, &spec.session_id)?;
    }
    if spec.resume_native.is_none() && let Some(title) = ingested.custom_title {
        ctx.store.sync_title(&spec.session_id, &title)?;
    } else if spec.resume_native.is_none()
        && let Some(title) = seg.title.as_deref()
    {
        ctx.store.sync_title(&spec.session_id, title)?;
    }
    ctx.store.touch_session(&spec.session_id)?;
    Ok(seg_id)
}

/// Path of the frag executable. After `cargo install` replaces the binary under a running frag,
/// Linux reports `<path> (deleted)`; the new binary at `<path>` is the one to start.
pub fn frag_exe() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("locating the frag executable")?;
    Ok(live_exe(exe))
}

fn live_exe(exe: PathBuf) -> PathBuf {
    if !exe.exists()
        && let Some(s) = exe.to_str().and_then(|s| s.strip_suffix(" (deleted)"))
    {
        return PathBuf::from(s);
    }
    exe
}

/// A TUI launch: the agent runs hosted in a PTY (`bg`), so the TUI can detach from it.
pub struct PtyHooks {
    pub termios: Option<crate::pty::SavedTermios>,
    pub link: Arc<crate::bg::Link>,
}

pub fn launch(ctx: &Ctx, spec: &LaunchSpec) -> Result<LaunchOutcome> {
    launch_with_pty(ctx, spec, None, None)
}

/// Exclusive OS-level advisory lock held while an interactive frag window has a session open.
/// Prevents opening the same session (Personal or Workspace) in two frag windows concurrently,
/// and prevents a second window from reusing or unlocking the first window's remote `rw` lease.
/// The kernel releases the flock automatically if the owning process exits or crashes.
#[derive(Debug)]
pub struct ActiveSessionLock {
    path: PathBuf,
    _file: std::fs::File,
}

fn active_session_lock_path(paths: &Paths, sid: &str) -> Result<PathBuf> {
    if !valid_lock_component(sid) {
        bail!("invalid session id for active lock: {sid:?}");
    }
    Ok(paths.active_sessions_dir().join(format!("{sid}.lock")))
}

fn valid_lock_component(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn workspace_lock_path(paths: &Paths, workspace: &str, snap_id: &str) -> Result<PathBuf> {
    if !valid_lock_component(workspace) || !valid_lock_component(snap_id) {
        bail!("invalid workspace or shared session id for active lock");
    }
    Ok(paths.active_sessions_dir().join(format!("{workspace}.{snap_id}.lock")))
}

fn ensure_active_sessions_dir(paths: &Paths) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;

    let dir = paths.active_sessions_dir();
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    if !std::fs::symlink_metadata(&dir)?.is_dir() {
        bail!("refusing non-directory active sessions path {}", dir.display());
    }
    Ok(())
}

impl ActiveSessionLock {
    /// Non-blocking exclusive lock for `sid`. Fails if another live frag process holds it.
    pub fn try_acquire(paths: &Paths, sid: &str) -> Result<Self> {
        let path = active_session_lock_path(paths, sid)?;
        Self::acquire(paths, path)
    }

    pub fn try_acquire_workspace(paths: &Paths, workspace: &str, snap_id: &str) -> Result<Self> {
        Self::acquire(paths, workspace_lock_path(paths, workspace, snap_id)?)
    }

    fn acquire(paths: &Paths, path: PathBuf) -> Result<Self> {
        ensure_active_sessions_dir(paths)?;
        let file = open_session_lock(&path, true)
            .with_context(|| format!("opening active session lock {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => bail!("session is already open in another frag window"),
            Err(std::fs::TryLockError::Error(err)) => return Err(err).with_context(|| format!("locking {}", path.display())),
        }
        Ok(Self { path, _file: file })
    }
}

impl Drop for ActiveSessionLock {
    fn drop(&mut self) {
        // A fork can briefly inherit the open file before exec closes its copy.
        let _ = self._file.unlock();
    }
}

/// Returns `true` iff another live frag process currently holds the active lock for `sid`.
pub fn is_session_active(paths: &Paths, sid: &str) -> bool {
    active_session_lock_path(paths, sid).is_ok_and(|path| is_lock_held(&path))
}

pub fn is_workspace_session_active(paths: &Paths, workspace: &str, snap_id: &str) -> bool {
    workspace_lock_path(paths, workspace, snap_id).is_ok_and(|path| is_lock_held(&path))
}

fn open_session_lock(path: &Path, create: bool) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    let file = std::fs::OpenOptions::new()
        .read(true).write(true).create(create)
        .mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        bail!("refusing non-file active session lock path {}", path.display());
    }
    Ok(file)
}

fn is_lock_held(path: &Path) -> bool {
    open_session_lock(path, false)
        .is_ok_and(|file| matches!(file.try_lock_shared(), Err(std::fs::TryLockError::WouldBlock)))
}

/// Returns the set of session IDs currently open in any live frag window on this machine.
pub fn active_session_ids(paths: &Paths) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    let Ok(rd) = std::fs::read_dir(paths.active_sessions_dir()) else { return out };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(s) = name.to_str() else { continue };
        let Some(sid) = s.strip_suffix(".lock") else { continue };
        if is_session_active(paths, sid) {
            out.insert(sid.to_string());
        }
    }
    out
}

/// A live launch can publish its snapshot after taking its local session lock.
pub fn check_workspace_links(
    store: &store::Store,
    paths: &Paths,
    workspace: &str,
    snap_id: &str,
    except: Option<&str>,
) -> Result<()> {
    let mut stmt = store.conn.prepare("SELECT id FROM sessions WHERE workspace=?1 AND remote_snap_id=?2")?;
    for sid in stmt.query_map([workspace, snap_id], |row| row.get::<_, String>(0))? {
        let sid = sid?;
        if Some(sid.as_str()) != except && is_session_active(paths, &sid) {
            bail!("session is already open in another frag window");
        }
    }
    Ok(())
}

/// Keep the same reservation through agent execution and exit sync.
pub fn with_session_lock<T>(
    ctx: &Ctx,
    sid: &str,
    workspace_reservation: Option<&ActiveSessionLock>,
    run: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let _local = ActiveSessionLock::try_acquire(&ctx.paths, sid)?;
    let session = ctx.store.session(sid)?;
    let _workspace = if let Some(snap_id) = session.remote_snap_id.as_deref() {
        let path = workspace_lock_path(&ctx.paths, &session.workspace, snap_id)?;
        let acquired = if workspace_reservation.is_some_and(|lock| lock.path == path) {
            None
        } else {
            Some(ActiveSessionLock::acquire(&ctx.paths, path)?)
        };
        check_workspace_links(&ctx.store, &ctx.paths, &session.workspace, snap_id, Some(sid))?;
        acquired
    } else {
        None
    };
    run()
}

pub fn launch_with_pty(
    ctx: &Ctx,
    spec: &LaunchSpec,
    pty: Option<PtyHooks>,
    workspace_reservation: Option<&ActiveSessionLock>,
) -> Result<LaunchOutcome> {
    with_session_lock(ctx, &spec.session_id, workspace_reservation, || launch_locked(ctx, spec, pty))
}

pub(crate) fn launch_locked(ctx: &Ctx, spec: &LaunchSpec, pty: Option<PtyHooks>) -> Result<LaunchOutcome> {
    if let Some(id) = spec.resume_native.as_deref().filter(|id| !adapters::valid_native_id(id)) {
        bail!("not a session id: {id:?}");
    }
    if let Some(native) = &spec.resume_native {
        let mut stmt = ctx.store.conn.prepare(
            "SELECT DISTINCT l.session_id FROM launches l
             WHERE l.agent=?1 AND l.session_id!=?3 AND (
                l.native_id=?2 OR (l.native_id IS NULL AND EXISTS (
                    SELECT 1 FROM segments g JOIN sessions s ON s.id=g.session_id
                    WHERE g.agent=?1 AND g.native_id=?2 AND s.id=?3 AND s.origin='external'
                        AND g.cwd=l.cwd AND COALESCE(g.started_at,g.last_activity_at)>=l.started_at
                ))
             )",
        )?;
        for owner in stmt.query_map(params![spec.agent.as_str(), native, spec.session_id], |row| row.get::<_, String>(0))? {
            if is_session_active(&ctx.paths, &owner?) {
                bail!("session is already open in another frag window");
            }
        }
    }
    let mut model = spec.model.clone();
    let mut effort = spec.effort.clone();
    if spec.agent == AgentKind::Agy && model.as_deref().unwrap_or("").is_empty() {
        // Pin every Agy launch to a concrete model when one is known, so another Agy window
        // writing to the shared settings.json cannot switch this session's model live.
        let acfg = ctx.cfg.agent(AgentKind::Agy);
        if !acfg.default_model.is_empty() {
            model = Some(acfg.default_model.clone());
            if effort.as_deref().unwrap_or("").is_empty() && !acfg.default_effort.is_empty() {
                effort = Some(acfg.default_effort.clone());
            }
        }
    }
    adapters::validate_model_effort(model.as_deref(), effort.as_deref())?;
    let ad = adapters::adapter(spec.agent, &ctx.paths);
    let mut injection = build_injection(ctx, spec.agent, &spec.cwd)?;
    let session_row = ctx.store.session(&spec.session_id).ok();
    let active_ws = session_row
        .as_ref()
        .map(|s| s.workspace.trim().to_string())
        .filter(|w| !w.is_empty() && !w.eq_ignore_ascii_case("personal"));
    let mut home_override = None;
    if let Some(ws_env) = prepare_workspace_env(ctx, spec.agent, active_ws.as_deref())? {
        if let Some(f) = ws_env.instructions_file {
            injection.instructions_file = Some(f);
        }
        if let Some(d) = ws_env.plugin_dir {
            injection.plugin_dir = Some(d);
        }
        home_override = ws_env.home_override;
    }
    let _mcp_guard = if spec.agent == AgentKind::Claude {
        let dir = ctx.paths.generated.join("claude");
        if let Some(json) = adapters::claude::mcp_config_json(&injection, &spec.session_id, active_ws.as_deref()) {
            let guard = write_private_mcp(&dir, &json)?;
            injection.mcp_config_file = Some(guard.path.clone());
            Some(guard)
        } else {
            None
        }
    } else {
        None
    };
    let new_id = (spec.agent == AgentKind::Claude && spec.resume_native.is_none()).then(|| uuid::Uuid::new_v4().to_string());
    let req = LaunchRequest {
        cwd: spec.cwd.clone(),
        model: model.clone(),
        effort: effort.clone(),
        resume: spec.resume_native.clone(),
        new_native_id: new_id.clone(),
        frag_session: spec.session_id.clone(),
        injection,
        initial_prompt: spec.prompt.clone(),
        print: spec.print,
        workspace: active_ws.clone(),
        home_override,
    };
    let mut cmd = ad.launch_command(&req, ctx.cfg.agent(spec.agent))?;
    let agy_log = if spec.agent == AgentKind::Agy {
        let path = ctx.paths.agy_root().join(format!("antigravity-cli/log/frag-{}.log", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(path.parent().unwrap())?;
        adapters::create_private(&path)?;
        cmd.arg("--log-file").arg(&path);
        Some(PrivateLog(path))
    } else {
        None
    };
    let log_path = agy_log.as_ref().map(|log| log.0.as_path());
    let started = now_ms();
    ctx.store.conn.execute(
        "INSERT INTO launches (session_id, agent, cwd, started_at, native_id) VALUES (?1,?2,?3,?4,?5)",
        params![spec.session_id, spec.agent.as_str(), spec.cwd.to_string_lossy(), started, spec.resume_native.clone().or(new_id.clone())],
    )?;
    let launch_row = ctx.store.conn.last_insert_rowid();
    // Agy deletes a `/btw` side question as soon as its overlay closes: read them while it runs.
    let mut agy_sides = (spec.agent == AgentKind::Agy && !spec.print)
        .then(|| ctx.store.path().and_then(|db| AgySideWatcher::spawn(db.to_path_buf(), ctx.paths.clone(), started - 1000)))
        .flatten();

    let in_pty = pty.is_some();
    let workspace_exit = (!spec.print && active_ws.is_some()).then(|| WorkspaceExit {
        ctx, sid: &spec.session_id,
    });
    let mut live_worker = if workspace_exit.is_some() {
        ctx.store.path().and_then(|db_path| {
            let init_max = ctx.store.session_max_item_id(&spec.session_id).unwrap_or(0);
            let init_pushed = session_row.as_ref().map(|s| s.last_synced_item_id).unwrap_or(0);
            LiveSyncWorker::spawn(
                db_path.to_path_buf(),
                ctx.paths.clone(),
                ctx.cfg.clone(),
                spec.session_id.clone(),
                init_max,
                init_pushed,
            )
            .ok()
        })
    } else {
        None
    };
    let mut out = LaunchOutcome::default();
    if spec.print {
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::inherit());
        let o = cmd.output().with_context(|| format!("running {}", ctx.cfg.agent(spec.agent).binary))?;
        out.success = o.status.success();
        out.stdout = Some(String::from_utf8_lossy(&o.stdout).into_owned());
    } else if let Some(hooks) = pty {
        // Hosted: the TUI thread owns the terminal (and the tmux title while attached).
        let title = ctx.store.session(&spec.session_id).ok().map(|s| s.title).unwrap_or_default();
        hooks.link.set_session(&spec.session_id, spec.agent, &title);
        let worker_ref = live_worker.as_ref();
        let link = &hooks.link;
        let mut poll_cb = || {
            // Keep the index live; errors here are not fatal.
            if let Ok(Some(n)) = find_native(ctx, ad.as_ref(), spec, &new_id, started, log_path) {
                let _ = ingest_and_attach(ctx, ad.as_ref(), spec, &n, log_path, model.as_deref(), effort.as_deref());
                if let Some(worker) = worker_ref
                    && let Ok(max_id) = ctx.store.session_max_item_id(&spec.session_id)
                {
                    worker.notify_transcript_updated(max_id);
                }
                if let Ok(s) = ctx.store.session(&spec.session_id) {
                    link.set_title(&s.title);
                }
            }
        };
        let status = crate::bg::run_hosted(&mut cmd, link, hooks.termios, &mut poll_cb)
            .with_context(|| format!("running {}", ctx.cfg.agent(spec.agent).binary))?;
        out.success = status.success();
    } else {
        let mut child = cmd.spawn().with_context(|| format!("running {}", ctx.cfg.agent(spec.agent).binary))?;
        let mut tmux = TmuxWindow::enter(
            ctx.store.session(&spec.session_id).ok().map(|s| s.title).as_deref().unwrap_or(""),
        );
        let mut last_poll = Instant::now();
        let status = loop {
            if let Some(st) = child.try_wait()? {
                break st;
            }
            std::thread::sleep(Duration::from_millis(250));
            if last_poll.elapsed() >= Duration::from_secs(5) {
                last_poll = Instant::now();
                // Keep the index live; errors here are not fatal.
                if let Ok(Some(n)) = find_native(ctx, ad.as_ref(), spec, &new_id, started, log_path) {
                    let _ = ingest_and_attach(ctx, ad.as_ref(), spec, &n, log_path, model.as_deref(), effort.as_deref());
                    if let Some(worker) = live_worker.as_ref()
                        && let Ok(max_id) = ctx.store.session_max_item_id(&spec.session_id)
                    {
                        worker.notify_transcript_updated(max_id);
                    }
                    if let Some(tw) = tmux.as_mut()
                        && let Ok(s) = ctx.store.session(&spec.session_id)
                    {
                        tw.set_title(&s.title);
                    }
                }
            }
        };
        drop(tmux);
        out.success = status.success();
    }
    if let Some(w) = agy_sides.as_mut() {
        w.finish();
    }

    // The agent may flush its transcript just after exit.
    let mut native = find_native(ctx, ad.as_ref(), spec, &new_id, started, log_path)?;
    if native.is_none() {
        for _ in 0..6 {
            std::thread::sleep(Duration::from_millis(500));
            native = find_native(ctx, ad.as_ref(), spec, &new_id, started, log_path)?;
            if native.is_some() {
                break;
            }
        }
    }
    if let Some(n) = native {
        out.segment_id = Some(ingest_and_attach(ctx, ad.as_ref(), spec, &n, log_path, model.as_deref(), effort.as_deref())?);
        ctx.store
            .conn
            .execute("UPDATE launches SET native_id=?2 WHERE id=?1", params![launch_row, n.0])?;
        out.native_id = Some(n.0);
    }
    if let Some(mut worker) = live_worker.take() {
        worker.shutdown();
    }
    if workspace_exit.is_some() {
        flush_workspace_session_on_exit(ctx, &spec.session_id);
    }
    drop(workspace_exit);
    if !spec.print && ctx.cfg.memory.auto_capture && out.segment_id.is_some() {
        maybe_capture_after_launch(ctx, &spec.session_id, !in_pty);
    }
    Ok(out)
}

fn prepare_workspace_env(
    ctx: &Ctx,
    agent: AgentKind,
    active_ws: Option<&str>,
) -> Result<Option<crate::env::WorkspaceLaunchEnv>> {
    let Some(ws) = active_ws else {
        return Ok(None);
    };
    // Best-effort pre-launch conditional asset sync (2s timeout; offline falls back silently to local cache).
    let _ = crate::workspace::sync_workspace_assets(&ctx.paths, &ctx.cfg, ws, Some(2));
    Ok(Some(crate::env::prepare_workspace_launch(&ctx.paths, &ctx.cfg, agent, ws)?))
}

fn flush_workspace_session_on_exit(ctx: &Ctx, session_id: &str) {
    let Ok(sess) = ctx.store.session(session_id) else {
        return;
    };
    if sess.workspace.eq_ignore_ascii_case("personal") {
        return;
    }
    if sess.share_mode == "rw" || sess.share_mode == "ro" {
        let _ = crate::workspace::sync_local_shared_session(&ctx.store, &ctx.paths, &ctx.cfg, session_id);
    }
}

struct WorkspaceExit<'a> {
    ctx: &'a Ctx,
    sid: &'a str,
}

impl Drop for WorkspaceExit<'_> {
    fn drop(&mut self) {
        release_workspace_lease(self.ctx, self.sid);
    }
}

fn release_workspace_lease(ctx: &Ctx, session_id: &str) {
    let Ok(updated) = ctx.store.session(session_id) else {
        return;
    };
    if updated.share_mode == "rw"
        && let Some(snap_id) = updated.remote_snap_id.as_deref()
        && crate::workspace::get_lock_lease(&ctx.paths, &updated.workspace, snap_id)
            .ok()
            .flatten()
            .is_some()
    {
        let _ = crate::workspace::unlock_session(
            &ctx.store,
            &ctx.paths,
            &ctx.cfg,
            &updated.workspace,
            snap_id,
            false,
        );
    }
}

#[derive(Clone, Copy, Debug)]
struct LiveSyncTimings {
    turn_push_debounce: Duration,
    turn_push_max_lag: Duration,
    capture_debounce: Duration,
    lock_renew_interval: Duration,
    lock_renew_retry_backoff: Duration,
    lock_idle_cutoff: Duration,
}

impl Default for LiveSyncTimings {
    fn default() -> Self {
        Self {
            turn_push_debounce: TURN_PUSH_DEBOUNCE,
            turn_push_max_lag: TURN_PUSH_MAX_LAG,
            capture_debounce: CAPTURE_DEBOUNCE,
            lock_renew_interval: LOCK_RENEW_INTERVAL,
            lock_renew_retry_backoff: LOCK_RENEW_RETRY_BACKOFF,
            lock_idle_cutoff: LOCK_IDLE_CUTOFF,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct LiveSyncSessionView<'a> {
    share_mode: &'a str,
    sync_status: &'a str,
    redact_on_push: bool,
    has_lock_lease: bool,
    auto_capture: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct LiveSyncActions {
    push_turns: bool,
    run_capture: bool,
    renew_lock: bool,
}

struct LiveSyncState {
    timings: LiveSyncTimings,
    last_activity: Instant,
    latest_item_id: i64,
    last_pushed_item_id: i64,
    first_dirty_push_at: Option<Instant>,
    last_dirty_push_at: Option<Instant>,
    secret_blocked_at: Option<(i64, bool)>,
    conflict_paused_at: Option<i64>,
    last_captured_item_id: i64,
    last_dirty_capture_at: Option<Instant>,
    last_lock_renew_at: Instant,
    last_lock_renew_failed_at: Option<Instant>,
}

impl LiveSyncState {
    fn new(now: Instant, init_max_item_id: i64, init_last_pushed_item_id: i64, timings: LiveSyncTimings) -> Self {
        let dirty_push = init_max_item_id > init_last_pushed_item_id;
        Self {
            timings,
            last_activity: now,
            latest_item_id: init_max_item_id,
            last_pushed_item_id: init_last_pushed_item_id,
            first_dirty_push_at: dirty_push.then_some(now),
            last_dirty_push_at: dirty_push.then_some(now),
            secret_blocked_at: None,
            conflict_paused_at: None,
            last_captured_item_id: init_max_item_id,
            last_dirty_capture_at: None,
            last_lock_renew_at: now,
            last_lock_renew_failed_at: None,
        }
    }

    fn on_transcript_updated(&mut self, max_item_id: i64, now: Instant) {
        if max_item_id <= self.latest_item_id {
            return;
        }
        self.latest_item_id = max_item_id;
        self.last_activity = now;
        let cleared_secret_block = self.secret_blocked_at.take().is_some();
        if max_item_id > self.last_pushed_item_id {
            if cleared_secret_block {
                self.first_dirty_push_at = Some(now);
            } else {
                self.first_dirty_push_at.get_or_insert(now);
            }
            self.last_dirty_push_at = Some(now);
        }
        if max_item_id > self.last_captured_item_id {
            self.last_dirty_capture_at = Some(now);
        }
    }

    fn evaluate(&self, now: Instant, view: &LiveSyncSessionView<'_>) -> LiveSyncActions {
        let mut actions = LiveSyncActions::default();

        let shared_mode = view.share_mode == "rw" || view.share_mode == "ro";
        let secret_paused = view.sync_status == "secret_blocked"
            && (!view.redact_on_push
                || self.secret_blocked_at == Some((self.latest_item_id, view.redact_on_push)));
        let conflict_paused = view.sync_status == "conflict"
            || self.conflict_paused_at == Some(self.latest_item_id);
        if shared_mode && !secret_paused && !conflict_paused && self.latest_item_id > self.last_pushed_item_id {
            let debounce_ready = self
                .last_dirty_push_at
                .is_some_and(|t| now.saturating_duration_since(t) >= self.timings.turn_push_debounce);
            let max_lag_ready = self
                .first_dirty_push_at
                .is_some_and(|t| now.saturating_duration_since(t) >= self.timings.turn_push_max_lag);
            if debounce_ready || max_lag_ready {
                actions.push_turns = true;
            }
        }

        if view.auto_capture
            && self.latest_item_id > self.last_captured_item_id
            && self
                .last_dirty_capture_at
                .is_some_and(|t| now.saturating_duration_since(t) >= self.timings.capture_debounce)
        {
            actions.run_capture = true;
        }

        if view.share_mode == "rw" && view.has_lock_lease {
            let idle = now.saturating_duration_since(self.last_activity);
            let since_renew = now.saturating_duration_since(self.last_lock_renew_at);
            let backoff_ok = self.last_lock_renew_failed_at.is_none_or(|t| {
                now.saturating_duration_since(t) >= self.timings.lock_renew_retry_backoff
            });
            if idle <= self.timings.lock_idle_cutoff
                && since_renew >= self.timings.lock_renew_interval
                && backoff_ok
            {
                actions.renew_lock = true;
            }
        }

        actions
    }

    fn record_push_succeeded(&mut self, pushed_item_id: i64, now: Instant) {
        self.last_pushed_item_id = self.last_pushed_item_id.max(pushed_item_id);
        self.secret_blocked_at = None;
        self.conflict_paused_at = None;
        if self.latest_item_id <= self.last_pushed_item_id {
            self.first_dirty_push_at = None;
            self.last_dirty_push_at = None;
        } else {
            self.first_dirty_push_at = Some(now);
            self.last_dirty_push_at = Some(now);
        }
    }

    fn record_push_secret_blocked(&mut self, item_id: i64, redact_on_push: bool) {
        self.secret_blocked_at = Some((item_id, redact_on_push));
    }

    fn record_push_conflict(&mut self, item_id: i64) {
        self.conflict_paused_at = Some(item_id);
    }

    fn clear_conflict_pause(&mut self) {
        self.conflict_paused_at = None;
    }

    fn record_push_deferred(&mut self, now: Instant) {
        if self.latest_item_id > self.last_pushed_item_id {
            self.first_dirty_push_at = Some(now);
            self.last_dirty_push_at = Some(now);
        }
    }

    fn record_capture_done(&mut self, captured_item_id: i64) {
        self.last_captured_item_id = self.last_captured_item_id.max(captured_item_id);
        if self.latest_item_id <= self.last_captured_item_id {
            self.last_dirty_capture_at = None;
        }
    }

    fn record_lock_renewed(&mut self, now: Instant) {
        self.last_lock_renew_at = now;
        self.last_lock_renew_failed_at = None;
    }

    fn record_lock_renew_failed(&mut self, now: Instant) {
        self.last_lock_renew_failed_at = Some(now);
    }
}

/// How often the Agy `/btw` watcher looks for side questions.
const AGY_SIDE_POLL: Duration = Duration::from_secs(2);

/// Reads the `/btw` side questions of a running Agy launch (`ingest::capture_agy_sides`) on its
/// own thread and store connection, every `AGY_SIDE_POLL`, and once more when the agent exits.
struct AgySideWatcher {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl AgySideWatcher {
    fn spawn(db_path: PathBuf, paths: Paths, since_ms: i64) -> Option<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let done = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("frag-agy-btw".into())
            .spawn(move || {
                let Ok(store) = store::Store::open(&db_path) else { return };
                let ad = adapters::adapter(AgentKind::Agy, &paths);
                let mut plain = std::collections::HashSet::new();
                loop {
                    // Read after the flag: the pass after the exit is the last one.
                    let last = done.load(Ordering::Acquire);
                    ingest::capture_agy_sides(&store, ad.as_ref(), since_ms, &mut plain);
                    if last {
                        break;
                    }
                    let t = Instant::now();
                    while t.elapsed() < AGY_SIDE_POLL && !done.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            })
            .ok()?;
        Some(Self { stop, handle: Some(handle) })
    }

    /// The agent exited: the last pass, then the thread ends.
    fn finish(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for AgySideWatcher {
    fn drop(&mut self) {
        self.finish();
    }
}

enum LiveSyncSignal {
    TranscriptUpdated { max_item_id: i64 },
}

struct LiveSyncWorker {
    tx: Option<SyncSender<LiveSyncSignal>>,
    latest_hint: Arc<AtomicI64>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl LiveSyncWorker {
    fn spawn(
        db_path: PathBuf,
        paths: crate::config::Paths,
        cfg: crate::config::Config,
        session_id: String,
        init_max_item_id: i64,
        init_last_pushed_item_id: i64,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::sync_channel::<LiveSyncSignal>(1);
        let latest_hint = Arc::new(AtomicI64::new(init_max_item_id));
        let hint = Arc::clone(&latest_hint);
        let shutdown = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&shutdown);
        let handle = std::thread::Builder::new()
            .name("frag-live-sync".into())
            .spawn(move || {
                let Ok(worker_store) = store::Store::open(&db_path) else {
                    return;
                };
                let mut state = LiveSyncState::new(
                    Instant::now(),
                    init_max_item_id,
                    init_last_pushed_item_id,
                    LiveSyncTimings::default(),
                );
                let llm_in_flight = Arc::new(AtomicBool::new(false));
                loop {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    match rx.recv_timeout(WORKER_TICK_INTERVAL) {
                        Ok(LiveSyncSignal::TranscriptUpdated { max_item_id }) => {
                            let effective = max_item_id.max(hint.load(Ordering::Acquire));
                            state.on_transcript_updated(effective, Instant::now());
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            let hinted = hint.load(Ordering::Acquire);
                            if hinted > state.latest_item_id {
                                state.on_transcript_updated(hinted, Instant::now());
                            }
                        }
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(sess) = worker_store.session(&session_id) else {
                        continue;
                    };
                    if sess.workspace.eq_ignore_ascii_case("personal") {
                        continue;
                    }
                    if sess.sync_status != "secret_blocked"
                        || state
                            .secret_blocked_at
                            .is_some_and(|(_, was_redact)| !was_redact && sess.redact_on_push)
                    {
                        state.secret_blocked_at = None;
                    }
                    if sess.sync_status != "conflict" {
                        state.clear_conflict_pause();
                    }
                    let has_lock_lease = sess.share_mode == "rw"
                        && sess
                            .remote_snap_id
                            .as_deref()
                            .is_some_and(|snap_id| {
                                crate::workspace::has_active_lock_lease(&paths, &sess.workspace, snap_id)
                            });
                    let view = LiveSyncSessionView {
                        share_mode: &sess.share_mode,
                        sync_status: &sess.sync_status,
                        redact_on_push: sess.redact_on_push,
                        has_lock_lease,
                        auto_capture: cfg.memory.auto_capture,
                    };
                    let actions = state.evaluate(Instant::now(), &view);

                    if actions.push_turns && !stop.load(Ordering::Acquire) {
                        let target_item_id = state.latest_item_id;
                        match crate::workspace::sync_local_shared_session(&worker_store, &paths, &cfg, &session_id) {
                            Ok(crate::workspace::LivePushOutcome::Pushed { .. })
                            | Ok(crate::workspace::LivePushOutcome::UpToDate) => {
                                state.record_push_succeeded(target_item_id, Instant::now());
                            }
                            Ok(crate::workspace::LivePushOutcome::SecretBlocked { .. }) => {
                                state.record_push_secret_blocked(target_item_id, view.redact_on_push);
                            }
                            Ok(crate::workspace::LivePushOutcome::Conflict { .. }) => {
                                state.record_push_conflict(target_item_id);
                            }
                            Ok(crate::workspace::LivePushOutcome::SkippedPrivate)
                            | Err(_) => {
                                state.record_push_deferred(Instant::now());
                            }
                        }
                    }

                    if actions.run_capture && !stop.load(Ordering::Acquire) {
                        let target_item_id = state.latest_item_id;
                        let _ = crate::memory::capture::capture_session_zero_llm(&worker_store, &paths, &cfg, &session_id);
                        state.record_capture_done(target_item_id);
                        if should_spawn_llm_capture_for(&worker_store, &cfg, &session_id).unwrap_or(false) {
                            spawn_live_llm_capture_if_idle(&session_id, &llm_in_flight);
                        }
                    }

                    if actions.renew_lock && !stop.load(Ordering::Acquire) {
                        if let Some(snap_id) = sess.remote_snap_id.as_deref() {
                            match crate::workspace::lock_session(
                                &worker_store,
                                &paths,
                                &cfg,
                                &sess.workspace,
                                snap_id,
                                LOCK_TTL_SECS,
                            ) {
                                Ok(_) => state.record_lock_renewed(Instant::now()),
                                Err(_) => state.record_lock_renew_failed(Instant::now()),
                            }
                        } else {
                            state.record_lock_renew_failed(Instant::now());
                        }
                    }
                }
            })
            .context("spawning live workspace sync worker")?;
        Ok(Self {
            tx: Some(tx),
            latest_hint,
            shutdown,
            handle: Some(handle),
        })
    }

    fn notify_transcript_updated(&self, max_item_id: i64) {
        self.latest_hint.fetch_max(max_item_id, Ordering::Release);
        if let Some(tx) = &self.tx {
            let _ = tx.try_send(LiveSyncSignal::TranscriptUpdated { max_item_id });
        }
    }

    fn shutdown(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for LiveSyncWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn spawn_live_llm_capture_if_idle(session_id: &str, in_flight: &Arc<AtomicBool>) {
    #[cfg(not(test))]
    {
        if in_flight.swap(true, Ordering::AcqRel) {
            return;
        }
        match frag_exe().and_then(|exe| build_llm_capture_command(&exe, session_id).spawn().context("spawning live memory capture")) {
            Ok(mut child) => {
                let flag = Arc::clone(in_flight);
                let _ = std::thread::Builder::new().name("frag-live-llm-reap".into()).spawn(move || {
                    let _ = child.wait();
                    flag.store(false, Ordering::Release);
                });
            }
            Err(_) => {
                in_flight.store(false, Ordering::Release);
            }
        }
    }
    #[cfg(test)]
    {
        let _ = (session_id, in_flight);
    }
}

fn maybe_capture_after_launch(ctx: &Ctx, session_id: &str, log_stderr: bool) {
    if let Err(e) = crate::memory::capture::capture_session_zero_llm(&ctx.store, &ctx.paths, &ctx.cfg, session_id)
        && log_stderr
    {
        eprintln!("frag: memory capture warning: {e:#}");
    }
    match should_spawn_llm_capture(ctx, session_id) {
        Ok(true) => spawn_llm_capture_bg(session_id, log_stderr),
        Ok(false) => {}
        Err(e) if log_stderr => eprintln!("frag: memory capture warning: {e:#}"),
        Err(_) => {}
    }
}

fn should_spawn_llm_capture(ctx: &Ctx, session_id: &str) -> Result<bool> {
    should_spawn_llm_capture_for(&ctx.store, &ctx.cfg, session_id)
}

fn should_spawn_llm_capture_for(store: &store::Store, cfg: &crate::config::Config, session_id: &str) -> Result<bool> {
    use rusqlite::OptionalExtension;
    if !cfg.memory.llm_extract.eq_ignore_ascii_case("auto") {
        return Ok(false);
    }
    let session = store.session(session_id)?;
    if session.status == "trashed" || session.hidden.is_some() {
        return Ok(false);
    }
    let min_llm = cfg.memory.min_llm_turns as i64;
    if session.turns < min_llm {
        return Ok(false);
    }
    let max_item_id = store.session_max_item_id(session_id)?;
    if max_item_id <= 0 {
        return Ok(false);
    }
    let prev: Option<(String, i64, i64, i64)> = store
        .conn
        .query_row(
            "SELECT method, last_item_id, llm_last_item_id, llm_last_turns FROM memory_capture WHERE session_id = ?1",
            [session_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    Ok(match prev {
        None => true,
        Some((method, last_item_id, llm_last_item_id, llm_last_turns)) => {
            let eff_llm_item = if llm_last_item_id > 0 {
                llm_last_item_id
            } else if method == "llm" {
                last_item_id
            } else {
                0
            };
            max_item_id > eff_llm_item && (session.turns - llm_last_turns) >= min_llm
        }
    })
}

fn build_llm_capture_command(exe: &Path, session_id: &str) -> std::process::Command {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new(exe);
    // Inherit XDG_* env vars from this process; detach process group so terminal signals do not kill it.
    cmd.args(["memory", "capture", "--session", session_id, "--llm", "--quiet"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    cmd
}

fn spawn_and_reap(mut cmd: std::process::Command) -> Result<()> {
    let mut child = crate::pty::spawn(&mut cmd).context("spawning background memory capture")?;
    // Reap in a detached thread so long-running TUI never leaks zombie children.
    let _ = std::thread::Builder::new().name("frag-llm-reap".into()).spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn spawn_llm_capture_bg(session_id: &str, log_stderr: bool) {
    #[cfg(not(test))]
    {
        if let Err(e) = frag_exe().and_then(|exe| spawn_and_reap(build_llm_capture_command(&exe, session_id)))
            && log_stderr
        {
            eprintln!("frag: memory capture warning: {e:#}");
        }
    }
    #[cfg(test)]
    {
        let _ = (session_id, log_stderr);
    }
}


struct PrivateLog(PathBuf);

impl Drop for PrivateLog {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

const MAX_TMUX_TITLE: usize = 24;

fn format_tmux_title(title: &str) -> String {
    let clean: String = title
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if clean.is_empty() || clean == PLACEHOLDER_TITLE {
        return "frag".into();
    }
    if clean.chars().count() <= MAX_TMUX_TITLE {
        format!("frag: {clean}")
    } else {
        let cut: String = clean.chars().take(MAX_TMUX_TITLE - 1).collect();
        format!("frag: {}…", cut.trim_end())
    }
}

enum TmuxRestore {
    Auto,
    Manual(String),
}

/// Renames the current tmux window to `frag: <session title>` while an interactive agent runs
/// (or a hosted one is attached), and restores automatic-rename (or the user's previous manual
/// title) when the agent exits (or is detached).
pub(crate) struct TmuxWindow {
    pane: String,
    restore: TmuxRestore,
    current: String,
}

impl TmuxWindow {
    pub(crate) fn enter(title: &str) -> Option<Self> {
        std::env::var_os("TMUX").filter(|v| !v.is_empty())?;
        let pane = std::env::var("TMUX_PANE").ok().filter(|v| !v.is_empty())?;
        let out = std::process::Command::new("tmux")
            .args(["display-message", "-p", "-t", &pane, "#{automatic-rename}\t#{window_name}"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let line = String::from_utf8_lossy(&out.stdout);
        let (auto, old_name) = line.trim_end_matches(['\r', '\n']).split_once('\t')?;
        let restore = if auto == "1" {
            TmuxRestore::Auto
        } else {
            TmuxRestore::Manual(old_name.to_string())
        };
        let mut tw = Self { pane, restore, current: String::new() };
        tw.set_title(title);
        Some(tw)
    }

    pub(crate) fn set_title(&mut self, title: &str) {
        let formatted = format_tmux_title(title);
        if formatted == self.current {
            return;
        }
        let ok = std::process::Command::new("tmux")
            .args(["rename-window", "-t", &self.pane, "--", &formatted])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            self.current = formatted;
        }
    }
}

impl Drop for TmuxWindow {
    fn drop(&mut self) {
        let mut cmd = std::process::Command::new("tmux");
        match &self.restore {
            TmuxRestore::Auto => {
                cmd.args(["set-window-option", "-t", &self.pane, "automatic-rename", "on"]);
            }
            TmuxRestore::Manual(old) => {
                cmd.args(["rename-window", "-t", &self.pane, "--", old]);
            }
        }
        let _ = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
}

/// A `0600` `mcp-<uuid>.json` in `dir`, flock-ed while this guard lives and removed on drop.
pub(crate) struct PrivateMcp {
    pub(crate) path: PathBuf,
    _lock: std::fs::File,
}

/// Writes the Claude MCP config of one launch (crew roles too); `dir` is `generated/claude`.
pub(crate) fn write_private_mcp(dir: &Path, json: &str) -> Result<PrivateMcp> {
    write_private_file(dir, &format!("mcp-{}.json", uuid::Uuid::new_v4()), json)
}

/// Writes a crew role's system prompt (`prompt-<uuid>.md`, `0600`, same lifetime and sweeper as the MCP file).
pub(crate) fn write_private_prompt(dir: &Path, text: &str) -> Result<PrivateMcp> {
    write_private_file(dir, &format!("prompt-{}.md", uuid::Uuid::new_v4()), text)
}

fn write_private_file(dir: &Path, name: &str, content: &str) -> Result<PrivateMcp> {
    sweep_stale_mcp_configs(dir);
    std::fs::create_dir_all(dir)?;
    let path = dir.join(name);
    let mut f = adapters::create_private(&path)?;
    {
        use std::os::fd::AsRawFd;
        let _ = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    }
    std::io::Write::write_all(&mut f, content.as_bytes())?;
    Ok(PrivateMcp { path, _lock: f })
}

impl Drop for PrivateMcp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

const MCP_SWEEP_AGE: Duration = Duration::from_secs(24 * 3600);

/// Removes stale per-launch `mcp-*.json` files left behind when a previous frag process was killed.
/// Skips symlinks, files younger than 1 day, and files locked by a live frag process.
pub(crate) fn sweep_stale_mcp_configs(dir: &Path) {
    sweep_stale_mcp_configs_older_than(dir, MCP_SWEEP_AGE);
}

fn sweep_stale_mcp_configs_older_than(dir: &Path, max_age: Duration) {
    use std::os::fd::AsRawFd;
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let ours = (name.starts_with("mcp-") && name.ends_with(".json")) || (name.starts_with("prompt-") && name.ends_with(".md"));
        if !ours {
            continue;
        }
        let path = entry.path();
        let Ok(md) = std::fs::symlink_metadata(&path) else { continue };
        if !md.file_type().is_file() {
            continue;
        }
        let Ok(modified) = md.modified() else { continue };
        let Ok(age) = modified.elapsed() else { continue };
        if age < max_age {
            continue;
        }
        let Ok(f) = std::fs::OpenOptions::new().read(true).open(&path) else { continue };
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            continue;
        }
        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn live_exe_drops_deleted_suffix() {
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("frag");
        std::fs::write(&bin, "").unwrap();
        let gone = PathBuf::from(format!("{} (deleted)", bin.display()));
        assert_eq!(live_exe(gone), bin);
        assert_eq!(live_exe(bin.clone()), bin);
    }

    use super::*;
    use std::os::fd::AsRawFd;

    #[test]
    fn sweep_removes_stale_unlocked_mcp_configs_and_keeps_active_ones() {
        let d = tempfile::tempdir().unwrap();
        let stale = d.path().join("mcp-stale.json");
        let active = d.path().join("mcp-active.json");
        let other = d.path().join("instructions.md");
        std::fs::write(&stale, "{}").unwrap();
        std::fs::write(&other, "hi").unwrap();
        let lock_file = adapters::create_private(&active).unwrap();
        assert_eq!(unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);

        // With a large age threshold, fresh files are kept.
        sweep_stale_mcp_configs_older_than(d.path(), Duration::from_secs(3600));
        assert!(stale.exists());
        assert!(active.exists());
        assert!(other.exists());

        // With a zero threshold, only the unlocked stale mcp-*.json is swept; locked & non-mcp files stay.
        sweep_stale_mcp_configs_older_than(d.path(), Duration::ZERO);
        assert!(!stale.exists(), "stale unlocked mcp config should be removed");
        assert!(active.exists(), "locked active mcp config must not be removed");
        assert!(other.exists(), "unrelated files must not be removed");
        drop(lock_file);
    }

    #[test]
    fn agy_log_updates_segment_model_per_session() {
        let d = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths::with_home(d.path());
        paths.ensure().unwrap();
        let cfg = crate::config::Config::default();
        let store = crate::store::Store::open_in_memory().unwrap();
        let ctx = Ctx { paths: paths.clone(), cfg, store };
        adapters::agy::catalog::save(
            &paths.agy_root(),
            "gemini-4-neon-medium\tGemini 4 Neon (Medium)\nclaude-opus-5-5-high\tClaude Opus 5.5 (High)\n",
        )
        .unwrap();
        let native_id = "52a7aa6e-91a6-42db-af44-693bee7a3094";
        let conv_dir = adapters::agy::conversations(&paths.agy_root());
        std::fs::create_dir_all(&conv_dir).unwrap();
        let db_path = conv_dir.join(format!("{native_id}.db"));
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.execute_batch(
            "CREATE TABLE steps(idx INT, step_type INT, status INT, step_format INT, metadata BLOB, step_payload BLOB);",
        )
        .unwrap();
        // Minimal valid user step (step_type=14, status=3, step_format=0).
        let text = b"hello";
        let mut part = vec![(1 << 3) | 2, text.len() as u8];
        part.extend_from_slice(text);
        let mut step = vec![(3 << 3) | 2, part.len() as u8];
        step.extend_from_slice(&part);
        let mut payload = vec![(19 % 16) * 8 + 130, 19 / 16, step.len() as u8];
        payload.extend_from_slice(&step);
        db.execute("INSERT INTO steps VALUES (1, 14, 3, 0, X'', ?1)", [&payload]).unwrap();
        drop(db);

        let sid = ctx.store.create_session("test", "/work", "frag").unwrap();
        let ad = adapters::adapter(AgentKind::Agy, &paths);
        let spec = LaunchSpec {
            session_id: sid.clone(),
            agent: AgentKind::Agy,
            cwd: PathBuf::from("/work"),
            model: Some("gemini-4-neon-medium".into()),
            effort: Some("medium".into()),
            resume_native: Some(native_id.into()),
            prompt: None,
            print: false,
        };
        let log = d.path().join("frag-agy.log");
        std::fs::write(
            &log,
            "I1204 13:00:00.000000 1 model_config_manager.go:375] Propagating selected model override to backend: label=\"Claude Opus 5.5 (High)\"\n",
        )
        .unwrap();
        let seg_id = ingest_and_attach(
            &ctx,
            ad.as_ref(),
            &spec,
            &(native_id.into(), db_path),
            Some(&log),
            spec.model.as_deref(),
            spec.effort.as_deref(),
        )
        .unwrap();
        let seg = ctx.store.segment(&seg_id).unwrap().unwrap();
        assert_eq!(seg.model.as_deref(), Some("claude-opus-5-5-high"));
        assert_eq!(seg.effort.as_deref(), Some("high"));
    }

    #[test]
    fn tmux_title_formats_sanitizes_and_truncates() {
        assert_eq!(format_tmux_title(""), "frag");
        assert_eq!(format_tmux_title(PLACEHOLDER_TITLE), "frag");
        assert_eq!(format_tmux_title("frag"), "frag: frag");
        assert_eq!(format_tmux_title("fix\n\tbug\x1b[31m"), "frag: fix bug [31m");
        let long = "immich, oracle, storage box and very long session title";
        let out = format_tmux_title(long);
        assert!(out.starts_with("frag: "));
        assert!(out.ends_with('…'));
        assert!(out.chars().count() <= "frag: ".len() + MAX_TMUX_TITLE);
    }

    #[test]
    fn auto_capture_hooks_and_llm_spawn_gate() {
        use crate::model::{ItemKind, ParsedItem, SegmentMeta};
        use crate::store::SegmentUpsert;

        let d = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths::with_home(d.path());
        paths.ensure().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.memory.min_turns = 2;
        cfg.memory.min_llm_turns = 3;
        cfg.memory.llm_extract = "manual".into();
        let store = crate::store::Store::open_in_memory().unwrap();
        let meta = SegmentMeta::default();
        let seg = store
            .upsert_segment(&SegmentUpsert {
                agent: AgentKind::Claude,
                native_id: "cap1",
                transcript_path: "/cap1",
                cwd: &d.path().join("Projects/demo").to_string_lossy(),
                meta: &meta,
            })
            .unwrap();
        let items = vec![
            ParsedItem { source_ref: "u1".into(), kind: ItemKind::User, text: Some("first question".into()), tool: None, ts: Some(100), starts_turn: true },
            ParsedItem { source_ref: "a1".into(), kind: ItemKind::Assistant, text: Some("first answer".into()), tool: None, ts: Some(110), starts_turn: false },
            ParsedItem { source_ref: "u2".into(), kind: ItemKind::User, text: Some("second question".into()), tool: None, ts: Some(200), starts_turn: true },
            ParsedItem { source_ref: "a2".into(), kind: ItemKind::Assistant, text: Some("second answer".into()), tool: None, ts: Some(210), starts_turn: false },
            ParsedItem { source_ref: "u3".into(), kind: ItemKind::User, text: Some("third question".into()), tool: None, ts: Some(300), starts_turn: true },
            ParsedItem { source_ref: "a3".into(), kind: ItemKind::Assistant, text: Some("third answer".into()), tool: None, ts: Some(310), starts_turn: false },
        ];
        store.insert_items(&seg, &items).unwrap();
        store.refresh_segment_stats(&seg).unwrap();
        let sid = store.ensure_session_for_segment(&seg).unwrap();
        let mut ctx = Ctx { paths, cfg, store };

        // Manual mode: zero-LLM episode runs, LLM gate stays false.
        maybe_capture_after_launch(&ctx, &sid, true);
        assert!(!should_spawn_llm_capture(&ctx, &sid).unwrap());
        let (method, last_id): (String, i64) = ctx
            .store
            .conn
            .query_row("SELECT method, last_item_id FROM memory_capture WHERE session_id = ?1", [&sid], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!(method, "zero_llm");
        assert!(last_id > 0);

        // Auto mode: method is still zero_llm, so LLM capture should spawn.
        ctx.cfg.memory.llm_extract = "auto".into();
        assert!(should_spawn_llm_capture(&ctx, &sid).unwrap());

        // Mark already LLM-captured at current last_item_id -> gate returns false.
        ctx.store
            .conn
            .execute("UPDATE memory_capture SET method = 'llm', last_item_id = ?2 WHERE session_id = ?1", params![sid, last_id])
            .unwrap();
        assert!(!should_spawn_llm_capture(&ctx, &sid).unwrap());

        // New item arrives -> gate returns true again.
        ctx.store
            .insert_items(&seg, &[ParsedItem { source_ref: "u4".into(), kind: ItemKind::User, text: Some("fourth".into()), tool: None, ts: Some(400), starts_turn: true }])
            .unwrap();
        ctx.store.refresh_segment_stats(&seg).unwrap();
        assert!(should_spawn_llm_capture(&ctx, &sid).unwrap());

        // Hidden or trashed session -> gate returns false.
        ctx.store.conn.execute("UPDATE sessions SET hidden = 'noise' WHERE id = ?1", [&sid]).unwrap();
        assert!(!should_spawn_llm_capture(&ctx, &sid).unwrap());
        ctx.store.conn.execute("UPDATE sessions SET hidden = NULL, status = 'trashed' WHERE id = ?1", [&sid]).unwrap();
        assert!(!should_spawn_llm_capture(&ctx, &sid).unwrap());

        // Detached command builds expected arguments.
        let cmd = build_llm_capture_command(Path::new("/bin/frag"), &sid);
        let argv: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(argv, ["memory", "capture", "--session", sid.as_str(), "--llm", "--quiet"]);

        // Spawning and reaping a short-lived child succeeds without blocking or error.
        spawn_and_reap(std::process::Command::new("true")).unwrap();
    }

    #[test]
    fn live_sync_state_machine_debounce_secret_pause_and_idle_heartbeat() {
        let t0 = Instant::now();
        let mut st = LiveSyncState::new(t0, 0, 0, LiveSyncTimings::default());
        let rw_view = LiveSyncSessionView {
            share_mode: "rw",
            sync_status: "",
            redact_on_push: false,
            has_lock_lease: true,
            auto_capture: true,
        };

        // 1. 20s turn push debounce and 30s capture debounce.
        st.on_transcript_updated(5, t0 + Duration::from_secs(10));
        assert_eq!(st.evaluate(t0 + Duration::from_secs(29), &rw_view), LiveSyncActions::default());
        let a30 = st.evaluate(t0 + Duration::from_secs(30), &rw_view);
        assert!(a30.push_turns, "expected turn push at 20s debounce");
        assert!(!a30.run_capture, "capture debounce is 30s, not 20s");

        // 2. secret_blocked pauses push retries until redact_on_push is flipped.
        let blocked_view = LiveSyncSessionView {
            sync_status: "secret_blocked",
            redact_on_push: false,
            ..rw_view
        };
        assert!(!st.evaluate(t0 + Duration::from_secs(35), &blocked_view).push_turns);
        st.on_transcript_updated(6, t0 + Duration::from_secs(36));
        assert!(!st.evaluate(t0 + Duration::from_secs(120), &blocked_view).push_turns);

        // Live capture still fires after 30s debounce (36 + 30 = 66).
        assert!(!st.evaluate(t0 + Duration::from_secs(65), &blocked_view).run_capture);
        assert!(st.evaluate(t0 + Duration::from_secs(66), &blocked_view).run_capture);
        st.record_capture_done(6);
        assert!(!st.evaluate(t0 + Duration::from_secs(70), &blocked_view).run_capture);

        // Flipping redact_on_push resumes turn push immediately.
        let redact_view = LiveSyncSessionView {
            sync_status: "secret_blocked",
            redact_on_push: true,
            ..rw_view
        };
        assert!(st.evaluate(t0 + Duration::from_secs(121), &redact_view).push_turns);

        // Gate 2 SecretBlocked even with redact_on_push == true must pause retries until latest_item_id advances.
        st.record_push_secret_blocked(6, true);
        assert!(
            !st.evaluate(t0 + Duration::from_secs(123), &redact_view).push_turns,
            "Gate 2 secret_blocked with redact_on_push=true must not retry every 2s"
        );
        assert!(
            !st.evaluate(t0 + Duration::from_secs(185), &redact_view).push_turns,
            "must remain paused while latest_item_id is unchanged"
        );
        // Advancing latest_item_id clears the Gate 2 pause and allows a retry after debounce.
        st.on_transcript_updated(7, t0 + Duration::from_secs(186));
        assert!(!st.evaluate(t0 + Duration::from_secs(205), &redact_view).push_turns);
        assert!(st.evaluate(t0 + Duration::from_secs(206), &redact_view).push_turns);
        st.record_push_succeeded(7, t0 + Duration::from_secs(206));
        assert!(!st.evaluate(t0 + Duration::from_secs(230), &rw_view).push_turns);

        // 3. 60s max lag triggers turn push even under continuous updates every 10s.
        let base = t0 + Duration::from_secs(300);
        for step in 0..6 {
            let now = base + Duration::from_secs(step * 10);
            st.on_transcript_updated(8 + step as i64, now);
            assert!(
                !st.evaluate(now, &rw_view).push_turns,
                "should not push before 60s max lag at step {step}"
            );
        }
        let at_60 = base + Duration::from_secs(60);
        st.on_transcript_updated(14, at_60);
        assert!(st.evaluate(at_60, &rw_view).push_turns, "must push at 60s max lag");
        st.record_push_succeeded(14, at_60);

        // 4. Activity-aware rw lock heartbeat: renews every 5m while idle <= 30m, stops after 30m idle.
        st.record_lock_renewed(at_60);
        assert!(!st.evaluate(at_60 + Duration::from_secs(299), &rw_view).renew_lock);
        assert!(st.evaluate(at_60 + Duration::from_secs(300), &rw_view).renew_lock);

        // Transient renew failure retries after 30s backoff instead of suppressing for 5m.
        st.record_lock_renew_failed(at_60 + Duration::from_secs(300));
        assert!(!st.evaluate(at_60 + Duration::from_secs(329), &rw_view).renew_lock);
        assert!(
            st.evaluate(at_60 + Duration::from_secs(330), &rw_view).renew_lock,
            "transient renew failure should retry after 30s backoff"
        );
        st.record_lock_renewed(at_60 + Duration::from_secs(330));
        assert!(!st.evaluate(at_60 + Duration::from_secs(629), &rw_view).renew_lock);
        assert!(st.evaluate(at_60 + Duration::from_secs(630), &rw_view).renew_lock);

        // Still within 30m idle cutoff at 30m exact.
        st.record_lock_renewed(at_60 + Duration::from_secs(1500));
        assert!(st.evaluate(at_60 + Duration::from_secs(1800), &rw_view).renew_lock);
        // Past 30m idle cutoff -> STOP renewing lock so teammates are not deadlocked!
        assert!(!st.evaluate(at_60 + Duration::from_secs(1801), &rw_view).renew_lock);

        // Expired post-idle lease (has_lock_lease == false) must NOT trigger renew_lock even after new activity.
        st.on_transcript_updated(15, at_60 + Duration::from_secs(1900));
        let expired_lease_view = LiveSyncSessionView {
            has_lock_lease: false,
            ..rw_view
        };
        assert!(
            !st.evaluate(at_60 + Duration::from_secs(2300), &expired_lease_view).renew_lock,
            "expired post-idle lease must not blindly re-lock before conflict check"
        );

        // ro share_mode never renews lock; private never pushes or renews.
        let ro_view = LiveSyncSessionView { share_mode: "ro", ..rw_view };
        assert!(!st.evaluate(at_60 + Duration::from_secs(2300), &ro_view).renew_lock);
        let priv_view = LiveSyncSessionView { share_mode: "private", ..rw_view };
        st.on_transcript_updated(16, at_60 + Duration::from_secs(2400));
        let priv_act = st.evaluate(at_60 + Duration::from_secs(2460), &priv_view);
        assert!(!priv_act.push_turns && !priv_act.renew_lock);

        // 5. Offline pre-launch asset sync returns Err gracefully without breaking launch prep.
        let d = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths::with_home(d.path());
        paths.ensure().unwrap();
        let mut cfg = crate::config::Config::default();
        // Bind and drop a listener to get a guaranteed-closed local port.
        let dead_port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        cfg.workspaces.remote.push(crate::config::RemoteWorkspaceCfg {
            name: "offline-team".into(),
            url: format!("http://127.0.0.1:{dead_port}"),
            topics: vec![],
            projects: vec![],
            auto_sync_mins: 5,
            role: "rw".into(),
            auto_publish: crate::config::AutoPublishMode::Live,
            ca_cert: None,
            allow_insecure_http: true,
        });
        crate::config::save_workspace_token(&paths, "offline-team", "frag_ws_offline").unwrap();
        crate::workspace::materialize_workspace_assets(
            &paths,
            "offline-team",
            &crate::workspace::RemoteWorkspaceAssets {
                instructions: crate::workspace::RemoteWorkspaceInstructions {
                    workspace_id: "offline-team".into(),
                    content: "Cached offline rule.".into(),
                    version: 1,
                    ..Default::default()
                },
                skills: Vec::new(),
                etag: "\"v1\"".into(),
            },
        )
        .unwrap();
        assert!(crate::workspace::sync_workspace_assets(&paths, &cfg, "offline-team", Some(2)).is_err());
        let store = crate::store::Store::open_in_memory().unwrap();
        let ctx = Ctx { paths, cfg, store };
        let ws_env = prepare_workspace_env(&ctx, AgentKind::Claude, Some("offline-team"))
            .unwrap()
            .expect("workspace launch env prepared from local cache");
        let text = std::fs::read_to_string(ws_env.instructions_file.unwrap()).unwrap();
        assert!(text.contains("Cached offline rule."), "{text}");
    }

    #[test]
    fn live_llm_capture_preserves_watermark_across_zero_llm_updates() {
        use crate::model::{ItemKind, ParsedItem, SegmentMeta};
        use crate::store::SegmentUpsert;

        let d = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths::with_home(d.path());
        paths.ensure().unwrap();
        let mut cfg = crate::config::Config::default();
        cfg.memory.min_turns = 2;
        cfg.memory.min_llm_turns = 4;
        cfg.memory.llm_extract = "auto".into();

        let store = crate::store::Store::open_in_memory().unwrap();
        let seg = store
            .upsert_segment(&SegmentUpsert {
                agent: AgentKind::Claude,
                native_id: "wm1",
                transcript_path: "/wm1",
                cwd: &d.path().join("Projects/demo").to_string_lossy(),
                meta: &SegmentMeta::default(),
            })
            .unwrap();
        let add_turn = |turn: i64| {
            store
                .insert_items(
                    &seg,
                    &[
                        ParsedItem {
                            source_ref: format!("u{turn}"),
                            kind: ItemKind::User,
                            text: Some(format!("user turn {turn}")),
                            tool: None,
                            ts: Some(turn * 100),
                            starts_turn: true,
                        },
                        ParsedItem {
                            source_ref: format!("a{turn}"),
                            kind: ItemKind::Assistant,
                            text: Some(format!("assistant turn {turn}")),
                            tool: None,
                            ts: Some(turn * 100 + 10),
                            starts_turn: false,
                        },
                    ],
                )
                .unwrap();
            store.refresh_segment_stats(&seg).unwrap();
        };
        for t in 1..=4 {
            add_turn(t);
        }
        let sid = store.ensure_session_for_segment(&seg).unwrap();

        // Turn 4: zero-LLM runs, LLM capture has not run yet -> should trigger.
        crate::memory::capture::capture_session_zero_llm(&store, &paths, &cfg, &sid).unwrap();
        assert!(should_spawn_llm_capture_for(&store, &cfg, &sid).unwrap());

        // Simulate LLM capture completing at turn 4.
        let item_at_4 = store.session_max_item_id(&sid).unwrap();
        crate::memory::capture::record_llm_capture_watermark(&store, &sid, item_at_4, 4).unwrap();
        assert!(!should_spawn_llm_capture_for(&store, &cfg, &sid).unwrap());

        // Turns 5, 6, 7: zero-LLM capture updates episode, MUST NOT trigger LLM capture yet.
        for t in 5..=7 {
            add_turn(t);
            crate::memory::capture::capture_session_zero_llm(&store, &paths, &cfg, &sid).unwrap();
            assert!(
                !should_spawn_llm_capture_for(&store, &cfg, &sid).unwrap(),
                "turn {t} ({t} - 4 < 4) must not trigger LLM capture after zero-LLM episode update"
            );
        }

        // Turn 8 (8 - 4 >= 4): MUST trigger LLM capture.
        add_turn(8);
        crate::memory::capture::capture_session_zero_llm(&store, &paths, &cfg, &sid).unwrap();
        assert!(
            should_spawn_llm_capture_for(&store, &cfg, &sid).unwrap(),
            "turn 8 (8 - 4 >= 4) must trigger LLM capture"
        );
    }

    #[test]
    fn live_sync_state_pauses_push_retries_on_conflict() {
        let t0 = Instant::now();
        let mut st = LiveSyncState::new(t0, 0, 0, LiveSyncTimings::default());
        let rw_view = LiveSyncSessionView {
            share_mode: "rw",
            sync_status: "",
            redact_on_push: false,
            has_lock_lease: true,
            auto_capture: true,
        };
        st.on_transcript_updated(10, t0 + Duration::from_secs(1));
        assert!(st.evaluate(t0 + Duration::from_secs(21), &rw_view).push_turns);

        // Push returns Conflict -> pause retries at item 10.
        st.record_push_conflict(10);
        let conflict_view = LiveSyncSessionView {
            sync_status: "conflict",
            ..rw_view
        };
        assert!(
            !st.evaluate(t0 + Duration::from_secs(25), &conflict_view).push_turns,
            "conflict must pause retries immediately"
        );
        assert!(
            !st.evaluate(t0 + Duration::from_secs(120), &conflict_view).push_turns,
            "conflict must not poll every 20s or 60s"
        );
        // Even if new items arrive while sync_status is still conflict, push remains paused while capture still runs.
        st.on_transcript_updated(11, t0 + Duration::from_secs(125));
        assert!(
            !st.evaluate(t0 + Duration::from_secs(200), &conflict_view).push_turns,
            "still paused while sync_status == conflict"
        );
        assert!(
            st.evaluate(t0 + Duration::from_secs(200), &conflict_view).run_capture,
            "live capture still runs while conflicted"
        );

        // Once conflict is resolved (sync_status cleared), push resumes.
        st.clear_conflict_pause();
        assert!(st.evaluate(t0 + Duration::from_secs(200), &rw_view).push_turns);
    }

    #[test]
    fn active_session_lock_blocks_second_acquire_and_releases_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths::with_home(dir.path());
        paths.ensure().unwrap();
        assert!(!is_session_active(&paths, "sess-abc"));
        assert!(active_session_ids(&paths).is_empty());

        let guard = ActiveSessionLock::try_acquire(&paths, "sess-abc").unwrap();
        assert!(is_session_active(&paths, "sess-abc"));
        assert!(active_session_ids(&paths).contains("sess-abc"));

        let err = ActiveSessionLock::try_acquire(&paths, "sess-abc").expect_err("second acquire must fail");
        assert!(err.to_string().contains("already open in another frag window"), "{err:#}");

        // Rejects unsafe path traversal IDs.
        assert!(ActiveSessionLock::try_acquire(&paths, "../evil").is_err());

        let inherited = guard._file.try_clone().unwrap();
        drop(guard);
        assert!(!is_session_active(&paths, "sess-abc"));
        drop(inherited);
        assert!(active_session_ids(&paths).is_empty());

        // Re-acquiring succeeds immediately after drop.
        let _guard2 = ActiveSessionLock::try_acquire(&paths, "sess-abc").unwrap();
        assert!(is_session_active(&paths, "sess-abc"));
    }
}
