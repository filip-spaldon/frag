//! What the hosted program shows: a virtual terminal (`vt100`) mirrors its output, so a client that
//! attaches gets the whole screen and the terminal modes the program set. The client shows it
//! inside its own alternate screen, so switches of that screen are left out.

use std::num::NonZeroU16;

/// More rows or columns than any terminal has; a client cannot make the mirror larger.
const MAX_SIDE: NonZeroU16 = NonZeroU16::new(1000).unwrap();
const MAX_SEQ_BUF: usize = 64;
const CLEAR_ALT_HOME: &[u8] = b"\x1b[2J\x1b[H";

/// Terminal state `vt100` does not keep: the kitty keyboard flags and focus reporting, plus
/// whether the agent rang the bell and the answers to its terminal queries.
#[derive(Default)]
struct Tracker {
    /// Flags set with `CSI = n ; m u` while no push is active.
    kitty_base: u16,
    /// `CSI > n u` pushes, the last one is active.
    kitty_stack: Vec<u16>,
    focus: bool,
    /// A bell, or a desktop notification (OSC 9, 777 `notify`, 99): agents send these instead when
    /// a turn ends or they need input while their terminal looks unfocused.
    bell: bool,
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
            [b"9", ..] | [b"99", ..] | [b"777", b"notify", ..] => self.bell = true,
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

pub(super) struct Screen {
    parser: vt100::Parser<Tracker>,
    /// For the output on its way to the attached client.
    filter: AltScreenFilter,
}

impl Screen {
    pub(super) fn new(rows: u16, cols: u16) -> Self {
        let (rows, cols) = usable_size(rows, cols);
        Screen { parser: vt100::Parser::new_with_callbacks(rows, cols, 0, Tracker::default()), filter: AltScreenFilter::new() }
    }

    /// Mirrors output. Returns whether the program asked for attention, and what a terminal
    /// answers to the queries in it.
    pub(super) fn feed(&mut self, chunk: &[u8]) -> (bool, Vec<u8>) {
        self.parser.process(chunk);
        let tracker = self.parser.callbacks_mut();
        (std::mem::take(&mut tracker.bell), std::mem::take(&mut tracker.replies))
    }

    /// The same output for the client that has the last `paint` and everything since.
    pub(super) fn forward(&mut self, chunk: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(chunk.len());
        self.filter.feed(chunk, &mut out);
        out
    }

    /// The bytes that paint the whole screen on a real terminal and restore the program's
    /// terminal modes.
    pub(super) fn paint(&mut self) -> Vec<u8> {
        let mut raw = b"\x1b[r\x1b[0m\x1b[H\x1b[2J".to_vec();
        raw.extend_from_slice(self.parser.screen().state_formatted().as_bytes());
        self.filter = AltScreenFilter::new();
        let mut out = self.forward(&raw);
        self.filter.flush(&mut out);
        out.extend(self.parser.callbacks().restore());
        out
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
struct AltScreenFilter {
    state: FilterState,
    buf: Vec<u8>,
}

impl AltScreenFilter {
    fn new() -> Self {
        Self::default()
    }

    fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) {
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

    fn flush(&mut self, out: &mut Vec<u8>) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bell_and_a_desktop_notification_ask_for_attention_but_progress_does_not() {
        let mut screen = Screen::new(24, 80);
        for (output, asks) in [
            (&b"a\x07b"[..], true),
            (b"plain", false),
            (b"\x1b]9;4;1;50\x07", false), // OSC 9;4 is a progress bar
            (b"\x1b]9;Codex: turn complete\x07", true),
            (b"\x1b]777;notify;Claude;done\x1b\\", true),
            (b"\x1b]99;;hello\x1b\\", true),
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
        assert_eq!(String::from_utf8(replies).unwrap(), "\x1b[?62;22c\x1b[?62;22c\x1b[0n\x1b[3;7R\x1b[?0u\x1b[?5u");
    }

    #[test]
    fn an_absurd_size_is_not_taken() {
        let mut screen = Screen::new(0, 0);
        assert_eq!(screen.resize(0, 100), (24, 100));
        assert_eq!(screen.resize(u16::MAX, u16::MAX), (1000, 1000));
    }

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
}
