// Phase 5 task 10 removes this: nothing starts a hosted agent any more
#![allow(dead_code)]

//! Background agents: every agent the TUI launches runs in a PTY hosted by its launch thread,
//! with a virtual terminal (`vt100`) that mirrors its screen. The TUI attaches to one agent at
//! a time (its output goes to the real terminal, the keyboard goes to it) and detaches with the
//! detach key; a detached agent keeps running and its screen is painted again on reattach.
//!
//! Who writes to stdout: a host writes agent output only while its link is `attached`, under
//! the link's lock. `attached` is set and cleared by `attach` on the TUI thread, under the same
//! lock, and the TUI draws only outside `attach`. So the TUI and an agent never interleave.

use crate::detach::{DetachKey, DetachScanner};
use crate::model::AgentKind;
use crate::pty::{self, AltScreenFilter, MasterRead, SavedTermios, SigwinchGuard, StdoutFd, WriteQueue};
use anyhow::{Context, Result};
use std::io::Write;
use std::num::NonZeroU16;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::process::{Child, Command, ExitStatus};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How often the launch thread refreshes the index of a running agent.
const POLL_EVERY: Duration = Duration::from_secs(5);
/// Output right after a detach (a repaint after the focus change) does not count as work.
const DETACH_GRACE: Duration = Duration::from_millis(1500);
/// A detached agent quiet this long after working gets `[bg !]`.
const QUIET_AFTER_WORK: Duration = Duration::from_secs(5);
/// A partial escape sequence that could still become the detach key is released after this.
const ESC_WAIT: Duration = Duration::from_millis(20);
/// On detach: pop every kitty keyboard flag the agent pushed, reset the base flags, normal
/// cursor keys and keypad, default cursor shape.
const DETACH_RESET: &[u8] = b"\x1b[<99u\x1b[=0;1u\x1b[?1l\x1b>\x1b[0 q";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// The launch thread prepares the launch; no agent process yet.
    Starting,
    Running,
    /// The agent process ended (or never started); the launch thread may still sync.
    Exited,
}

#[derive(Debug, PartialEq, Eq)]
pub enum AttachEnd {
    Detached,
    Exited,
}

/// Terminal state `vt100` does not keep: the kitty keyboard flags and focus reporting, plus
/// whether the agent rang the bell and the answers to its terminal queries.
#[derive(Default)]
struct Tracker {
    /// Flags set with `CSI = n ; m u` while no push is active.
    kitty_base: u16,
    /// `CSI > n u` pushes, the last one is active.
    kitty_stack: Vec<u16>,
    focus: bool,
    bell: bool,
    /// A desktop notification (OSC 9, 777 `notify`, 99): agents send these, not a bell, when a
    /// turn ends or they need input while their terminal looks unfocused.
    notify: bool,
    /// What a terminal answers to the queries in the output; sent only while detached (an
    /// attached agent gets the real terminal's answers).
    replies: Vec<u8>,
}

impl Tracker {
    fn kitty_flags(&self) -> u16 {
        self.kitty_stack.last().copied().unwrap_or(self.kitty_base)
    }

    /// Escape sequences that put the outer terminal into the modes the agent set.
    fn restore(&self) -> Vec<u8> {
        let mut v = Vec::new();
        if self.kitty_base != 0 {
            v.extend_from_slice(format!("\x1b[={};1u", self.kitty_base).as_bytes());
        }
        for f in &self.kitty_stack {
            v.extend_from_slice(format!("\x1b[>{f}u").as_bytes());
        }
        if self.focus {
            v.extend_from_slice(b"\x1b[?1004h");
        }
        v
    }
}

impl vt100::Callbacks for Tracker {
    fn audible_bell(&mut self, _: &mut vt100::Screen) {
        self.bell = true;
    }

    fn unhandled_osc(&mut self, _: &mut vt100::Screen, params: &[&[u8]]) {
        match params {
            // OSC 9 ; 4 is a progress bar (ConEmu, Ghostty), not a notification.
            [b"9", b"4", ..] => {}
            [b"9", ..] | [b"99", ..] | [b"777", b"notify", ..] => self.notify = true,
            _ => {}
        }
    }

