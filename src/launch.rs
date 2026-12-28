//! Role injection, locks, and private launch files for frag sessions.

use crate::adapters;
use crate::crew::driver::RoleServers;
use crate::config::Paths;
use crate::model::AgentKind;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Title of a frag-origin session until its first segment provides one.
pub const PLACEHOLDER_TITLE: &str = "new session";

/// MCP commands for a role. Both run frag with the role process's environment.
pub(crate) fn role_injection(frag_bin: PathBuf) -> RoleServers {
    RoleServers { program: frag_bin }
}

/// Which pane of herdr or terminal of herdr-app a program runs in. What frag starts runs in none.
pub(crate) fn of_terminal(key: &[u8]) -> bool { key.starts_with(b"HERDR_") || key == b"HC_TERMINAL_ID" }

/// What a role's program must not get from the user's shell: its terminal, so it never reports into the
/// user's pane, and variables that let a command do something else than its text says, on which the
/// permission policy relies (`crew::policy`). Home variables stay.
fn withheld(key: &[u8]) -> bool {
    of_terminal(key)
        || key.starts_with(b"GIT_CONFIG")
        || matches!(
            key,
            b"CDPATH" | b"BASH_ENV" | b"ENV" | b"GIT_DIR" | b"GIT_WORK_TREE" | b"GIT_EXTERNAL_DIFF" | b"GIT_PAGER"
                | b"RIPGREP_CONFIG_PATH"
        )
}

/// Prepares the environment of a crew role's command.
pub fn role_env(command: &mut std::process::Command) {
    role_env_with(command, std::env::vars_os().map(|(key, _)| key));
}

/// Over SSH Agy reads its sign-in from a file and else from the desktop's keyring, so that somebody signed in at the
/// computer is signed out on the phone. Where the keyring runs, every Agy of frag uses that.
/// True there: then it finds its sign-in from any home folder.
pub fn agy_sign_in(command: &mut std::process::Command) -> bool {
    use std::os::unix::fs::FileTypeExt;
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty());
    let keyring = set("XDG_RUNTIME_DIR").map(|dir| Path::new(&dir).join("keyring/control"));
    let runs = keyring.and_then(|socket| socket.symlink_metadata().ok()).is_some_and(|found| found.file_type().is_socket());
    let keyring = runs && set("DBUS_SESSION_BUS_ADDRESS").is_some();
    agy_sign_in_with(command, keyring);
    keyring
}

fn agy_sign_in_with(command: &mut std::process::Command, keyring: bool) {
    if !keyring { return; }
    for key in ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"] { command.env_remove(key); }
}

