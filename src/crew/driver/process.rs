//! Bounded JSON lines over nonblocking pipes. One role owns one process group.

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::collections::BTreeSet;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
#[cfg(target_os = "linux")]
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

const MAX_LINE: usize = 4 << 20;
/// A message to the agent, with ten images of 5 MB in base64.
pub(crate) const MAX_SENT: usize = 72 << 20;

#[derive(Debug)]
pub(crate) struct FrameTooLarge;

impl std::fmt::Display for FrameTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "message not delivered: with its images it is over {} MB. Send a smaller one", MAX_SENT >> 20)
    }
}

impl std::error::Error for FrameTooLarge {}
const MAX_STDERR: usize = 16 << 10;
/// Output read at once. A program that never stops writing must not hold up its role.
const MAX_DRAIN: usize = 1 << 20;
const READ: usize = 8192;
/// Output read while a frame is being sent.
const MAX_AHEAD: usize = 2 * MAX_LINE;
const PIPE_SLICE: Duration = Duration::from_millis(20);
/// How long the agent may take no input while a frame waits for it.
const WRITE_LIMIT: Duration = Duration::from_secs(2);
const CLOSE_GRACE: Duration = Duration::from_millis(250);
const PARTIAL_LIMIT: Duration = Duration::from_secs(10);

/// Separate from the runner's exclusive lock. Each watcher holds a shared lock until its
/// group has been signalled, including when a new host starts immediately after a crash.
fn group_lock(paths: &crate::config::Paths, session: &str, create: bool) -> io::Result<std::fs::File> {
    let path = paths.active_sessions_dir().join(format!("{session}.roles"));
    std::fs::File::options().read(true).write(true).create(create).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(path)
}

pub(crate) fn wait_for_groups(paths: &crate::config::Paths, session: &str) -> Result<()> {
    let lock = match group_lock(paths, session, false) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    let end = Instant::now() + WRITE_LIMIT;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < end => std::thread::sleep(PIPE_SLICE),
            Err(error) => anyhow::bail!("earlier processes of this session have not stopped: {error}"),
        }
    }
}

/// A pidfd follows the host process even when the thread that launched the role goes away.
/// Arm the watcher inside the new group before exec. It can only signal its own group,
/// never a saved PID that could have been reused. The role pidfd also covers failed exec.
#[cfg(target_os = "linux")]
pub(super) fn supervise(command: &mut Command, paths: &crate::config::Paths, session: &str) -> Result<()> {
    let lock = group_lock(paths, session, true)?;
    lock.lock_shared()?;
    // SAFETY: pidfd_open returns a new descriptor on success. The pre-exec hook and watcher
    // use only raw system calls, never locks, allocation or the Rust exit path.
    unsafe {
        let fd = libc::syscall(libc::SYS_pidfd_open, libc::getpid(), 0) as i32;
        if fd < 0 { return Err(io::Error::last_os_error().into()); }
        let host = OwnedFd::from_raw_fd(fd);
        // Query the limit before fork. Older kernels have pidfds but no close_range.
        let limit = i32::try_from(libc::sysconf(libc::_SC_OPEN_MAX)).ok().filter(|n| *n > 0).unwrap_or(1 << 20);
        command.pre_exec(move || {
            if libc::getpgrp() != libc::getpid() || host.as_raw_fd() < 3 || lock.as_raw_fd() < 3 {
                return Err(io::Error::from_raw_os_error(libc::EINVAL));
            }
            let role = libc::syscall(libc::SYS_pidfd_open, libc::getpid(), 0) as i32;
            if role < 0 { return Err(io::Error::last_os_error()); }
            // fork without invoking atfork handlers in the already forked process.
            let watcher = libc::syscall(libc::SYS_clone, libc::SIGCHLD, 0usize, 0usize, 0usize, 0usize);
            if watcher < 0 { return Err(io::Error::last_os_error()); }
            if watcher > 0 { libc::close(role); return Ok(()); }

            // Do not keep any protocol pipes, database handles or unrelated locks alive.
            if libc::dup2(host.as_raw_fd(), 0) == 0 && libc::dup2(role, 1) == 1 && libc::dup2(lock.as_raw_fd(), 2) == 2 {
                if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 0) < 0 {
                    for fd in 3..limit { libc::close(fd); }
                }
                let mut watch = [0, 1].map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
                while libc::poll(watch.as_mut_ptr(), 2, -1) < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {}
            }
            libc::kill(0, libc::SIGKILL);
            libc::_exit(1);
        });
    }
    Ok(())
}

