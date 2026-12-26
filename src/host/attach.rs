//! The terminal side of a host: its screen goes to the user's terminal, the keyboard goes to it,
//! until the detach key, the program's end or another client.

use super::proto::{ClientMsg, FrameReader, HostMsg};
use super::pty::{self, ReadOnce};
use super::{Colors, HostInfo, WriteQueue};
use anyhow::{Context, Result, bail};
use std::io::{self, PipeReader, PipeWriter};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

/// A partial escape sequence that could still become the detach key is released after this.
const ESC_WAIT: Duration = Duration::from_millis(20);
/// How long a host may take for the last keys before the detach key.
const DETACH_WAIT: Duration = Duration::from_millis(500);
const TERMINAL_QUEUE: usize = 2 * super::proto::MAX_PAYLOAD;
/// Keys queued for a host that does not read; beyond it the terminal is not read either.
pub(super) const MAX_PENDING_INPUT: usize = 64 * 1024;
/// Takes back every terminal mode a program can have set (all kitty keyboard flags, xterm's modifyOtherKeys, cursor keys
/// and shape, mouse, focus, paste, synchronized output, scroll region, colors, its reported state) and clears. The
/// alternate screen stays: it is frag's.
const RESET: &[u8] = concat!(
    "\x18\x1b[<99u\x1b[=0;1u\x1b[>4m\x1b[?1l\x1b>\x1b[0 q",
    "\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1015l\x1b[?1004l\x1b[?2004l\x1b[?2026l",
    "\x1b]7501;state=clear\x1b\\\x1b[r\x1b[0m\x1b[?25h\x1b[2J\x1b[H",
).as_bytes();

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttachEnd {
    /// The detach key; the program goes on.
    Detached,
    /// The program ended; no code after a signal or when the host died.
    Exited(Option<i32>, String),
    /// Another client attached.
    Replaced,
}

impl AttachEnd {
    pub fn exit_message(agent: &str, code: Option<i32>, text: &str) -> String {
        let status = match code {
            Some(code) => format!("{agent} ended with exit code {code}"),
            None => format!("{agent} ended without an exit code"),
        };
        let text = text.trim();
        if text.is_empty() { status } else { format!("{status}\n{text}") }
    }
}

struct Nonblocking {
    fd: RawFd,
    flags: libc::c_int,
}

impl Nonblocking {
    fn new(fd: RawFd) -> io::Result<Self> {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd, flags })
    }
}

impl Drop for Nonblocking {
    fn drop(&mut self) {
        unsafe { libc::fcntl(self.fd, libc::F_SETFL, self.flags) };
    }
}

fn flush_until(queue: &mut WriteQueue, fd: RawFd, until: Instant) {
    while queue.flush_to(fd).is_ok() && !queue.is_empty() {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let mut fds = [libc::pollfd { fd, events: libc::POLLOUT, revents: 0 }];
        unsafe { libc::poll(fds.as_mut_ptr(), 1, left.as_millis().max(1) as i32) };
    }
}

/// Shows a host on this terminal, which nobody else draws on or reads meanwhile. The terminal is
/// in raw mode and on its alternate screen for that time, and as before afterwards.
pub fn attach(host: &HostInfo, key: DetachKey) -> Result<AttachEnd> {
    let dir = super::dir()?;
    let stream = match super::connect(&dir, host) {
        Ok(stream) => stream,
        Err(_) if !host.alive() => return Ok(AttachEnd::Exited(None, String::new())),
        Err(e) => return Err(e).with_context(|| format!("connecting to '{}'", host.name())),
    };
    let winch = SigwinchGuard::install()?;
    let raw = crossterm::terminal::is_raw_mode_enabled()?;
    let _nonblocking = Nonblocking::new(libc::STDOUT_FILENO)?;
    crossterm::terminal::enable_raw_mode().context("setting the terminal up")?;
    let end = forward(&stream, key, libc::STDIN_FILENO, libc::STDOUT_FILENO, winch.reader.as_raw_fd(), true, super::colors::known());
    let mut reset = WriteQueue::default();
    reset.push(RESET);
    reset.push(b"\x1b[?1049l");
    flush_until(&mut reset, libc::STDOUT_FILENO, Instant::now() + DETACH_WAIT);
    // Replies to the program's last queries are not the user's keys.
    // SAFETY: plain syscall on the standard input.
    unsafe {
        libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH);
    }
    if !raw {
        let _ = crossterm::terminal::disable_raw_mode();
    }
    if matches!(end, Ok(AttachEnd::Detached)) {
        // The list must not read "open in another window" for this one.
        let until = Instant::now() + DETACH_WAIT;
        while super::read_state(&dir, &host.id).is_some_and(|h| h.attached) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    end
}

