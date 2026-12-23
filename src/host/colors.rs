//! The colors of the user's terminal (OSC 10 foreground, 11 background, 12 cursor): asked once per
//! process, before anything else reads the keyboard, and handed to the hosts, which answer an
//! agent's color queries with them.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::io::{self, IsTerminal, Write};
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// In the order of OSC 10, 11 and 12.
const OSC: [&[u8]; 3] = [b"\x1b]10;", b"\x1b]11;", b"\x1b]12;"];
const COLOR_QUERY: &[u8] = b"\x1b]10;?\x07\x1b]11;?\x07\x1b]12;?\x07";
/// Whether the terminal takes pictures of the kitty protocol.
const PICTURE_QUERY: &[u8] = b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\";
/// Every terminal answers it, so it ends the replies.
const END_QUERY: &[u8] = b"\x1b[c";
const SGR_MOUSE: &[u8] = b"\x1b[<";
const DA: &[u8] = b"\x1b[?";
const PICTURE: &[u8] = b"\x1b_G";

/// Foreground, background and cursor color; `None` where the terminal did not say.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Colors(pub [Option<[u8; 3]>; 3]);

impl Colors {
    /// Three fields of `rrggbb` or `-`, for the command line of a host.
    pub(crate) fn to_arg(self) -> String {
        self.0.map(|c| c.map_or_else(|| "-".into(), |[r, g, b]| format!("{r:02x}{g:02x}{b:02x}"))).join(",")
    }

    pub fn from_arg(arg: &str) -> Self {
        let mut fields = arg.split(',').map(|f| {
            let n = u32::from_str_radix(f, 16).ok().filter(|_| f.len() == 6)?;
            let [_, r, g, b] = n.to_be_bytes();
            Some([r, g, b])
        });
        Colors(std::array::from_fn(|_| fields.next().flatten()))
    }

    /// Takes over what `newer` knows; the rest stays.
    pub(crate) fn update(&mut self, newer: Colors) {
        for (old, new) in self.0.iter_mut().zip(newer.0) {
            *old = new.or(*old);
        }
    }
}

/// Only kitty and ghostty place pictures at the characters frag writes. Others say yes to the question and draw boxes,
/// and tmux takes it for a title.
fn may_draw(var: impl Fn(&str) -> Option<String>) -> bool {
    let is = |name: &str, values: &[&str]| var(name).is_some_and(|value| values.contains(&value.as_str()));
    var("TMUX").is_none() && var("HERDR_ENV").is_none()
        && (is("TERM", &["xterm-kitty", "xterm-ghostty"]) || is("TERM", &["xterm-256color"]) && is("TERM_PROGRAM", &["ghostty"]))
}

static KNOWN: OnceLock<Colors> = OnceLock::new();
static PICTURES: AtomicBool = AtomicBool::new(false);

/// The terminal said that it draws pictures.
pub fn draws_pictures() -> bool { PICTURES.load(Ordering::Relaxed) }

/// What this process's terminal said, nothing before `probe`.
pub fn known() -> Colors {
    KNOWN.get().copied().unwrap_or_default()
}

/// Stands in for a terminal that said its colors.
#[cfg(test)]
pub(crate) fn pretend(colors: Colors) { let _ = KNOWN.set(colors); }

fn rgb(reply: &[u8]) -> Option<[u8; 3]> {
    let mut parts = std::str::from_utf8(reply).ok()?.strip_prefix("rgb:")?.split('/');
    let mut result = [0; 3];
    for channel in &mut result {
        let s = parts.next()?;
        if !(1..=4).contains(&s.len()) || !s.bytes().all(|b| b.is_ascii_hexdigit()) { return None; }
        let max = (1 << (4 * s.len())) - 1;
        *channel = ((u32::from_str_radix(s, 16).ok()? * 255 + max / 2) / max) as u8;
    }
    parts.next().is_none().then_some(result)
}

