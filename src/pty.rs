//! Alternate-screen PTY proxy for TUI-launched agents.
//!
//! Runs a child agent inside its own pseudo-terminal while `frag` stays in the outer terminal's
//! alternate screen. Alternate-screen toggles (`1049`, `1047`, `47`) emitted by the child are
//! intercepted so the outer terminal never drops back to the user's main shell screen or leaks
//! agent exit banners into it.

use anyhow::{Context, Result};
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitStatus};
use std::ptr;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

const MAX_SEQ_BUF: usize = 64;
const MAX_PENDING_INPUT: usize = 64 * 1024;
const CLEAR_ALT_HOME: &[u8] = b"\x1b[2J\x1b[H";
const ENTER_AGENT_SCREEN: &[u8] = b"\x1b[2J\x1b[H\x1b[?25h";
const RESET_ALT_SCREEN: &[u8] = concat!(
    "\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1015l",
    "\x1b[?1004l",
    "\x1b[?2004l",
    "\x1b[?2026l",
    "\x1b[<u",
    "\x1b[r",
    "\x1b[0m\x1b[?25h\x1b[2J\x1b[H",
)
.as_bytes();

/// Saved cooked `termios` captured before the TUI enables raw mode.
pub struct SavedTermios(libc::termios);

/// Captures the current `termios` of stdin, if it is a terminal.
pub fn save_termios() -> Option<SavedTermios> {
    let mut t = std::mem::MaybeUninit::<libc::termios>::zeroed();
    // SAFETY: `tcgetattr` initializes `t` when it returns 0.
    if unsafe { libc::tcgetattr(libc::STDIN_FILENO, t.as_mut_ptr()) } == 0 {
        Some(SavedTermios(unsafe { t.assume_init() }))
    } else {
        None
    }
}

/// Resets terminal modes left behind by a child agent while remaining inside the alternate screen.
pub fn reset_alt_screen() {
    let mut out = StdoutFd;
    let _ = write_all_retry(&mut out, RESET_ALT_SCREEN);
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum FilterState {
    #[default]
    Normal,
    /// Buffered `\x1b`.
    Esc,
    /// Buffered `\x1b[`.
    Csi,
    /// Buffered `\x1b[?` plus zero or more ASCII digits or `;`.
    DecPrivate,
}

/// Byte-stream filter that neutralizes DEC private alternate-screen mode sequences
/// (`\x1b[?...h` / `\x1b[?...l` containing `1049`, `1047`, or `47`).
#[derive(Default)]
pub struct AltScreenFilter {
    state: FilterState,
    buf: Vec<u8>,
}

impl AltScreenFilter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) {
        let mut i = 0;
        while i < chunk.len() {
            if self.state == FilterState::Normal {
                let rest = &chunk[i..];
                match rest.iter().position(|&b| b == 0x1b) {
                    Some(pos) => {
                        out.extend_from_slice(&rest[..pos]);
                        self.buf.clear();
                        self.buf.push(0x1b);
                        self.state = FilterState::Esc;
                        i += pos + 1;
                    }
                    None => {
                        out.extend_from_slice(rest);
                        break;
                    }
                }
                continue;
            }

            let b = chunk[i];
            i += 1;
            match self.state {
                FilterState::Normal => unreachable!(),
                FilterState::Esc => {
                    if b == b'[' {
                        self.buf.push(b);
                        self.state = FilterState::Csi;
                    } else if b == 0x1b {
                        out.extend_from_slice(&self.buf);
                        self.buf.clear();
                        self.buf.push(b);
                    } else {
                        out.extend_from_slice(&self.buf);
                        self.buf.clear();
                        out.push(b);
                        self.state = FilterState::Normal;
                    }
                }
                FilterState::Csi => {
                    if b == b'?' {
                        self.buf.push(b);
                        self.state = FilterState::DecPrivate;
                    } else if b == 0x1b {
                        out.extend_from_slice(&self.buf);
                        self.buf.clear();
                        self.buf.push(b);
                        self.state = FilterState::Esc;
                    } else {
                        out.extend_from_slice(&self.buf);
                        self.buf.clear();
                        out.push(b);
                        self.state = FilterState::Normal;
                    }
                }
                FilterState::DecPrivate => {
                    if b.is_ascii_digit() || b == b';' {
                        self.buf.push(b);
                        if self.buf.len() >= MAX_SEQ_BUF {
                            out.extend_from_slice(&self.buf);
                            self.buf.clear();
                            self.state = FilterState::Normal;
                        }
                    } else if b == b'h' || b == b'l' {
                        self.emit_dec_private(b, out);
                        self.buf.clear();
                        self.state = FilterState::Normal;
                    } else if b == 0x1b {
                        out.extend_from_slice(&self.buf);
                        self.buf.clear();
                        self.buf.push(b);
                        self.state = FilterState::Esc;
                    } else {
                        out.extend_from_slice(&self.buf);
                        self.buf.clear();
                        out.push(b);
                        self.state = FilterState::Normal;
                    }
                }
            }
        }
    }

    pub fn flush(&mut self, out: &mut Vec<u8>) {
        if !self.buf.is_empty() {
            out.extend_from_slice(&self.buf);
            self.buf.clear();
        }
        self.state = FilterState::Normal;
    }

    fn emit_dec_private(&self, final_byte: u8, out: &mut Vec<u8>) {
        let params = &self.buf[3..];
        if params.is_empty() || !params.split(|&c| c == b';').any(is_alt_screen_param) {
            out.extend_from_slice(&self.buf);
            out.push(final_byte);
            return;
        }
        let mut wrote_any = false;
        for part in params.split(|&c| c == b';') {
            if is_alt_screen_param(part) {
                continue;
            }
            if !wrote_any {
                out.extend_from_slice(b"\x1b[?");
                wrote_any = true;
            } else {
                out.push(b';');
            }
            out.extend_from_slice(part);
        }
        if wrote_any {
            out.push(final_byte);
        }
        if final_byte == b'h' {
            out.extend_from_slice(CLEAR_ALT_HOME);
        }
    }
}

