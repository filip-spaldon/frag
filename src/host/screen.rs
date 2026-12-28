//! What the hosted program shows: a virtual terminal (`vt100`) mirrors its output, so a client that
//! attaches gets the whole screen and the terminal modes the program set. The client shows it
//! inside its own alternate screen, so switches of that screen are left out.

use super::{Colors, RunState};
use std::num::NonZeroU16;

/// More rows or columns than any terminal has; a client cannot make the mirror larger.
const MAX_SIDE: NonZeroU16 = NonZeroU16::new(1000).unwrap();
const MAX_SEQ_BUF: usize = 32 * 1024;
const CLEAR_ALT_HOME: &[u8] = b"\x1b[2J\x1b[H";

/// Takes back what `Tracker::restore` and `vt100` only ever turn on, and a drawing that never ended: the terminal may
/// have it from before.
const MODES_OFF: &[u8] = b"\x1b[?2026l\x1b[<99u\x1b[=0;1u\x1b[>4m\x1b[?9l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1004l\x1b]7501;state=clear\x1b\\";

/// Terminal state `vt100` does not keep: the kitty keyboard flags, modifyOtherKeys and focus reporting, plus
/// whether the agent rang the bell and the answers to its terminal queries.
#[derive(Default)]
struct Tracker {
    /// Flags set with `CSI = n ; m u` while no push is active.
    kitty_base: u16,
    /// `CSI > n u` pushes, the last one is active.
    kitty_stack: Vec<u16>,
    /// xterm's modifyOtherKeys, `CSI > 4 ; n m`.
    other_keys: u16,
    focus: bool,
    bell: bool,
    /// What the user's terminal said; white on black where it said nothing.
    colors: Colors,
    /// The program's own word on what it does (`OSC 7501`), as it was written and as frag reads it.
    report: Vec<u8>,
    said: Option<RunState>,
    /// Replies owned by the mirror. Those query sequences never reach the outer terminal.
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
        if self.other_keys != 0 {
            v.extend_from_slice(format!("\x1b[>4;{}m", self.other_keys).as_bytes());
        }
        if self.focus {
            v.extend_from_slice(b"\x1b[?1004h");
        }
        v.extend_from_slice(&self.report);
        v
    }
}

/// What frag tells a program that asks whether its terminal takes reports of its state.
const TAKES_REPORTS: &[u8] = b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\";

/// The state in a report of `OSC 7501`; `Some(None)` takes the last one back. A report on a part of the program
/// (`id=`) says nothing about the whole.
fn reported(unit: &[u8]) -> Option<Option<RunState>> {
    let body = unit.strip_prefix(b"\x1b]7501;")?;
    let body = body.strip_suffix(b"\x07").or_else(|| body.strip_suffix(b"\x1b\\"))?;
    let mut fields = body.split(|&b| b == b':');
    if fields.clone().any(|field| field.starts_with(b"id=") && field.len() > 3) { return None; }
    match fields.find_map(|field| field.strip_prefix(b"state="))? {
        b"working" => Some(Some(RunState::Works)),
        b"blocked" | b"error" => Some(Some(RunState::NeedsYou)),
        b"idle" | b"done" => Some(Some(RunState::Idle)),
        b"clear" => Some(None),
        _ => None,
    }
}

impl vt100::Callbacks for Tracker {
    fn audible_bell(&mut self, _: &mut vt100::Screen) {
        self.bell = true;
    }

    fn unhandled_osc(&mut self, _: &mut vt100::Screen, params: &[&[u8]]) {
        if params == [&b"7501"[..], b"?"] { return self.replies.extend_from_slice(TAKES_REPORTS); }
        let (slot, unknown) = match params {
            [b"10", b"?"] => (0, [255; 3]),
            [b"11", b"?"] => (1, [0; 3]),
            [b"12", b"?"] => (2, [255; 3]),
            _ => return,
        };
        let [r, g, b] = self.colors.0[slot].unwrap_or(unknown).map(|c| u16::from(c) * 0x101);
        self.replies.extend_from_slice(b"\x1b]");
        self.replies.extend_from_slice(params[0]);
        self.replies.extend_from_slice(format!(";rgb:{r:04x}/{g:04x}/{b:04x}\x1b\\").as_bytes());
    }

