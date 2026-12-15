//! One startup query, before crossterm takes over stdin.
use super::theme;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::io::{self, Write};
use std::os::fd::RawFd;
use std::time::{Duration, Instant};

const OSC: &[u8] = b"\x1b]11;";
const SGR_MOUSE: &[u8] = b"\x1b[<";
const DA: &[u8] = b"\x1b[?";

fn truecolor(term: &str, color: &str) -> bool {
    term != "dumb" && (color.contains("truecolor") || color.contains("24bit")
        || term.contains("direct") || term.contains("truecolor"))
}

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
    Background(Option<[u8; 3]>),
    End,
    Input,
}

fn is_reply_prefix(bytes: &[u8]) -> bool {
    bytes.starts_with(OSC) || bytes.starts_with(DA) || bytes.starts_with(SGR_MOUSE)
}

// Use the same framing on both sides of the raw input / key event boundary.
fn classify(bytes: &[u8]) -> Reply {
    if let Some(body) = bytes.strip_prefix(OSC) {
        if let Some(value) = body.strip_suffix(b"\x07").or_else(|| body.strip_suffix(b"\x1b\\")) {
            return Reply::Background(rgb(value));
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
    } else if OSC.starts_with(bytes) || DA.starts_with(bytes) {
        return Reply::Pending;
    }
    Reply::Input
}

#[derive(Default)]
pub(super) struct Startup {
    pub keys: Vec<KeyEvent>,
    pub late: Option<LateReplyFilter>,
}

pub(super) fn probe() -> Startup {
    let var = |name| std::env::var(name).unwrap_or_default().to_ascii_lowercase();
    if !theme::colored() || !truecolor(&var("TERM"), &var("COLORTERM")) {
        return Startup::default();
    }
    let mut out = io::stdout().lock();
    let _ = out.write_all(b"\x1b]11;?\x07\x1b[c").and_then(|_| out.flush());
    let (color, startup) = read_reply(libc::STDIN_FILENO);
    if let Some(rgb) = color { theme::set_chat_background(rgb); }
    startup
}

fn read_reply(fd: RawFd) -> (Option<[u8; 3]>, Startup) {
    let deadline = Instant::now() + Duration::from_millis(100);
    let mut poll = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    let mut input = Vec::new();
    let mut pending = Vec::new();
    let mut color = None;
    let mut done = false;
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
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
        // An unterminated OSC can be followed directly by the DA1 marker.
        if byte == b'[' && pending.starts_with(OSC) && pending.ends_with(b"\x1b") {
            pending.truncate(1);
        }
        pending.push(byte);
        match classify(&pending) {
            Reply::Pending => continue,
            Reply::End => { done = true; break; }
            Reply::Mouse => {}
            Reply::Background(value) => color = value,
            Reply::Input => {
                // Never spill an already-identified OSC 11 / DA1 reply into user input.
                let was_reply = is_reply_prefix(&pending);
                // A new ESC can start a reply immediately after an ordinary Escape key.
                if byte == 27 { pending.pop(); }
                if was_reply {
                    let keep_byte = byte != 27 && !(0x20..=0x7e).contains(&byte);
                    pending.clear();
                    if keep_byte { input.push(byte); }
                } else {
                    input.append(&mut pending);
                }
                if byte == 27 { pending.push(byte); }
                continue;
            }
        }
        pending.clear();
    }
    let late = (!done).then(|| LateReplyFilter {
        held: if is_reply_prefix(&pending) { Vec::new() } else { startup_keys(&pending) },
        pending,
    });
    (color, Startup { keys: startup_keys(&input), late })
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

pub(super) struct LateReplyFilter {
    pending: Vec<u8>,
    held: Vec<KeyEvent>,
}

impl LateReplyFilter {
    // Crossterm normally consumes DA1 itself. OSC and ST arrive as Alt+] and Alt+\,
    // or as separate Escape and character events when split across reads.
    pub fn feed(&mut self, key: KeyEvent, keys: &mut Vec<KeyEvent>) -> bool {
        let was_reply = is_reply_prefix(&self.pending);
        if matches!(key.code, KeyCode::Char('[')) && key.modifiers.is_empty()
            && self.pending.starts_with(OSC) && self.pending.ends_with(b"\x1b")
        {
            // An unterminated OSC can be followed directly by the DA1 marker.
            self.pending.truncate(1);
            self.held.clear();
        }
        let start = self.pending.len();
        match (key.code, key.modifiers) {
            (KeyCode::Char(c @ (']' | '[' | '\\')), KeyModifiers::ALT) => self.pending.extend([27, c as u8]),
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
            Reply::Mouse | Reply::Background(_) => self.held.clear(),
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
    fn terminal_capabilities() {
        assert!(truecolor("xterm-direct", ""));
        assert!(truecolor("tmux-truecolor", ""));
        assert!(truecolor("xterm", "24bit"));
        assert!(truecolor("", "truecolor"));
        assert!(!truecolor("dumb", "truecolor"));
        assert!(!truecolor("xterm-256color", ""));
    }

    #[test]
    fn background_channels() {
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
            let (color, startup) = read_reply(rx.as_raw_fd());
            assert_eq!(color, Some([18, 171, 52]));
            assert!(startup.late.is_none());
            assert_eq!(startup.keys, [KeyCode::Char('é').into(), KeyCode::Up.into(), KeyCode::Char('q').into()]);
            drop(tx);
            let mut rest = [0];
            rx.read_exact(&mut rest).unwrap();
            assert_eq!(rest, [b'!']);
        }
        let (rx, mut tx) = io::pipe().unwrap();
        tx.write_all(b"\x1b]11;rgb:invalid\x1b[?1;2c").unwrap();
        let (color, startup) = read_reply(rx.as_raw_fd());
        assert!(color.is_none() && startup.late.is_none() && startup.keys.is_empty());
        assert!(matches!(classify(b"\x1b[?1;2"), Reply::Pending));
        assert!(matches!(classify(b"\x1b[?1;2c"), Reply::End));
        assert!(matches!(classify(b"\x1b[1;2c"), Reply::Input));
        assert!(matches!(classify(b"\x1b]11;rgb:bad\x07"), Reply::Background(None)));
    }

    #[test]
    fn silent_terminal_is_bounded() {
        let (rx, _tx) = io::pipe().unwrap();
        let start = Instant::now();
        let (color, startup) = read_reply(rx.as_raw_fd());
        assert!((Duration::from_millis(80)..Duration::from_millis(250)).contains(&start.elapsed()));
        assert!(color.is_none());
        assert!(startup.late.is_some());
    }

    #[test]
    fn late_replies_at_every_byte_boundary() {
        for end in ["\x07", "\x1b\\"] {
            let reply = format!("\x1b[<32;24;6M\x1b]11;rgb:aaaa/1234/5678{end}\x1b[?62;4;6c");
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
        let (color, startup) = read_reply(rx.as_raw_fd());
        assert!(color.is_none() && startup.late.is_none());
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