    fn unhandled_csi(&mut self, screen: &mut vt100::Screen, i1: Option<u8>, _i2: Option<u8>, params: &[&[u16]], c: char) {
        let param = |i: usize| params.get(i).and_then(|p| p.first().copied());
        match (i1, c) {
            // Primary device attributes: a VT220-class terminal with ANSI color.
            (None, 'c') if param(0).unwrap_or(0) == 0 => self.replies.extend_from_slice(b"\x1b[?62;22c"),
            (None, 'n') if param(0) == Some(5) => self.replies.extend_from_slice(b"\x1b[0n"),
            (None, 'n') if param(0) == Some(6) => {
                let (row, col) = screen.cursor_position();
                self.replies.extend_from_slice(format!("\x1b[{};{}R", row + 1, col + 1).as_bytes());
            }
            (Some(b'?'), 'u') => self.replies.extend_from_slice(format!("\x1b[?{}u", self.kitty_flags()).as_bytes()),
            (Some(b'>'), 'u') => {
                if self.kitty_stack.len() >= 64 {
                    self.kitty_stack.remove(0);
                }
                self.kitty_stack.push(param(0).unwrap_or(0));
            }
            (Some(b'<'), 'u') => {
                let n = usize::from(param(0).unwrap_or(1).max(1));
                let keep = self.kitty_stack.len().saturating_sub(n);
                if keep == 0 {
                    // Emptying the stack resets all flags.
                    self.kitty_base = 0;
                }
                self.kitty_stack.truncate(keep);
            }
            (Some(b'='), 'u') => {
                let flags = param(0).unwrap_or(0);
                let cur = self.kitty_stack.last_mut().unwrap_or(&mut self.kitty_base);
                match param(1).unwrap_or(1) {
                    2 => *cur |= flags,
                    3 => *cur &= !flags,
                    _ => *cur = flags,
                }
            }
            (Some(b'?'), 'h' | 'l') if params.iter().any(|p| *p == [1004]) => self.focus = c == 'h',
            _ => {}
        }
    }
}

struct Inner {
    state: State,
    sid: Option<String>,
    agent: Option<AgentKind>,
    title: String,
    /// The agent's pid, which is also its process group (it leads its own session).
    pid: Option<i32>,
    master: Option<Arc<OwnedFd>>,
    parser: vt100::Parser<Tracker>,
    /// Filters agent output on its way to the real terminal while attached.
    filter: AltScreenFilter,
    attached: bool,
    /// The agent asked for attention while detached: a bell, a desktop notification, or it
    /// went quiet after working (a turn ended).
    attention: bool,
    /// When the agent was last detached, and when it last wrote after that (past a short
    /// grace period that ignores the repaint a focus change can cause).
    detached_at: Option<Instant>,
    busy_since_detach: Option<Instant>,
    /// The strongest signal `stop`/`kill` asked for: an agent that has not started yet is not
    /// started, one that started meanwhile gets it at once.
    stop_signal: Option<libc::c_int>,
}

/// One TUI-launched agent, shared between the TUI thread and its launch thread.
pub struct Link {
    inner: Mutex<Inner>,
}

fn size_of(ws: &libc::winsize) -> (NonZeroU16, NonZeroU16) {
    (NonZeroU16::new(ws.ws_row).unwrap_or(vt100::Parser::DEFAULT_ROWS), NonZeroU16::new(ws.ws_col).unwrap_or(vt100::Parser::DEFAULT_COLS))
}

impl Default for Link {
    fn default() -> Self {
        Self::new()
    }
}

