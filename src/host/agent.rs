//! The host of one agent: it owns the PTY the agent runs in and mirrors its screen, so the agent
//! works on while no client shows it.

use super::attach::MAX_PENDING_INPUT;
use super::proto::{ClientMsg, HostMsg};
use super::pty::{self, ReadOnce};
use super::screen::Screen;
use super::{Colors, Host, HostInfo, HostKind, RunState, WriteQueue};
use crate::config::{Config, Paths};
use crate::ingest;
use crate::launch::ActiveSessionLock;
use crate::model::AgentKind;
use crate::store::Store;
use anyhow::{Context, Result};
use std::ffi::OsString;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Output right after a detach (a repaint after the focus change) does not count as work.
const DETACH_GRACE: Duration = Duration::from_millis(1500);
/// A program that is quiet this long is idle.
const QUIET_AFTER_WORK: Duration = Duration::from_secs(5);
/// What a program has between a stop (`SIGTERM`) and `SIGKILL`.
const STOP_GRACE: Duration = Duration::from_secs(3);
/// Between two looks for the session of an agent that started without one.
const SESSION_LOOK: Duration = Duration::from_secs(2);
/// A program that ends leaves its full screen first and says goodbye outside of it. Only one that stays longer is shown there.
const LEFT_WAIT: Duration = Duration::from_secs(3);

/// What to run, and what the state file says about it.
pub struct AgentRun {
    pub session: Option<String>,
    pub link: Option<String>,
    pub agent: Option<AgentKind>,
    /// The native session, when it is known before the start.
    pub native: Option<String>,
    /// The terminal size until a client attaches.
    pub rows: u16,
    pub cols: u16,
    /// The colors of the terminal that starts it.
    pub colors: Colors,
    /// The program and its arguments.
    pub command: Vec<OsString>,
}

/// What the output of a program says about it. A plain PTY tells no more than this, but for what the program reports itself.
struct Activity {
    attached: bool,
    /// Its own report (`OSC 7501`); it knows better than its output shows.
    said: Option<RunState>,
    asked: bool,
    detached_at: Option<Instant>,
    worked_at: Option<Instant>,
}

impl Activity {
    /// A program that has just started works.
    fn new(now: Instant) -> Self {
        Activity { attached: false, said: None, asked: false, detached_at: None, worked_at: Some(now) }
    }

    fn output(&mut self, now: Instant, asks: bool) {
        // Who looks at the screen needs no reminder.
        self.asked |= asks && !self.attached;
        if self.detached_at.is_none_or(|t| now.duration_since(t) >= DETACH_GRACE) {
            self.worked_at = Some(now);
        }
    }

    fn attach(&mut self) {
        (self.attached, self.asked, self.detached_at) = (true, false, None);
    }

    fn detach(&mut self, now: Instant) {
        (self.attached, self.detached_at) = (false, Some(now));
    }

    fn state(&self, now: Instant) -> RunState {
        if self.asked {
            RunState::NeedsYou
        } else if let Some(said) = self.said {
            said
        } else if self.worked_at.is_some_and(|t| now.duration_since(t) < QUIET_AFTER_WORK) {
            RunState::Works
        } else {
            RunState::Idle
        }
    }
}

/// Installed only in the dedicated host process. The loop handles the signal like a Stop frame.
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_term(_: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::Relaxed);
}

/// Whether a `SIGTERM` came since the last call.
pub(super) fn stop_requested() -> bool { STOP_REQUESTED.swap(false, Ordering::Relaxed) }

pub fn handle_stop_signal() -> Result<()> {
    // SAFETY: the handler only stores an atomic flag.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_term as *const () as usize;
        libc::sigemptyset(&mut action.sa_mask);
        if libc::sigaction(libc::SIGTERM, &action, std::ptr::null_mut()) != 0 {
            return Err(std::io::Error::last_os_error()).context("watching for host stop");
        }
    }
    Ok(())
}

struct Program(Child);

impl Program {
    /// Leave the leader's PID reserved until the host is done supervising its session.
    fn exited(&self) -> Result<Option<Option<i32>>> {
        let mut status: libc::siginfo_t = unsafe { std::mem::zeroed() };
        loop {
            let rc = unsafe {
                libc::waitid(libc::P_PID, self.0.id(), &raw mut status, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT)
            };
            if rc == 0 {
                return Ok((unsafe { status.si_pid() } != 0).then(|| {
                    (status.si_code == libc::CLD_EXITED).then(|| unsafe { status.si_status() })
                }));
            }
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::Interrupted {
                return Err(err).context("waiting for the program");
            }
        }
    }

    fn session_groups(&self) -> Vec<i32> {
        let sid = self.0.id() as i32;
        let mut groups: Vec<_> = process_ids().into_iter()
            .filter_map(|pid| {
                // Both checks refer to the current process with this pid. Keep the leader
                // unreaped so a different session cannot acquire its id.
                let group = unsafe { libc::getpgid(pid) };
                (group > 0 && super::start_ticks(pid).is_some() && unsafe { libc::getsid(pid) } == sid).then_some(group)
            })
            .collect();
        groups.sort_unstable();
        groups.dedup();
        groups
    }

    fn signal(groups: &[i32], signal: libc::c_int) {
        for &group in groups {
            unsafe { libc::kill(-group, signal) };
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) fn process_ids() -> Vec<i32> {
    std::fs::read_dir("/proc").into_iter().flatten().flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok()).collect()
}

#[cfg(target_os = "macos")]
pub(super) fn process_ids() -> Vec<i32> {
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    let mut pids = vec![0i32; count.max(0) as usize + 64];
    let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), std::mem::size_of_val(pids.as_slice()) as i32) };
    pids.truncate(count.max(0) as usize);
    pids.into_iter().filter(|pid| *pid > 0).collect()
}

impl Drop for Program {
    fn drop(&mut self) {
        if matches!(self.exited(), Ok(None)) {
            Program::signal(&self.session_groups(), libc::SIGKILL);
        }
        let _ = self.0.wait();
    }
}