enum Reply {
    Mouse,
    Pending,
    Color(usize, Option<[u8; 3]>),
    Picture(bool),
    End,
    Input,
}

/// Which color a reply is about, and its text after the number.
fn color_reply(bytes: &[u8]) -> Option<(usize, &[u8])> {
    OSC.iter().enumerate().find_map(|(i, osc)| Some((i, bytes.strip_prefix(*osc)?)))
}

fn is_reply_prefix(bytes: &[u8]) -> bool {
    color_reply(bytes).is_some() || bytes.starts_with(DA) || bytes.starts_with(SGR_MOUSE) || bytes.starts_with(PICTURE)
}

// Use the same framing on both sides of the raw input / key event boundary.
fn classify(bytes: &[u8]) -> Reply {
    if let Some((slot, body)) = color_reply(bytes) {
        if let Some(value) = body.strip_suffix(b"\x07").or_else(|| body.strip_suffix(b"\x1b\\")) {
            return Reply::Color(slot, rgb(value));
        }
        let content = body.strip_suffix(b"\x1b").unwrap_or(body);
        if body.len() <= 64 && content.iter().all(|b| (0x20..=0x7e).contains(b)) {
            return Reply::Pending;
        }
    } else if let Some(body) = bytes.strip_prefix(DA) {
        if body.ends_with(b"c") { return Reply::End; }
        if body.len() <= 256 && body.iter().all(|b| b.is_ascii_digit() || *b == b';') {
            return Reply::Pending;
        }
    } else if let Some(body) = bytes.strip_prefix(SGR_MOUSE) {
        // A report may already be queued when the previous terminal owner released the mouse.
        if body.ends_with(b"M") || body.ends_with(b"m") { return Reply::Mouse; }
        if body.len() <= 32 && body.iter().all(|b| b.is_ascii_digit() || *b == b';') {
            return Reply::Pending;
        }
    } else if let Some(body) = bytes.strip_prefix(PICTURE) {
        if let Some(said) = body.strip_suffix(b"\x1b\\") { return Reply::Picture(said.ends_with(b";OK")); }
        let content = body.strip_suffix(b"\x1b").unwrap_or(body);
        if body.len() <= 256 && content.iter().all(|b| (0x20..=0x7e).contains(b)) { return Reply::Pending; }
    } else if OSC.iter().any(|osc| osc.starts_with(bytes)) || DA.starts_with(bytes) || PICTURE.starts_with(bytes) {
        return Reply::Pending;
    }
    Reply::Input
}

#[derive(Default)]
pub struct Startup {
    pub keys: Vec<KeyEvent>,
    pub late: Option<LateReplyFilter>,
}

/// Asks the terminal, in raw mode, for its colors. It ends with the answer to the device query, so
/// a terminal that answers costs no wait and a silent one 100 ms. Also returns what was typed
/// meanwhile. Does nothing without a terminal, or a second time.
pub fn probe() -> Startup {
    if !ask() {
        return Startup::default();
    }
    let (colors, startup) = read_reply(libc::STDIN_FILENO);
    let _ = KNOWN.set(colors);
    startup
}

/// `probe` for a window that only attaches: what was typed meanwhile, and an answer that is late,
/// are left for the attach (`take_ahead`).
pub fn probe_for_agent() {
    if ask() {
        let (colors, read) = read_raw(libc::STDIN_FILENO);
        let _ = KNOWN.set(colors);
        *AHEAD.lock().unwrap_or_else(PoisonError::into_inner) = Some(Ahead::of(read));
    }
}

/// Sends the query, unless there is no terminal to ask or its answer is known.
fn ask() -> bool {
    let dumb = std::env::var_os("TERM").is_some_and(|t| t == "dumb");
    if KNOWN.get().is_some() || dumb || !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return false;
    }
    let mut out = io::stdout().lock();
    let picture = if may_draw(|name| std::env::var(name).ok()) { PICTURE_QUERY } else { b"" };
    let _ = out.write_all(&[COLOR_QUERY, picture, END_QUERY].concat()).and_then(|_| out.flush());
    true
}

