//! Shared-layer injection, direct agent launches, and locks and private files for frag sessions.

use crate::adapters::{self, Injection};
use crate::store;
use crate::config::{Config, Paths};
use crate::model::AgentKind;
use crate::render;
use anyhow::{Context, Result, bail};
use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Title of a frag-origin session until its first segment provides one.
pub const PLACEHOLDER_TITLE: &str = "new session";

pub(crate) fn shared_injection(paths: &Paths, cfg: &crate::config::Config, agent: AgentKind, cwd: &Path) -> Result<Injection> {
    sync_home(paths, cfg, agent)?;
    Ok(Injection {
        mcp: crate::settings::launch_mcp(paths, agent, cwd)?,
        frag_bin: Some(frag_exe()?),
        instructions_file: (agent == AgentKind::Claude).then(|| paths.generated.join("claude/instructions.md")),
        ..Default::default()
    })
}

fn sync_home(paths: &Paths, cfg: &Config, agent: AgentKind) -> Result<()> {
    if !cfg.agent_enabled(agent) {
        bail!("{} is not set up in frag (frag setup)", agent.name());
    }
    // Every launch: settings, skills and subagents of frag's agent home follow the shared layer
    // (render_if_stale syncs the homes when it renders).
    if !render::render_if_stale(paths, cfg)? {
        crate::env::sync(paths, cfg)?;
    }
    Ok(())
}

pub(crate) fn run_agent(agent: AgentKind, args: Vec<OsString>) -> Result<()> {
    let paths = Paths::from_env()?;
    if let Some(id) = requested_native_id(agent, &args)
        && running_crew_role(&paths, agent, id).unwrap_or(false)
    {
        eprintln!("frag: warning: native session {id} belongs to a running crew");
    }
    let (mut cmd, _mcp) = direct_command(&paths, agent, false)?;
    let error = cmd.args(args).exec();
    Err(error).with_context(|| agent_start_context(agent, &cmd))
}

pub(crate) fn direct_command(paths: &Paths, agent: AgentKind, login: bool) -> Result<(Command, Option<PrivateMcp>)> {
    let home = match agent {
        AgentKind::Claude => paths.claude_root(),
        AgentKind::Codex => paths.codex_root(),
        AgentKind::Agy => paths.agy_home(),
    };
    if !home.is_dir() {
        bail!("missing {} home at {}; run `frag setup` and select {}", agent.name(), home.display(), agent);
    }

    let cfg = Config::load(paths);
    let bin = cfg.as_ref().map_or_else(|_| agent.as_str(), |cfg| cfg.agent(agent).binary.as_str());
    let mut cmd = match agent {
        AgentKind::Claude | AgentKind::Codex => {
            let mut cmd = Command::new(bin);
            let var = if agent == AgentKind::Claude { "CLAUDE_CONFIG_DIR" } else { "CODEX_HOME" };
            cmd.env(var, &home);
            cmd
        }
        AgentKind::Agy => adapters::agy::command(bin, &home),
    };
    for key in ["FRAG_CREW", "FRAG_CREW_DRIVER", "FRAG_CREW_EXECUTABLE", "FRAG_ROLE",
        "FRAG_SESSION_ID", "FRAG_AGENT", "FRAG_CWD", "FRAG_WORKSPACE"] {
        cmd.env_remove(key);
    }

    let injection = cfg.as_ref().map_err(|error| anyhow::anyhow!("{error}")).and_then(|cfg| {
        if login || agent != AgentKind::Claude {
            sync_home(paths, cfg, agent)?;
            return Ok(None);
        }
        let injection = shared_injection(paths, cfg, agent, &std::env::current_dir()?)?;
        let json = adapters::claude::mcp_config_json(&injection, None).context("missing frag MCP configuration")?;
        let name = format!("direct-mcp-{}-{}.json", std::process::id(), uuid::Uuid::new_v4());
        let mcp = write_private_file(&paths.generated.join("claude"), &name, &json)?;
        // A flag must follow the variadic --mcp-config so it consumes only the file path.
        cmd.arg("--mcp-config").arg(&mcp.path);
        if let Some(file) = injection.instructions_file {
            cmd.arg("--append-system-prompt-file").arg(file);
        }
        Ok(Some(mcp))
    });
    match injection {
        Ok(mcp) => Ok((cmd, mcp)),
        Err(error) => {
            // A TOML error can contain both newlines and the source line (including credentials).
            let message = error.to_string();
            eprintln!("frag: warning: {}; using the existing {} home",
                message.lines().next().unwrap_or("shared layer unavailable"), agent.name());
            Ok((cmd, None))
        }
    }
}