impl Link {
    pub fn new() -> Self {
        let (rows, cols) = size_of(&pty::query_winsize());
        Link {
            inner: Mutex::new(Inner {
                state: State::Starting,
                sid: None,
                agent: None,
                title: String::new(),
                pid: None,
                master: None,
                parser: vt100::Parser::new_with_callbacks(rows, cols, 0, Tracker::default()),
                filter: AltScreenFilter::new(),
                attached: false,
                attention: false,
                detached_at: None,
                busy_since_detach: None,
                stop_signal: None,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The frag session this agent belongs to, once known (a new session gets its id on the
    /// launch thread).
    pub fn set_sid(&self, sid: &str) {
        self.lock().sid = Some(sid.to_string());
    }

    pub fn set_session(&self, sid: &str, agent: AgentKind, title: &str) {
        let mut g = self.lock();
        g.sid = Some(sid.to_string());
        g.agent = Some(agent);
        g.title = title.to_string();
    }

    /// The agent, when known before the launch thread names it (the busy line uses it).
    pub fn set_agent(&self, agent: AgentKind) {
        self.lock().agent = Some(agent);
    }

    pub fn set_title(&self, title: &str) {
        let mut g = self.lock();
        if g.title != title {
            g.title = title.to_string();
        }
    }

    pub fn agent(&self) -> Option<AgentKind> {
        self.lock().agent
    }

    pub fn title(&self) -> String {
        self.lock().title.clone()
    }

    pub fn state(&self) -> State {
        self.lock().state
    }

    pub fn attention(&self) -> bool {
        self.lock().attention
    }

    pub fn is_sid(&self, sid: &str) -> bool {
        self.lock().sid.as_deref() == Some(sid)
    }

    pub fn sid(&self) -> Option<String> {
        self.lock().sid.clone()
    }

    /// Marks the agent as ended. The launch thread calls it when it returns, so a launch that
    /// failed before its agent started still releases a waiting `attach`.
    pub fn finish(&self) {
        let mut g = self.lock();
        g.state = State::Exited;
        g.pid = None;
        g.master = None;
    }

    #[cfg(test)]
    pub fn set_state_for_test(&self, state: State) {
        self.lock().state = state;
    }

    #[cfg(test)]
    pub fn set_attention_for_test(&self, on: bool) {
        self.lock().attention = on;
    }

    /// Feeds agent output to the virtual screen and, while attached, to `out` (filtered).
    fn feed(&self, chunk: &[u8], scratch: &mut Vec<u8>, out: &mut dyn Write) {
        let mut g = self.lock();
        g.parser.process(chunk);
        let bell = std::mem::take(&mut g.parser.callbacks_mut().bell);
        let notify = std::mem::take(&mut g.parser.callbacks_mut().notify);
        let replies = std::mem::take(&mut g.parser.callbacks_mut().replies);
        if !g.attached
            && !replies.is_empty()
            && let Some(m) = &g.master
        {
            write_nonblocking(m.as_raw_fd(), &replies);
        }
        if g.attached {
            scratch.clear();
            g.filter.feed(chunk, scratch);
            if !scratch.is_empty() {
                // A terminal that cannot be written is gone; the TUI notices and quits.
                let _ = pty::write_all_retry(out, scratch);
                let _ = out.flush();
            }
        } else {
            if bell || notify {
                g.attention = true;
            }
            if g.detached_at.is_some_and(|t| t.elapsed() >= DETACH_GRACE) {
                g.busy_since_detach = Some(Instant::now());
            }
        }
    }

    /// A detached agent that wrote output and then stayed quiet has likely finished its turn.
    fn check_quiet(&self) {
        let mut g = self.lock();
        if !g.attached && g.busy_since_detach.is_some_and(|t| t.elapsed() >= QUIET_AFTER_WORK) {
            g.busy_since_detach = None;
            g.attention = true;
        }
    }

    /// The bytes that paint the virtual screen on a real terminal and restore the agent's
    /// terminal modes. Alternate-screen switches are filtered out: frag stays in its own.
    fn paint(g: &mut Inner) -> Vec<u8> {
        let mut raw = b"\x1b[r\x1b[0m\x1b[H\x1b[2J".to_vec();
        raw.extend_from_slice(g.parser.screen().state_formatted().as_bytes());
        let mut out = Vec::with_capacity(raw.len() + 32);
        let mut f = AltScreenFilter::new();
        f.feed(&raw, &mut out);
        f.flush(&mut out);
        out.extend(g.parser.callbacks().restore());
        out
    }

    fn resize(&self, ws: &libc::winsize) {
        let mut g = self.lock();
        let (rows, cols) = size_of(ws);
        g.parser.set_size(rows, cols);
        if g.state == State::Running
            && let Some(m) = &g.master
        {
            pty::set_winsize(m.as_raw_fd(), ws);
        }
    }

    fn signal(&self, sig: libc::c_int) {
        let mut g = self.lock();
        if g.stop_signal != Some(libc::SIGKILL) {
            g.stop_signal = Some(sig);
        }
        if g.state == State::Running
            && let Some(pid) = g.pid
        {
            // SAFETY: plain syscall; `pid` leads the agent's process group and is not reaped
            // yet (the host clears it under this lock when it reaps the child).
            unsafe {
                libc::kill(-pid, sig);
            }
        }
    }
}

/// Best-effort write of a few bytes to the non-blocking master (answers to terminal queries).
fn write_nonblocking(fd: RawFd, mut buf: &[u8]) {
    while !buf.is_empty() {
        // SAFETY: `buf` is valid for `buf.len()` bytes.
        let n = unsafe { libc::write(fd, buf.as_ptr() as *const libc::c_void, buf.len()) };
        if n > 0 {
            buf = &buf[n as usize..];
        } else if n < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
            continue;
        } else {
            break;
        }
    }
}

/// Sets every agent's PTY and virtual screen to the terminal's new size.
pub fn resize_all(links: &[Arc<Link>], rows: u16, cols: u16) {
    let mut ws = pty::query_winsize();
    if (ws.ws_row, ws.ws_col) != (rows, cols) {
        (ws.ws_row, ws.ws_col, ws.ws_xpixel, ws.ws_ypixel) = (rows, cols, 0, 0);
    }
    for l in links {
        l.resize(&ws);
    }
}

/// Asks the agent to end: `SIGTERM` to its process group. The caller escalates with `kill`.
pub fn stop(link: &Link) {
    link.signal(libc::SIGTERM);
}

/// The signal a stop was requested with, if any (`SIGTERM`, or `SIGKILL` after escalation).
#[cfg(test)]
pub fn stop_requested(link: &Link) -> Option<i32> {
    link.lock().stop_signal
}

/// `SIGKILL` to the agent's process group.
pub fn kill(link: &Link) {
    link.signal(libc::SIGKILL);
}

/// Marks the link as ended when dropped: the launch thread holds one so an error or a panic
/// before (or instead of) `run_hosted` never leaves `attach` waiting.
pub struct FinishOnDrop(pub Arc<Link>);

impl Drop for FinishOnDrop {
    fn drop(&mut self) {
        self.0.finish();
    }
}

/// Runs `cmd` in a fresh PTY on the launch thread. The output goes to the link's virtual
/// screen, and to the terminal while the TUI is attached; `on_poll` runs every 5 s. Returns
/// when the agent exits. Never reads stdin: `attach` does.
pub fn run_hosted(cmd: &mut Command, link: &Link, termios: Option<SavedTermios>, on_poll: &mut dyn FnMut()) -> Result<ExitStatus> {
    host(cmd, link, termios, &mut StdoutFd, on_poll)
}

fn host(cmd: &mut Command, link: &Link, termios: Option<SavedTermios>, out: &mut dyn Write, on_poll: &mut dyn FnMut()) -> Result<ExitStatus> {
    let res = host_inner(cmd, link, termios, out, on_poll);
    link.finish();
    res
}

fn host_inner(cmd: &mut Command, link: &Link, termios: Option<SavedTermios>, out: &mut dyn Write, on_poll: &mut dyn FnMut()) -> Result<ExitStatus> {
    let (master, slave) = pty::open_pty(termios.as_ref())?;
    pty::attach_slave(cmd, slave.as_raw_fd());
    if link.lock().stop_signal.is_some() {
        anyhow::bail!("stopped before the agent started");
    }
    let mut child = pty::spawn(cmd).context("spawning command in PTY")?;
    // Close the slave in this process so the master sees EOF/EIO when the agent exits.
    drop(slave);
    let master = Arc::new(master);
    let pid = child.id() as i32;
    {
        let mut g = link.lock();
        let ws = pty::query_winsize();
        let (rows, cols) = size_of(&ws);
        g.parser.set_size(rows, cols);
        pty::set_winsize(master.as_raw_fd(), &ws);
        g.pid = Some(pid);
        g.master = Some(master.clone());
        g.state = State::Running;
        // A stop that came while the agent was being spawned applies now.
        if let Some(sig) = g.stop_signal {
            // SAFETY: plain syscall on the agent's process group, not reaped yet.
            unsafe {
                libc::kill(-pid, sig);
            }
        }
    }
    let res = pump(&mut child, master.as_raw_fd(), link, out, on_poll);
    if res.is_err() {
        let mut g = link.lock();
        if g.pid.is_some() {
            // SAFETY: plain syscall; the group leader is not reaped yet.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
            let _ = child.wait();
            g.pid = None;
        }
    }
    res
}

/// Reaps the child under the link lock, so `stop` never signals a reused pid.
fn try_reap(child: &mut Child, link: &Link) -> Result<Option<ExitStatus>> {
    let mut g = link.lock();
    let st = child.try_wait().context("waiting for the agent")?;
    if st.is_some() {
        g.pid = None;
    }
    Ok(st)
}

fn pump(child: &mut Child, master_fd: RawFd, link: &Link, out: &mut dyn Write, on_poll: &mut dyn FnMut()) -> Result<ExitStatus> {
    let mut buf = [0u8; 16 * 1024];
    let mut scratch = Vec::with_capacity(buf.len());
    let mut master_closed = false;
    let mut last_poll = Instant::now();
    loop {
        if let Some(st) = try_reap(child, link)? {
            drain(master_fd, &mut buf, link, &mut scratch, out);
            return Ok(st);
        }
        if master_closed {
            // All slave descriptors are closed but the agent has not exited yet.
            std::thread::sleep(Duration::from_millis(50));
        } else {
            let mut fds = [libc::pollfd { fd: master_fd, events: libc::POLLIN, revents: 0 }];
            // SAFETY: `fds` is valid for one entry.
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), 1, 250) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EINTR) {
                    return Err(err).context("poll failed in PTY host");
                }
            } else if rc > 0 {
                if fds[0].revents & libc::POLLIN != 0 {
                    match pty::read_master_once(master_fd, &mut buf) {
                        MasterRead::Data(n) => link.feed(&buf[..n], &mut scratch, out),
                        MasterRead::Closed => master_closed = true,
                        MasterRead::Again => {}
                        MasterRead::Err(e) => return Err(e).context("reading PTY master"),
                    }
                } else if fds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                    master_closed = true;
                }
            }
        }
        link.check_quiet();
        if last_poll.elapsed() >= POLL_EVERY {
            last_poll = Instant::now();
            on_poll();
        }
    }
}

