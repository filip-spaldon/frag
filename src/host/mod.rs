//! Every running agent or crew is a process of its own, detached from the terminal (SPEC §16.6):
//! it goes on when frag closes, and a crash or an upgrade touches one item only. A host has a
//! state file, a socket and a log in one private directory. The state file counts only while its
//! process lives.

pub mod agent;
mod attach;
pub mod colors;
pub mod crew;
pub mod proto;
mod pty;
mod screen;

pub use attach::{AttachEnd, DetachKey, attach};
pub use colors::Colors;

use crate::config::Paths;
use crate::model::AgentKind;
use anyhow::{Context, Result, bail, ensure};
use proto::{ClientMsg, FrameReader, HostMsg};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long `spawn` waits for the state file of a new host.
const START_WAIT: Duration = Duration::from_secs(5);
/// How long `stop` waits for a host that was asked to end: it gives its item 3 s, then syncs.
const STOP_WAIT: Duration = Duration::from_secs(10);
/// The host of a crew reads no stop while it starts an agent.
const CREW_STOP_WAIT: Duration = Duration::from_secs(40);
/// How long a schema change waits for a lock no listed host explains (a host that is starting).
const UPGRADE_WAIT: Duration = Duration::from_secs(2);
/// How long a host that ends waits for a client to take the last output.
const LAST_WORDS: Duration = Duration::from_secs(5);
/// Output queued for a client that does not read; beyond it the client gets a new screen instead.
const MAX_PENDING_OUTPUT: usize = 1024 * 1024;
const MAX_CLIENT_QUEUE: usize = 16 * MAX_PENDING_OUTPUT;
const MAX_CLIENTS: usize = 16;
const CLIENT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostKind {
    Agent,
    Crew,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Works,
    NeedsYou,
    Idle,
    Done,
}

impl RunState {
    /// In the order of their numbers in the protocol.
    const ALL: [RunState; 4] = [RunState::Works, RunState::NeedsYou, RunState::Idle, RunState::Done];
}

/// What a host tells about itself in its state file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostInfo {
    pub id: String,
    pub kind: HostKind,
    pub pid: i32,
    /// When the process started, in the system's own unit: a reused pid has another one.
    pub start_ticks: u64,
    pub session: Option<String>,
    pub link: Option<String>,
    pub agent: Option<AgentKind>,
    /// The native session, when it was known at the start.
    pub native: Option<String>,
    pub cwd: PathBuf,
    pub title: String,
    /// When the host started, in epoch milliseconds.
    pub started_at: i64,
    /// A client shows it.
    pub attached: bool,
    /// The version of the database the host runs on.
    pub schema: i64,
    pub state: RunState,
}

impl HostInfo {
    /// Whether the process that wrote this still runs.
    pub fn alive(&self) -> bool {
        start_ticks(self.pid) == Some(self.start_ticks)
    }

    fn name(&self) -> String {
        if self.title.is_empty() { self.cwd.display().to_string() } else { self.title.clone() }
    }
}

/// Where hosts keep their files: `$XDG_RUNTIME_DIR/frag`, without one `<data>/run`.
pub fn dir() -> Result<PathBuf> {
    dir_of(&Paths::from_env()?.data_dir)
}

/// `dir` for a known data directory; asks nobody for the agents' homes.
pub fn dir_of(data: &Path) -> Result<PathBuf> {
    dir_in(std::env::var_os("XDG_RUNTIME_DIR"), data)
}

/// The same without making it.
pub(crate) fn dir_path(data: &Path) -> PathBuf {
    dir_path_in(std::env::var_os("XDG_RUNTIME_DIR"), data)
}

fn dir_path_in(runtime: Option<OsString>, data: &Path) -> PathBuf {
    match runtime.map(PathBuf::from).filter(|p| p.is_absolute() && p.is_dir()) {
        Some(runtime) => runtime.join("frag"),
        None => data.join("run"),
    }
}

fn dir_in(runtime: Option<OsString>, data: &Path) -> Result<PathBuf> {
    let dir = dir_path_in(runtime, data);
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let meta = fs::symlink_metadata(&dir)?;
    ensure!(meta.is_dir() && meta.uid() == own_uid(), "{} is not a directory of this user", dir.display());
    if meta.mode() & 0o077 != 0 {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

/// The running hosts, oldest first. Files a dead one left behind are removed, except a log that
/// says why it died.
pub fn list(dir: &Path) -> Vec<HostInfo> {
    let mut hosts = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let Some(id) = name.to_str().and_then(|n| n.strip_suffix(".json")) else { continue };
        // Not readable: another version of frag wrote it, and its host may well be alive.
        let Some(host) = read_state(dir, id) else { continue };
        if host.alive() {
            hosts.push(host);
        } else {
            clean_stale(dir, &host);
        }
    }
    hosts.sort_by(|a, b| (a.start_ticks, &a.id).cmp(&(b.start_ticks, &b.id)));
    hosts
}

/// For `frag reset`: an error when a host of `dir` runs or a state file does not tell. Unlike `list` it removes nothing.
pub(crate) fn none_running(dir: &Path) -> Result<()> {
    if !dir.try_exists()? {
        return Ok(());
    }
    for entry in fs::read_dir(dir).with_context(|| format!("listing {}", dir.display()))? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "json") {
            let host: HostInfo = serde_json::from_slice(&fs::read(&path)?).ok()
                .with_context(|| format!("cannot tell whether the host of {} runs", crate::cli::plain(&path.display().to_string())))?;
            ensure!(!host.alive(), "'{}' is running (process {}); stop it first", crate::cli::plain(&host.name()), host.pid);
        }
    }
    Ok(())
}

