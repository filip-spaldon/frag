//! Shared plumbing for frag sessions: session and workspace locks, the shared-layer injection
//! and private config files. frag no longer launches an interactive agent (Phase 5): sessions
//! continue as crews.

use crate::adapters::{self, Injection};
use crate::store;
use crate::config::Paths;
use crate::model::AgentKind;
use crate::render;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

/// Title of a frag-origin session until its first segment provides one.
pub const PLACEHOLDER_TITLE: &str = "new session";

// Phase 5 task 10 removes this (the PTY host reports launch outcomes)
#[allow(dead_code)]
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