fn drain(master_fd: RawFd, buf: &mut [u8], link: &Link, scratch: &mut Vec<u8>, out: &mut dyn Write) {
    while let MasterRead::Data(n) = pty::read_master_once(master_fd, buf) {
        link.feed(&buf[..n], scratch, out);
    }
}

/// Sends `SIGWINCH` to the agent's foreground process group so it repaints.
fn nudge(g: &Inner) {
    let pgrp = g.master.as_ref().map_or(-1, |m| {
        // SAFETY: `tcgetpgrp` on a valid PTY master descriptor.
        unsafe { libc::tcgetpgrp(m.as_raw_fd()) }
    });
    let target = if pgrp > 0 { Some(pgrp) } else { g.pid };
    if let Some(p) = target {
        // SAFETY: plain syscall.
        unsafe {
            libc::kill(-p, libc::SIGWINCH);
        }
    }
}

/// Ends an attach in every case: the host stops writing to the terminal, then the terminal
/// modes the agent set are reset (frag stays in its alternate screen).
struct Attached<'a> {
    link: &'a Link,
    tmux: Option<crate::launch::TmuxWindow>,
}

impl Drop for Attached<'_> {
    fn drop(&mut self) {
        let mut g = self.link.lock();
        g.attached = false;
        g.detached_at = Some(Instant::now());
        g.busy_since_detach = None;
        // Tell an agent that tracks focus it is no longer watched, so it notifies when done.
        if g.parser.callbacks().focus
            && let Some(m) = &g.master
        {
            write_nonblocking(m.as_raw_fd(), b"\x1b[O");
        }
        let mut out = StdoutFd;
        let _ = pty::write_all_retry(&mut out, DETACH_RESET);
        pty::reset_alt_screen();
    }
}