/// Runs `run.command` in the current folder until it ends. This process is the host: it returns
/// after the last client has the exit code and the session is indexed.
pub fn run(paths: &Paths, dir: &Path, id: &str, run: AgentRun) -> Result<()> {
    // One program per session and agent: the second start fails here.
    let lock = match (&run.session, run.agent) {
        (Some(sid), Some(agent)) => Some(ActiveSessionLock::try_acquire_agent(paths, sid, agent)?),
        _ => None,
    };
    let mut host = Host::bind(dir, id)?;
    let cwd = std::env::current_dir()?;
    let (pid, start_ticks) = super::own_process()?;
    let mut info = HostInfo {
        id: id.into(), kind: HostKind::Agent, pid, start_ticks, session: run.session, link: run.link, agent: run.agent,
        native: run.native, cwd: cwd.clone(), title: run.agent.map(|agent| format!("new {} session", agent.name())).unwrap_or_default(), started_at: crate::model::now_ms(),
        attached: false, schema: 0, state: RunState::Starting, socket: None,
    };
    // Before anything that can take seconds: who started this waits for it.
    host.publish(&info)?;
    let guard = super::upgrade_guard(&paths.data_dir)?;
    info.schema = super::schema(&paths.db)?;
    // Not on the command line, which every user of the machine can read, and only after the guard: an upgrade may hold the database.
    if let Some(sid) = &info.session {
        info.title = Store::open(&paths.db).and_then(|store| store.session(sid)).map(|row| row.title).unwrap_or_default();
        host.update(&info);
    }
    let mut screen = Screen::new(run.rows, run.cols);
    screen.set_colors(run.colors);
    let (rows, cols) = screen.resize(run.rows, run.cols);
    let (master, slave) = pty::open_pty(rows, cols)?;
    let (program, args) = run.command.split_first().context("no command to run")?;
    let mut cmd = Command::new(program);
    // Its terminal is no pane of herdr and no terminal of herdr-app, also when frag runs in one: nothing to report there,
    // and what herdr-app types into the terminal that started something would come to frag's list.
    for (key, _) in std::env::vars_os().filter(|(key, _)| crate::launch::of_terminal(key.as_encoded_bytes())) {
        cmd.env_remove(key);
    }
    if info.agent == Some(AgentKind::Agy) { crate::launch::agy_sign_in(&mut cmd); }
    pty::attach_slave(cmd.args(args), slave.as_raw_fd());
    let scope = info.agent.map(|_| match &info.session {
        Some(sid) => crate::sync::Scope::Session(sid.clone()),
        None => crate::sync::Scope::Folder(cwd),
    });
    if let Some(scope) = scope.clone() {
        crate::sync::before_open(paths, scope);
    }
    let program = Program(cmd.spawn().with_context(|| format!("starting {}", program.display()))?);
    // Closed here, so that the master notices when the program closes its side.
    drop(slave);
    info.state = RunState::Works;
    host.update(&info);
    let mut held = SessionLock { paths, id: id.into(), agent: info.agent, native: info.native.clone(), lock, store: None, looked: Instant::now(), failed: false };
    // Uploads the session's turns while the agent works. Dropping `_sync` cancels any in-flight curl.
    let _sync = scope.map(|scope| crate::sync::spawn(paths.clone(), scope));

    let ended_at = serve(&mut host, &mut info, &program, &master, &mut screen, &mut held)?;
    drop((program, master, _sync));
    // Nothing reads a Stop from here on: `SIGTERM` ends the host again.
    // SAFETY: plain syscall that restores the default action.
    unsafe {
        libc::signal(libc::SIGTERM, libc::SIG_DFL);
    }
    drop((guard, held));
    if info.agent.is_some() {
        sync_ended(paths, id, ended_at).context("indexing the session")?;
    }
    host.close();
    Ok(())
}

/// Held while the agent runs its session. A new session is locked as soon as frag knows it, so that
/// no other start resumes it, whatever became of this host's files.
struct SessionLock<'a> {
    paths: &'a Paths,
    id: String,
    agent: Option<AgentKind>,
    native: Option<String>,
    lock: Option<ActiveSessionLock>,
    /// Open while the session is not known.
    store: Option<Store>,
    looked: Instant,
    failed: bool,
}

impl SessionLock<'_> {
    fn look(&mut self) {
        let Some(agent) = self.agent.filter(|_| self.lock.is_none() && self.looked.elapsed() >= SESSION_LOOK) else { return };
        self.looked = Instant::now();
        match self.take(agent) {
            Ok(()) => self.failed = false,
            Err(e) if !self.failed => {
                eprintln!("frag: locking the session: {e:#}; trying again");
                self.failed = true;
            }
            Err(_) => {}
        }
    }

    fn take(&mut self, agent: AgentKind) -> Result<()> {
        let store = match &self.store {
            Some(store) => store,
            None => self.store.insert(Store::open(&self.paths.db)?),
        };
        if let Some(session) = crate::running::session_of(store, &self.id, agent, self.native.as_deref())? {
            self.lock = Some(ActiveSessionLock::try_acquire_agent(self.paths, &session, agent)?);
            self.store = None;
        }
        Ok(())
    }
}