    fn unhandled_csi(&mut self, screen: &mut vt100::Screen, i1: Option<u8>, _i2: Option<u8>, params: &[&[u16]], c: char) {
        let param = |i: usize| params.get(i).and_then(|p| p.first().copied());
        match (i1, c) {
            // Primary device attributes: a VT220-class terminal with ANSI color.
            (None, 'c') if param(0).unwrap_or(0) == 0 => self.replies.extend_from_slice(b"\x1b[?62;22c"),
            (Some(b'>'), 'c') if param(0).unwrap_or(0) == 0 => self.replies.extend_from_slice(b"\x1b[>0;0;0c"),
            (None, 'n') if param(0) == Some(5) => self.replies.extend_from_slice(b"\x1b[0n"),
            (prefix @ (None | Some(b'?')), 'n') if param(0) == Some(6) => {
                let (row, col) = screen.cursor_position();
                let prefix = if prefix.is_some() { "?" } else { "" };
                self.replies.extend_from_slice(format!("\x1b[{prefix}{};{}R", row + 1, col + 1).as_bytes());
            }
            (None, 't') if param(0) == Some(18) => {
                let (rows, cols) = screen.size();
                self.replies.extend_from_slice(format!("\x1b[8;{rows};{cols}t").as_bytes());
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
            // Without a value back to the default, without any parameter all of these settings.
            (Some(b'>'), 'm') if matches!(param(0).unwrap_or(0), 0 | 4) => self.other_keys = param(1).unwrap_or(0),
            (Some(b'>'), 'n') if param(0) == Some(4) => self.other_keys = 0,
            (Some(b'?'), 'h' | 'l') if params.iter().any(|p| *p == [1004]) => self.focus = c == 'h',
            _ => {}
        }
    }
}

pub(super) struct Screen {
    parser: vt100::Parser<Tracker>,
    pending: Vec<u8>,
    sequence: Sequence,
    dropping: bool,
    /// Between the end of a full screen and the next one, `output` gives nothing to show: agents write there how to resume.
    left: bool,
    returned: bool,
}

impl Screen {
    pub(super) fn new(rows: u16, cols: u16) -> Self {
        let (rows, cols) = usable_size(rows, cols);
        Screen { parser: vt100::Parser::new_with_callbacks(rows, cols, 0, Tracker::default()), pending: Vec::new(), sequence: Sequence::Ground, dropping: false, left: false, returned: false }
    }

    /// Commits whole characters and sequences to both streams. A paint always represents the
    /// committed prefix, even if a program stalls halfway through writing a sequence.
    pub(super) fn output(&mut self, mut chunk: &[u8]) -> (bool, Vec<u8>, Vec<u8>) {
        let mut shown = Vec::with_capacity(chunk.len());
        let mut replies = Vec::new();
        while let Some((&byte, rest)) = chunk.split_first() {
            if self.sequence == Sequence::Ground && byte.is_ascii() && byte != 0x1b {
                let end = chunk.iter().position(|&b| b == 0x1b || !b.is_ascii()).unwrap_or(chunk.len());
                self.parser.process(&chunk[..end]);
                if !self.left { shown.extend_from_slice(&chunk[..end]); }
                chunk = &chunk[end..];
                continue;
            }
            if matches!(self.sequence, Sequence::Utf8(_)) && !(0x80..=0xbf).contains(&byte) {
                self.commit("�".as_bytes(), &mut shown, &mut replies);
                self.pending.clear();
                self.sequence = Sequence::Ground;
                continue;
            }
            chunk = rest;
            // ESC restarts an unfinished escape, except as part of a string terminator.
            if byte == 0x1b && !matches!(self.sequence, Sequence::String(_) | Sequence::StringEsc(_)) {
                self.pending.clear();
                self.dropping = false;
                self.sequence = Sequence::Ground;
            }
            if self.sequence == Sequence::Ground && byte >= 0x80 && !(0xc2..=0xf4).contains(&byte) {
                self.commit("�".as_bytes(), &mut shown, &mut replies);
                continue;
            }
            let was_string_esc = matches!(self.sequence, Sequence::StringEsc(_));
            self.sequence = self.sequence.next(byte);
            if was_string_esc && byte != b'\\' {
                self.pending.clear();
                // An ESC that ends the string this way is pushed below.
                if byte != 0x1b {
                    self.pending.push(0x1b);
                }
                self.dropping = false;
            }
            if !self.dropping {
                self.pending.push(byte);
                if self.pending.len() > MAX_SEQ_BUF {
                    self.pending.clear();
                    self.dropping = true;
                }
            }
            if self.sequence == Sequence::Ground {
                if !self.dropping {
                    let mut unit = std::mem::take(&mut self.pending);
                    let bytes = if unit.first().is_some_and(|b| *b >= 0x80) && std::str::from_utf8(&unit).is_err() {
                        "�".as_bytes()
                    } else {
                        &unit
                    };
                    self.commit(bytes, &mut shown, &mut replies);
                    unit.clear();
                    self.pending = unit;
                }
                self.dropping = false;
            }
        }
        (std::mem::take(&mut self.parser.callbacks_mut().bell), replies, shown)
    }