fn is_alt_screen_param(param: &[u8]) -> bool {
    let trimmed = param.iter().position(|&c| c != b'0').map_or(&param[..0], |i| &param[i..]);
    matches!(trimmed, b"1049" | b"1047" | b"47")
}

/// Runs `cmd` attached to a fresh PTY, proxying stdin/stdout while keeping the outer terminal
/// inside `frag`'s alternate screen. Calls `on_poll` roughly every 5 seconds while running.
pub fn run(
    cmd: &mut Command,
    orig: Option<&SavedTermios>,
    on_poll: &mut dyn FnMut(),
) -> Result<ExitStatus> {
    let mut out = StdoutFd;
    run_with_io(cmd, orig, Some(libc::STDIN_FILENO), &mut out, true, false, on_poll)
}

fn run_with_io(
    cmd: &mut Command,
    orig: Option<&SavedTermios>,
    stdin_fd: Option<RawFd>,
    out: &mut dyn Write,
    is_tty_out: bool,
    drain_on_exit: bool,
    on_poll: &mut dyn FnMut(),
) -> Result<ExitStatus> {
    let (master, slave) = open_pty(orig)?;
    let slave_fd = slave.as_raw_fd();

    // SAFETY: only async-signal-safe syscalls are called inside `pre_exec`.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::ioctl(slave_fd, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            for target in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
                if slave_fd == target {
                    let flags = libc::fcntl(target, libc::F_GETFD);
                    if flags >= 0 {
                        let _ = libc::fcntl(target, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
                    }
                } else if libc::dup2(slave_fd, target) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            if slave_fd > libc::STDERR_FILENO {
                let _ = libc::close(slave_fd);
            }
            Ok(())
        });
    }

    let mut child = cmd.spawn().context("spawning command in PTY")?;
    // Close the slave side in the parent immediately so master sees EOF/EIO when the child exits.
    drop(slave);

    let winch = if is_tty_out {
        match SigwinchGuard::install() {
            Ok(g) => Some(g),
            Err(e) => {
                drop(master);
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        }
    } else {
        None
    };
    if is_tty_out {
        sync_winsize(master.as_raw_fd());
        let _ = crossterm::terminal::enable_raw_mode();
        let _ = write_all_retry(out, ENTER_AGENT_SCREEN);
    }

    let master_fd = master.as_raw_fd();
    let winch_fd = winch.as_ref().map_or(-1, SigwinchGuard::read_fd);

    let loop_res = proxy_loop(
        &mut child,
        master_fd,
        stdin_fd,
        winch_fd,
        out,
        drain_on_exit,
        on_poll,
    );

    // Close master before any fallback wait so a broken-pipe error sends SIGHUP to the child.
    drop(master);
    drop(winch);

    match loop_res {
        Ok(status) => {
            if is_tty_out {
                reset_alt_screen();
            }
            Ok(status)
        }
        Err(err) => {
            let _ = child.kill();
            let _ = child.wait();
            if is_tty_out {
                reset_alt_screen();
            }
            Err(err)
        }
    }
}