/// What the terminal sent while it was asked, apart from its answers.
#[derive(Default)]
struct Read {
    input: Vec<u8>,
    /// The start of something that has not ended.
    pending: Vec<u8>,
    /// The answer to the device query came: nothing more is on the way.
    done: bool,
}

/// Takes one byte of the terminal's input: an answer goes to `colors`, anything else to `input`
/// once it is known not to be one. True at the end of the last answer.
fn step(pending: &mut Vec<u8>, byte: u8, input: &mut Vec<u8>, colors: &mut Colors) -> bool {
    // An unterminated OSC can be followed directly by the DA1 marker.
    if byte == b'[' && color_reply(pending).is_some() && pending.ends_with(b"\x1b") {
        pending.truncate(1);
    }
    pending.push(byte);
    match classify(pending) {
        Reply::Pending => return false,
        Reply::End => {
            pending.clear();
            return true;
        }
        Reply::Mouse => {}
        Reply::Color(slot, value) => colors.0[slot] = value,
        Reply::Picture(yes) => PICTURES.store(yes, Ordering::Relaxed),
        Reply::Input => {
            // Never spill an already-identified color or DA1 reply into user input.
            let was_reply = is_reply_prefix(pending);
            // A new ESC can start a reply immediately after an ordinary Escape key.
            if byte == 27 { pending.pop(); }
            if was_reply {
                let keep_byte = byte != 27 && !(0x20..=0x7e).contains(&byte);
                pending.clear();
                if keep_byte { input.push(byte); }
            } else {
                input.append(pending);
            }
            if byte == 27 { pending.push(byte); }
            return false;
        }
    }
    pending.clear();
    false
}

fn read_raw(fd: RawFd) -> (Colors, Read) {
    let deadline = Instant::now() + Duration::from_millis(100);
    let mut poll = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    let mut read_so_far = Read::default();
    let mut colors = Colors::default();
    while !read_so_far.done && let Some(left) = deadline.checked_duration_since(Instant::now()) {
        // Read one byte so keys after DA1 stay in the terminal for crossterm.
        let mut byte = 0u8;
        let timeout = left.as_millis().clamp(1, i32::MAX as u128) as i32;
        let ready = unsafe { libc::poll(&mut poll, 1, timeout) };
        if ready < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted { continue; }
            break;
        }
        if ready == 0 { break; }
        let read = unsafe { libc::read(fd, (&mut byte as *mut u8).cast(), 1) };
        if read < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted { continue; }
            break;
        }
        if read != 1 { break; }
        read_so_far.done = step(&mut read_so_far.pending, byte, &mut read_so_far.input, &mut colors);
    }
    (colors, read_so_far)
}

fn read_reply(fd: RawFd) -> (Colors, Startup) {
    let (colors, Read { input, pending, done }) = read_raw(fd);
    let late = (!done).then(|| LateReplyFilter {
        held: if is_reply_prefix(&pending) { Vec::new() } else { startup_keys(&pending) },
        pending,
    });
    (colors, Startup { keys: startup_keys(&input), late })
}

/// How long an answer that is late may still be on its way to an attach.
const LATE: Duration = Duration::from_secs(2);

/// What `probe_for_agent` read and the attach that follows still has to handle.
pub(crate) struct Ahead {
    /// Typed while the terminal was asked: the program's.
    pub(crate) typed: Vec<u8>,
    /// While an answer is still to come: what of it is here.
    late: Option<Vec<u8>>,
    until: Instant,
}

static AHEAD: Mutex<Option<Ahead>> = Mutex::new(None);

impl Ahead {
    fn of(read: Read) -> Self {
        Ahead { typed: read.input, late: (!read.done).then_some(read.pending), until: Instant::now() + LATE }
    }

