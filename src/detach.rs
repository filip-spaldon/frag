//! Detach key: a ctrl+<letter>, ctrl+] or ctrl+\ chord watched in the raw stdin bytes that go to an agent.
//! Recognizes the legacy control byte, kitty keyboard protocol and xterm modifyOtherKeys.

use anyhow::{Result, bail};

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

    // Phase 5 task 10 removes this
    #[allow(dead_code)]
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

pub struct DetachScanner {
    key: DetachKey,
    pending: Vec<u8>,
    /// Inside a bracketed paste: how much of the end marker has been seen.
    paste: Option<usize>,
}

impl DetachScanner {
    pub fn new(key: DetachKey) -> Self {
        DetachScanner { key, pending: Vec::new(), paste: None }
    }

    /// Scans raw stdin bytes going to the agent and appends the ones that belong to it to `out`.
    /// Returns true when the detach key was pressed; bytes after it are discarded. A bracketed
    /// paste goes through verbatim: a control byte in pasted text is not the key.
    pub fn feed(&mut self, input: &[u8], out: &mut Vec<u8>) -> bool {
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
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Releases a buffered partial sequence to `out`.
    pub fn flush(&mut self, out: &mut Vec<u8>) {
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