fn proxy_loop(
    child: &mut std::process::Child,
    master_fd: RawFd,
    stdin_fd: Option<RawFd>,
    winch_fd: RawFd,
    out: &mut dyn Write,
    drain_on_exit: bool,
    on_poll: &mut dyn FnMut(),
) -> Result<ExitStatus> {
    let mut filter = AltScreenFilter::new();
    let mut filtered = Vec::with_capacity(8192);
    let mut master_buf = [0u8; 8192];
    let mut stdin_buf = [0u8; 4096];
    let mut to_master = WriteQueue::new();
    let mut stdin_eof = stdin_fd.is_none();
    let mut master_closed = false;
    let mut last_poll = Instant::now();

    let status = loop {
        if !drain_on_exit && let Some(st) = child.try_wait()? {
            break st;
        }

        let poll_stdin = match stdin_fd {
            Some(fd) if !stdin_eof && !master_closed && to_master.remaining() < MAX_PENDING_INPUT => fd,
            _ => -1,
        };
        let master_events = libc::POLLIN | if !to_master.is_empty() { libc::POLLOUT } else { 0 };
        let mut fds = [
            libc::pollfd { fd: poll_stdin, events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: master_fd, events: master_events, revents: 0 },
            libc::pollfd { fd: winch_fd, events: libc::POLLIN, revents: 0 },
        ];

        // SAFETY: `fds` is valid for 3 entries.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 250) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EINTR) {
                return Err(err).context("poll failed in PTY proxy");
            }
        } else if rc > 0 {
            if fds[2].revents & libc::POLLIN != 0 {
                drain_fd(winch_fd);
                sync_winsize(master_fd);
            }

            if !drain_on_exit && let Some(st) = child.try_wait()? {
                break st;
            }

            if fds[1].revents & libc::POLLIN != 0 {
                match read_master_once(master_fd, &mut master_buf) {
                    MasterRead::Data(n) => {
                        filtered.clear();
                        filter.feed(&master_buf[..n], &mut filtered);
                        if !filtered.is_empty() {
                            write_all_retry(out, &filtered)?;
                            out.flush()?;
                        }
                    }
                    MasterRead::Closed => master_closed = true,
                    MasterRead::Again => {}
                    MasterRead::Err(e) => return Err(e).context("reading PTY master"),
                }
            }

            if fds[1].revents & libc::POLLOUT != 0 && !to_master.is_empty() {
                to_master.flush_to(master_fd).context("writing PTY master")?;
            }

            if fds[0].revents & libc::POLLIN != 0
                && let Some(sfd) = stdin_fd
            {
                // SAFETY: `stdin_buf` is valid for `stdin_buf.len()` bytes.
                let n = unsafe {
                    libc::read(sfd, stdin_buf.as_mut_ptr() as *mut libc::c_void, stdin_buf.len())
                };
                if n > 0 {
                    to_master.push(&stdin_buf[..n as usize]);
                    to_master.flush_to(master_fd).context("writing PTY master")?;
                } else if n == 0 {
                    stdin_eof = true;
                } else {
                    let err = std::io::Error::last_os_error();
                    if !matches!(err.raw_os_error(), Some(libc::EINTR | libc::EAGAIN)) {
                        stdin_eof = true;
                    }
                }
            } else if fds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                stdin_eof = true;
            }

            if fds[1].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
                && fds[1].revents & libc::POLLIN == 0
            {
                master_closed = true;
            }
        }

        if let Some(st) = child.try_wait()? {
            if drain_on_exit {
                drain_master(master_fd, &mut master_buf, &mut filter, &mut filtered, out)?;
            }
            break st;
        }

        if master_closed {
            if drain_on_exit {
                drain_master(master_fd, &mut master_buf, &mut filter, &mut filtered, out)?;
            }
            // Wait for the child so no zombie is left when the slave closes just before exit.
            break child.wait().context("waiting for PTY child")?;
        }

        if last_poll.elapsed() >= Duration::from_secs(5) {
            last_poll = Instant::now();
            on_poll();
        }
    };

    if drain_on_exit {
        filtered.clear();
        filter.flush(&mut filtered);
        if !filtered.is_empty() {
            write_all_retry(out, &filtered)?;
            out.flush()?;
        }
    }

    Ok(status)
}