/// Puts a running agent on the terminal (TUI thread; raw mode on, the TUI not drawing) until
/// the detach key or the agent's exit. `all` is every hosted agent: a resize applies to each.
/// An agent that has not started yet is left alone (`Detached`).
pub fn attach(link: &Link, key: DetachKey, all: &[Arc<Link>]) -> Result<AttachEnd> {
    // The TUI waits for the start itself (it keeps drawing); never block here.
    match link.state() {
        State::Starting => return Ok(AttachEnd::Detached),
        State::Exited => return Ok(AttachEnd::Exited),
        State::Running => {}
    }
    let winch = SigwinchGuard::install()?;
    let ws = pty::query_winsize();
    resize_all(all, ws.ws_row, ws.ws_col);
    let (master, title) = {
        let mut g = link.lock();
        if g.state != State::Running {
            return Ok(AttachEnd::Exited);
        }
        let Some(master) = g.master.clone() else { return Ok(AttachEnd::Exited) };
        let bytes = Link::paint(&mut g);
        let mut out = StdoutFd;
        pty::write_all_retry(&mut out, &bytes).context("painting the agent's screen")?;
        g.filter = AltScreenFilter::new();
        g.attached = true;
        g.attention = false;
        g.busy_since_detach = None;
        if g.parser.callbacks().focus {
            write_nonblocking(master.as_raw_fd(), b"\x1b[I");
        }
        nudge(&g);
        (master, g.title.clone())
    };
    let mut guard = Attached { link, tmux: crate::launch::TmuxWindow::enter(&title) };
    let end = forward(link, &master, key, all, winch.read_fd(), &mut guard);
    drop(guard);
    drop(winch);
    end
}