/// Runs the terminal and socket together, including stop escalation and final delivery.
fn serve(host: &mut Host, info: &mut HostInfo, program: &Program, master: &OwnedFd, screen: &mut Screen, held: &mut SessionLock) -> Result<i64> {
    let fd = master.as_raw_fd();
    let mut activity = Activity::new(Instant::now());
    let mut input = WriteQueue::default();
    let mut buf = [0u8; 16 * 1024];
    let mut open = true;
    let mut stopped_at: Option<Instant> = None;
    let mut finished: Option<(Instant, HostMsg, i64)> = None;
    let mut collected = false;
    let mut left_at: Option<Instant> = None;
    loop {
        let events = libc::POLLIN | if input.is_empty() { 0 } else { libc::POLLOUT };
        let mut fds = [libc::pollfd { fd: if open { fd } else { -1 }, events, revents: 0 }];
        let timeout = if stopped_at.is_some() || !open { 50 } else { 500 };
        let wants = host.poll(&mut fds, input.remaining() >= MAX_PENDING_INPUT, timeout)?;
        held.look();
        let now = Instant::now();
        if (wants.contains(&ClientMsg::Stop) || stop_requested()) && stopped_at.is_none() {
            stopped_at = Some(now);
            let groups = program.session_groups();
            Program::signal(&groups, libc::SIGTERM);
            Program::signal(&groups, libc::SIGHUP);
        }
        for want in wants {
            match want {
                ClientMsg::Attach { rows, cols } => {
                    activity.attach();
                    if let Some((_, exit, _)) = &finished {
                        host.send(exit);
                    } else {
                        let (rows, cols) = screen.resize(rows, cols);
                        pty::set_size(master, rows, cols);
                        screen.show_all();
                        host.send(&HostMsg::Screen(screen.paint()));
                        if screen.reports_focus() {
                            input.push(b"\x1b[I");
                        }
                        pty::nudge(master);
                    }
                }
                ClientMsg::Input(keys) => input.push(&keys),
                ClientMsg::Colors(colors) => screen.set_colors(colors),
                ClientMsg::Resize { rows, cols } if open => {
                    let (rows, cols) = screen.resize(rows, cols);
                    pty::set_size(master, rows, cols);
                }
                ClientMsg::Detach => {
                    activity.detach(now);
                    if screen.reports_focus() && open {
                        input.push(b"\x1b[O");
                    }
                }
                ClientMsg::ExitSeen if finished.is_some() => collected = true,
                _ => {}
            }
        }
        let stopping = if let Some(started) = stopped_at {
            let groups = program.session_groups();
            if now.duration_since(started) >= STOP_GRACE {
                Program::signal(&groups, libc::SIGKILL);
            }
            !groups.is_empty() && now.duration_since(started) < STOP_GRACE + Duration::from_secs(1)
        } else {
            false
        };
        if let Some((ended, _, ended_at)) = &finished {
            if !stopping && (collected || (stopped_at.is_some() && !host.attached()) || now.duration_since(*ended) >= super::LAST_WORDS) {
                return Ok(*ended_at);
            }
        } else if let Some(code) = program.exited()? {
            let ended_at = crate::model::now_ms();
            // A background job may still hold the PTY open. Drain a bounded amount.
            for _ in 0..64 {
                let Ok(ReadOnce::Data(n)) = pty::read_once(fd, &mut buf) else { break };
                show(host, screen, &buf[..n], &mut input);
            }
            open = false;
            let exit = HostMsg::Exit(code, screen.last_text());
            host.send(&exit);
            finished = Some((now, exit, ended_at));
            if !stopping && stopped_at.is_some() && !host.attached() {
                return Ok(ended_at);
            }
        } else if fds[0].revents & !libc::POLLOUT != 0 {
            match pty::read_once(fd, &mut buf).context("reading from the program")? {
                ReadOnce::Data(n) => {
                    activity.output(now, show(host, screen, &buf[..n], &mut input));
                    activity.said = screen.said();
                }
                ReadOnce::Closed => open = false,
                ReadOnce::Again => {}
            }
        }
        if open {
            input.flush_to(fd).context("writing to the program")?;
            left_at = if screen.left() { left_at.or(Some(now)) } else { None };
            let shows = left_at.is_some_and(|at| now.duration_since(at) >= LEFT_WAIT);
            if shows { screen.show_all(); }
            if shows || host.needs_screen() && !screen.left() {
                host.send(&HostMsg::Screen(screen.paint()));
            }
        }
        let state = if finished.is_some() { RunState::Done } else { activity.state(now) };
        if (state, activity.attached) != (info.state, info.attached) {
            let changed = state != info.state;
            (info.state, info.attached) = (state, activity.attached);
            host.update(info);
            if changed {
                host.send(&HostMsg::State(state));
            }
        }
    }
}

/// The answers to terminal queries share the queue with the keys, so neither splits the other.
fn show(host: &mut Host, screen: &mut Screen, chunk: &[u8], input: &mut WriteQueue) -> bool {
    let (asked, answers, shown) = screen.output(chunk);
    // A program that asks and never reads must not fill the memory.
    if input.remaining() < 4 * MAX_PENDING_INPUT {
        input.push(&answers);
    }
    if screen.returned() {
        host.send(&HostMsg::Screen(screen.paint()));
    } else if !shown.is_empty() {
        host.send(&HostMsg::Output(shown));
    }
    asked
}

/// Like `sync`, after the end of a private start is stored. Then the start is matched with what it wrote.
fn sync_ended(paths: &Paths, id: &str, ended_at: i64) -> Result<()> {
    let store = Store::open(&paths.db)?;
    crate::private_start::ended(&store, id, ended_at)?;
    sync(paths)?;
    crate::running::ended(&store, id, ended_at)
}