/// `winch` becomes readable when the terminal `output` changes its size.
pub(super) fn forward(stream: &UnixStream, key: DetachKey, input: RawFd, output: RawFd, winch: RawFd, alternate: bool, colors: Colors) -> Result<AttachEnd> {
    stream.set_nonblocking(true)?;
    let _nonblocking = Nonblocking::new(output)?;
    let host = stream.as_raw_fd();
    let mut frames = FrameReader::default();
    let mut to_host = WriteQueue::default();
    let mut to_terminal = WriteQueue::default();
    if alternate {
        to_terminal.push(b"\x1b[?1049h");
    }
    let send = |queue: &mut WriteQueue, msg: ClientMsg| {
        let mut frame = Vec::new();
        msg.encode(&mut frame);
        queue.push(&frame);
    };
    let (rows, cols) = pty::size(output);
    send(&mut to_host, ClientMsg::Attach { rows, cols });
    if colors != Colors::default() {
        send(&mut to_host, ClientMsg::Colors(colors));
    }
    let mut resized = false;
    let mut missed_output = false;
    let mut repaint_requested = false;
    let mut scanner = DetachScanner::new(key);
    // From the question about the colors: keys typed meanwhile, and an answer still on its way.
    let mut ahead = super::colors::take_ahead();
    let mut typed = ahead.as_mut().map(|a| std::mem::take(&mut a.typed)).unwrap_or_default();
    let mut typed_at = Instant::now();
    let mut buf = [0u8; 16 * 1024];
    loop {
        // An error here means the host is gone; reading from it tells.
        let _ = to_host.flush_to(host);
        to_terminal.flush_to(output).context("writing to the terminal")?;
        if resized && to_host.remaining() < MAX_PENDING_INPUT {
            resized = false;
            let (rows, cols) = pty::size(output);
            send(&mut to_host, ClientMsg::Resize { rows, cols });
        }
        if missed_output && !repaint_requested && to_terminal.is_empty() && to_host.remaining() < MAX_PENDING_INPUT {
            send(&mut to_host, ClientMsg::Repaint);
            repaint_requested = true;
        }
        let watch = |fd, events| libc::pollfd { fd, events, revents: 0 };
        let mut fds = [
            watch(host, libc::POLLIN | if to_host.is_empty() { 0 } else { libc::POLLOUT }),
            watch(winch, libc::POLLIN),
            watch(if to_host.remaining() < MAX_PENDING_INPUT { input } else { -1 }, libc::POLLIN),
            watch(if to_terminal.is_empty() { -1 } else { output }, libc::POLLOUT),
        ];
        let timeout = if scanner.has_pending() || !typed.is_empty() { 10 } else { -1 };
        // SAFETY: `fds` is valid for its length.
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) } < 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err).context("waiting for the terminal");
            }
            continue;
        }
        if fds[0].revents & !libc::POLLOUT != 0 {
            match pty::read_once(host, &mut buf).context("reading from the background process")? {
                ReadOnce::Data(n) => frames.push(&buf[..n]),
                ReadOnce::Closed => return Ok(AttachEnd::Exited(None, String::new())),
                ReadOnce::Again => {}
            }
            while let Some((kind, payload)) = frames.frame()? {
                match HostMsg::decode(kind, payload)? {
                    msg @ (HostMsg::Screen(_) | HostMsg::Output(_)) => {
                        let bytes = match msg {
                            HostMsg::Screen(bytes) => {
                                // Cancel a partial sequence from a truncated multi-frame paint.
                                if missed_output {
                                    to_terminal.push(b"\x18");
                                }
                                missed_output = false;
                                repaint_requested = false;
                                bytes
                            }
                            HostMsg::Output(bytes) => bytes,
                            _ => unreachable!(),
                        };
                        missed_output |= to_terminal.remaining() + bytes.len() > TERMINAL_QUEUE;
                        if !missed_output {
                            to_terminal.push(&bytes);
                        }
                    }
                    HostMsg::Exit(code, text) => {
                        let until = Instant::now() + DETACH_WAIT;
                        send(&mut to_host, ClientMsg::ExitSeen);
                        flush_until(&mut to_host, host, until);
                        flush_until(&mut to_terminal, output, until);
                        return Ok(AttachEnd::Exited(code, text));
                    }
                    HostMsg::Replaced => return Ok(AttachEnd::Replaced),
                    HostMsg::State(_) => {}
                }
            }
        }
        if fds[1].revents != 0 {
            pty::read_once(winch, &mut buf)?;
            resized = true;
        }
        let mut detach = false;
        let mut keys = Vec::new();
        let mut read = std::mem::take(&mut typed);
        let mut closed = false;
        if fds[2].revents != 0 {
            match pty::read_once(input, &mut buf).context("reading the terminal")? {
                ReadOnce::Data(n) => match &mut ahead {
                    Some(ahead) => read.extend(ahead.feed(&buf[..n])),
                    None => read.extend_from_slice(&buf[..n]),
                },
                // The terminal is gone; frag fails on its next read and quits.
                ReadOnce::Closed => closed = true,
                ReadOnce::Again => {}
            }
        }
        if !read.is_empty() {
            typed_at = Instant::now();
            detach = scanner.feed(&read, &mut keys);
        }
        detach |= closed;
        if scanner.has_pending() && typed_at.elapsed() >= ESC_WAIT {
            scanner.flush(&mut keys);
        }
        if !keys.is_empty() {
            send(&mut to_host, ClientMsg::Input(keys));
        }
        if detach {
            send(&mut to_host, ClientMsg::Detach);
            flush_until(&mut to_host, host, Instant::now() + DETACH_WAIT);
            return Ok(AttachEnd::Detached);
        }
    }
}