fn role_env_with(command: &mut std::process::Command, inherited: impl IntoIterator<Item = std::ffi::OsString>) {
    let configured: Vec<std::ffi::OsString> = command
        .get_envs()
        .filter(|&(key, value)| value.is_some() && withheld(key.as_encoded_bytes()))
        .map(|(key, _)| key.to_os_string())
        .collect();
    for key in configured {
        command.env_remove(key);
    }
    for key in inherited {
        if withheld(key.as_encoded_bytes()) {
            command.env_remove(key);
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
/// Prevents opening the same session in two frag windows concurrently.
/// The kernel releases the flock automatically if the owning process exits or crashes.
#[derive(Debug)]
pub struct ActiveSessionLock {
    file: std::fs::File,
    path: PathBuf,
}

/// Another window asks whether a lock is held by taking it for a moment.
const PROBE: Duration = Duration::from_millis(50);
/// A lock file nobody holds is what a crash left, unless a holder has just made it.
const STALE_LOCK: Duration = Duration::from_secs(60);

fn active_session_lock_path(paths: &Paths, sid: &str) -> Result<PathBuf> {
    if !valid_lock_component(sid) {
        bail!("invalid session id for active lock: {sid:?}");
    }
    Ok(paths.active_sessions_dir().join(format!("{sid}.lock")))
}

fn agent_lock_path(paths: &Paths, sid: &str, agent: AgentKind) -> Result<PathBuf> {
    Ok(active_session_lock_path(paths, sid)?.with_extension(format!("{agent}.lock")))
}

fn valid_lock_component(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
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

    /// Held while `agent` runs this session in a window: another agent may join, the same one not.
    pub fn try_acquire_agent(paths: &Paths, sid: &str, agent: AgentKind) -> Result<Self> {
        Self::acquire(paths, agent_lock_path(paths, sid, agent)?)
    }

    /// Held while a start of this session is under way, until the host has its own lock, and while
    /// its transcripts move.
    pub fn try_acquire_start(paths: &Paths, sid: &str, agent: AgentKind) -> Result<Self> {
        Self::acquire(paths, agent_lock_path(paths, sid, agent)?.with_extension("start.lock"))
    }

    fn acquire(paths: &Paths, path: PathBuf) -> Result<Self> {
        ensure_active_sessions_dir(paths)?;
        let begun = Instant::now();
        loop {
            let file = open_session_lock(&path, true)
                .with_context(|| format!("opening active session lock {}", path.display()))?;
            match file.try_lock() {
                Ok(()) if still_at(&file, &path) => return Ok(Self { file, path }),
                // Its last holder removed it meanwhile: the next one is another file.
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) if begun.elapsed() < PROBE => std::thread::sleep(PROBE / 10),
                Err(std::fs::TryLockError::WouldBlock) => bail!("session is already open in another frag window"),
                Err(std::fs::TryLockError::Error(err)) => return Err(err).with_context(|| format!("locking {}", path.display())),
            }
        }
    }
}

impl Drop for ActiveSessionLock {
    fn drop(&mut self) {
        // Removed while it is held: who opened it before sees that and takes the next one.
        if still_at(&self.file, &self.path) {
            let _ = std::fs::remove_file(&self.path);
        }
        // A fork can briefly inherit the open file before exec closes its copy.
        let _ = self.file.unlock();
    }
}

/// Whether an open lock file is still the one at `path`: a removed one guards nothing.
pub(crate) fn still_at(file: &std::fs::File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let id = |m: std::fs::Metadata| (m.dev(), m.ino());
    file.metadata().ok().map(id).is_some_and(|open| std::fs::symlink_metadata(path).ok().map(id) == Some(open))
}

/// Removes a lock file, unless somebody holds it. New holders check `still_at`.
pub(crate) fn remove_free_lock(path: &Path) {
    if let Ok(file) = open_session_lock(path, false)
        && file.try_lock().is_ok()
    {
        if still_at(&file, path) {
            let _ = std::fs::remove_file(path);
        }
        let _ = file.unlock();
    }
}

/// Returns `true` iff another live frag process currently holds the active lock for `sid`.
pub fn is_session_active(paths: &Paths, sid: &str) -> bool {
    active_session_lock_path(paths, sid).is_ok_and(|path| is_lock_held(&path))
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

/// The agents a frag window runs this session with.
pub fn running_agents(paths: &Paths, sid: &str) -> Vec<AgentKind> {
    AgentKind::ALL.into_iter().filter(|&agent| agent_lock_path(paths, sid, agent).is_ok_and(|path| is_lock_held(&path))).collect()
}

/// Returns the set of session IDs currently open in any live frag window on this machine, and
/// removes the lock files that crashes left.
pub fn active_session_ids(paths: &Paths) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    let Ok(rd) = std::fs::read_dir(paths.active_sessions_dir()) else { return out };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(s) = name.to_str() else { continue };
        let Some(sid) = s.strip_suffix(".lock") else { continue };
        if entry.metadata().and_then(|m| m.modified()).ok().and_then(|at| at.elapsed().ok()).is_some_and(|age| age >= STALE_LOCK) {
            remove_free_lock(&entry.path());
        }
        // `<sid>.<agent>.lock`: an agent runs the session.
        let agent = sid.rsplit_once('.').and_then(|(sid, agent)| Some((sid, AgentKind::parse(agent)?)));
        let (sid, active) = match agent {
            Some((sid, _)) => (sid, is_lock_held(&entry.path())),
            None => (sid, is_session_active(paths, sid)),
        };
        if active {
            out.insert(sid.to_string());
        }
    }
    out
}

/// A private launch file (0600), locked while this guard lives and removed on drop.
pub struct PrivateFile {
    pub path: PathBuf,
    _lock: std::fs::File,
}

pub fn write_private_file(dir: &Path, name: &str, content: &str) -> Result<PrivateFile> {
    sweep_stale_files(dir);
    std::fs::create_dir_all(dir)?;
    let path = dir.join(name);
    let f = adapters::create_private(&path)?;
    {
        use std::os::fd::AsRawFd;
        let _ = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    }
    let mut file = PrivateFile { path, _lock: f };
    std::io::Write::write_all(&mut file._lock, content.as_bytes())?;
    Ok(file)
}

impl Drop for PrivateFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

const SWEEP_AGE: Duration = Duration::from_secs(24 * 3600);

/// Removes stale MCP, settings and prompt files left behind when a previous frag process was killed.
/// Skips symlinks, files younger than 1 day, and files locked by a live frag process.
pub fn sweep_stale_files(dir: &Path) {
    sweep_stale_files_older_than(dir, SWEEP_AGE);
}

fn sweep_stale_files_older_than(dir: &Path, max_age: Duration) {
    use std::os::fd::AsRawFd;
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with("role-") {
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
    fn sweep_removes_stale_unlocked_role_files_and_keeps_active_ones() {
        let d = tempfile::tempdir().unwrap();
        let stale = d.path().join("role-stale-prompt.md");
        let active = d.path().join("role-active-mcp.json");
        let other = d.path().join("instructions.md");
        std::fs::write(&stale, "{}").unwrap();
        std::fs::write(&other, "hi").unwrap();
        let lock_file = adapters::create_private(&active).unwrap();
        assert_eq!(unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);

        // With a large age threshold, fresh files are kept.
        sweep_stale_files_older_than(d.path(), Duration::from_secs(3600));
        assert!(stale.exists());
        assert!(active.exists());
        assert!(other.exists());

        // With a zero threshold, only the unlocked stale role file is swept; locked and other files stay.
        sweep_stale_files_older_than(d.path(), Duration::ZERO);
        assert!(!stale.exists(), "stale unlocked role file should be removed");
        assert!(active.exists(), "locked active role file must not be removed");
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

        let inherited = guard.file.try_clone().unwrap();
        drop(guard);
        assert!(!is_session_active(&paths, "sess-abc"));
        assert_eq!(std::fs::read_dir(paths.active_sessions_dir()).unwrap().count(), 0, "a finished session leaves no lock");
        drop(inherited);
        assert!(active_session_ids(&paths).is_empty());

        // Re-acquiring succeeds immediately after drop.
        let _guard2 = ActiveSessionLock::try_acquire(&paths, "sess-abc").unwrap();
        assert!(is_session_active(&paths, "sess-abc"));
    }

    #[test]
    fn locks_that_crashes_left_go_and_a_new_holder_keeps_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths::with_home(dir.path());
        ensure_active_sessions_dir(&paths).unwrap();
        let old = std::fs::FileTimes::new().set_modified(std::time::SystemTime::now() - 2 * STALE_LOCK);
        let left = |name: &str| {
            let file = std::fs::File::create(paths.active_sessions_dir().join(name)).unwrap();
            file.set_times(old).unwrap();
        };
        for name in ["dead.lock", "dead.claude.lock", "dead.codex.start.lock", "private-start-7.lock", "held.lock"] { left(name); }
        // Taken again after a crash, and one that somebody makes right now.
        let held = ActiveSessionLock::try_acquire(&paths, "held").unwrap();
        std::fs::File::create(paths.active_sessions_dir().join("new.lock")).unwrap();
        assert_eq!(active_session_ids(&paths), ["held".to_string()].into());
        let mut names: Vec<_> = std::fs::read_dir(paths.active_sessions_dir()).unwrap().map(|e| e.unwrap().file_name()).collect();
        names.sort();
        assert_eq!(names, ["held.lock", "new.lock"]);
        drop(held);

        // Many windows at once: never two holders, though each end removes the file.
        let (inside, wrong) = (std::sync::atomic::AtomicUsize::new(0), std::sync::atomic::AtomicBool::new(false));
        std::thread::scope(|scope| for _ in 0..4 {
            scope.spawn(|| for _ in 0..300 {
                use std::sync::atomic::Ordering::SeqCst;
                let Ok(_lock) = ActiveSessionLock::try_acquire(&paths, "busy") else { continue };
                if inside.fetch_add(1, SeqCst) != 0 { wrong.store(true, SeqCst); }
                std::thread::yield_now();
                inside.fetch_sub(1, SeqCst);
            });
        });
        assert!(!wrong.into_inner());
    }

    #[test]
    fn agents_start_without_home_variables() {
        let cfg = crate::config::Config::default();
        let commands = [
            ("claude catalog", crate::catalog::claude_query(&cfg)),
            ("codex catalog", crate::catalog::codex_query(&cfg)),
            ("codex usage", crate::usage::codex_usage_command(&cfg.agents.codex.binary)),
            ("agy catalog", crate::adapters::agy::catalog::models_command(&cfg.agents.agy.binary)),
            ("agy usage", crate::usage::agy_usage_command(&cfg.agents.agy.binary)),
            ("copilot catalog and usage", crate::adapters::copilot::live::query_command(&cfg.agents.copilot.binary)),
        ];
        for (label, cmd) in commands {
            let envs: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
            for home_var in ["CLAUDE_CONFIG_DIR", "CODEX_HOME", "COPILOT_HOME", "HOME"] {
                assert!(!envs.contains_key(std::ffi::OsStr::new(home_var)), "{label} must not touch {home_var}");
            }
        }

        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", r#"printf '%s|%s|%s|%s' "${HERDR_ENV-unset}" "${HERDR_SOCKET-unset}" "${HERDR_PANE_ID-unset}" "${KEEP_VAR-unset}""#])
            .env("HERDR_ENV", "1")
            .env("HERDR_SOCKET", "/tmp/herdr.sock")
            .env("HERDR_PANE_ID", "7")
            .env("KEEP_VAR", "ok");
        role_env_with(&mut cmd, ["HERDR_INHERITED", "HC_TERMINAL_ID", "GIT_DIR", "GIT_CONFIG_COUNT", "BASH_ENV", "PATH"].map(std::ffi::OsString::from));
        let envs: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
        assert!(!envs.contains_key(std::ffi::OsStr::new("PATH")));
        for key in ["HERDR_ENV", "HERDR_SOCKET", "HERDR_PANE_ID", "HERDR_INHERITED", "HC_TERMINAL_ID", "GIT_DIR", "GIT_CONFIG_COUNT", "BASH_ENV"] {
            assert_eq!(envs.get(std::ffi::OsStr::new(key)), Some(&None), "{key} must be removed");
        }
        assert_eq!(envs.get(std::ffi::OsStr::new("KEEP_VAR")), Some(&Some(std::ffi::OsStr::new("ok"))));
        for home_var in ["CLAUDE_CONFIG_DIR", "CODEX_HOME", "COPILOT_HOME", "HOME"] {
            assert!(!envs.contains_key(std::ffi::OsStr::new(home_var)), "{home_var} must not be set");
        }
        let out = cmd.output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "unset|unset|unset|ok");

        // One sign-in of Agy at the computer and over SSH, where there is a keyring.
        for (keyring, expected) in [(true, "unset"), (false, "phone")] {
            let mut agy = std::process::Command::new("sh");
            agy.args(["-c", r#"printf '%s' "${SSH_CONNECTION-unset}""#]).env("SSH_CONNECTION", "phone");
            agy_sign_in_with(&mut agy, keyring);
            assert_eq!(String::from_utf8_lossy(&agy.output().unwrap().stdout), expected);
        }

        // Also exercise the public `role_env` wrapper directly.
        let mut public_cmd = std::process::Command::new("sh");
        public_cmd.env("HERDR_TAB", "3");
        role_env(&mut public_cmd);
        let envs: std::collections::BTreeMap<_, _> = public_cmd.get_envs().collect();
        assert_eq!(envs.get(std::ffi::OsStr::new("HERDR_TAB")), Some(&None));
    }
}