pub(crate) fn agent_start_context(agent: AgentKind, cmd: &Command) -> String {
    format!("starting {} ({:?}); install `{}` or set [agents.{}].binary in frag's config.toml",
        agent.name(), cmd.get_program(), agent, agent)
}

fn requested_native_id(agent: AgentKind, args: &[OsString]) -> Option<&str> {
    let flag = match agent {
        AgentKind::Claude => "--resume",
        AgentKind::Agy => "--conversation",
        AgentKind::Codex => {
            let args = args.strip_prefix(&[OsString::from("exec")]).unwrap_or(args);
            let [subcommand, id, ..] = args else { return None };
            return (subcommand == "resume").then(|| id.to_str()).flatten()
                .filter(|id| adapters::valid_native_id(id));
        }
    };
    for (i, arg) in args.iter().enumerate() {
        if arg == "--" { break; }
        let Some(arg) = arg.to_str() else { continue };
        let id = if arg == flag || (agent == AgentKind::Claude && arg == "-r") {
            args.get(i + 1).and_then(|arg| arg.to_str())
        } else {
            arg.split_once('=').filter(|(key, _)| *key == flag).map(|(_, id)| id)
        };
        if id.is_some_and(adapters::valid_native_id) { return id; }
    }
    None
}

fn running_crew_role(paths: &Paths, agent: AgentKind, native_id: &str) -> Result<bool> {
    use rusqlite::{OpenFlags, params};
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let db = crate::store::DatabaseFile::existing(&paths.db)?;
    let mut header = [0; 20];
    std::fs::File::options().read(true).custom_flags(libc::O_NOFOLLOW).open(db.path())?.read_exact(&mut header)?;
    if header[18..20] == [2, 2] {
        // SQLite can create sidecars even for a read-only WAL connection. The crew's
        // connection already holds both open when it is running.
        for suffix in ["-wal", "-shm"] {
            let mut sidecar = db.path().as_os_str().to_os_string();
            sidecar.push(suffix);
            if !Path::new(&sidecar).is_file() { return Ok(false); }
        }
    }
    let conn = db.connect(OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(Duration::ZERO)?;
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM crew_roles r JOIN crews c USING (session_id)
                       WHERE r.agent=?1 AND r.native_id=?2 AND c.status='running')",
        params![agent.as_str(), native_id], |r| r.get(0),
    )?)
}

/// exec keeps the PID but bypasses Drop. Sweep only files belonging to a process that is gone.
pub(crate) fn sweep_direct_mcp(paths: &Paths) {
    let Ok(entries) = std::fs::read_dir(paths.generated.join("claude")) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some((pid, uuid)) = name.to_str().and_then(|name| name.strip_prefix("direct-mcp-"))
            .and_then(|name| name.strip_suffix(".json")).and_then(|name| name.split_once('-')) else { continue };
        let Ok(pid) = pid.parse::<libc::pid_t>() else { continue };
        if pid <= 0 || uuid::Uuid::parse_str(uuid).is_err() || !entry.file_type().is_ok_and(|ty| ty.is_file()) {
            continue;
        }
        if unsafe { libc::kill(pid, 0) } == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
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

/// Exclusive OS-level advisory lock held while an interactive frag window has a session open.
/// Prevents opening the same session (Personal or Workspace) in two frag windows concurrently,
/// and prevents a second window from reusing or unlocking the first window's remote `rw` lease.
/// The kernel releases the flock automatically if the owning process exits or crashes.
#[derive(Debug)]
pub struct ActiveSessionLock {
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
        Ok(Self { _file: file })
    }
}