static WINCH_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn on_sigwinch(_: libc::c_int) {
    // SAFETY: `write` is async-signal-safe. A full nonblocking pipe already signals a resize.
    unsafe {
        libc::write(WINCH_FD.load(Ordering::Relaxed), b"w".as_ptr().cast(), 1);
    }
}

/// Turns `SIGWINCH` into bytes in a pipe, and gives the signal back to its former handler.
struct SigwinchGuard {
    reader: PipeReader,
    _writer: PipeWriter,
    former: libc::sigaction,
}

impl SigwinchGuard {
    fn install() -> Result<Self> {
        let (reader, writer) = io::pipe().context("creating a pipe for SIGWINCH")?;
        std::mem::forget(Nonblocking::new(writer.as_raw_fd())?);
        WINCH_FD.store(writer.as_raw_fd(), Ordering::SeqCst);
        // SAFETY: all-zero is a valid `sigaction`, and the handler is async-signal-safe.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_sigwinch as *const () as usize;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            let mut former: libc::sigaction = std::mem::zeroed();
            if libc::sigaction(libc::SIGWINCH, &action, &mut former) != 0 {
                return Err(io::Error::last_os_error()).context("watching the terminal size");
            }
            Ok(SigwinchGuard { reader, _writer: writer, former })
        }
    }
}

impl Drop for SigwinchGuard {
    fn drop(&mut self) {
        WINCH_FD.store(-1, Ordering::Relaxed);
        // The handler goes before the pipe it writes to.
        // SAFETY: `former` came from `sigaction`.
        unsafe {
            libc::sigaction(libc::SIGWINCH, &self.former, std::ptr::null_mut());
        }
    }
}