/// Starts `frag host … <args>` in `cwd`, detached from this process and its terminal. `args`
/// begins with `agent` or `crew`.
pub fn spawn(dir: &Path, args: &[OsString], cwd: &Path) -> Result<HostInfo> {
    spawn_within(dir, args, cwd, START_WAIT)
}

fn spawn_within(dir: &Path, args: &[OsString], cwd: &Path, wait: Duration) -> Result<HostInfo> {
    let id = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
    let mut cmd = Command::new(crate::launch::frag_exe()?);
    cmd.arg("host").arg("--dir").arg(dir).args(["--id", &id]).args(args);
    start(cmd, dir, &id, cwd, wait)
}

pub(crate) fn start(mut cmd: Command, dir: &Path, id: &str, cwd: &Path, wait: Duration) -> Result<HostInfo> {
    let log_path = file(dir, id, "log");
    let mut log = OpenOptions::new().read(true).append(true).create_new(true).mode(0o600).open(&log_path)
        .with_context(|| format!("creating {}", log_path.display()))?;
    cmd.current_dir(cwd).stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log.try_clone()?);
    // SAFETY: `setsid` is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| if libc::setsid() < 0 { Err(io::Error::last_os_error()) } else { Ok(()) });
    }
    let why = match cmd.spawn() {
        Err(e) => format!("starting {}: {e}", cmd.get_program().display()),
        Ok(mut child) => {
            let end = Instant::now() + wait;
            let why = loop {
                if let Some(host) = read_state(dir, id).filter(|h| h.pid == child.id() as i32 && h.alive()) {
                    // Somebody has to wait for it, or it stays a zombie while this frag runs.
                    std::thread::spawn(move || child.wait());
                    return Ok(host);
                }
                if child.try_wait()?.is_some() {
                    break "ended at once";
                }
                if Instant::now() >= end {
                    // Its program ends with it: the terminal it runs in closes.
                    let _ = child.kill();
                    let _ = child.wait();
                    break "did not start in time";
                }
                std::thread::sleep(Duration::from_millis(20));
            };
            let mut said = String::new();
            log.rewind()?;
            let _ = log.read_to_string(&mut said);
            format!("the background process {why}: {}", said.trim())
        }
    };
    if let Ok(lock) = id_lock(dir, id)
        && lock.try_lock().is_ok()
    {
        // Also the socket of one that died before it wrote its state.
        if !read_state(dir, id).is_some_and(|h| h.alive()) {
            remove_state(dir, id);
        }
        let _ = fs::remove_file(&log_path);
        let _ = lock.unlock();
    }
    bail!("{why}")
}

/// Ends a host of `dir` and what it runs, and waits until it is gone.
pub fn stop(dir: &Path, host: &HostInfo) -> Result<()> {
    let wait = if host.kind == HostKind::Crew { CREW_STOP_WAIT } else { STOP_WAIT };
    let gone = || {
        let end = Instant::now() + wait;
        while host.alive() {
            if Instant::now() >= end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    };
    if !host.alive() || !same_record(dir, host) {
        clean_stale(dir, host);
        return Ok(());
    }
    let asked = connect(dir, host).and_then(|mut stream| {
        stream.set_write_timeout(Some(Duration::from_secs(1)))?;
        let mut frame = Vec::new();
        ClientMsg::Stop.encode(&mut frame);
        stream.write_all(&frame)?;
        Ok(())
    });
    if (asked.is_err() || !gone()) && host.alive() && same_record(dir, host) {
        // A host treats it as the same stop.
        unsafe { libc::kill(host.pid, libc::SIGTERM) };
        ensure!(gone(), "'{}' does not stop (process {})", host.name(), host.pid);
    }
    clean_stale(dir, host);
    Ok(())
}

fn own_uid() -> u32 {
    // SAFETY: plain syscall that cannot fail.
    unsafe { libc::geteuid() }
}

/// The pid and start time a host puts into its state file.
pub fn own_process() -> Result<(i32, u64)> {
    let pid = std::process::id() as i32;
    Ok((pid, start_ticks(pid).context("reading the start time of this process")?))
}

/// When a process started; `None` when it is gone, also if nobody has waited for it yet.
#[cfg(target_os = "linux")]
fn start_ticks(pid: i32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name in parentheses can contain anything; the state follows it, the start is field 22.
    let mut fields = stat.rsplit_once(')')?.1.split_ascii_whitespace();
    if matches!(fields.next()?, "Z" | "X") {
        return None;
    }
    fields.nth(18)?.parse().ok()
}

#[cfg(target_os = "macos")]
fn start_ticks(pid: i32) -> Option<u64> {
    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: an all-zero `proc_bsdinfo` is valid, and the call writes at most `size` bytes to it.
    let (got, info) = unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        (libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size), info)
    };
    (got == size && info.pbi_status != libc::SZOMB).then(|| info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
}