    /// The part of the terminal's input that is the user's.
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let Some(mut pending) = self.late.take() else { return bytes.to_vec() };
        if Instant::now() >= self.until {
            if !is_reply_prefix(&pending) { out = pending; }
            out.extend_from_slice(bytes);
            return out;
        }
        let mut colors = Colors::default();
        for (i, &byte) in bytes.iter().enumerate() {
            if step(&mut pending, byte, &mut out, &mut colors) {
                out.extend_from_slice(&bytes[i + 1..]);
                return out;
            }
        }
        // The Escape key comes alone; an answer does not stop right after its first byte.
        if bytes == [27] && pending == [27] {
            out.append(&mut pending);
        }
        self.late = Some(pending);
        out
    }
}

/// What the last `probe_for_agent` left for this attach.
pub(crate) fn take_ahead() -> Option<Ahead> {
    let mut ahead = AHEAD.lock().unwrap_or_else(PoisonError::into_inner).take()?;
    ahead.until = Instant::now() + LATE;
    Some(ahead)
}

// Plain text, controls and navigation typed before or between the two replies.
fn startup_keys(input: &[u8]) -> Vec<KeyEvent> {
    let text = String::from_utf8_lossy(input);
    let mut chars = text.chars();
    let mut keys = Vec::new();
    while let Some(c) = chars.next() {
        let key = match c {
            '\x1b' => {
                match chars.as_str().as_bytes() {
                    [b'[' | b'O', dir @ (b'A'..=b'D' | b'F' | b'H'), ..] => {
                        chars.nth(1);
                        match dir {
                            b'A' => KeyCode::Up, b'B' => KeyCode::Down,
                            b'C' => KeyCode::Right, b'D' => KeyCode::Left,
                            b'F' => KeyCode::End, _ => KeyCode::Home,
                        }.into()
                    }
                    [b'[', n @ b'1'..=b'6', b'~', ..] => {
                        chars.nth(2);
                        [KeyCode::Home, KeyCode::Insert, KeyCode::Delete, KeyCode::End,
                            KeyCode::PageUp, KeyCode::PageDown][(n - b'1') as usize].into()
                    }
                    _ => match chars.next() {
                        Some(c) => KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT),
                        None => KeyCode::Esc.into(),
                    },
                }
            }
            '\r' => KeyCode::Enter.into(),
            '\t' => KeyCode::Tab.into(),
            '\x7f' => KeyCode::Backspace.into(),
            '\x01'..='\x1a' => KeyEvent::new(KeyCode::Char((c as u8 + 96) as char), KeyModifiers::CONTROL),
            _ => KeyEvent::new(KeyCode::Char(c), if c.is_uppercase() { KeyModifiers::SHIFT } else { KeyModifiers::NONE }),
        };
        keys.push(key);
    }
    keys
}

pub struct LateReplyFilter {
    pending: Vec<u8>,
    held: Vec<KeyEvent>,
}