/// Known limit: elsewhere a role goes on when its host is killed, until it reads the end of its input.
#[cfg(not(target_os = "linux"))]
pub(super) fn supervise(_: &mut Command, _: &crate::config::Paths, _: &str) -> Result<()> { Ok(()) }

pub(super) enum Item {
    Json(Value),
    Fault(String),
    Exited { code: Option<i32>, error: Option<String> },
}

pub(super) struct JsonChild {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
    line: Vec<u8>,
    checked: usize,
    partial_since: Option<Instant>,
    errors: Vec<u8>,
    deadline: Option<Instant>,
    deadline_drained: bool,
    closing: Option<Instant>,
    fault: Option<String>,
    /// The agent's commands run in process groups of their own, which its end leaves running.
    pub shells: bool,
}

impl JsonChild {
    pub fn spawn(command: &mut Command) -> Result<Self> {
        crate::launch::role_env(command);
        let mut child = command.process_group(0)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()
            .with_context(|| format!("starting {:?}", command.get_program()))?;
        let process = Self {
            stdin: child.stdin.take(), stdout: child.stdout.take(), stderr: child.stderr.take(),
            child: Some(child), line: Vec::new(), checked: 0, partial_since: None, errors: Vec::new(),
            deadline: None, deadline_drained: false, closing: None, fault: None, shells: false,
        };
        for fd in [pipe_fd(&process.stdin), pipe_fd(&process.stdout), pipe_fd(&process.stderr)] {
            // SAFETY: fd is an owned local pipe endpoint.
            if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
                return Err(io::Error::last_os_error().into());
            }
        }
        Ok(process)
    }

    pub fn set_deadline(&mut self, end: Option<Instant>) {
        self.deadline = end;
        self.deadline_drained = false;
    }

    pub fn fail(&mut self, error: String) {
        self.fault.get_or_insert(error);
        self.end_shells(Duration::ZERO);
        self.signal(libc::SIGKILL);
        self.stdout = None;
        self.line.clear();
        self.checked = 0;
        self.partial_since = None;
        self.stdin = None;
        self.deadline = None;
        self.deadline_drained = false;
        self.closing = Some(Instant::now());
    }

    /// Has to come before the end of the agent: only its living process tells which ones are its own.
    fn end_shells(&self, grace: Duration) {
        let Some(child) = self.child.as_ref().filter(|_| self.shells) else { return };
        let end = |groups: &BTreeSet<i32>, signal| for group in groups {
            // SAFETY: a negative PID targets a process group.
            unsafe { libc::kill(-group, signal); }
        };
        let below = || BTreeSet::from_iter(crate::host::groups_below(child.id() as i32));
        let until = Instant::now() + grace;
        let mut asked = BTreeSet::new();
        while Instant::now() < until {
            let groups = below();
            end(&groups.difference(&asked).copied().collect(), libc::SIGTERM);
            // One that lost its first process is no longer below the agent, but may still be cleaning up.
            // SAFETY: signal 0 only asks whether the group is there.
            asked.retain(|group| unsafe { libc::kill(-group, 0) } == 0);
            asked.extend(groups);
            if asked.is_empty() { break; }
            std::thread::sleep(PIPE_SLICE);
        }
        // One that was asked may have lost its first process, and with it the way to the agent.
        asked.extend(below());
        end(&asked, libc::SIGKILL);
    }

    pub fn signal(&self, signal: libc::c_int) {
        if let Some(child) = &self.child {
            // SAFETY: the PID is reserved until wait. A negative PID targets its process group.
            unsafe { libc::kill(-(child.id() as libc::pid_t), signal); }
        }
    }

    pub fn send(&mut self, value: &Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(value)?;
        ensure!(bytes.len() < MAX_SENT, FrameTooLarge);
        bytes.push(b'\n');
        let result = self.write(&bytes);
        if let Err(error) = &result { self.fail(format!("{error:#}")); }
        result
    }

    /// Reads the agent's output meanwhile: it may not take input before it got rid of its own.
    fn write(&mut self, mut pending: &[u8]) -> Result<()> {
        let mut end = Instant::now() + WRITE_LIMIT;
        while !pending.is_empty() {
            ensure!(Instant::now() < end, "agent input timed out");
            match self.stdin.as_mut().context("agent input is closed")?.write(pending) {
                Ok(0) => anyhow::bail!("agent input closed during write"),
                Ok(n) => {
                    pending = &pending[n..];
                    end = Instant::now() + WRITE_LIMIT;
                }
                Err(error) if retry(&error) => {
                    let stdout = if self.line.len() < MAX_AHEAD { pipe_fd(&self.stdout) } else { -1 };
                    let mut pipes = [
                        libc::pollfd { fd: pipe_fd(&self.stdin), events: libc::POLLOUT, revents: 0 },
                        libc::pollfd { fd: stdout, events: libc::POLLIN, revents: 0 },
                        libc::pollfd { fd: pipe_fd(&self.stderr), events: libc::POLLIN, revents: 0 },
                    ];
                    wait_pipe(&mut pipes, end);
                    if pipes[1].revents != 0 { self.read_stdout()?; }
                    if pipes[2].revents != 0 { self.drain_stderr(); }
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    /// One read into `line`. False when there is nothing to read now.
    fn read_stdout(&mut self) -> io::Result<bool> {
        let mut bytes = [0; READ];
        let Some(stdout) = self.stdout.as_mut() else { return Ok(false) };
        match stdout.read(&mut bytes) {
            Ok(0) => { self.stdout = None; Ok(false) }
            Ok(n) => { self.line.extend_from_slice(&bytes[..n]); Ok(true) }
            Err(error) if retry(&error) => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn drain_stderr(&mut self) {
        let mut bytes = [0; READ];
        let mut left = MAX_DRAIN;
        while left > 0 {
            match self.stderr.as_mut().map(|pipe| pipe.read(&mut bytes)) {
                Some(Ok(n)) if n != 0 => {
                    left = left.saturating_sub(n);
                    let excess = (self.errors.len() + n).saturating_sub(MAX_STDERR);
                    self.errors.drain(..excess);
                    self.errors.extend_from_slice(&bytes[..n]);
                }
                Some(Err(error)) if retry(&error) => break,
                _ => { self.stderr = None; break; }
            }
        }
    }

    fn frame(&mut self) -> Option<Item> {
        let blank = self.line.iter().take_while(|b| b.is_ascii_whitespace()).count();
        self.line.drain(..blank);
        self.checked = self.checked.saturating_sub(blank);
        if let Some(at) = self.line[self.checked..].iter().position(|&b| b == b'\n').map(|at| self.checked + at)
            && at < MAX_LINE
        {
            let frame = serde_json::from_slice::<Value>(&self.line[..at]);
            self.line.drain(..=at);
            self.checked = 0;
            self.partial_since = None;
            return Some(match frame {
                Ok(value) if value.is_object() => Item::Json(value),
                _ => Item::Fault("invalid agent protocol frame".into()),
            });
        }
        if self.line.len() >= MAX_LINE {
            self.fail(format!("agent frame exceeds {MAX_LINE} bytes"));
        }
        if self.line.is_empty() { self.partial_since = None; } else { self.partial_since.get_or_insert_with(Instant::now); }
        self.checked = self.line.len();
        self.fault.take().map(Item::Fault)
    }

    pub fn poll(&mut self) -> Option<Item> {
        if let Some(error) = self.fault.take() { return Some(Item::Fault(error)); }
        let pid = self.child.as_ref()?.id() as libc::pid_t;
        self.drain_stderr();
        if let Some(item) = self.frame() { return Some(item); }
        let exited = crate::query_child::exited(pid).unwrap_or(false);
        if exited && self.closing.is_none() {
            self.signal(libc::SIGKILL);
            self.closing = Some(Instant::now() + CLOSE_GRACE);
        }
        let expired = self.deadline.is_some_and(|end| Instant::now() >= end);
        let closing_due = self.closing.is_some_and(|end| Instant::now() >= end);
        if !self.deadline_drained && !closing_due {
            if expired { self.deadline_drained = true; }
            // Blank lines are no items, so their end may never come. The limits below hold also then.
            for _ in 0..MAX_DRAIN / READ {
                match self.read_stdout() {
                    Ok(true) => if let Some(item) = self.frame() { return Some(item); },
                    Ok(false) => break,
                    Err(error) => {
                        self.fail(format!("reading agent output: {error}"));
                        return self.fault.take().map(Item::Fault);
                    }
                }
            }
        }
        // Checked after reading: what came in time counts, however late frag looks.
        let late = if self.deadline.is_some_and(|end| Instant::now() >= end) {
            Some("agent operation timed out")
        } else if self.stdout.is_some() && self.partial_since.is_some_and(|start| start.elapsed() >= PARTIAL_LIMIT) {
            Some("incomplete agent protocol frame timed out")
        } else { None };
        if let Some(late) = late {
            self.fail(late.into());
            return self.fault.take().map(Item::Fault);
        }
        if self.stdout.is_none() {
            self.closing.get_or_insert_with(|| Instant::now() + CLOSE_GRACE);
            if !self.line.is_empty() {
                self.line.clear();
                self.checked = 0;
                return Some(Item::Fault("partial agent protocol frame".into()));
            }
        }
        if (exited && self.stdout.is_none()) || self.closing.is_some_and(|end| Instant::now() >= end) {
            let status = self.reap();
            self.drain_stderr();
            let stderr = String::from_utf8_lossy(&self.errors);
            return Some(Item::Exited {
                code: status.as_ref().ok().and_then(|status| status.code()),
                error: if stderr.trim().is_empty() {
                    match status {
                        Ok(status) => status.signal().map(|signal| format!("agent terminated by signal {signal}")),
                        Err(error) => Some(error.to_string()),
                    }
                } else { Some(stderr.trim().into()) },
            });
        }
        None
    }

    pub fn read_until(&mut self, end: Instant) -> Option<Item> {
        while Instant::now() < end {
            if let Some(item) = self.poll() { return Some(item); }
            if self.child.is_none() { break; }
            let mut pipes = [
                libc::pollfd { fd: pipe_fd(&self.stdout), events: libc::POLLIN, revents: 0 },
                libc::pollfd { fd: pipe_fd(&self.stderr), events: libc::POLLIN, revents: 0 },
            ];
            wait_pipe(&mut pipes, end);
        }
        None
    }

    fn reap(&mut self) -> io::Result<std::process::ExitStatus> {
        self.end_shells(Duration::ZERO);
        self.signal(libc::SIGKILL);
        self.child.take().ok_or(ErrorKind::NotFound)?.wait()
    }

    pub fn shutdown(&mut self) -> Result<()> {
        self.end_shells(CLOSE_GRACE);
        self.stdin = None;
        let end = Instant::now() + CLOSE_GRACE;
        while let Some(child) = &self.child {
            if crate::query_child::exited(child.id() as libc::pid_t)? || Instant::now() >= end {
                self.reap()?;
                break;
            }
            std::thread::sleep(PIPE_SLICE);
        }
        Ok(())
    }
}

impl Drop for JsonChild {
    fn drop(&mut self) {
        if self.child.is_some() { let _ = self.reap(); }
    }
}

fn wait_pipe(pipes: &mut [libc::pollfd], end: Instant) {
    let timeout = end.saturating_duration_since(Instant::now()).min(PIPE_SLICE);
    // SAFETY: descriptors belong to the child pipes, or are -1. poll only writes revents.
    unsafe { libc::poll(pipes.as_mut_ptr(), pipes.len() as libc::nfds_t, timeout.as_millis() as i32); }
}

fn pipe_fd(pipe: &Option<impl AsRawFd>) -> libc::c_int { pipe.as_ref().map_or(-1, AsRawFd::as_raw_fd) }

fn retry(error: &io::Error) -> bool { matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) }