/// Brings the session the agent just ended into frag's index.
pub(super) fn sync(paths: &Paths) -> Result<()> {
    ingest::run(&Store::open(&paths.db)?, paths, &Config::load(paths)?, false)?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::host::attach::{AttachEnd, DetachKey, forward};
    use crate::host::{file, list};
    use std::io::{BufRead, BufReader, Write, pipe};
    use std::net::TcpListener;
    use std::os::unix::net::UnixStream;
    use std::thread::JoinHandle;

    const PATIENCE: Duration = Duration::from_secs(10);

    fn until(what: &str, mut done: impl FnMut() -> bool) {
        let end = Instant::now() + PATIENCE;
        while !done() {
            assert!(Instant::now() < end, "still waiting for: {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_short_session_is_shown_when_only_its_host_saw_it() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(home.path());
        paths.ensure().unwrap();
        let store = Store::open(&paths.db).unwrap();
        store.set_index_since(0).unwrap();
        crate::running::tests::recorded(&store, &crate::running::tests::info("h1", None, AgentKind::Codex, home.path()));
        let id = "01a23683-9665-7993-8416-c6c3be934024";
        let folder = crate::homes::transcript_folders(&paths, AgentKind::Codex)[0].join("2026/12/02");
        std::fs::create_dir_all(&folder).unwrap();
        let says = |n: i32, role: &str, kind: &str, text: &str| serde_json::json!({"timestamp": format!("2026-12-02T11:28:{n}.000Z"), "ordinal": n, "type": "response_item",
            "payload": {"type": "message", "role": role, "content": [{"type": kind, "text": text}]}});
        let lines = [serde_json::json!({"timestamp": "2026-12-02T11:28:43.000Z", "ordinal": 0, "type": "session_meta", "payload": {"id": id, "cwd": home.path(), "source": "cli"}}),
            says(44, "user", "input_text", "What is the capital?"), says(45, "assistant", "output_text", "Bratislava")];
        std::fs::write(folder.join(format!("rollout-2026-12-02T12-28-43-{id}.jsonl")), lines.map(|line| format!("{line}\n")).concat()).unwrap();
        sync_ended(&paths, "h1", crate::model::now_ms().max(1_800_000_000_000)).unwrap();
        let hidden: Option<String> = store.conn.query_row("SELECT s.hidden FROM sessions s JOIN segments g ON g.session_id=s.id WHERE g.native_id=?1", [id], |r| r.get(0)).unwrap();
        assert_eq!(hidden, None);
    }

    /// A host on a thread, in a home of its own. It is stopped when a test ends or fails.
    struct Running {
        home: tempfile::TempDir,
        thread: Option<JoinHandle<Result<()>>>,
    }

    impl Running {
        fn start(script: &str, agent: Option<AgentKind>) -> Self {
            Self::with_home(tempfile::tempdir().unwrap(), script, agent)
        }

        fn with_home(home: tempfile::TempDir, script: &str, agent: Option<AgentKind>) -> Self {
            let paths = Paths::with_home(home.path());
            std::fs::create_dir_all(&paths.data_dir).unwrap();
            drop(Store::open(&paths.db).unwrap()); // frag has made it before it starts a host
            let script = script.replace("$HERE", home.path().to_str().unwrap());
            let run = AgentRun {
                session: None, link: Some("9c1e44d0".into()), agent, native: None, rows: 24, cols: 80, colors: Colors::default(),
                command: ["/bin/sh", "-c", &script].map(OsString::from).to_vec(),
            };
            let dir = crate::host::dir_of(&paths.data_dir).unwrap();
            let thread = std::thread::spawn(move || super::run(&paths, &dir, "h1", run));
            let running = Running { home, thread: Some(thread) };
            until("the state file", || running.thread.as_ref().unwrap().is_finished() || running.state().is_some_and(|s| s != RunState::Starting));
            running
        }

        /// Where the script and the test meet (`$HERE`).
        fn here(&self) -> &Path {
            self.home.path()
        }

        fn dir(&self) -> std::path::PathBuf {
            Paths::with_home(self.here()).data_dir.join("run")
        }

        fn info(&self) -> Option<HostInfo> {
            list(&self.dir()).pop()
        }

        fn state(&self) -> Option<RunState> {
            self.info().map(|i| i.state)
        }

        fn stop(&self) {
            if let Ok(mut stream) = UnixStream::connect(file(&self.dir(), "h1", "sock")) {
                let mut frame = Vec::new();
                ClientMsg::Stop.encode(&mut frame);
                let _ = stream.write_all(&frame);
            }
        }

        fn end(&mut self) -> Result<()> {
            self.thread.take().unwrap().join().unwrap()
        }

        /// Attaches a terminal of this size, as `attach` does with the user's.
        fn attach(&self, rows: u16, cols: u16) -> Terminal {
            let stream = UnixStream::connect(file(&self.dir(), "h1", "sock")).unwrap();
            let (master, slave) = raw_terminal(rows, cols);
            let (winch, resized) = pipe().unwrap();
            let end = std::thread::spawn(move || {
                forward(&stream, DetachKey::default(), slave.as_raw_fd(), slave.as_raw_fd(), winch.as_raw_fd(), false, Colors::default())
            });
            Terminal { master, resized: Some(resized), end, screen: Screen::new(rows, cols), raw: Vec::new() }
        }

        /// The same with `attach` itself, in a process that has the terminal (see `frag_window`).
        fn attach_from_a_process(&self, rows: u16, cols: u16) -> Terminal {
            let (master, slave) = raw_terminal(rows, cols);
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            cmd.args(["host::agent::tests::frag_window", "--exact", "--nocapture"])
                .env("FRAG_TEST_WINDOW", "1").env("HOME", self.here()).env_remove("XDG_DATA_HOME");
            pty::attach_slave(&mut cmd, slave.as_raw_fd());
            let mut window = Program(cmd.spawn().unwrap());
            drop(slave);
            let end = std::thread::spawn(move || {
                anyhow::ensure!(window.0.wait()?.success());
                Ok(AttachEnd::Detached)
            });
            Terminal { master, resized: None, end, screen: Screen::new(rows, cols), raw: Vec::new() }
        }
    }

    pub(crate) fn workspace_server(paths: &Paths, folder: &Path, on_assets: impl Fn() + Send + 'static) -> JoinHandle<()> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let remote = crate::config::RemoteWorkspaceCfg {
            name: "eng".into(), url: format!("http://{}", listener.local_addr().unwrap()), role: "rw".into(),
            projects: crate::memory::resolve_project(folder, &paths.home).keys, ..Default::default()
        };
        crate::config::save_remote_workspace(paths, &remote).unwrap();
        crate::workspace::test_join(paths, "eng", "server", "ann");
        listener.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            let deadline = Instant::now() + PATIENCE;
            while Instant::now() < deadline {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut reader = BufReader::new(&stream);
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                        break;
                    }
                }
                let assets = request.starts_with("GET /v1/workspaces/eng/assets ");
                let status = if assets { "404 Not Found" } else { "200 OK" };
                if assets {
                    on_assets();
                }
                let body = r#"{"server_id":"server"}"#;
                let _ = write!(stream, "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                if assets {
                    return;
                }
            }
        })
    }

    #[test]
    fn a_new_host_pulls_before_starting_and_indexes_while_open() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(home.path());
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        Store::open(&paths.db).unwrap().set_index_since(0).unwrap();
        let cwd = std::env::current_dir().unwrap();
        let server = workspace_server(&paths, &cwd, || {});
        let project = paths.agent_root(AgentKind::Claude).join("projects/test-workspace");
        std::fs::create_dir_all(&project).unwrap();
        let transcript = project.join("00000000-0000-4000-8000-000000000001.jsonl");
        let user = serde_json::json!({"type":"user","message":{"role":"user","content":"hello tern"},
            "uuid":"u1","timestamp":"2026-10-02T14:57:31.694Z","cwd":cwd});
        std::fs::write(transcript, format!("{user}\n{}",
            r#"{"type":"assistant","message":{"model":"m","id":"m1","content":[{"type":"text","text":"hi"}]},"uuid":"a1","timestamp":"2026-10-02T14:57:33.000Z"}"#)).unwrap();
        let host = Running::with_home(home, r#"
            [ -s "$HERE/.local/share/frag/workspaces-state.json" ] && : > "$HERE/pulled"
            : > "$HERE/started"
            while :; do sleep 0.02; done
        "#, Some(AgentKind::Claude));
        until("the stub agent", || host.here().join("started").exists());
        assert!(host.here().join("pulled").exists(), "agent started before the workspace pull finished");
        let store = Store::open(&paths.db).unwrap();
        until("the new host's background ingest", || !store.search("tern", None, 5, true).unwrap().is_empty());
        server.join().unwrap();
    }

    impl Drop for Running {
        fn drop(&mut self) {
            if let Some(thread) = self.thread.take() {
                self.stop();
                let _ = thread.join();
            }
        }
    }

    fn raw_terminal(rows: u16, cols: u16) -> (OwnedFd, OwnedFd) {
        let (master, slave) = pty::open_pty(rows, cols).unwrap();
        // SAFETY: plain syscalls on a valid terminal; zeroed is a valid `termios`.
        unsafe {
            let mut raw: libc::termios = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(slave.as_raw_fd(), &mut raw), 0);
            libc::cfmakeraw(&mut raw);
            assert_eq!(libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &raw), 0);
        }
        (master, slave)
    }

    /// The user's terminal: a PTY whose slave the client uses, and what its window shows.
    struct Terminal {
        master: OwnedFd,
        /// Stands for `SIGWINCH` where the client is a thread.
        resized: Option<std::io::PipeWriter>,
        end: JoinHandle<Result<AttachEnd>>,
        screen: Screen,
        raw: Vec<u8>,
    }

    impl Terminal {
        fn keys(&self, keys: &[u8]) {
            pty::write_all(self.master.as_raw_fd(), keys).unwrap();
        }

        fn resize(&mut self, rows: u16, cols: u16) {
            self.screen.resize(rows, cols);
            pty::set_size(&self.master, rows, cols);
            if let Some(pipe) = &mut self.resized {
                pipe.write_all(b"w").unwrap();
            }
        }

        /// Takes in what the client wrote.
        fn read(&mut self) {
            let mut buf = [0; 4096];
            while let Ok(ReadOnce::Data(n)) = pty::read_once(self.master.as_raw_fd(), &mut buf) {
                self.screen.feed(&buf[..n]);
                self.raw.extend_from_slice(&buf[..n]);
            }
        }

        fn shows(&mut self, text: &str) {
            let end = Instant::now() + PATIENCE;
            while !self.screen.contents().contains(text) {
                assert!(Instant::now() < end, "no {text:?} in {:?}", self.screen.contents());
                std::thread::sleep(Duration::from_millis(5));
                self.read();
            }
        }

        fn ends(mut self) -> (AttachEnd, String) {
            until("the end of the client", || { self.read(); self.end.is_finished() });
            self.read();
            (self.end.join().unwrap().unwrap(), self.screen.contents())
        }
    }

    /// A full-screen program that paints itself again when its size changed or on `SIGWINCH`.
    const FULL_SCREEN: &str = r#"
        trap 'size=; echo > "$HERE/nudged"' WINCH
        while :; do
            now=$(stty size)
            if [ "$now" != "$size" ]; then
                size=$now
                printf '\033[?1049h\033[2J\033[Hsize %s\033[%s;1Hlast row' "$now" "${now% *}"
            fi
            sleep 0.02
        done"#;

    #[test]
    fn a_program_runs_in_a_terminal_and_its_end_is_reported() {
        let mut host = Running::start(r#"stty size > "$HERE/size"; read -r line; echo "ECHO:$line"; exit 7"#, None);
        let info = host.info().unwrap();
        assert_eq!((info.kind, info.title.as_str(), info.link.as_deref()), (HostKind::Agent, "", Some("9c1e44d0")));
        assert_eq!((info.schema, info.cwd), (crate::store::SCHEMA_VERSION, std::env::current_dir().unwrap()));
        until("the size", || std::fs::read_to_string(host.here().join("size")).is_ok_and(|s| s == "24 80\n"));
        let term = host.attach(30, 100);
        term.keys(b"ping\r");
        let (end, screen) = term.ends();
        assert!(matches!(end, AttachEnd::Exited(Some(7), ref text) if text.contains("ECHO:ping")));
        assert!(screen.contains("ECHO:ping"), "{screen:?}");
        host.end().unwrap();
        assert!(host.info().is_none());
        assert!(std::fs::read_dir(host.dir()).unwrap().all(|e| e.unwrap().file_name() == "h1.lock"));
    }

    #[test]
    fn a_program_that_does_not_start_is_an_error() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(home.path());
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        let run = AgentRun {
            session: None, link: None, agent: None, native: None, rows: 24, cols: 80, colors: Colors::default(),
            command: vec!["/nonexistent/agent".into()],
        };
        let err = super::run(&paths, home.path(), "h1", run).unwrap_err();
        assert!(format!("{err:#}").contains("starting /nonexistent/agent"), "{err:#}");
        assert!(!file(home.path(), "h1", "sock").exists());
    }

    #[test]
    fn a_new_session_is_locked_once_it_is_known() {
        let mut host = Running::start("while :; do /bin/sleep 1; done", Some(AgentKind::Codex));
        let paths = Paths::with_home(host.here());
        let store = Store::open(&paths.db).unwrap();
        let segment = store.upsert_segment(&crate::store::SegmentUpsert {
            agent: AgentKind::Codex, native_id: "n1", transcript_path: "n1", cwd: "/p", meta: &Default::default(),
        }).unwrap();
        let sid = store.ensure_session_for_segment(&segment).unwrap();
        assert!(crate::launch::running_agents(&paths, &sid).is_empty());
        // As a window finds it out.
        crate::running::record(&store, &crate::running::Start {
            id: "h1".into(), session: None, agent: AgentKind::Codex, native: Some("n1".into()), cwd: "/p".into(), tab: None,
            before: Vec::new(), workspace: "personal".into(), started_at: 0, process: None,
        }).unwrap();
        until("the lock", || crate::launch::running_agents(&paths, &sid) == [AgentKind::Codex]);
        // Also when the host is no longer listed.
        std::fs::remove_file(file(&host.dir(), "h1", "json")).unwrap();
        assert_eq!(crate::launch::running_agents(&paths, &sid), [AgentKind::Codex]);
        host.stop();
        host.end().unwrap();
        assert!(crate::launch::running_agents(&paths, &sid).is_empty());
    }

    #[test]
    fn detach_and_attach_repaints_the_screen() {
        let host = Running::start(FULL_SCREEN, None);
        let mut term = host.attach(30, 100);
        term.shows("size 30 100");
        term.resize(32, 90);
        term.shows("size 32 90");
        term.keys(b"\x1d");
        let raw = |t: &Terminal| String::from_utf8_lossy(&t.raw).into_owned();
        assert!(!raw(&term).contains("1049"), "a switch of the alternate screen came through: {:?}", raw(&term));
        assert_eq!(term.ends().0, AttachEnd::Detached);

        let _ = std::fs::remove_file(host.here().join("nudged"));
        let mut term = host.attach(32, 90);
        term.shows("size 32 90");
        term.shows("last row");
        until("SIGWINCH though the size is the same", || host.here().join("nudged").exists());
        term.keys(b"\x1b[93;5u");
        assert_eq!(term.ends().0, AttachEnd::Detached);

        // The window became smaller while nobody was attached.
        let mut term = host.attach(20, 60);
        term.shows("size 20 60");
        let rows: Vec<_> = term.screen.contents().lines().map(str::to_string).collect();
        assert_eq!((rows.len(), rows[19].as_str()), (20, "last row"));
    }

    #[test]
    fn the_last_words_after_a_full_screen_are_not_shown() {
        // As Claude and Codex end: back to the shell's screen, how to resume, and then some more work.
        let mut host = Running::start(r#"
            printf '\033[?1049h\033[2J\033[Hfull screen'; read -r line
            printf 'bye\033[?1049l\r\nResume this session with:\r\nclaude --resume 1\r\n'; sleep 0.5; exit 3"#, None);
        let mut term = host.attach(30, 100);
        term.shows("full screen");
        term.keys(b"\r");
        term.shows("bye");
        until("the end", || { term.read(); term.end.is_finished() });
        term.read();
        let raw = String::from_utf8_lossy(&term.raw).into_owned();
        assert!(!raw.contains("esume"), "{raw:?}");
        assert!(matches!(term.ends().0, AttachEnd::Exited(Some(3), ref text) if text.contains("claude --resume 1")), "the reason of a failure stays");
        host.end().unwrap();
    }

    #[test]
    fn a_program_that_only_leaves_its_full_screen_is_shown() {
        // An editor of its own full screen in between, then a long stay outside.
        let host = Running::start(r#"
            printf '\033[?1049hfirst'; read -r line
            printf '\033[?1049lbetween\033[?1049h\033[2J\033[Hsecond'; read -r line
            printf '\033[?1049l\033[2J\033[Houtside'; while :; do sleep 0.02; done"#, None);
        let mut term = host.attach(30, 100);
        term.shows("first");
        term.keys(b"\r");
        term.shows("second");
        assert!(!String::from_utf8_lossy(&term.raw).contains("between"));
        term.keys(b"\r");
        term.shows("outside");
    }

    /// Not a test: the process `attach_from_a_process` starts.
    #[test]
    fn frag_window() {
        if std::env::var_os("FRAG_TEST_WINDOW").is_none() {
            return;
        }
        let host = list(&crate::host::dir().unwrap()).pop().unwrap();
        assert_eq!(crate::host::attach(&host, DetachKey::default()).unwrap(), AttachEnd::Detached);
        println!("back in frag");
    }

    #[test]
    fn attach_follows_the_terminal_and_gives_it_back() {
        let host = Running::start(FULL_SCREEN, None);
        let mut term = host.attach_from_a_process(30, 100);
        term.shows("size 30 100");
        term.resize(28, 90);
        term.shows("size 28 90");
        term.keys(b"\x1d");
        term.shows("back in frag");
        let screen = term.screen.contents();
        assert!(!screen.contains("last row"), "the screen of the program stays: {screen:?}");
        assert_eq!(term.ends().0, AttachEnd::Detached);
        // What it wrote while attached counts as work for a while yet.
        until("idle", || host.state() == Some(RunState::Idle));
    }

    #[test]
    fn another_window_takes_the_screen_over() {
        let host = Running::start(FULL_SCREEN, None);
        let mut first = host.attach(24, 80);
        first.shows("last row");
        let mut second = host.attach(25, 80);
        second.shows("size 25 80");
        assert_eq!(first.ends().0, AttachEnd::Replaced);
        // A window that is closed without a word is a detach too, not an end.
        drop(second);
        host.attach(26, 80).shows("size 26 80");
    }

    #[test]
    fn stop_ends_the_program_and_its_children() {
        let mut host = Running::start(r#"sleep 60 & echo $! > "$HERE/child"; wait"#, None);
        until("the child", || std::fs::read_to_string(host.here().join("child")).is_ok_and(|s| s.ends_with('\n')));
        let child: i32 = std::fs::read_to_string(host.here().join("child")).unwrap().trim().parse().unwrap();
        let mut term = host.attach(24, 80);
        term.read();
        let t = Instant::now();
        host.stop();
        assert!(matches!(term.ends().0, AttachEnd::Exited(None, _)), "a signal has no exit code");
        host.end().unwrap();
        assert!(t.elapsed() < STOP_GRACE, "stop took {:?}", t.elapsed());
        until("the end of the child", || super::super::start_ticks(child).is_none());
    }

    #[test]
    fn a_program_that_ignores_the_stop_is_killed() {
        let mut host = Running::start("trap '' TERM HUP; echo ready; while :; do sleep 1; done", None);
        host.attach(24, 80).shows("ready");
        let t = Instant::now();
        host.stop();
        host.end().unwrap();
        assert!(t.elapsed() >= STOP_GRACE);
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore = "the bash of macOS gives this job no group of its own")]
    fn a_program_that_ends_by_itself_leaves_its_jobs_running() {
        let mut host = Running::start(r#"bash -mc 'sleep 60 </dev/null >/dev/null 2>&1 & echo $! > "$1"' bash "$HERE/job""#, None);
        host.end().unwrap();
        let pid: i32 = std::fs::read_to_string(host.here().join("job")).unwrap().trim().parse().unwrap();
        let alive = super::super::start_ticks(pid).is_some();
        // SAFETY: plain syscall on the job this test started.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        assert!(alive, "the job was killed with the program");
    }

    #[test]
    fn a_terminal_that_attaches_brings_its_colors() {
        let host = Running::start(r#"
            stty raw -echo
            while [ ! -e "$HERE/go" ]; do sleep 0.02; done
            printf '\033]11;?\007'
            dd bs=1 count=25 of="$HERE/part" 2>/dev/null
            mv "$HERE/part" "$HERE/answer"
            sleep 60"#, None);
        let (master, slave) = raw_terminal(24, 80);
        let (winch, _resized) = pipe().unwrap();
        let stream = UnixStream::connect(file(&host.dir(), "h1", "sock")).unwrap();
        let colors = Colors([None, Some([0xef, 0xf1, 0xf5]), None]);
        let client = std::thread::spawn(move || {
            forward(&stream, DetachKey::default(), slave.as_raw_fd(), slave.as_raw_fd(), winch.as_raw_fd(), false, colors)
        });
        until("attached state", || host.info().is_some_and(|h| h.attached));
        std::fs::write(host.here().join("go"), "").unwrap();
        until("color answer", || host.here().join("answer").exists());
        assert_eq!(std::fs::read(host.here().join("answer")).unwrap(), b"\x1b]11;rgb:efef/f1f1/f5f5\x1b\\");
        pty::write_all(master.as_raw_fd(), b"\x1d").unwrap();
        assert_eq!(client.join().unwrap().unwrap(), AttachEnd::Detached);
    }

    #[test]
    fn bell_sets_needs_you() {
        let host = Running::start(r#"while [ ! -e "$HERE/go" ]; do sleep 0.02; done; printf 'a\007b'; sleep 60"#, None);
        assert_eq!(host.state(), Some(RunState::Works));
        std::fs::write(host.here().join("go"), "").unwrap();
        until("needs you", || host.state() == Some(RunState::NeedsYou));
        let mut term = host.attach(24, 80);
        term.shows("ab");
        until("it was seen", || host.state() != Some(RunState::NeedsYou));
    }

    #[test]
    fn a_bell_is_for_who_does_not_look() {
        let t = Instant::now();
        let mut a = Activity::new(t);
        a.attach();
        a.output(t, true);
        assert_eq!(a.state(t), RunState::Works);
        a.detach(t);
        a.output(t, true);
        assert_eq!(a.state(t + QUIET_AFTER_WORK * 9), RunState::NeedsYou, "until somebody attaches");
        a.attach();
        assert_eq!(a.state(t), RunState::Works);
    }

    #[test]
    fn its_own_report_counts_more_than_its_output() {
        let t = Instant::now();
        let mut a = Activity::new(t);
        a.said = Some(RunState::Idle);
        a.output(t, false);
        assert_eq!(a.state(t), RunState::Idle, "keys echoed are no work");
        a.said = Some(RunState::Works);
        assert_eq!(a.state(t + QUIET_AFTER_WORK * 9), RunState::Works, "nor is silence the end of it");
        a.said = Some(RunState::NeedsYou);
        a.attach();
        assert_eq!(a.state(t), RunState::NeedsYou, "in a tab nobody may look at");
    }

    #[test]
    fn quiet_after_work_is_idle() {
        let t = Instant::now();
        let mut a = Activity::new(t);
        assert_eq!(a.state(t), RunState::Works, "it has just started");
        assert_eq!(a.state(t + QUIET_AFTER_WORK), RunState::Idle);
        let later = t + QUIET_AFTER_WORK * 2;
        a.output(later, false);
        assert_eq!(a.state(later + QUIET_AFTER_WORK - Duration::from_millis(1)), RunState::Works);
        assert_eq!(a.state(later + QUIET_AFTER_WORK), RunState::Idle);
    }

    #[test]
    fn output_right_after_detach_is_not_work() {
        let t = Instant::now();
        let mut a = Activity::new(t);
        a.attach();
        a.output(t, false);
        a.detach(t);
        a.output(t + DETACH_GRACE / 2, false);
        assert_eq!(a.state(t + DETACH_GRACE / 2), RunState::Works);
        assert_eq!(a.state(t + QUIET_AFTER_WORK), RunState::Idle);
        a.output(t + DETACH_GRACE, false);
        assert_eq!(a.state(t + DETACH_GRACE), RunState::Works);
    }

    #[test]
    fn the_mirror_answers_queries_even_while_attached() {
        // Asks the terminal for its status once `go` exists; without an answer `dd` ends after 0.5 s.
        let script = r#"
            stty raw -echo min 0 time 5
            while [ ! -e "$HERE/go" ]; do sleep 0.02; done
            printf '\033[5n'; dd bs=1 count=4 of="$HERE/part" 2>/dev/null; mv "$HERE/part" "$HERE/answer"; sleep 60"#;
        let answer = |host: &Running| {
            std::fs::write(host.here().join("go"), "").unwrap();
            until("the answer", || host.here().join("answer").exists());
            std::fs::read(host.here().join("answer")).unwrap()
        };
        assert_eq!(answer(&Running::start(script, None)), b"\x1b[0n");
        let host = Running::start(script, None);
        let mut term = host.attach(24, 80);
        until("the client", || { term.read(); !term.raw.is_empty() });
        assert_eq!(answer(&host), b"\x1b[0n");
        term.read();
        assert!(!term.raw.windows(4).any(|w| w == b"\x1b[5n"));
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore = "the bash of macOS gives this job no group of its own")]
    fn stop_kills_stubborn_jobs_after_the_leader_exits() {
        let mut host = Running::start(r#"
            trap 'exit 0' TERM
            bash -mc '(trap "" TERM HUP; echo ready; exec sleep 60) & echo $! > "$1"; wait' bash "$HERE/child" &
            wait"#, None);
        let mut term = host.attach(24, 80);
        term.shows("ready");
        let path = host.here().join("child");
        until("child pid", || std::fs::read_to_string(&path).is_ok_and(|s| s.ends_with('\n')));
        let pid: i32 = std::fs::read_to_string(path).unwrap().trim().parse().unwrap();
        assert_eq!(unsafe { libc::getpgid(pid) }, pid, "job must lead a separate group");
        host.stop();
        term.ends();
        host.end().unwrap();
        let survived = super::super::start_ticks(pid).is_some();
        if survived {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        assert!(!survived, "job survived explicit stop");
    }

    #[test]
    fn attach_during_split_output_keeps_escape_and_utf8_whole() {
        let host = Running::start(r#"
            printf 'ready\033[?10'
            while [ ! -e "$HERE/one" ]; do sleep 0.02; done
            printf '49hsecond\347'
            while [ ! -e "$HERE/two" ]; do sleep 0.02; done
            printf '\225\214DONE'
            read -r line"#, None);
        let mut first = host.attach(24, 80);
        first.shows("ready");
        let mut second = host.attach(24, 80);
        second.shows("ready");
        std::fs::write(host.here().join("one"), "").unwrap();
        second.shows("second");
        let leaked = second.raw.windows(3).any(|w| w == b"49h");
        let mut third = host.attach(24, 80);
        third.shows("second");
        std::fs::write(host.here().join("two"), "").unwrap();
        third.shows("DONE");
        assert!(!leaked);
        assert!(third.screen.contents().contains("second界DONE"));
    }

    #[test]
    fn a_slow_client_gets_no_query_to_answer_and_the_pty_gets_one_reply() {
        let host = Running::start(r#"
            stty raw -echo min 0 time 20
            while [ ! -e "$HERE/go" ]; do sleep 0.02; done
            dd if=/dev/zero bs=16384 count=128 2>/dev/null | tr '\000' 'x'
            printf '\033[5n'
            dd bs=1 count=8 of="$HERE/part" 2>/dev/null
            mv "$HERE/part" "$HERE/answer"
            sleep 60"#, None);
        let mut stream = UnixStream::connect(file(&host.dir(), "h1", "sock")).unwrap();
        let mut frame = Vec::new();
        ClientMsg::Attach { rows: 24, cols: 80 }.encode(&mut frame);
        stream.write_all(&frame).unwrap();
        until("attached state", || host.info().is_some_and(|h| h.attached));
        std::fs::write(host.here().join("go"), "").unwrap();
        until("query answer", || host.here().join("answer").exists());
        assert_eq!(std::fs::read(host.here().join("answer")).unwrap(), b"\x1b[0n");
    }

    #[test]
    fn blocked_terminal_still_reads_detach() {
        let host = Running::start(r#"
            while [ ! -e "$HERE/go" ]; do sleep 0.02; done
            dd if=/dev/zero bs=16384 count=128 2>/dev/null | tr '\000' 'x'
            echo > "$HERE/wrote"
            sleep 60"#, None);
        let mut term = host.attach(24, 80);
        until("initial screen", || { term.read(); !term.raw.is_empty() });
        std::fs::write(host.here().join("go"), "").unwrap();
        until("output flood", || host.here().join("wrote").exists());
        term.keys(b"\x1d");
        let until = Instant::now() + Duration::from_secs(3);
        while !term.end.is_finished() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        let detached_without_reading = term.end.is_finished();
        assert_eq!(term.ends().0, AttachEnd::Detached);
        assert!(detached_without_reading);
    }

    #[test]
    fn agent_exit_ends_the_host_and_syncs_the_session() {
        let mut host = Running::start(r#"while [ ! -e "$HERE/go" ]; do sleep 0.02; done"#, Some(AgentKind::Claude));
        let paths = Paths::with_home(host.here());
        let project = paths.agent_root(AgentKind::Claude).join("projects/-w");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("00000000-0000-4000-8000-000000000001.jsonl"), concat!(
            r#"{"type":"user","message":{"role":"user","content":"hello pelican"},"uuid":"u1","timestamp":"2026-10-02T14:57:31.694Z","cwd":"/w"}"#, "\n",
            r#"{"type":"assistant","message":{"model":"m","id":"m1","content":[{"type":"text","text":"hi"}]},"uuid":"a1","timestamp":"2026-10-02T14:57:33.000Z"}"#, "\n",
        )).unwrap();
        std::fs::write(host.here().join("go"), "").unwrap();
        host.end().unwrap();
        assert!(host.info().is_none());
        let hits = Store::open(&paths.db).unwrap().search("pelican", None, 5, true).unwrap();
        assert_eq!(hits.len(), 1);
    }
}