// The detach key: ctrl+<letter>, ctrl+] or ctrl+\ in the raw bytes that go to the program, as the
// legacy control byte, in the kitty keyboard protocol or as xterm modifyOtherKeys.

const ESC: u8 = 0x1b;
const MAX_PENDING: usize = 32;
/// Bracketed paste: the terminal wraps pasted text in these; inside, nothing is a key.
const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";
/// Letters whose control byte is also Ctrl+C, Backspace, Tab, LF or Enter.
const RESERVED: [char; 5] = ['c', 'h', 'i', 'j', 'm'];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DetachKey {
    /// ASCII code point of the key: a lowercase letter, `]` (93) or `\\` (92).
    letter: u8,
}

impl DetachKey {
    /// The one the user set (`[keys] detach`).
    pub fn of(cfg: &crate::config::Config) -> Result<Self> {
        Self::parse(&cfg.keys.detach).context("keys.detach in config.toml")
    }

    /// Parses "ctrl+<letter>" (also "C-<letter>", case-insensitive). Reserved letters are refused.
    pub fn parse(spec: &str) -> Result<Self> {
        let s = spec.trim();
        let lower = s.to_ascii_lowercase();
        let rest = lower.strip_prefix("ctrl+").or_else(|| lower.strip_prefix("c-"));
        let Some(rest) = rest else { bail!("detach key must look like ctrl+<letter>, ctrl+] or ctrl+\\, got '{s}'") };
        let mut chars = rest.chars();
        let (Some(c), None) = (chars.next(), chars.next()) else {
            bail!("detach key must look like ctrl+<letter>, ctrl+] or ctrl+\\, got '{s}'");
        };
        if !(c.is_ascii_lowercase() || c == ']' || c == '\\') {
            bail!("detach key must look like ctrl+<letter>, ctrl+] or ctrl+\\, got '{s}'");
        }
        if RESERVED.contains(&c) {
            bail!("ctrl+{c} is reserved (it is also Ctrl+C, Backspace, Tab, Enter or a newline)");
        }
        Ok(DetachKey { letter: c as u8 })
    }

    pub fn label(&self) -> String {
        format!("ctrl+{}", self.letter as char)
    }

    fn legacy(&self) -> u8 {
        self.letter & 0x1f
    }
}

impl Default for DetachKey {
    fn default() -> Self {
        DetachKey { letter: b']' }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Prefix,
    Detach,
    Release,
    PasteStart,
    NoMatch,
}

struct DetachScanner {
    key: DetachKey,
    pending: Vec<u8>,
    /// Inside a bracketed paste: how much of the end marker has been seen.
    paste: Option<usize>,
}

impl DetachScanner {
    fn new(key: DetachKey) -> Self {
        DetachScanner { key, pending: Vec::new(), paste: None }
    }

    /// Scans raw stdin bytes going to the agent and appends the ones that belong to it to `out`.
    /// Returns true when the detach key was pressed; bytes after it are discarded. A bracketed
    /// paste goes through verbatim: a control byte in pasted text is not the key.
    fn feed(&mut self, input: &[u8], out: &mut Vec<u8>) -> bool {
        for &byte in input {
            let b = byte;
            if let Some(seen) = self.paste {
                out.push(b);
                let seen = if b == PASTE_END[seen] { seen + 1 } else { usize::from(b == ESC) };
                self.paste = (seen < PASTE_END.len()).then_some(seen);
                continue;
            }
            loop {
                if self.pending.is_empty() {
                    if b == self.key.legacy() {
                        return true;
                    }
                    if b == ESC {
                        self.pending.push(b);
                    } else {
                        out.push(b);
                    }
                    break;
                }
                self.pending.push(b);
                match self.verdict() {
                    Verdict::Prefix => break,
                    Verdict::Detach => {
                        self.pending.clear();
                        return true;
                    }
                    Verdict::Release => {
                        self.pending.clear();
                        break;
                    }
                    Verdict::PasteStart => {
                        out.append(&mut self.pending);
                        self.paste = Some(0);
                        break;
                    }
                    Verdict::NoMatch => {
                        if b == ESC {
                            // The new ESC may start a detach sequence of its own.
                            self.pending.pop();
                            out.append(&mut self.pending);
                            continue;
                        }
                        out.append(&mut self.pending);
                        break;
                    }
                }
            }
        }
        false
    }