enum MasterRead {
    Data(usize),
    Closed,
    Again,
    Err(std::io::Error),
}

fn read_master_once(master_fd: RawFd, buf: &mut [u8]) -> MasterRead {
    // SAFETY: `buf` is valid for `buf.len()` bytes.
    let n = unsafe { libc::read(master_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
    if n > 0 {
        MasterRead::Data(n as usize)
    } else if n == 0 {
        MasterRead::Closed
    } else {
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINTR | libc::EAGAIN) => MasterRead::Again,
            // Linux returns EIO on the PTY master once all slave descriptors have closed.
            Some(libc::EIO) => MasterRead::Closed,
            _ => MasterRead::Err(err),
        }
    }
}

fn drain_master(
    master_fd: RawFd,
    buf: &mut [u8],
    filter: &mut AltScreenFilter,
    filtered: &mut Vec<u8>,
    out: &mut dyn Write,
) -> Result<()> {
    loop {
        match read_master_once(master_fd, buf) {
            MasterRead::Data(n) => {
                filtered.clear();
                filter.feed(&buf[..n], filtered);
                if !filtered.is_empty() {
                    write_all_retry(out, filtered)?;
                }
            }
            MasterRead::Closed | MasterRead::Again => break,
            MasterRead::Err(e) => return Err(e).context("draining PTY master"),
        }
    }
    out.flush()?;
    Ok(())
}

fn open_pty(orig: Option<&SavedTermios>) -> Result<(OwnedFd, OwnedFd)> {
    let mut master_raw: libc::c_int = -1;
    let mut slave_raw: libc::c_int = -1;
    #[allow(unused_mut)] // `openpty` takes `*mut` on macOS/BSD and `*const` on Linux.
    let mut termios_copy = orig.map(|t| t.0);
    #[allow(unused_mut)]
    let mut ws = query_winsize();
    // SAFETY: pointers are valid; `openpty` populates `master_raw` and `slave_raw` on success.
    // Linux takes `*const` pointers while macOS/BSD take `*mut` pointers.
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    let rc = unsafe {
        let termios_ptr = termios_copy.as_mut().map_or(ptr::null_mut(), |t| t as *mut libc::termios);
        libc::openpty(&mut master_raw, &mut slave_raw, ptr::null_mut(), termios_ptr, &mut ws)
    };
    #[cfg(not(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    let rc = unsafe {
        let termios_ptr = termios_copy.as_ref().map_or(ptr::null(), |t| t as *const libc::termios);
        libc::openpty(&mut master_raw, &mut slave_raw, ptr::null_mut(), termios_ptr, &ws)
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("openpty failed");
    }
    // SAFETY: `openpty` returned fresh owned file descriptors.
    let master = unsafe { OwnedFd::from_raw_fd(master_raw) };
    let slave = unsafe { OwnedFd::from_raw_fd(slave_raw) };
    set_cloexec(master.as_raw_fd()).context("setting FD_CLOEXEC on PTY master")?;
    set_cloexec(slave.as_raw_fd()).context("setting FD_CLOEXEC on PTY slave")?;
    set_nonblock(master.as_raw_fd()).context("setting O_NONBLOCK on PTY master")?;
    Ok((master, slave))
}