/// Serializes command submission with worker startup and exit.
pub(crate) fn lock_crew_inbox(paths: &Paths, sid: &str) -> Result<std::fs::File> {
    lock_session_file(paths, sid, "inbox")
}

/// Serializes pass-scoped memory changes with pass closure.
pub(crate) fn lock_memory_mutation(paths: &Paths, sid: &str) -> Result<std::fs::File> {
    lock_session_file(paths, sid, "memory-mutation")
}

fn lock_session_file(paths: &Paths, sid: &str, extension: &str) -> Result<std::fs::File> {
    let path = active_session_lock_path(paths, sid)?.with_extension(extension);
    ensure_active_sessions_dir(paths)?;
    let file = open_session_lock(&path, true)?;
    file.lock()?;
    Ok(file)
}

pub(crate) fn lock_memory_pass(paths: &Paths, sid: &str) -> Result<ActiveSessionLock> {
    let path = active_session_lock_path(paths, sid)?.with_extension("memory");
    ActiveSessionLock::acquire(paths, path)
}

pub(crate) fn is_memory_pass_live(paths: &Paths, sid: &str) -> bool {
    active_session_lock_path(paths, sid).is_ok_and(|path| is_lock_held(&path.with_extension("memory")))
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
    let Ok(file) = open_session_lock(path, false) else { return false };
    match file.try_lock_shared() {
        // Unlock explicitly: a child forked meanwhile shares the probe's open file until it execs,
        // and closing our copy alone would leave the shared lock blocking an exclusive acquire.
        Ok(()) => { let _ = file.unlock(); false }
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(std::fs::TryLockError::Error(_)) => false,
    }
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

/// A session can publish its snapshot after taking its local session lock.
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

/// A private launch file (0600), locked while this guard lives and removed on drop.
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

/// Claude settings can include credentials. Keep them private just like MCP config.
pub(crate) fn write_private_settings(dir: &Path, json: &str) -> Result<PrivateMcp> {
    write_private_file(dir, &format!("settings-{}.json", uuid::Uuid::new_v4()), json)
}

fn write_private_file(dir: &Path, name: &str, content: &str) -> Result<PrivateMcp> {
    sweep_stale_mcp_configs(dir);
    std::fs::create_dir_all(dir)?;
    let path = dir.join(name);
    let f = adapters::create_private(&path)?;
    {
        use std::os::fd::AsRawFd;
        let _ = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    }
    let mut file = PrivateMcp { path, _lock: f };
    std::io::Write::write_all(&mut file._lock, content.as_bytes())?;
    Ok(file)
}

impl Drop for PrivateMcp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

const MCP_SWEEP_AGE: Duration = Duration::from_secs(24 * 3600);

/// Removes stale MCP, settings and prompt files left behind when a previous frag process was killed.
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
        let ours = (name.starts_with("mcp-") && name.ends_with(".json"))
            || (name.starts_with("prompt-") && name.ends_with(".md"))
            || name.strip_prefix("settings-").and_then(|s| s.strip_suffix(".json")).is_some_and(adapters::valid_native_id);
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
        let settings = write_private_settings(d.path(), "{}").unwrap();
        let stale_settings = d.path().join(format!("settings-{}.json", uuid::Uuid::new_v4()));
        std::fs::write(&stale_settings, "{}").unwrap();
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
        assert!(!stale_settings.exists() && settings.path.is_file());
        assert!(active.exists(), "locked active mcp config must not be removed");
        assert!(other.exists(), "unrelated files must not be removed");
        drop(lock_file);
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