    /// True while a partial escape sequence that could still become the detach key is buffered.
    fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Releases a buffered partial sequence to `out`.
    fn flush(&mut self, out: &mut Vec<u8>) {
        out.append(&mut self.pending);
    }

    fn verdict(&self) -> Verdict {
        let buf = &self.pending;
        if buf.len() > MAX_PENDING {
            return Verdict::NoMatch;
        }
        if buf.len() == 1 {
            return Verdict::Prefix;
        }
        if PASTE_START.starts_with(buf) {
            return if buf.len() == PASTE_START.len() { Verdict::PasteStart } else { Verdict::Prefix };
        }
        if buf[1] != b'[' {
            return Verdict::NoMatch;
        }
        let body = &buf[2..];
        let Some((&last, params)) = body.split_last() else { return Verdict::Prefix };
        let is_final = matches!(last, 0x40..=0x7e);
        let (params, tail) = if is_final { (params, Some(last)) } else { (body, None) };
        if !params.iter().all(|c| c.is_ascii_digit() || *c == b';' || *c == b':') {
            return Verdict::NoMatch;
        }
        let cp = (self.key.letter as u32).to_string();
        let first_end = params.iter().position(|c| *c == b';' || *c == b':');
        let first = &params[..first_end.unwrap_or(params.len())];
        let first_ok = match first_end {
            None => cp.as_bytes().starts_with(first) || b"27".starts_with(first),
            Some(_) => first == cp.as_bytes() || first == b"27",
        };
        if !first_ok || (first.is_empty() && first_end.is_some()) {
            return Verdict::NoMatch;
        }
        match tail {
            None => Verdict::Prefix,
            Some(b'u') => self.kitty(params),
            Some(b'~') => self.other_keys(params),
            Some(_) => Verdict::NoMatch,
        }
    }

    /// Whether a CSI modifier parameter is exactly ctrl (plus lock bits).
    fn ctrl_only(m: u32) -> bool {
        let bits = m.wrapping_sub(1);
        m >= 1 && bits & 4 != 0 && bits & !(4 | 64 | 128) == 0
    }

    fn kitty(&self, params: &[u8]) -> Verdict {
        let text = std::str::from_utf8(params).unwrap_or("");
        let mut fields = text.split(';');
        let key = fields.next().unwrap_or("");
        let primary = key.split(':').next().unwrap_or("");
        if primary != (self.key.letter as u32).to_string() {
            return Verdict::NoMatch;
        }
        let mods_field = fields.next().unwrap_or("");
        let mut sub = mods_field.split(':');
        let mods = match sub.next().unwrap_or("") {
            "" => 1,
            m => match m.parse::<u32>() {
                Ok(v) => v,
                Err(_) => return Verdict::NoMatch,
            },
        };
        let event = match sub.next() {
            None | Some("") => 1,
            Some(e) => match e.parse::<u32>() {
                Ok(v) => v,
                Err(_) => return Verdict::NoMatch,
            },
        };
        if !Self::ctrl_only(mods) {
            return Verdict::NoMatch;
        }
        match event {
            1 | 2 => Verdict::Detach,
            3 => Verdict::Release,
            _ => Verdict::NoMatch,
        }
    }