fn query_winsize() -> libc::winsize {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: `TIOCGWINSZ` writes a `libc::winsize`.
    let ok = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ as _, &mut ws) } == 0
        || unsafe { libc::ioctl(libc::STDIN_FILENO, libc::TIOCGWINSZ as _, &mut ws) } == 0;
    if !ok || ws.ws_col == 0 || ws.ws_row == 0 {
        ws.ws_col = 80;
        ws.ws_row = 24;
        ws.ws_xpixel = 0;
        ws.ws_ypixel = 0;
    }
    ws
}

fn sync_winsize(master_fd: RawFd) {
    let ws = query_winsize();
    // SAFETY: `TIOCSWINSZ` reads `ws`.
    unsafe {
        let _ = libc::ioctl(master_fd, libc::TIOCSWINSZ as _, &ws);
    }
}

fn set_cloexec(fd: RawFd) -> std::io::Result<()> {
    // SAFETY: `fcntl(F_GETFD / F_SETFD)` on a valid descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn set_nonblock(fd: RawFd) -> std::io::Result<()> {
    // SAFETY: `fcntl(F_GETFL / F_SETFL)` on a valid descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn drain_fd(fd: RawFd) {
    let mut buf = [0u8; 64];
    loop {
        // SAFETY: `fd` is O_NONBLOCK and `buf` is valid for 64 bytes.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n <= 0 {
            break;
        }
    }
}

static WINCH_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn handle_sigwinch(_sig: libc::c_int) {
    let fd = WINCH_WRITE_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        let b: u8 = 1;
        // SAFETY: `write` is async-signal-safe and `fd` is non-blocking.
        unsafe {
            let _ = libc::write(fd, &b as *const u8 as *const libc::c_void, 1);
        }
    }
}

struct SigwinchGuard {
    read_fd: OwnedFd,
    _write_fd: OwnedFd,
    prev_fd: i32,
    prev_action: libc::sigaction,
}

impl SigwinchGuard {
    fn install() -> Result<Self> {
        let mut fds = [-1 as libc::c_int; 2];
        // SAFETY: `pipe` writes two descriptors into `fds`.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error()).context("creating SIGWINCH self-pipe");
        }
        // SAFETY: `pipe` succeeded and returned two owned descriptors.
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        for fd in [read_fd.as_raw_fd(), write_fd.as_raw_fd()] {
            set_cloexec(fd).context("setting FD_CLOEXEC on SIGWINCH pipe")?;
            set_nonblock(fd).context("setting O_NONBLOCK on SIGWINCH pipe")?;
        }

        let prev_fd = WINCH_WRITE_FD.swap(write_fd.as_raw_fd(), Ordering::SeqCst);
        let mut sa: libc::sigaction = unsafe { std::mem::zeroed() };
        sa.sa_sigaction = handle_sigwinch as *const () as usize;
        sa.sa_flags = libc::SA_RESTART;
        // SAFETY: `sigemptyset` initializes `sa.sa_mask`.
        unsafe { libc::sigemptyset(&mut sa.sa_mask) };

        let mut prev_action: libc::sigaction = unsafe { std::mem::zeroed() };
        // SAFETY: installing a valid async-signal-safe `SIGWINCH` handler.
        if unsafe { libc::sigaction(libc::SIGWINCH, &sa, &mut prev_action) } != 0 {
            WINCH_WRITE_FD.store(prev_fd, Ordering::SeqCst);
            return Err(std::io::Error::last_os_error()).context("installing SIGWINCH handler");
        }
        Ok(Self { read_fd, _write_fd: write_fd, prev_fd, prev_action })
    }

    fn read_fd(&self) -> RawFd {
        self.read_fd.as_raw_fd()
    }
}