impl LateReplyFilter {
    // Crossterm normally consumes DA1 itself. OSC and ST arrive as Alt+] and Alt+\,
    // or as separate Escape and character events when split across reads.
    pub fn feed(&mut self, key: KeyEvent, keys: &mut Vec<KeyEvent>) -> bool {
        let was_reply = is_reply_prefix(&self.pending);
        if matches!(key.code, KeyCode::Char('[')) && key.modifiers.is_empty()
            && color_reply(&self.pending).is_some() && self.pending.ends_with(b"\x1b")
        {
            // An unterminated OSC can be followed directly by the DA1 marker.
            self.pending.truncate(1);
            self.held.clear();
        }
        let start = self.pending.len();
        match (key.code, key.modifiers) {
            (KeyCode::Char(c @ (']' | '[' | '\\' | '_')), KeyModifiers::ALT) => self.pending.extend([27, c as u8]),
            (KeyCode::Esc, _) => self.pending.push(27),
            (KeyCode::Char('g'), KeyModifiers::CONTROL) => self.pending.push(7),
            (KeyCode::Char(c), m) if c.is_ascii() && (m - KeyModifiers::SHIFT).is_empty() => self.pending.push(c as u8),
            _ => self.pending.push(0xff),
        }
        match classify(&self.pending) {
            Reply::Pending => {
                if is_reply_prefix(&self.pending) { self.held.clear(); } else { self.held.push(key); }
                return false;
            }
            Reply::End => { self.held.clear(); return true; }
            Reply::Picture(yes) => {
                PICTURES.store(yes, Ordering::Relaxed);
                self.held.clear();
            }
            Reply::Mouse | Reply::Color(..) => self.held.clear(),
            Reply::Input => {
                if was_reply { self.held.clear(); } else { keys.append(&mut self.held); }
                if start > 0 && self.pending[start] == 27 {
                    self.pending.clear();
                    return self.feed(key, keys);
                }
                if !was_reply || self.pending[start] == 0xff {
                    keys.push(key);
                }
            }
        }
        self.pending.clear();
        false
    }