fn file(dir: &Path, id: &str, ext: &str) -> PathBuf {
    dir.join(format!("{id}.{ext}"))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn id_lock(dir: &Path, id: &str) -> Result<File> {
    ensure!(valid_id(id), "invalid host id {id:?}");
    Ok(OpenOptions::new().write(true).create(true).truncate(false).mode(0o600)
        .custom_flags(libc::O_NOFOLLOW).open(file(dir, id, "lock"))?)
}

fn same_record(dir: &Path, host: &HostInfo) -> bool {
    read_state(dir, &host.id).is_some_and(|h| (h.pid, h.start_ticks) == (host.pid, host.start_ticks))
}

fn clean_stale(dir: &Path, host: &HostInfo) {
    if !host.alive()
        && let Ok(lock) = id_lock(dir, &host.id)
        && lock.try_lock().is_ok()
    {
        if same_record(dir, host) && !host.alive() {
            remove_state(dir, &host.id);
            remove_empty_log(dir, &host.id);
        }
        let _ = lock.unlock();
    }
}

fn connect(dir: &Path, host: &HostInfo) -> Result<UnixStream> {
    ensure!(valid_id(&host.id) && host.alive() && same_record(dir, host), "host has ended");
    let stream = UnixStream::connect(file(dir, &host.id, "sock"))?;
    ensure!(peer_pid(&stream)? == host.pid && host.alive() && same_record(dir, host), "host has ended");
    Ok(stream)
}

fn read_state(dir: &Path, id: &str) -> Option<HostInfo> {
    let host: HostInfo = serde_json::from_slice(&fs::read(file(dir, id, "json")).ok()?).ok()?;
    (host.id == id).then_some(host)
}

fn write_state(dir: &Path, info: &HostInfo) -> Result<()> {
    let tmp = file(dir, &info.id, "tmp");
    OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?.write_all(&serde_json::to_vec(info)?)?;
    fs::rename(&tmp, file(dir, &info.id, "json"))?;
    Ok(())
}

fn remove_state(dir: &Path, id: &str) {
    for ext in ["json", "tmp", "sock"] {
        let _ = fs::remove_file(file(dir, id, ext));
    }
}

fn remove_empty_log(dir: &Path, id: &str) {
    let log = file(dir, id, "log");
    if fs::metadata(&log).is_ok_and(|m| m.len() == 0) {
        let _ = fs::remove_file(log);
    }
}

/// Every host holds `<data>/upgrade.lock` shared while it runs, so the database under it keeps its
/// schema. Taken before the database is read; waits while an upgrade runs.
pub fn upgrade_guard(data: &Path) -> Result<File> {
    let file = open_upgrade_lock(data)?;
    file.lock_shared().context("waiting for a database upgrade")?;
    Ok(file)
}

/// The other side, for the store: held around a schema change, never while a host runs. Fails with
/// the titles of the hosts to close. The caller unlocks the file explicitly: a child forked
/// meanwhile holds a copy of it until it execs.
pub fn upgrade_lock(data: &Path, hosts: &Path) -> Result<File> {
    let file = open_upgrade_lock(data)?;
    let end = Instant::now() + UPGRADE_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => return Err(e).context("locking the database for an upgrade"),
        }
        let running: Vec<_> = list(hosts).iter().map(|h| format!("'{}'", h.name())).collect();
        if !running.is_empty() {
            bail!("this version of frag has to upgrade its database; first close what still runs on the old one: {}", running.join(", "));
        }
        if Instant::now() >= end {
            bail!("this version of frag has to upgrade its database, but another frag is starting; try again");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// For `frag reset`: refuses at once while a host or an upgrade holds it.
pub(crate) fn reset_lock(data: &Path) -> Result<File> {
    let file = open_upgrade_lock(data)?;
    file.try_lock().context("a frag host or a database upgrade is running")?;
    Ok(file)
}

fn open_upgrade_lock(data: &Path) -> Result<File> {
    let path = data.join("upgrade.lock");
    OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600).custom_flags(libc::O_NOFOLLOW)
        .open(&path).with_context(|| format!("opening {}", path.display()))
}

/// The version of the database a host runs on, 0 without one. Read under `upgrade_guard`.
pub fn schema(db: &Path) -> Result<i64> {
    if !db.exists() {
        return Ok(0);
    }
    let conn = rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("opening {}", db.display()))?;
    conn.busy_timeout(Duration::from_secs(10))?;
    Ok(conn.pragma_query_value(None, "user_version", |r| r.get(0))?)
}

/// The next waiting connection. One of another user is closed before anything is read from it.
fn accept(listener: &UnixListener, uid: u32) -> io::Result<Option<UnixStream>> {
    match listener.accept() {
        Ok((stream, _)) if peer_uid(&stream).is_ok_and(|peer| peer == uid) => {
            stream.set_nonblocking(true)?;
            Ok(Some(stream))
        }
        Ok(_) => Ok(None),
        Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted) => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(target_os = "linux")]
fn peer_credentials(stream: &UnixStream) -> io::Result<libc::ucred> {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the kernel writes at most `len` bytes to `cred`.
    let rc = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut cred).cast(), &mut len) };
    if rc == 0 { Ok(cred) } else { Err(io::Error::last_os_error()) }
}

#[cfg(target_os = "linux")]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    Ok(peer_credentials(stream)?.uid)
}

#[cfg(target_os = "linux")]
fn peer_pid(stream: &UnixStream) -> io::Result<i32> {
    Ok(peer_credentials(stream)?.pid)
}

#[cfg(target_os = "macos")]
fn peer_pid(stream: &UnixStream) -> io::Result<i32> {
    let mut pid = 0i32;
    let mut len = size_of::<i32>() as libc::socklen_t;
    let rc = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_LOCAL, libc::LOCAL_PEERPID, (&raw mut pid).cast(), &mut len) };
    if rc == 0 { Ok(pid) } else { Err(io::Error::last_os_error()) }
}