    fn commit(&mut self, bytes: &[u8], shown: &mut Vec<u8>, replies: &mut Vec<u8>) {
        let full = self.parser.screen().alternate_screen();
        self.parser.process(bytes);
        match (full, self.parser.screen().alternate_screen()) {
            (true, false) => self.left = true,
            (_, true) if self.left => (self.left, self.returned) = (false, true),
            _ => {}
        }
        if let Some(said) = reported(bytes) {
            let tracker = self.parser.callbacks_mut();
            tracker.said = said;
            tracker.report = if said.is_some() { bytes.to_vec() } else { Vec::new() };
        }
        let answers = &mut self.parser.callbacks_mut().replies;
        if answers.is_empty() {
            if !self.left { filter_alt(bytes, shown); }
        } else {
            replies.append(answers);
        }
    }

    /// The program left its full screen and has not come back. What it writes now is not in `output`.
    pub(super) fn left(&self) -> bool { self.left }

    /// What the program says it does; `None` when it does not say.
    pub(super) fn said(&self) -> Option<RunState> { self.parser.callbacks().said }

    /// From now on `output` has everything again; the client needs a new paint.
    pub(super) fn show_all(&mut self) { self.left = false; }

    /// Whether the program came back to its full screen since the last call: the client needs a new paint.
    pub(super) fn returned(&mut self) -> bool { std::mem::take(&mut self.returned) }

    #[cfg(test)]
    pub(super) fn feed(&mut self, chunk: &[u8]) -> (bool, Vec<u8>) {
        let (bell, replies, _) = self.output(chunk);
        (bell, replies)
    }

    /// The bytes that paint the committed screen and restore the program's terminal modes.
    pub(super) fn paint(&self) -> Vec<u8> {
        let mut out = [MODES_OFF, b"\x1b[r\x1b[0m\x1b[H\x1b[2J"].concat();
        // vt100 formats screen contents and modes, but does not emit alternate-screen switches.
        out.extend_from_slice(self.parser.screen().state_formatted().as_bytes());
        out.extend(self.parser.callbacks().restore());
        out
    }

    pub(super) fn last_text(&self) -> String {
        let mut text = self.parser.screen().contents();
        let start = text.ceil_char_boundary(text.len().saturating_sub(4096));
        text.drain(..start);
        text
    }

    pub(super) fn set_colors(&mut self, colors: super::Colors) {
        self.parser.callbacks_mut().colors.update(colors);
    }

    /// Returns the size that applies now.
    pub(super) fn resize(&mut self, rows: u16, cols: u16) -> (u16, u16) {
        let (rows, cols) = usable_size(rows, cols);
        self.parser.set_size(rows, cols);
        (rows.get(), cols.get())
    }

    #[cfg(test)]
    pub(super) fn contents(&self) -> String {
        self.parser.screen().contents()
    }