    fn other_keys(&self, params: &[u8]) -> Verdict {
        let text = std::str::from_utf8(params).unwrap_or("");
        let f: Vec<&str> = text.split(';').collect();
        if f.len() != 3 || f[0] != "27" || f[2] != (self.key.letter as u32).to_string() {
            return Verdict::NoMatch;
        }
        match f[1].parse::<u32>() {
            Ok(m) if Self::ctrl_only(m) => Verdict::Detach,
            _ => Verdict::NoMatch,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scanner() -> DetachScanner {
        DetachScanner::new(DetachKey::parse("ctrl+b").unwrap())
    }

    /// Feeds `input` whole; returns (detached, forwarded bytes).
    fn run(input: &[u8]) -> (bool, Vec<u8>) {
        let mut s = scanner();
        let mut out = Vec::new();
        let d = s.feed(input, &mut out);
        s.flush(&mut out);
        (d, out)
    }

    /// Feeds `input` one byte at a time.
    fn run_split(input: &[u8]) -> (bool, Vec<u8>) {
        let mut s = scanner();
        let mut out = Vec::new();
        for b in input {
            if s.feed(&[*b], &mut out) {
                return (true, out);
            }
        }
        s.flush(&mut out);
        (false, out)
    }

    fn both(input: &[u8]) -> [(bool, Vec<u8>); 2] {
        [run(input), run_split(input)]
    }

    #[test]
    fn parse_accepts_and_rejects() {
        assert_eq!(DetachKey::parse("ctrl+]").unwrap(), DetachKey::default());
        assert_eq!(DetachKey::parse("Ctrl+]").unwrap().label(), "ctrl+]");
        assert_eq!(DetachKey::parse("C-\\").unwrap().label(), "ctrl+\\");
        assert_eq!(DetachKey::parse("ctrl+\\").unwrap().label(), "ctrl+\\");
        assert_eq!(DetachKey::parse("Ctrl+B").unwrap().label(), "ctrl+b");
        assert_eq!(DetachKey::parse(" C-x ").unwrap().label(), "ctrl+x");
        for bad in ["", "b", "ctrl+", "ctrl+bb", "alt+b", "ctrl+1", "ctrl+c", "ctrl+h", "ctrl+i", "ctrl+j", "ctrl+m", "ctrl+ctrl+b", "ctrl+é", "ctrl+[", "ctrl+^", "ctrl+]]", "ctrl+/"] {
            assert!(DetachKey::parse(bad).is_err(), "{bad}");
        }
        assert_eq!(DetachKey::default().label(), "ctrl+]");
    }

    /// frag's own window reads neither encoding: shift+tab and capitals would be lost in it.
    #[test]
    fn leaving_takes_back_both_key_modes() {
        let reset = String::from_utf8_lossy(RESET);
        for off in ["\x1b[<99u", "\x1b[=0;1u", "\x1b[>4m"] {
            assert!(reset.contains(off), "{off:?}");
        }
    }

    #[test]
    fn legacy_byte() {
        for r in both(b"ab\x02cd") {
            assert_eq!(r, (true, b"ab".to_vec()));
        }
        let mut s = DetachScanner::new(DetachKey::parse("ctrl+x").unwrap());
        let mut out = Vec::new();
        assert!(s.feed(&[0x18], &mut out));
        assert!(!s.feed(&[0x02], &mut out));
        assert_eq!(out, vec![0x02]);
    }

    #[test]
    fn kitty_press_repeat_and_lock_bits() {
        for seq in [
            &b"\x1b[98;5u"[..],
            b"\x1b[98;5:1u",
            b"\x1b[98;5:2u",
            b"\x1b[98;69u",  // ctrl + caps lock
            b"\x1b[98;133u", // ctrl + num lock
            b"\x1b[98:66;5u",
            b"\x1b[98:66:98;5:1u",
            b"\x1b[98;5;2u",
            b"\x1b[98;5:1;98u",
        ] {
            let mut input = b"x".to_vec();
            input.extend_from_slice(seq);
            input.extend_from_slice(b"tail");
            for r in both(&input) {
                assert_eq!(r, (true, b"x".to_vec()), "{:?}", String::from_utf8_lossy(seq));
            }
        }
    }

    #[test]
    fn kitty_release_swallowed() {
        for r in both(b"a\x1b[98;5:3ub") {
            assert_eq!(r, (false, b"ab".to_vec()));
        }
    }

    #[test]
    fn modify_other_keys() {
        for r in both(b"q\x1b[27;5;98~z") {
            assert_eq!(r, (true, b"q".to_vec()));
        }
        for r in both(b"\x1b[27;6;98~") {
            assert_eq!(r, (false, b"\x1b[27;6;98~".to_vec()));
        }
    }

    #[test]
    fn extra_modifiers_do_not_detach() {
        for seq in [
            &b"\x1b[98;6u"[..],  // shift
            b"\x1b[98;7u",       // ctrl+alt
            b"\x1b[98;13u",      // ctrl+super
            b"\x1b[98;1u",       // plain b
            b"\x1b[98u",         // plain b
            b"\x1b[98;3u",       // alt
            b"\x1b[98;5:4u",     // unknown event
            b"\x1b[27;3;98~",
            b"\x1b[27;5;99~",
        ] {
            for r in both(seq) {
                assert_eq!(r, (false, seq.to_vec()), "{:?}", String::from_utf8_lossy(seq));
            }
        }
    }

    #[test]
    fn other_sequences_passthrough_byte_exact() {
        for seq in [
            &b"\x1b[A"[..],
            b"\x1b[1;5A",
            b"\x1b[99;5u",
            b"\x1b[97;5u",
            b"\x1b[200~paste\x1b[201~",
            b"\x1bOP",
            b"\x1b\x02",
            b"\x1b[<0;10;5M",
            b"\x1b[9;5u",
            b"\x1b]0;title\x07",
            b"\x1b\x1b[A",
            b"hello \xc3\xa9 \x03\x01",
        ] {
            for r in both(seq) {
                assert_eq!(r, (false, seq.to_vec()), "{:?}", String::from_utf8_lossy(seq));
            }
        }
    }

    #[test]
    fn esc_then_detach_sequence() {
        for r in both(b"\x1b\x1b[98;5u") {
            assert_eq!(r, (true, vec![0x1b]));
        }
    }

    #[test]
    fn lone_esc_buffered_then_flushed() {
        let mut s = scanner();
        let mut out = Vec::new();
        assert!(!s.feed(&[0x1b], &mut out));
        assert!(out.is_empty());
        assert!(s.has_pending());
        s.flush(&mut out);
        assert_eq!(out, vec![0x1b]);
        assert!(!s.has_pending());
        // partial CSI also flushes verbatim
        assert!(!s.feed(b"\x1b[98;", &mut out));
        assert!(s.has_pending());
        s.flush(&mut out);
        assert_eq!(out, b"\x1b\x1b[98;");
    }

    #[test]
    fn overlong_buffer_forwarded() {
        let mut input = b"\x1b[98:".to_vec();
        input.extend(std::iter::repeat_n(b'1', 40));
        for r in both(&input) {
            assert_eq!(r, (false, input.clone()));
        }
    }

    #[test]
    fn state_reset_after_detach() {
        let mut s = scanner();
        let mut out = Vec::new();
        assert!(!s.feed(b"\x1b[98;", &mut out));
        assert!(s.feed(b"5u", &mut out));
        assert!(!s.has_pending());
        assert!(!s.feed(b"ok", &mut out));
        assert_eq!(out, b"ok");
    }

    #[test]
    fn bracketed_paste_is_forwarded_verbatim() {
        let paste = b"a\x1b[200~x\x02y\x1b[98;5uz\x1b\x1b[201~";
        for r in both(paste) {
            assert_eq!(r, (false, paste.to_vec()));
        }
        // After the paste the key works again.
        let mut input = paste.to_vec();
        input.extend_from_slice(b"k\x02rest");
        let mut expect = paste.to_vec();
        expect.push(b'k');
        for r in both(&input) {
            assert_eq!(r, (true, expect.clone()));
        }
    }

    #[test]
    fn paste_markers_split_across_chunks() {
        let mut s = scanner();
        let mut out = Vec::new();
        for chunk in [&b"\x1b[2"[..], b"00", b"~pa\x02", b"ste\x1b[20", b"1", b"~", b"\x02"] {
            if s.feed(chunk, &mut out) {
                assert_eq!(out, b"\x1b[200~pa\x02ste\x1b[201~");
                return;
            }
        }
        panic!("detach key after the paste was not seen: {out:?}");
    }

    #[test]
    fn paste_end_outside_a_paste_and_near_misses_pass_through() {
        for seq in [&b"\x1b[201~"[..], b"\x1b[20~", b"\x1b[2~", b"\x1b[200;5~"] {
            for r in both(seq) {
                assert_eq!(r, (false, seq.to_vec()), "{:?}", String::from_utf8_lossy(seq));
            }
        }
    }

    #[test]
    fn other_ctrl_letters_passthrough() {
        let (d, out) = run(&[0x01, 0x03, 0x04, 0x0d]);
        assert!(!d);
        assert_eq!(out, vec![0x01, 0x03, 0x04, 0x0d]);
    }

    /// Runs `input` through a scanner for `spec`, whole and byte by byte.
    fn run_key(spec: &str, input: &[u8]) -> [(bool, Vec<u8>); 2] {
        let key = DetachKey::parse(spec).unwrap();
        let mut res = Vec::new();
        for split in [false, true] {
            let mut s = DetachScanner::new(key);
            let mut out = Vec::new();
            let mut det = false;
            let chunks: Vec<&[u8]> = if split { input.chunks(1).collect() } else { vec![input] };
            for c in chunks {
                if s.feed(c, &mut out) {
                    det = true;
                    break;
                }
            }
            if !det {
                s.flush(&mut out);
            }
            res.push((det, out));
        }
        [res.remove(0), res.remove(0)]
    }

    #[test]
    fn symbol_keys_all_encodings() {
        for (spec, byte, cp) in [("ctrl+]", 0x1du8, 93u32), ("ctrl+\\", 0x1c, 92)] {
            let detach: Vec<Vec<u8>> = vec![
                vec![byte],
                format!("\x1b[{cp};5u").into_bytes(),
                format!("\x1b[{cp};5:1u").into_bytes(),
                format!("\x1b[{cp};5:2u").into_bytes(),
                format!("\x1b[{cp};69u").into_bytes(),
                format!("\x1b[{cp};133u").into_bytes(),
                format!("\x1b[27;5;{cp}~").into_bytes(),
            ];
            for seq in detach {
                let mut input = b"x".to_vec();
                input.extend_from_slice(&seq);
                input.extend_from_slice(b"tail");
                for r in run_key(spec, &input) {
                    assert_eq!(r, (true, b"x".to_vec()), "{spec} {:?}", String::from_utf8_lossy(&seq));
                }
            }
            // Release is swallowed.
            let rel = format!("a\x1b[{cp};5:3ub");
            for r in run_key(spec, rel.as_bytes()) {
                assert_eq!(r, (false, b"ab".to_vec()), "{spec}");
            }
            // Extra modifiers, plain key and the other symbol pass through.
            let other = if cp == 93 { 92 } else { 93 };
            for seq in [
                format!("\x1b[{cp};6u"),
                format!("\x1b[{cp};7u"),
                format!("\x1b[{cp};1u"),
                format!("\x1b[{cp}u"),
                format!("\x1b[27;3;{cp}~"),
                format!("\x1b[{other};5u"),
                format!("\x1b[27;5;{other}~"),
            ] {
                for r in run_key(spec, seq.as_bytes()) {
                    assert_eq!(r, (false, seq.clone().into_bytes()), "{spec} {seq:?}");
                }
            }
            for r in run_key(spec, &[if byte == 0x1d { 0x1c } else { 0x1d }]) {
                assert!(!r.0, "{spec}");
            }
            // Pasted text is not the key.
            let paste = format!("\x1b[200~a{}b\x1b[{cp};5u\x1b[201~", byte as char);
            for r in run_key(spec, paste.as_bytes()) {
                assert_eq!(r, (false, paste.clone().into_bytes()), "{spec}");
            }
            // Split chunks.
            let mut s = DetachScanner::new(DetachKey::parse(spec).unwrap());
            let mut out = Vec::new();
            let head = format!("\x1b[{cp};");
            assert!(!s.feed(head.as_bytes(), &mut out));
            assert!(s.has_pending());
            assert!(s.feed(b"5u", &mut out));
            assert!(out.is_empty());
        }
    }
}