impl Drop for SigwinchGuard {
    fn drop(&mut self) {
        // Restore the previous handler before clearing the FD and closing the pipe.
        // SAFETY: `prev_action` was populated by `sigaction` in `install`.
        unsafe {
            let _ = libc::sigaction(libc::SIGWINCH, &self.prev_action, ptr::null_mut());
        }
        WINCH_WRITE_FD.store(self.prev_fd, Ordering::SeqCst);
    }
}

struct WriteQueue {
    buf: Vec<u8>,
    off: usize,
}

impl WriteQueue {
    fn new() -> Self {
        Self { buf: Vec::new(), off: 0 }
    }

    fn is_empty(&self) -> bool {
        self.off >= self.buf.len()
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.off)
    }

    fn push(&mut self, data: &[u8]) {
        if self.is_empty() {
            self.buf.clear();
            self.off = 0;
        }
        self.buf.extend_from_slice(data);
    }

    fn flush_to(&mut self, fd: RawFd) -> std::io::Result<()> {
        while !self.is_empty() {
            let slice = &self.buf[self.off..];
            // SAFETY: `slice` is valid for `slice.len()` bytes.
            let n = unsafe { libc::write(fd, slice.as_ptr() as *const libc::c_void, slice.len()) };
            if n > 0 {
                self.off += n as usize;
            } else if n == 0 {
                break;
            } else {
                let err = std::io::Error::last_os_error();
                match err.raw_os_error() {
                    Some(libc::EINTR) => continue,
                    Some(libc::EAGAIN) => break,
                    Some(libc::EIO | libc::EPIPE) => {
                        self.buf.clear();
                        self.off = 0;
                        break;
                    }
                    _ => return Err(err),
                }
            }
        }
        if self.is_empty() {
            self.buf.clear();
            self.off = 0;
        } else if self.off > 4096 {
            self.buf.drain(..self.off);
            self.off = 0;
        }
        Ok(())
    }
}

struct StdoutFd;