#[cfg(target_os = "macos")]
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: both pointers are valid for the call.
    let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    if rc == 0 { Ok(uid) } else { Err(io::Error::last_os_error()) }
}

/// Bytes waiting for a descriptor that does not block.
#[derive(Default)]
pub(crate) struct WriteQueue {
    buf: Vec<u8>,
    off: usize,
}

impl WriteQueue {
    pub(crate) fn is_empty(&self) -> bool {
        self.remaining() == 0
    }

    pub(crate) fn remaining(&self) -> usize {
        self.buf.len() - self.off
    }

    pub(crate) fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    /// Writes what the descriptor takes now. A reader that is gone empties the queue.
    pub(crate) fn flush_to(&mut self, fd: RawFd) -> io::Result<()> {
        while !self.is_empty() {
            let rest = &self.buf[self.off..];
            // SAFETY: `rest` is valid for `rest.len()` bytes.
            let n = unsafe { libc::write(fd, rest.as_ptr().cast(), rest.len()) };
            if n > 0 {
                self.off += n as usize;
                continue;
            }
            match io::Error::last_os_error() {
                e if n == 0 || e.raw_os_error() == Some(libc::EAGAIN) => break,
                e if e.raw_os_error() == Some(libc::EINTR) => {}
                e if matches!(e.raw_os_error(), Some(libc::EIO | libc::EPIPE)) => self.off = self.buf.len(),
                e => return Err(e),
            }
        }
        if self.is_empty() || self.off > 4096 {
            self.buf.drain(..self.off);
            self.off = 0;
        }
        Ok(())
    }
}

struct Client {
    stream: UnixStream,
    frames: FrameReader,
    out: WriteQueue,
    attached: bool,
    /// It did not read fast enough, so output is left out until it gets a new screen.
    lagging: bool,
    /// Another client took over: it gets what is queued, and nothing is read from it.
    replaced: bool,
    gone: bool,
    progress: Instant,
}

impl Client {
    fn new(stream: UnixStream) -> Self {
        Client { stream, frames: FrameReader::default(), out: WriteQueue::default(), attached: false, lagging: false, replaced: false, gone: false, progress: Instant::now() }
    }

    fn send(&mut self, msg: &HostMsg) {
        let mut frame = Vec::new();
        msg.encode(&mut frame);
        if self.out.remaining() + frame.len() > MAX_CLIENT_QUEUE {
            self.gone = true;
            return;
        }
        if self.out.is_empty() {
            self.progress = Instant::now();
        }
        self.out.push(&frame);
        self.flush();
    }

    fn flush(&mut self) {
        let before = self.out.remaining();
        self.gone |= self.out.flush_to(self.stream.as_raw_fd()).is_err();
        if self.out.remaining() < before {
            self.progress = Instant::now();
        }
    }

    /// One bounded read even when the peer hung up. EOF follows any final frames.
    fn read(&mut self, hung_up: bool) -> bool {
        let mut buf = [0u8; 16 * 1024];
        match self.stream.read(&mut buf) {
            Ok(0) => true,
            Ok(n) => {
                self.frames.push(&buf[..n]);
                false
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => false,
            Err(e) => hung_up || e.kind() != io::ErrorKind::WouldBlock,
        }
    }
}

/// The host's own side: the socket, its clients and the state file. At most one client is
/// attached. The files go when this is dropped.
pub struct Host {
    dir: PathBuf,
    id: String,
    listener: UnixListener,
    clients: Vec<Client>,
    lock: File,
    accept_after: Instant,
}

impl Host {
    pub fn bind(dir: &Path, id: &str) -> Result<Self> {
        let lock = id_lock(dir, id)?;
        lock.try_lock().map_err(|e| anyhow::anyhow!("host {id} is already starting or running: {e}"))?;
        ensure!(!read_state(dir, id).is_some_and(|h| h.alive()), "host {id} is already running");
        remove_state(dir, id);
        let sock = file(dir, id, "sock");
        let listener = UnixListener::bind(&sock).with_context(|| format!("listening on {}", sock.display()))?;
        let host = Host { dir: dir.into(), id: id.into(), listener, clients: Vec::new(), lock, accept_after: Instant::now() };
        host.listener.set_nonblocking(true)?;
        fs::set_permissions(&sock, fs::Permissions::from_mode(0o600))?;
        Ok(host)
    }

    /// Writes the state file; from the first time on the host is listed.
    pub fn publish(&self, info: &HostInfo) -> Result<()> {
        ensure!(info.id == self.id && (info.pid, info.start_ticks) == own_process()?, "invalid host identity");
        write_state(&self.dir, info).with_context(|| format!("writing the state of host {}", self.id))
    }