    pub fn expire(self, keys: &mut Vec<KeyEvent>) {
        if !is_reply_prefix(&self.pending) {
            keys.extend(self.held);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    #[test]
    fn the_three_colors_and_their_argument() {
        let (rx, mut tx) = io::pipe().unwrap();
        tx.write_all(b"\x1b]10;rgb:1010/2020/3030\x07\x1b]11;rgb:ef/f1/f5\x1b\\\x1b]12;rgb:a/b/c\x07\x1b[?62c").unwrap();
        let (colors, startup) = read_reply(rx.as_raw_fd());
        assert_eq!(colors, Colors([Some([16, 32, 48]), Some([239, 241, 245]), Some([170, 187, 204])]));
        assert!(startup.keys.is_empty() && startup.late.is_none());
        assert_eq!(colors.to_arg(), "102030,eff1f5,aabbcc");
        assert_eq!(Colors::from_arg(&colors.to_arg()), colors);
        let one = Colors::from_arg("-,000001,-");
        assert_eq!(one, Colors([None, Some([0, 0, 1]), None]));
        assert_eq!(Colors::from_arg(""), Colors::default());
        let mut merged = colors;
        merged.update(one);
        assert_eq!(merged, Colors([colors.0[0], one.0[1], colors.0[2]]));
    }

    #[test]
    fn only_terminals_that_place_pictures_are_asked() {
        let of = |vars: &'static [(&str, &str)]| may_draw(|name| vars.iter().find(|(known, _)| *known == name).map(|(_, value)| value.to_string()));
        assert!(of(&[("TERM", "xterm-kitty")]) && of(&[("TERM", "xterm-ghostty")]));
        assert!(of(&[("TERM", "xterm-256color"), ("TERM_PROGRAM", "ghostty")]));
        for vars in [&[("TERM", "xterm-256color"), ("TERM_PROGRAM", "WezTerm")][..], &[("TERM", "tmux-256color"), ("TERM_PROGRAM", "ghostty")],
            &[("TERM", "xterm-ghostty"), ("TMUX", "/tmp/tmux")], &[("TERM", "xterm-ghostty"), ("HERDR_ENV", "1")], &[]] { assert!(!of(vars)); }
    }

    #[test]
    fn color_channels() {
        for value in ["rgb:f/8/0", "rgb:ff/88/00", "rgb:FFF/888/000", "rgb:ffff/8888/0000"] {
            assert_eq!(rgb(value.as_bytes()), Some([255, 136, 0]));
        }
        for value in ["", "ff/88/00", "rgb:0/0", "rgb:0//0", "rgb:0/0/0/0", "rgb:gg/0/0",
                      "rgb:0/0/+1", "rgb:12345/0/0", "rgb:0/0/0x"] {
            assert_eq!(rgb(value.as_bytes()), None);
        }
    }

    #[test]
    fn probe_preserves_surrounding_keys_and_stops_at_da1() {
        use std::io::Read;
        for osc in ["\x1b]11;rgb:12/Ab/34\x07", "\x1b]11;rgb:1212/abab/3434\x1b\\"] {
            let (mut rx, mut tx) = io::pipe().unwrap();
            write!(tx, "é\x1b[A\x1b[<0;2;3M\x1b[<32;42;18M{osc}\x1b[<0;2;3mq\x1b[?1;2c!").unwrap();
            let (colors, startup) = read_reply(rx.as_raw_fd());
            assert_eq!(colors.0, [None, Some([18, 171, 52]), None]);
            assert!(startup.late.is_none());
            assert_eq!(startup.keys, [KeyCode::Char('é').into(), KeyCode::Up.into(), KeyCode::Char('q').into()]);
            drop(tx);
            let mut rest = [0];
            rx.read_exact(&mut rest).unwrap();
            assert_eq!(rest, [b'!']);
        }
        let (rx, mut tx) = io::pipe().unwrap();
        tx.write_all(b"\x1b]11;rgb:invalid\x1b[?1;2c").unwrap();
        let (colors, startup) = read_reply(rx.as_raw_fd());
        assert!(colors == Colors::default() && startup.late.is_none() && startup.keys.is_empty());
        assert!(matches!(classify(b"\x1b[?1;2"), Reply::Pending));
        assert!(matches!(classify(b"\x1b[?1;2c"), Reply::End));
        assert!(matches!(classify(b"\x1b[1;2c"), Reply::Input));
        assert!(matches!(classify(b"\x1b]11;rgb:bad\x07"), Reply::Color(1, None)));
    }

    #[test]
    fn silent_terminal_is_bounded() {
        let (rx, _tx) = io::pipe().unwrap();
        let start = Instant::now();
        let (colors, startup) = read_reply(rx.as_raw_fd());
        assert!((Duration::from_millis(80)..Duration::from_millis(250)).contains(&start.elapsed()));
        assert!(colors == Colors::default());
        assert!(startup.late.is_some());
    }

    #[test]
    fn late_replies_at_every_byte_boundary() {
        for end in ["\x07", "\x1b\\"] {
            let reply = format!("\x1b[<32;24;6M\x1b]11;rgb:aaaa/1234/5678{end}\x1b_Gi=31;OK\x1b\\\x1b[?62;4;6c");
            for split in 0..reply.len() {
                let (rx, mut tx) = io::pipe().unwrap();
                write!(tx, "x{}", &reply[..split]).unwrap();
                drop(tx); // End the raw read at this byte without waiting 100 ms per case.
                let Startup { mut keys, late } = read_reply(rx.as_raw_fd()).1;
                let mut filter = late.unwrap();
                let mut done = false;
                for key in startup_keys(&reply.as_bytes()[split..]) {
                    assert!(!done);
                    done = filter.feed(key, &mut keys);
                }
                assert!(done);
                assert_eq!(keys, startup_keys(b"x"), "split {split}");
            }
        }
    }

    #[test]
    fn an_attach_gets_the_typed_keys_and_not_the_late_answer() {
        let reply = b"\x1b]11;rgb:aaaa/1234/5678\x07\x1b_Gi=31;ENOTSUPPORTED:no\x1b\\\x1b[?62;4;6c";
        for split in 1..reply.len() {
            let (rx, mut tx) = io::pipe().unwrap();
            tx.write_all(b"x").unwrap();
            tx.write_all(&reply[..split]).unwrap();
            drop(tx);
            let mut ahead = Ahead::of(read_raw(rx.as_raw_fd()).1);
            assert_eq!(ahead.typed, b"x");
            let mut got = ahead.feed(&reply[split..]);
            got.extend(ahead.feed(b"\x1b"));
            got.extend(ahead.feed(b"\x1b[A\x1b[?1;2c"));
            assert_eq!(got, b"\x1b\x1b[A\x1b[?1;2c", "split {split}");
        }
        let mut ahead = Ahead::of(Read { pending: b"\x1b]11;rgb:".to_vec(), ..Default::default() });
        ahead.until = Instant::now();
        assert_eq!(ahead.feed(b"y"), b"y");
    }

    #[test]
    fn separate_escape_events_and_expiry() {
        let mut filter = LateReplyFilter { pending: vec![], held: vec![] };
        let mut keys = vec![];
        for c in "x\x1b]11;rgb:f/f/f\x1b\\y\x1b".chars() {
            let code = if c == '\x1b' { KeyCode::Esc } else { KeyCode::Char(c) };
            assert!(!filter.feed(code.into(), &mut keys));
        }
        filter.expire(&mut keys);
        assert_eq!(keys, startup_keys(b"xy\x1b"));
    }

    #[test]
    fn crossterm_alt_sequences_and_ordinary_keys() {
        let alt = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT);
        for end in [alt('\\'), KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL)] {
            let mut filter = LateReplyFilter { pending: vec![], held: vec![] };
            let mut keys = vec![];
            let ordinary = [KeyCode::Left.into(), alt(']'), KeyCode::Char('x').into()];
            for key in ordinary.into_iter().chain([alt(']')]).chain(startup_keys(b"11;rgb:ff/ee/dd"))
                .chain([end]).chain(ordinary) {
                assert!(!filter.feed(key, &mut keys));
            }
            filter.expire(&mut keys);
            assert_eq!(keys, ordinary.repeat(2));
        }
    }