impl Write for StdoutFd {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        // SAFETY: `buf` is valid for `buf.len()` bytes.
        let n = unsafe {
            libc::write(libc::STDOUT_FILENO, buf.as_ptr() as *const libc::c_void, buf.len())
        };
        if n < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn write_all_retry(out: &mut dyn Write, mut buf: &[u8]) -> std::io::Result<()> {
    while !buf.is_empty() {
        match out.write(buf) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "failed to write to terminal",
                ));
            }
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_filter(input: &[u8]) -> Vec<u8> {
        let mut f = AltScreenFilter::new();
        let mut out = Vec::new();
        f.feed(input, &mut out);
        f.flush(&mut out);
        out
    }

    #[test]
    fn filter_plain_passthrough() {
        let data = b"hello world\r\nline 2\t\x07";
        assert_eq!(run_filter(data), data);
    }

    #[test]
    fn filter_enter_alt_screen_clears() {
        assert_eq!(run_filter(b"a\x1b[?1049hb"), b"a\x1b[2J\x1b[Hb");
        assert_eq!(run_filter(b"\x1b[?1047h"), b"\x1b[2J\x1b[H");
        assert_eq!(run_filter(b"\x1b[?47h"), b"\x1b[2J\x1b[H");
    }

    #[test]
    fn filter_leave_alt_screen_swallowed() {
        assert_eq!(run_filter(b"before\x1b[?1049lafter"), b"beforeafter");
        assert_eq!(run_filter(b"a\x1b[?1047lb"), b"ab");
        assert_eq!(run_filter(b"a\x1b[?47lb"), b"ab");
    }

    #[test]
    fn filter_compound_sequences() {
        assert_eq!(run_filter(b"\x1b[?1049;2004l"), b"\x1b[?2004l");
        assert_eq!(run_filter(b"\x1b[?1049;2004h"), b"\x1b[?2004h\x1b[2J\x1b[H");
        assert_eq!(run_filter(b"\x1b[?2004;1049;25l"), b"\x1b[?2004;25l");
        assert_eq!(run_filter(b"\x1b[?47;1049h"), b"\x1b[2J\x1b[H");
    }

    #[test]
    fn filter_split_across_one_byte_chunks() {
        let input = b"hi\x1b[?1049h\x1b[31mred\x1b[?1049;2004l\x1b[?1049lbye";
        let mut f = AltScreenFilter::new();
        let mut out = Vec::new();
        for b in input {
            f.feed(std::slice::from_ref(b), &mut out);
        }
        f.flush(&mut out);
        assert_eq!(out, b"hi\x1b[2J\x1b[H\x1b[31mred\x1b[?2004lbye");
    }

    #[test]
    fn filter_unrelated_csi_and_other_sequences_untouched() {
        let input = b"\x1b[31m\x1b[?25l\x1b[?2004h\x1b[>1u\x1b]0;title\x07\x1bOP";
        assert_eq!(run_filter(input), input);
        // Back-to-back ESC followed by alt-screen leave still filters the second sequence.
        assert_eq!(run_filter(b"\x1b\x1b[?1049l"), b"\x1b");
    }

    #[test]
    fn filter_long_and_invalid_sequences_flushed_verbatim() {
        let mut long = b"\x1b[?".to_vec();
        long.extend_from_slice(&[b'1'; 80]);
        long.push(b'l');
        assert_eq!(run_filter(&long), long);

        let query = b"\x1b[?1049$p";
        assert_eq!(run_filter(query), query);

        let truncated = b"abc\x1b[?104";
        let mut f = AltScreenFilter::new();
        let mut out = Vec::new();
        f.feed(truncated, &mut out);
        assert_eq!(out, b"abc");
        f.flush(&mut out);
        assert_eq!(out, truncated);
    }

    #[test]
    fn pty_subprocess_filters_alt_screen_and_returns_exit_status() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", r#"printf '\033[?1049hhi\033[?1049lbye\n'"#]);
        let mut out = Vec::new();
        let status = run_with_io(&mut cmd, None, None, &mut out, false, true, &mut || {})
            .expect("PTY subprocess run");
        assert!(status.success(), "expected exit 0, got {status:?}");
        let s = String::from_utf8_lossy(&out);
        assert!(
            !s.contains("\x1b[?1049l") && !s.contains("\x1b[?1049h"),
            "alt-screen toggles leaked into output: {s:?}"
        );
        assert!(s.contains("\x1b[2J\x1b[H"), "expected alt clear sequence: {s:?}");
        assert!(s.contains("hi") && s.contains("bye"), "expected payload text: {s:?}");

        let mut fail = Command::new("/bin/sh");
        fail.args(["-c", "exit 7"]);
        let mut out2 = Vec::new();
        let status2 = run_with_io(&mut fail, None, None, &mut out2, false, true, &mut || {})
            .expect("PTY failing subprocess");
        assert_eq!(status2.code(), Some(7));
    }

    #[test]
    fn pty_subprocess_forwards_stdin_and_filters_output() {
        let mut fds = [-1 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        let input = b"ping-pty\n";
        let written = unsafe {
            libc::write(write_fd.as_raw_fd(), input.as_ptr() as *const libc::c_void, input.len())
        };
        assert_eq!(written as usize, input.len());
        drop(write_fd);

        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", r#"IFS= read -r line; printf '\033[?1049lECHO:%s\n' "$line""#]);
        let mut out = Vec::new();
        let status = run_with_io(
            &mut cmd,
            None,
            Some(read_fd.as_raw_fd()),
            &mut out,
            false,
            true,
            &mut || {},
        )
        .expect("PTY stdin forward run");
        assert!(status.success(), "expected exit 0, got {status:?}");
        let s = String::from_utf8_lossy(&out);
        assert!(s.contains("ECHO:ping-pty"), "expected forwarded stdin output: {s:?}");
        assert!(!s.contains("\x1b[?1049l"), "alt-screen leave leaked: {s:?}");
    }
}