fn forward(link: &Link, master: &OwnedFd, key: DetachKey, all: &[Arc<Link>], winch_fd: RawFd, guard: &mut Attached) -> Result<AttachEnd> {
    let master_fd = master.as_raw_fd();
    let mut scanner = DetachScanner::new(key);
    let mut to_master = WriteQueue::new();
    let mut input = [0u8; 4096];
    let mut fwd = Vec::with_capacity(input.len());
    let mut last_input = Instant::now();
    let mut last_title = Instant::now();
    loop {
        if link.state() != State::Running {
            return Ok(AttachEnd::Exited);
        }
        let poll_stdin = if to_master.remaining() < pty::MAX_PENDING_INPUT { libc::STDIN_FILENO } else { -1 };
        let master_events = if to_master.is_empty() { 0 } else { libc::POLLOUT };
        let mut fds = [
            libc::pollfd { fd: poll_stdin, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: winch_fd, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: if master_events != 0 { master_fd } else { -1 }, events: master_events, revents: 0 },
        ];
        let timeout = if scanner.has_pending() { 10 } else { 50 };
        // SAFETY: `fds` is valid for 3 entries.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EINTR) {
                return Err(err).context("poll failed while attached");
            }
            continue;
        }
        if fds[1].revents & libc::POLLIN != 0 {
            pty::drain_fd(winch_fd);
            let ws = pty::query_winsize();
            resize_all(all, ws.ws_row, ws.ws_col);
        }
        if fds[2].revents & libc::POLLOUT != 0 {
            to_master.flush_to(master_fd).context("writing PTY master")?;
        }
        if fds[0].revents & libc::POLLIN != 0 {
            // SAFETY: `input` is valid for `input.len()` bytes.
            let n = unsafe { libc::read(libc::STDIN_FILENO, input.as_mut_ptr() as *mut libc::c_void, input.len()) };
            if n > 0 {
                last_input = Instant::now();
                fwd.clear();
                let detach = scanner.feed(&input[..n as usize], &mut fwd);
                to_master.push(&fwd);
                to_master.flush_to(master_fd).context("writing PTY master")?;
                if detach {
                    return Ok(AttachEnd::Detached);
                }
            } else if n == 0 {
                // The terminal is gone; the TUI fails on its next read and quits.
                return Ok(AttachEnd::Detached);
            } else {
                let err = std::io::Error::last_os_error();
                if !matches!(err.raw_os_error(), Some(libc::EINTR | libc::EAGAIN)) {
                    return Err(err).context("reading the terminal");
                }
            }
        } else if fds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            return Ok(AttachEnd::Detached);
        }
        if scanner.has_pending() && last_input.elapsed() >= ESC_WAIT {
            fwd.clear();
            scanner.flush(&mut fwd);
            to_master.push(&fwd);
            to_master.flush_to(master_fd).context("writing PTY master")?;
        }
        if last_title.elapsed() >= Duration::from_secs(1) {
            last_title = Instant::now();
            if let Some(tw) = guard.tmux.as_mut() {
                tw.set_title(&link.title());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    fn sh(script: &str) -> Command {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script]);
        cmd
    }

    type Hosted = std::thread::JoinHandle<(Result<ExitStatus>, Vec<u8>)>;

    /// Hosts `cmd` on a thread like a launch thread; returns the link and the join handle.
    fn spawn_host(mut cmd: Command) -> (Arc<Link>, Hosted) {
        let link = Arc::new(Link::new());
        let l = link.clone();
        let h = std::thread::spawn(move || {
            let mut out = Vec::new();
            let r = host(&mut cmd, &l, None, &mut out, &mut || {});
            (r, out)
        });
        (link, h)
    }

    fn wait_running(link: &Link) {
        let t = Instant::now();
        while link.state() == State::Starting {
            assert!(t.elapsed() < Duration::from_secs(5), "agent did not start");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn screen_text(link: &Link) -> String {
        link.lock().parser.screen().contents()
    }

    #[test]
    fn host_mirrors_output_and_reports_exit() {
        let (link, h) = spawn_host(sh(r#"printf '\033[?1049hhi\033[?1049lbye\n'"#));
        let (res, out) = h.join().unwrap();
        assert!(res.unwrap().success());
        assert!(out.is_empty(), "detached output must not reach the terminal: {out:?}");
        assert_eq!(link.state(), State::Exited);
        assert!(screen_text(&link).contains("bye"), "{:?}", screen_text(&link));

        let (link, h) = spawn_host(sh("exit 7"));
        assert_eq!(h.join().unwrap().0.unwrap().code(), Some(7));
        assert_eq!(link.state(), State::Exited);
    }

    #[test]
    fn attached_output_is_filtered_to_the_terminal() {
        let link = Arc::new(Link::new());
        link.lock().attached = true;
        let mut out = Vec::new();
        let mut cmd = sh(r#"printf '\033[?1049hhi\033[?1049lbye\n'"#);
        let st = host(&mut cmd, &link, None, &mut out, &mut || {}).unwrap();
        assert!(st.success());
        let s = String::from_utf8_lossy(&out);
        assert!(!s.contains("\x1b[?1049h") && !s.contains("\x1b[?1049l"), "alt-screen toggles leaked: {s:?}");
        assert!(s.contains("\x1b[2J\x1b[H") && s.contains("hi") && s.contains("bye"), "{s:?}");
    }

    #[test]
    fn input_written_to_master_reaches_the_agent() {
        let (link, h) = spawn_host(sh(r#"IFS= read -r line; printf '\033[?1049lECHO:%s\n' "$line""#));
        wait_running(&link);
        let master = link.lock().master.clone().unwrap();
        let mut q = WriteQueue::new();
        q.push(b"ping-pty\n");
        q.flush_to(master.as_raw_fd()).unwrap();
        let (res, _) = h.join().unwrap();
        assert!(res.unwrap().success());
        assert!(screen_text(&link).contains("ECHO:ping-pty"), "{:?}", screen_text(&link));
    }

    #[test]
    fn stop_ends_the_agent_process_group() {
        let (link, h) = spawn_host(sh("sleep 30 & wait"));
        wait_running(&link);
        let t = Instant::now();
        stop(&link);
        let st = h.join().unwrap().0.unwrap();
        assert!(t.elapsed() < Duration::from_secs(3), "stop took {:?}", t.elapsed());
        assert_eq!(st.signal(), Some(libc::SIGTERM));
        assert_eq!(link.state(), State::Exited);
        // Stopping an ended agent is harmless.
        stop(&link);
        kill(&link);
    }

    #[test]
    fn stop_before_start_prevents_the_launch() {
        let link = Link::new();
        stop(&link);
        let err = host(&mut sh("exit 0"), &link, None, &mut Vec::new(), &mut || {}).unwrap_err();
        assert!(format!("{err:#}").contains("stopped before"), "{err:#}");
        assert_eq!(link.state(), State::Exited);
    }

    #[test]
    fn resize_updates_pty_and_screen() {
        let (link, h) = spawn_host(sh("sleep 30"));
        wait_running(&link);
        resize_all(std::slice::from_ref(&link), 31, 101);
        let (rows, cols) = link.lock().parser.screen().size();
        assert_eq!((rows.get(), cols.get()), (31, 101));
        let master = link.lock().master.clone().unwrap();
        let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCGWINSZ as _, &mut ws) }, 0);
        assert_eq!((ws.ws_row, ws.ws_col), (31, 101));
        kill(&link);
        assert_eq!(h.join().unwrap().0.unwrap().signal(), Some(libc::SIGKILL));
    }

    #[test]
    fn bell_while_detached_sets_attention() {
        let (link, h) = spawn_host(sh(r#"printf 'a\007b'"#));
        assert!(h.join().unwrap().0.unwrap().success());
        assert!(link.attention());
    }

    #[test]
    fn desktop_notification_while_detached_sets_attention_but_progress_does_not() {
        let link = Link::new();
        let mut scratch = Vec::new();
        let mut out = Vec::new();
        link.feed(b"\x1b]9;4;1;50\x07", &mut scratch, &mut out);
        assert!(!link.attention(), "OSC 9;4 is a progress bar");
        link.feed(b"\x1b]9;Codex: turn complete\x07", &mut scratch, &mut out);
        assert!(link.attention());
        link.lock().attention = false;
        link.feed(b"\x1b]777;notify;Claude;done\x1b\\", &mut scratch, &mut out);
        assert!(link.attention());
        link.lock().attention = false;
        link.feed(b"\x1b]99;;hello\x1b\\", &mut scratch, &mut out);
        assert!(link.attention());
    }

    #[test]
    fn quiet_after_work_while_detached_sets_attention() {
        let link = Link::new();
        let mut scratch = Vec::new();
        let mut out = Vec::new();
        // Output inside the grace period after a detach does not count as work.
        link.lock().detached_at = Some(Instant::now());
        link.feed(b"repaint", &mut scratch, &mut out);
        assert!(link.lock().busy_since_detach.is_none());
        link.lock().detached_at = Some(Instant::now() - DETACH_GRACE);
        link.feed(b"working", &mut scratch, &mut out);
        link.check_quiet();
        assert!(!link.attention(), "still working");
        link.lock().busy_since_detach = Some(Instant::now() - QUIET_AFTER_WORK);
        link.check_quiet();
        assert!(link.attention());
        assert!(link.lock().busy_since_detach.is_none());
    }

    #[test]
    fn tracks_kitty_flags_and_focus_for_reattach() {
        let link = Link::new();
        let mut scratch = Vec::new();
        link.feed(b"\x1b[>1u\x1b[>5u\x1b[>7u\x1b[<u\x1b[=2;3u\x1b[?1004h\x1b[?1049h", &mut scratch, &mut Vec::new());
        let paint = Link::paint(&mut link.lock());
        let s = String::from_utf8_lossy(&paint);
        assert!(s.ends_with("\x1b[>1u\x1b[>5u\x1b[?1004h"), "{s:?}");
        assert!(!s.contains("1049"), "{s:?}");
        link.feed(b"\x1b[<5u\x1b[=3u\x1b[?1004l", &mut scratch, &mut Vec::new());
        let paint = Link::paint(&mut link.lock());
        assert!(String::from_utf8_lossy(&paint).ends_with("\x1b[=3;1u"), "{:?}", String::from_utf8_lossy(&paint));
    }

    #[test]
    fn paint_reproduces_the_virtual_screen() {
        let link = Link::new();
        link.feed(b"\x1b[31mred\x1b[0m plain", &mut Vec::new(), &mut Vec::new());
        let paint = Link::paint(&mut link.lock());
        let mut check = vt100::Parser::default();
        check.process(&paint);
        assert!(check.screen().contents().starts_with("red plain"), "{:?}", check.screen().contents());
    }

    #[test]
    fn attach_never_waits_for_a_start() {
        let link = Link::new();
        assert_eq!(attach(&link, DetachKey::default(), &[]).unwrap(), AttachEnd::Detached);
        drop(FinishOnDrop(Arc::new(Link::new())));
        link.finish();
        assert_eq!(attach(&link, DetachKey::default(), &[]).unwrap(), AttachEnd::Exited);
    }

    #[test]
    fn answers_terminal_queries() {
        let mut p = vt100::Parser::new_with_callbacks(NonZeroU16::new(24).unwrap(), NonZeroU16::new(80).unwrap(), 0, Tracker::default());
        p.process(b"\x1b[c\x1b[0c\x1b[5n\x1b[3;7H\x1b[6n\x1b[?u\x1b[>5u\x1b[?u\x1b[>c\x1b]11;?\x07");
        let r = String::from_utf8(std::mem::take(&mut p.callbacks_mut().replies)).unwrap();
        assert_eq!(r, "\x1b[?62;22c\x1b[?62;22c\x1b[0n\x1b[3;7R\x1b[?0u\x1b[?5u");
    }

    fn query_reply(attached: bool) -> String {
        // Raw mode with a 0.5 s read timeout: no answer ends `dd` instead of hanging.
        let mut cmd = sh(r#"stty raw -echo min 0 time 5; printf '\033[5n'; r=$(dd bs=1 count=4 2>/dev/null | od -An -c | tr -d ' \n'); stty sane; printf 'R=%s.\n' "$r""#);
        let link = Link::new();
        link.lock().attached = attached;
        host(&mut cmd, &link, None, &mut Vec::new(), &mut || {}).unwrap();
        screen_text(&link)
    }

    #[test]
    fn detached_agent_gets_answers_attached_one_does_not() {
        assert!(query_reply(false).contains("R=033[0n."), "{:?}", query_reply(false));
        assert!(query_reply(true).contains("R=."), "the real terminal answers while attached");
    }
}