    #[test]
    fn malformed_or_unterminated_replies_never_leak_and_preserve_real_keys() {
        // An unterminated OSC 11 interrupted by Enter during raw probe must not leak OSC bytes
        // and must preserve the real Enter key before DA1 ends the probe.
        let (rx, mut tx) = io::pipe().unwrap();
        tx.write_all(b"\x1b]11;rgb:12/34\r\x1b[?1;2c").unwrap();
        drop(tx);
        let (colors, startup) = read_reply(rx.as_raw_fd());
        assert!(colors == Colors::default() && startup.late.is_none());
        assert_eq!(startup.keys, [KeyCode::Enter.into()]);

        // Partial OSC 11 handed off to LateReplyFilter followed by a real navigation key:
        // OSC bytes must never leak and the real key must survive.
        let (rx, mut tx) = io::pipe().unwrap();
        tx.write_all(b"\x1b]11;rgb:1a1a/1b").unwrap();
        drop(tx);
        let Startup { mut keys, late } = read_reply(rx.as_raw_fd()).1;
        let mut filter = late.unwrap();
        assert!(!filter.feed(KeyCode::Down.into(), &mut keys));
        assert_eq!(keys, [KeyCode::Down.into()]);

        // Partial OSC 11 handed off to LateReplyFilter that simply expires must not leak bytes.
        let (rx, mut tx) = io::pipe().unwrap();
        tx.write_all(b"\x1b]11;rgb:1a1a/1b").unwrap();
        drop(tx);
        let Startup { mut keys, late } = read_reply(rx.as_raw_fd()).1;
        late.unwrap().expire(&mut keys);
        assert!(keys.is_empty());

        // Unterminated OSC 11 followed directly by DA1 (both separate Esc+[ and Alt+[).
        let alt = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT);
        for da_start in [vec![KeyCode::Esc.into(), KeyCode::Char('[').into()], vec![alt('[')]] {
            let mut filter = LateReplyFilter { pending: b"\x1b]11;rgb:1a1a".to_vec(), held: vec![] };
            let mut keys = vec![];
            let mut done = false;
            for key in da_start.into_iter().chain(startup_keys(b"?62;4c")) {
                assert!(!done);
                done = filter.feed(key, &mut keys);
            }
            assert!(done);
            assert!(keys.is_empty());
        }
    }
}