    /// Waits for the clients and for `extra`, whose `revents` it fills, and returns what the
    /// clients want. An attached client that goes away gives a `Detach`. With `hold_input` nothing
    /// is read from the attached client.
    pub fn poll(&mut self, extra: &mut [libc::pollfd], hold_input: bool, timeout_ms: i32) -> Result<Vec<ClientMsg>> {
        let mut fds = extra.to_vec();
        let cooldown = self.accept_after.saturating_duration_since(Instant::now());
        let listener = if cooldown.is_zero() { self.listener.as_raw_fd() } else { -1 };
        let timeout_ms = if listener < 0 { timeout_ms.min(100) } else { timeout_ms };
        fds.push(libc::pollfd { fd: listener, events: libc::POLLIN, revents: 0 });
        fds.extend(self.clients.iter().map(|c| {
            let read = if c.replaced || (hold_input && c.attached) { 0 } else { libc::POLLIN };
            let write = if c.out.is_empty() { 0 } else { libc::POLLOUT };
            libc::pollfd { fd: c.stream.as_raw_fd(), events: read | write, revents: 0 }
        }));
        // SAFETY: `fds` is valid for its length.
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) } < 0 {
            let err = io::Error::last_os_error();
            ensure!(err.kind() == io::ErrorKind::Interrupted, "waiting for clients: {err}");
        }
        extra.copy_from_slice(&fds[..extra.len()]);
        let mut wants = Vec::new();
        for (i, fd) in fds[extra.len() + 1..].iter().enumerate() {
            if fd.revents != 0 {
                self.serve(i, fd.revents, &mut wants);
            }
        }
        self.clients.retain(|c| {
            let stalled = (!c.attached || !c.out.is_empty()) && c.progress.elapsed() >= CLIENT_TIMEOUT;
            let keep = !c.gone && !stalled && !(c.replaced && c.out.is_empty());
            if !keep && c.attached {
                wants.push(ClientMsg::Detach);
            }
            keep
        });
        if fds[extra.len()].revents != 0 {
            for _ in 0..MAX_CLIENTS {
                match accept(&self.listener, own_uid()) {
                    Ok(Some(stream)) if self.clients.len() < MAX_CLIENTS => self.clients.push(Client::new(stream)),
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(_) => {
                        self.accept_after = Instant::now() + Duration::from_millis(250);
                        break;
                    }
                }
            }
        }
        Ok(wants)
    }

    fn serve(&mut self, i: usize, revents: libc::c_short, wants: &mut Vec<ClientMsg>) {
        let hung_up = revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0;
        let client = &mut self.clients[i];
        client.flush();
        if client.replaced {
            client.gone |= hung_up;
            return;
        }
        let mut ended = client.gone;
        if hung_up || revents & libc::POLLIN != 0 {
            ended |= client.read(hung_up);
        }
        loop {
            let client = &mut self.clients[i];
            let msg = match client.frames.frame() {
                Ok(None) => break,
                Ok(Some((kind, payload))) => ClientMsg::decode(kind, payload),
                Err(e) => Err(e),
            };
            match msg {
                Ok(ClientMsg::Attach { rows, cols }) => {
                    (client.attached, client.lagging) = (true, false);
                    // Replies and sizes belong to the winner of this poll.
                    wants.retain(|msg| matches!(msg, ClientMsg::Stop));
                    for (_, other) in self.clients.iter_mut().enumerate().filter(|(j, c)| *j != i && c.attached) {
                        other.send(&HostMsg::Replaced);
                        (other.attached, other.replaced) = (false, true);
                    }
                    wants.push(ClientMsg::Attach { rows, cols });
                }
                Ok(ClientMsg::Stop) => wants.push(ClientMsg::Stop),
                Ok(ClientMsg::Repaint) if client.attached => client.lagging = true,
                Ok(ClientMsg::ExitSeen) if client.attached => wants.push(ClientMsg::ExitSeen),
                Ok(msg @ (ClientMsg::Input(_) | ClientMsg::Resize { .. } | ClientMsg::Colors(_))) if client.attached => wants.push(msg),
                // It says goodbye, breaks the protocol or types without a screen.
                _ => {
                    ended = true;
                    break;
                }
            }
        }
        if ended {
            let client = &mut self.clients[i];
            client.gone = true;
            if std::mem::take(&mut client.attached) {
                wants.push(ClientMsg::Detach);
            }
        }
    }

    /// Sends to the attached client; without one the message goes nowhere.
    pub fn send(&mut self, msg: &HostMsg) {
        let Some(client) = self.clients.iter_mut().find(|c| c.attached) else { return };
        match msg {
            HostMsg::Screen(_) => client.lagging = false,
            HostMsg::Output(_) => {
                client.lagging |= client.out.remaining() > MAX_PENDING_OUTPUT;
                if client.lagging {
                    return;
                }
            }
            _ => {}
        }
        client.send(msg);
    }

    /// The attached client missed output and has taken all it was sent: it needs a new `Screen`.
    pub fn needs_screen(&self) -> bool {
        self.clients.iter().any(|c| c.attached && c.lagging && c.out.is_empty())
    }

    fn attached(&self) -> bool {
        self.clients.iter().any(|c| c.attached)
    }

    /// An end without an error: the log goes too, unless something was written to it.
    pub fn close(self) {
        remove_empty_log(&self.dir, &self.id);
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        remove_state(&self.dir, &self.id);
        let _ = self.lock.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHILD: &str = "FRAG_TEST_HOST_CHILD";

    fn info(id: &str, title: &str) -> HostInfo {
        let (pid, start_ticks) = own_process().unwrap();
        HostInfo {
            id: id.into(), kind: HostKind::Agent, pid, start_ticks, session: Some("s1".into()), link: None,
            agent: Some(AgentKind::Claude), native: None, cwd: "/w".into(), title: title.into(), started_at: 0,
            attached: false, schema: 10, state: RunState::Works,
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.retain(|name| !name.ends_with(".lock"));
        names.sort();
        names
    }

    fn say(stream: &mut UnixStream, msg: &ClientMsg) {
        let mut buf = Vec::new();
        msg.encode(&mut buf);
        stream.write_all(&buf).unwrap();
    }

    /// What the host sent until it closed the connection or `want` messages arrived.
    fn hear(stream: &mut UnixStream, want: usize) -> Vec<HostMsg> {
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut reader = FrameReader::default();
        let mut msgs = Vec::new();
        let mut buf = [0; 4096];
        while msgs.len() < want {
            match stream.read(&mut buf) {
                Ok(n) if n > 0 => reader.push(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => panic!("the host says nothing, after {msgs:?}"),
                _ => break,
            }
            while let Some((kind, payload)) = reader.frame().unwrap() {
                msgs.push(HostMsg::decode(kind, payload).unwrap());
            }
        }
        msgs
    }

    /// Starts this test binary again as `role` (see `child`).
    fn child_command(role: &str, dir: &Path, id: &str) -> Command {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["host::tests::child", "--exact", "--nocapture"]).env(CHILD, role).env("FRAG_TEST_HOST_DIR", dir).env("FRAG_TEST_HOST_ID", id);
        cmd
    }

    /// Not a test: the process the other tests start.
    #[test]
    fn child() {
        let Ok(role) = std::env::var(CHILD) else { return };
        let dir = PathBuf::from(std::env::var_os("FRAG_TEST_HOST_DIR").unwrap());
        let id = std::env::var("FRAG_TEST_HOST_ID").unwrap();
        match role.as_str() {
            "parent" => {
                start(child_command("host", &dir, &id), &dir, &id, &dir, START_WAIT).unwrap();
            }
            "host" => {
                let mut host = Host::bind(&dir, &id).unwrap();
                host.publish(&info(&id, "survivor")).unwrap();
                let end = Instant::now() + Duration::from_secs(60);
                while Instant::now() < end {
                    for msg in host.poll(&mut [], false, 1000).unwrap() {
                        match msg {
                            ClientMsg::Attach { .. } => host.send(&HostMsg::Screen(b"still here".to_vec())),
                            ClientMsg::Stop => return host.close(),
                            _ => {}
                        }
                    }
                }
            }
            "fails" => {
                eprintln!("no such agent: nope");
                std::process::exit(3);
            }
            other => panic!("{other}"),
        }
    }

    #[test]
    fn stale_state_files_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let mut dead = Command::new("true").spawn().unwrap();
        let dead_pid = dead.id() as i32;
        dead.wait().unwrap();
        let live = info("live", "a");
        write_state(dir.path(), &live).unwrap();
        write_state(dir.path(), &HostInfo { pid: dead_pid, ..info("dead", "b") }).unwrap();
        write_state(dir.path(), &HostInfo { start_ticks: live.start_ticks + 1, ..info("reused", "c") }).unwrap();
        for name in ["dead.sock", "dead.log", "reused.sock"] {
            File::create(dir.path().join(name)).unwrap();
        }
        fs::write(dir.path().join("reused.log"), "why it died").unwrap();
        fs::write(dir.path().join("newer.json"), r#"{"id":"newer","shape":2}"#).unwrap();
        assert_eq!(list(dir.path()), [live]);
        // A log with something in it says why the host died; a file of another version may be alive.
        assert_eq!(names(dir.path()), ["live.json", "newer.json", "reused.log"]);
        assert_eq!(list(&dir.path().join("missing")), []);
    }

    #[test]
    fn a_process_nobody_waited_for_is_dead() {
        let mut child = Command::new("true").spawn().unwrap();
        let pid = child.id() as i32;
        let end = Instant::now() + Duration::from_secs(5);
        while start_ticks(pid).is_some() {
            assert!(Instant::now() < end, "a zombie counts as alive");
            std::thread::sleep(Duration::from_millis(5));
        }
        child.wait().unwrap();
    }

    /// Ends every host in the directory, also when a test fails.
    struct StopAll<'a>(&'a Path);

    impl Drop for StopAll<'_> {
        fn drop(&mut self) {
            for host in list(self.0) {
                let _ = stop(self.0, &host);
            }
        }
    }

    #[test]
    fn host_survives_its_parent() {
        let dir = tempfile::tempdir().unwrap();
        let _stop = StopAll(dir.path());
        let out = child_command("parent", dir.path(), "h1").output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let hosts = list(dir.path());
        assert_eq!(hosts.len(), 1, "{:?}", names(dir.path()));
        let host = &hosts[0];
        assert_eq!((host.id.as_str(), host.title.as_str()), ("h1", "survivor"));
        // Its own session: closing the terminal does not reach it.
        assert_eq!(unsafe { libc::getsid(host.pid) }, host.pid);
        for name in ["h1.json", "h1.sock", "h1.log"] {
            assert_eq!(fs::metadata(dir.path().join(name)).unwrap().mode() & 0o777, 0o600, "{name}");
        }
        let mut client = UnixStream::connect(file(dir.path(), "h1", "sock")).unwrap();
        say(&mut client, &ClientMsg::Attach { rows: 24, cols: 80 });
        assert_eq!(hear(&mut client, 1), [HostMsg::Screen(b"still here".to_vec())]);
        stop(dir.path(), host).unwrap();
        assert!(!host.alive());
        assert_eq!(list(dir.path()), []);
        // The log of this one holds what the test harness prints.
        assert_eq!(names(dir.path()), ["h1.log"]);
        // Stopping what already ended is harmless.
        stop(dir.path(), host).unwrap();
    }

    #[test]
    fn a_start_that_fails_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let err = start(child_command("fails", dir.path(), "h1"), dir.path(), "h1", dir.path(), START_WAIT).unwrap_err();
        assert!(format!("{err:#}").contains("no such agent: nope"), "{err:#}");
        assert_eq!(names(dir.path()), <[&str; 0]>::default());
        let err = start(Command::new("/nonexistent/frag"), dir.path(), "h1", dir.path(), START_WAIT).unwrap_err();
        assert!(format!("{err:#}").contains("/nonexistent/frag"), "{err:#}");
        assert_eq!(names(dir.path()), <[&str; 0]>::default());
    }

    /// A host and a function that connects a client to it.
    fn host(dir: &Path) -> (Host, impl Fn() -> UnixStream) {
        let host = Host::bind(dir, "h1").unwrap();
        let sock = file(dir, "h1", "sock");
        (host, move || UnixStream::connect(&sock).unwrap())
    }

    /// Lets the host take in what the clients sent.
    fn turn(host: &mut Host) -> Vec<ClientMsg> {
        (0..4).flat_map(|_| host.poll(&mut [], false, 20).unwrap()).collect()
    }

    const ATTACH: ClientMsg = ClientMsg::Attach { rows: 24, cols: 80 };

    #[test]
    fn only_the_winning_attach_is_processed_in_a_poll() {
        let dir = tempfile::tempdir().unwrap();
        let (mut host, connect) = host(dir.path());
        let mut first = connect();
        let mut last = connect();
        assert!(host.poll(&mut [], false, 1000).unwrap().is_empty());
        say(&mut first, &ATTACH);
        let winner = ClientMsg::Attach { rows: 50, cols: 60 };
        say(&mut last, &winner);
        assert_eq!(host.poll(&mut [], false, 1000).unwrap(), [winner]);
        assert_eq!(hear(&mut first, 1), [HostMsg::Replaced]);
    }

    #[test]
    fn stale_socket_and_stale_stop_do_not_affect_the_replacement() {
        let dir = tempfile::tempdir().unwrap();
        drop(UnixListener::bind(file(dir.path(), "h1", "sock")).unwrap());
        let mut host = Host::bind(dir.path(), "h1").unwrap();
        let current = info("h1", "replacement");
        host.publish(&current).unwrap();
        let stale = HostInfo { start_ticks: current.start_ticks + 1, ..current.clone() };
        stop(dir.path(), &stale).unwrap();
        assert_eq!(read_state(dir.path(), "h1"), Some(current));
        assert!(host.poll(&mut [], false, 0).unwrap().is_empty());
        assert!(host.poll(&mut [], false, 0).unwrap().is_empty());
    }

    #[test]
    fn idle_clients_are_bounded_and_expire() {
        let dir = tempfile::tempdir().unwrap();
        let (mut host, connect) = host(dir.path());
        let _idle: Vec<_> = (0..32).map(|_| connect()).collect();
        host.poll(&mut [], false, 0).unwrap();
        assert!(host.clients.len() <= 16);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !host.clients.is_empty() && Instant::now() < deadline {
            host.poll(&mut [], false, 100).unwrap();
        }
        assert!(host.clients.is_empty());
    }

    #[test]
    fn second_client_replaces_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let (mut host, connect) = host(dir.path());
        let mut first = connect();
        say(&mut first, &ATTACH);
        assert_eq!(turn(&mut host), [ATTACH]);
        host.send(&HostMsg::Output(b"one".to_vec()));
        // A client that only asks to stop does not take the screen.
        let mut other = connect();
        say(&mut other, &ClientMsg::Stop);
        assert_eq!(turn(&mut host), [ClientMsg::Stop]);

        let mut second = connect();
        say(&mut second, &ClientMsg::Attach { rows: 30, cols: 90 });
        assert_eq!(turn(&mut host), [ClientMsg::Attach { rows: 30, cols: 90 }], "no detach between them");
        host.send(&HostMsg::Output(b"two".to_vec()));
        assert_eq!(hear(&mut first, 9), [HostMsg::Output(b"one".to_vec()), HostMsg::Replaced], "and then it is closed");
        assert_eq!(hear(&mut second, 1), [HostMsg::Output(b"two".to_vec())]);

        say(&mut second, &ClientMsg::Input(b"x".to_vec()));
        say(&mut second, &ClientMsg::Detach);
        assert_eq!(turn(&mut host), [ClientMsg::Input(b"x".to_vec()), ClientMsg::Detach]);
        assert!(hear(&mut second, 1).is_empty());
    }

    #[test]
    fn oversized_or_broken_frame_closes_only_the_client() {
        let dir = tempfile::tempdir().unwrap();
        let (mut host, connect) = host(dir.path());
        let mut good = connect();
        say(&mut good, &ATTACH);
        assert_eq!(turn(&mut host), [ATTACH]);
        for bytes in [&[2u8, 1, 0, 16, 0][..], &[99, 0, 0, 0, 0], &[1, 1, 0, 0, 0, 7], &[2, 1, 0, 0, 0, b'x']] {
            // The last one is input from a client that is not attached.
            let mut bad = connect();
            bad.write_all(bytes).unwrap();
            assert_eq!(turn(&mut host), [], "{bytes:?}");
            assert!(hear(&mut bad, 1).is_empty(), "{bytes:?}");
        }
        host.send(&HostMsg::Output(b"fine".to_vec()));
        assert_eq!(hear(&mut good, 1), [HostMsg::Output(b"fine".to_vec())]);
        good.write_all(&[2, 255, 255, 255, 255]).unwrap();
        assert_eq!(turn(&mut host), [ClientMsg::Detach], "the attached one is gone too");
        let mut next = connect();
        say(&mut next, &ATTACH);
        assert_eq!(turn(&mut host), [ATTACH]);
    }

    #[test]
    fn peer_check_runs_on_accept() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("s");
        let listener = UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();
        // SAFETY: plain syscall.
        let me = unsafe { libc::geteuid() };
        let mut stranger = UnixStream::connect(&sock).unwrap();
        say(&mut stranger, &ClientMsg::Stop);
        assert!(accept(&listener, me + 1).unwrap().is_none());
        assert!(hear(&mut stranger, 1).is_empty(), "closed, and its frame was never read");
        let _friend = UnixStream::connect(&sock).unwrap();
        assert!(accept(&listener, me).unwrap().is_some());
        assert!(accept(&listener, me).unwrap().is_none());
    }

    #[test]
    fn a_client_that_does_not_read_gets_a_new_screen() {
        let dir = tempfile::tempdir().unwrap();
        let (mut host, connect) = host(dir.path());
        let mut slow = connect();
        say(&mut slow, &ATTACH);
        turn(&mut host);
        for _ in 0..200 {
            host.send(&HostMsg::Output(vec![b'x'; 64 * 1024]));
        }
        assert!(host.clients[0].out.remaining() <= MAX_PENDING_OUTPUT + 65 * 1024);
        assert!(!host.needs_screen(), "not before it took what is queued");
        let reader = std::thread::spawn(move || {
            let msgs = hear(&mut slow, usize::MAX);
            (msgs.len(), msgs.last().cloned())
        });
        let end = Instant::now() + Duration::from_secs(10);
        while !host.needs_screen() {
            assert!(Instant::now() < end);
            host.poll(&mut [], false, 20).unwrap();
        }
        host.send(&HostMsg::Screen(b"now".to_vec()));
        assert!(!host.needs_screen());
        drop(host);
        let (count, last) = reader.join().unwrap();
        assert!(count < 200, "{count}");
        assert_eq!(last, Some(HostMsg::Screen(b"now".to_vec())));
    }

    #[test]
    fn the_directory_is_private() {
        let tmp = tempfile::tempdir().unwrap();
        let (runtime, data) = (tmp.path().join("run"), tmp.path().join("data"));
        fs::create_dir(&runtime).unwrap();
        let in_runtime = dir_in(Some(runtime.clone().into()), &data).unwrap();
        assert_eq!(in_runtime, runtime.join("frag"));
        assert_eq!(fs::metadata(&in_runtime).unwrap().mode() & 0o777, 0o700);
        fs::set_permissions(&in_runtime, fs::Permissions::from_mode(0o755)).unwrap();
        dir_in(Some(runtime.clone().into()), &data).unwrap();
        assert_eq!(fs::metadata(&in_runtime).unwrap().mode() & 0o777, 0o700);
        for unusable in [None, Some("".into()), Some("run".into()), Some(tmp.path().join("missing").into())] {
            assert_eq!(dir_in(unusable, &data).unwrap(), data.join("run"));
        }
        assert_eq!(fs::metadata(data.join("run")).unwrap().mode() & 0o777, 0o700);
        fs::remove_dir(&in_runtime).unwrap();
        std::os::unix::fs::symlink(&data, &in_runtime).unwrap();
        assert!(dir_in(Some(runtime.into()), &data).is_err(), "a symlink can lead anywhere");
    }

    #[test]
    fn upgrade_waits_for_hosts() {
        let tmp = tempfile::tempdir().unwrap();
        let (data, dir) = (tmp.path(), tmp.path().join("run"));
        fs::create_dir(&dir).unwrap();
        let db = data.join("frag.db");
        assert_eq!(schema(&db).unwrap(), 0, "no database yet");
        let set = |v: i64| rusqlite::Connection::open(&db).unwrap().pragma_update(None, "user_version", v).unwrap();
        set(10);

        // The host came first: the upgrade names it.
        let guard = upgrade_guard(data).unwrap();
        let second = upgrade_guard(data).unwrap();
        write_state(&dir, &HostInfo { schema: schema(&db).unwrap(), ..info("h1", "login flow") }).unwrap();
        let err = upgrade_lock(data, &dir).unwrap_err().to_string();
        assert!(err.contains("login flow"), "{err}");
        assert_eq!(list(&dir)[0].schema, 10);

        // Both hosts have to go.
        guard.unlock().unwrap();
        assert!(upgrade_lock(data, &dir).is_err());
        second.unlock().unwrap();
        let upgrade = upgrade_lock(data, &dir).unwrap();

        // The upgrade came first: a host that starts now waits and gets the new schema.
        let host = {
            let (data, db) = (data.to_path_buf(), db.clone());
            std::thread::spawn(move || {
                let _guard = upgrade_guard(&data).unwrap();
                schema(&db).unwrap()
            })
        };
        std::thread::sleep(Duration::from_millis(100));
        assert!(!host.is_finished());
        set(11);
        upgrade.unlock().unwrap();
        assert_eq!(host.join().unwrap(), 11);
    }

    #[test]
    fn a_host_that_is_starting_blocks_an_upgrade_without_a_title() {
        let tmp = tempfile::tempdir().unwrap();
        let _guard = upgrade_guard(tmp.path()).unwrap();
        let err = upgrade_lock(tmp.path(), &tmp.path().join("run")).unwrap_err().to_string();
        assert!(err.contains("try again"), "{err}");
    }
}