    /// The program wants to know when its terminal gets or loses the focus.
    pub(super) fn reports_focus(&self) -> bool {
        self.parser.callbacks().focus
    }
}

fn usable_size(rows: u16, cols: u16) -> (NonZeroU16, NonZeroU16) {
    let usable = |n, default| NonZeroU16::new(n).unwrap_or(default).min(MAX_SIDE);
    (usable(rows, vt100::Parser::DEFAULT_ROWS), usable(cols, vt100::Parser::DEFAULT_COLS))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sequence {
    Ground,
    Escape,
    Intermediate,
    Csi,
    String(bool), // OSC also accepts BEL as a terminator.
    StringEsc(bool),
    Utf8(u8),
}

impl Sequence {
    fn next(self, b: u8) -> Self {
        use Sequence::*;
        match (self, b) {
            (Ground, 0x1b) => Escape,
            (Ground, 0xc2..=0xdf) => Utf8(1),
            (Ground, 0xe0..=0xef) => Utf8(2),
            (Ground, 0xf0..=0xf4) => Utf8(3),
            (Utf8(n), _) if n > 1 => Utf8(n - 1),
            (Escape | StringEsc(_), b'[') => Csi,
            (Escape | StringEsc(_), b']') => String(true),
            (Escape | StringEsc(_), b'P' | b'X' | b'^' | b'_') => String(false),
            (Escape | Intermediate | StringEsc(_), 0x20..=0x2f) => Intermediate,
            (StringEsc(_), 0x1b) => Escape,
            (String(osc), 0x1b) => StringEsc(osc),
            (String(true), 7) | (_, 0x18 | 0x1a) => Ground,
            (String(_), _) => self,
            (Escape | Intermediate, 0..=0x1f | 0x7f) => self,
            (Csi, 0..=0x3f | 0x7f) => Csi,
            _ => Ground,
        }
    }
}

fn filter_alt(bytes: &[u8], out: &mut Vec<u8>) {
    let Some((final_byte @ (b'h' | b'l'), params)) = bytes.strip_prefix(b"\x1b[?").and_then(|b| b.split_last()) else {
        out.extend_from_slice(bytes);
        return;
    };
    if !params.split(|&c| c == b';').any(is_alt_screen_param) {
        out.extend_from_slice(bytes);
        return;
    }
    let mut wrote = false;
    for part in params.split(|&c| c == b';').filter(|part| !is_alt_screen_param(part)) {
        out.extend_from_slice(if wrote { b";" } else { b"\x1b[?" });
        out.extend_from_slice(part);
        wrote = true;
    }
    if wrote {
        out.push(*final_byte);
    }
    if *final_byte == b'h' {
        out.extend_from_slice(CLEAR_ALT_HOME);
    }
}

fn is_alt_screen_param(param: &[u8]) -> bool {
    let trimmed = param.iter().position(|&c| c != b'0').map_or(&param[..0], |i| &param[i..]);
    matches!(trimmed, b"1049" | b"1047" | b"47")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_audible_bell_asks_for_attention() {
        let mut screen = Screen::new(24, 80);
        for (output, asks) in [
            (&b"a\x07b"[..], true),
            (b"plain", false),
            (b"\x1b]9;4;1;50\x07", false), // OSC 9;4 is a progress bar
            (b"\x1b]9;Codex: turn complete\x07", false),
            (b"\x1b]777;notify;Claude;done\x1b\\", false),
            (b"\x1b]99;;hello\x1b\\", false),
        ] {
            assert_eq!(screen.feed(output).0, asks, "{:?}", String::from_utf8_lossy(output));
        }
    }

    #[test]
    fn tracks_kitty_flags_and_focus_for_reattach() {
        let mut screen = Screen::new(24, 80);
        screen.feed(b"\x1b[>1u\x1b[>5u\x1b[>7u\x1b[<u\x1b[=2;3u\x1b[?1004h\x1b[?1049h");
        assert!(screen.reports_focus());
        let paint = screen.paint();
        let s = String::from_utf8_lossy(&paint);
        assert!(s.ends_with("\x1b[>1u\x1b[>5u\x1b[?1004h"), "{s:?}");
        assert!(!s.contains("1049"), "{s:?}");
        screen.feed(b"\x1b[<5u\x1b[=3u\x1b[?1004l");
        assert!(!screen.reports_focus());
        let paint = screen.paint();
        assert!(String::from_utf8_lossy(&paint).ends_with("\x1b[=3;1u"), "{:?}", String::from_utf8_lossy(&paint));
    }

    #[test]
    fn a_new_paint_on_the_same_terminal_leaves_no_mode_behind() {
        let (mut screen, mut outer) = (Screen::new(24, 80), Screen::new(24, 80));
        for chunk in [&b"\x1b[?1049h\x1b[?2026h\x1b[>1u\x1b[>4;2m\x1b[?1003h\x1b[?1006h\x1b[?1004h\x1b]7501;state=working\x1b\\"[..], b"\x1b[?1049l",
            b"\x1b[>4m\x1b[?1003l\x1b[?1006l\x1b[?1004l\x1b]7501;state=clear\x1b\\", b"\x1b[?1049h"] {
            let shown = screen.output(chunk).2;
            outer.feed(&if screen.returned() { screen.paint() } else { shown });
        }
        // The end of its drawing came while the screen was left.
        assert!(String::from_utf8(screen.paint()).unwrap().starts_with("\x1b[?2026l"));
        let mouse = |s: &Screen| (s.parser.screen().mouse_protocol_mode(), s.parser.screen().mouse_protocol_encoding());
        assert_eq!(outer.parser.callbacks().kitty_stack, [1]);
        assert_eq!((outer.parser.callbacks().other_keys, outer.reports_focus(), outer.said()), (0, false, None));
        assert_eq!(mouse(&outer), mouse(&screen));
        outer.feed(&screen.output(b"\x1b[<u").2);
        assert_eq!(outer.parser.callbacks().kitty_flags(), 0);
    }

    #[test]
    fn tracks_modify_other_keys_for_reattach() {
        let mut screen = Screen::new(24, 80);
        let mut ends = |input: &[u8], with: &str| {
            screen.feed(input);
            let paint = String::from_utf8_lossy(&screen.paint()[MODES_OFF.len()..]).into_owned();
            assert!(paint.ends_with(with) && paint.contains("\x1b[>4") == with.contains("\x1b[>4"), "{paint:?}");
        };
        ends(b"\x1b[>5u\x1b[>4;2m", "\x1b[>5u\x1b[>4;2m");
        ends(b"\x1b[>1;2m\x1b[4m\x1b[0m", "\x1b[>5u\x1b[>4;2m");
        ends(b"\x1b[>4m", "\x1b[>5u");
        ends(b"\x1b[>4;1m\x1b[>4n", "\x1b[>5u");
    }

    #[test]
    fn paint_reproduces_the_virtual_screen() {
        let mut screen = Screen::new(24, 80);
        screen.feed(b"\x1b[31mred\x1b[0m plain");
        let mut check = vt100::Parser::default();
        check.process(&screen.paint());
        assert!(check.screen().contents().starts_with("red plain"), "{:?}", check.screen().contents());
    }

    #[test]
    fn answers_terminal_queries() {
        let mut screen = Screen::new(24, 80);
        let (_, replies) = screen.feed(b"\x1b[c\x1b[0c\x1b[5n\x1b[3;7H\x1b[6n\x1b[?u\x1b[>5u\x1b[?u\x1b[>c\x1b]11;?\x07");
        assert_eq!(String::from_utf8(replies).unwrap(), "\x1b[?62;22c\x1b[?62;22c\x1b[0n\x1b[3;7R\x1b[?0u\x1b[?5u\x1b[>0;0;0c\x1b]11;rgb:0000/0000/0000\x1b\\");
    }

    #[test]
    fn color_queries_get_the_users_colors() {
        let mut screen = Screen::new(24, 80);
        let ask = |screen: &mut Screen| String::from_utf8(screen.feed(b"\x1b]10;?\x07\x1b]11;?\x07\x1b]12;?\x07").1).unwrap();
        let answers = |fg: &str, bg: &str, cursor: &str| {
            format!("\x1b]10;rgb:{fg}\x1b\\\x1b]11;rgb:{bg}\x1b\\\x1b]12;rgb:{cursor}\x1b\\")
        };
        screen.set_colors(Colors([None, Some([0xef, 0xf1, 0xf5]), None]));
        assert_eq!(ask(&mut screen), answers("ffff/ffff/ffff", "efef/f1f1/f5f5", "ffff/ffff/ffff"));
        // Another terminal attaches: what it does not know stays.
        screen.set_colors(Colors([Some([1, 2, 3]), None, None]));
        assert_eq!(ask(&mut screen), answers("0101/0202/0303", "efef/f1f1/f5f5", "ffff/ffff/ffff"));
    }

    #[test]
    fn a_program_that_reports_its_state_is_taken_at_its_word() {
        let mut screen = Screen::new(24, 80);
        let (_, answer, shown) = screen.output(b"\x1b]7501;?\x1b\\");
        assert_eq!((answer.as_slice(), shown.as_slice()), (TAKES_REPORTS, &b""[..]), "the outer terminal is not asked too");
        for (state, said) in [("working", Some(RunState::Works)), ("blocked:kind=question", Some(RunState::NeedsYou)), ("done", Some(RunState::Idle))] {
            let report = format!("\x1b]7501;state={state}:app=claude-code:msg=aGk=\x1b\\");
            assert_eq!(screen.output(report.as_bytes()).2, report.as_bytes(), "the outer terminal learns it");
            assert_eq!(screen.said(), said);
            let paint = String::from_utf8(screen.paint()).unwrap();
            assert!(paint.ends_with(&report), "one that attaches later too");
        }
        // Of a part of it, of a later version, and cut off.
        for other in [&b"\x1b]7501;state=working:app=x:id=sub\x1b\\"[..], b"\x1b]7501;state=dreaming\x07", b"\x1b]7501;state=working\x1b[m"] {
            screen.output(other);
            assert_eq!(screen.said(), Some(RunState::Idle));
        }
        screen.output(b"\x1b]7501;state=clear\x07");
        assert!(screen.said().is_none() && !String::from_utf8(screen.paint()[MODES_OFF.len()..].to_vec()).unwrap().contains("7501"));
    }

    #[test]
    fn an_absurd_size_is_not_taken() {
        let mut screen = Screen::new(0, 0);
        assert_eq!(screen.resize(0, 100), (24, 100));
        assert_eq!(screen.resize(u16::MAX, u16::MAX), (1000, 1000));
    }

    fn run_filter(input: &[u8]) -> Vec<u8> {
        Screen::new(24, 80).output(input).2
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
        let input = b"hi\x1b[?1049h\x1b[31mred\x1b[?2004;1049hblue\x1b[?1049lbye\x1b[?1049l";
        let mut screen = Screen::new(24, 80);
        let out: Vec<_> = input.iter().flat_map(|b| screen.output(std::slice::from_ref(b)).2).collect();
        assert_eq!(out, b"hi\x1b[2J\x1b[H\x1b[31mred\x1b[?2004h\x1b[2J\x1b[Hblue");
    }

    #[test]
    fn filter_unrelated_csi_and_other_sequences_untouched() {
        let input = b"\x1b[31m\x1b[?25l\x1b[?2004h\x1b[>1u\x1b]0;title\x07\x1bOP";
        assert_eq!(run_filter(input), input);
        assert!(run_filter(b"\x1b\x1b[?1049l").is_empty());
    }

    #[test]
    fn escape_after_an_escape_inside_a_string_is_not_doubled() {
        assert!(run_filter(b"\x1b]0;title\x1b\x1b[?1049l").is_empty());
        assert_eq!(run_filter(b"\x1b]0;title\x1b\x1b[31mred"), b"\x1b[31mred");
    }

    #[test]
    fn oversized_unfinished_string_does_not_hold_back_a_paint_or_leak() {
        let mut screen = Screen::new(24, 80);
        screen.output(b"ready\x1b]0;");
        assert!(screen.output(&vec![b'x'; MAX_SEQ_BUF]).2.is_empty());
        assert!(String::from_utf8_lossy(&screen.paint()).contains("ready"));
        assert_eq!(screen.output(b"tail\x1b\\done").2, b"done");
    }
}
