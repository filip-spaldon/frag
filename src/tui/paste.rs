//! What is pasted. Reads the desktop's clipboard for ctrl+v: an image, else text; the terminal itself only pastes text.
//! Tells a paste that a terminal types as keys from what the user types, and folds a long text into a mark.

use crate::crew::images::MAX_BYTES;
use crate::query_child::QueryChild;
use anyhow::{Context, Result, bail, ensure};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::io::ErrorKind;
use std::process::Command;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(5);
/// Keys at once from which nobody typed them, how soon the next part of a paste comes, and how long and how many keys are read
/// before the next drawing.
const FAST: usize = 8;
const PART: Duration = Duration::from_millis(100);
/// How long a key that could answer a question waits for one that shows it is a part of a text.
const LONELY: Duration = Duration::from_millis(30);
const TOGETHER: Duration = Duration::from_secs(1);
const MOST: usize = 1 << 16;
/// Characters of a pasted text that still stands in the line itself.
const LONG: usize = 800;
const TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Clip { Image(Vec<u8>), Text(String) }

pub(super) fn read() -> Result<Clip> {
    let set = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    if set("WAYLAND_DISPLAY") {
        let kinds = run("wl-paste", &["--list-types"])?;
        return choose(&kinds, |kind| match kind {
            Some(kind) => run("wl-paste", &["--no-newline", "--type", kind]),
            None => run("wl-paste", &["--no-newline"]),
        });
    }
    ensure!(set("DISPLAY"), "there is no clipboard here");
    let kinds = run("xclip", &["-selection", "clipboard", "-t", "TARGETS", "-o"])?;
    choose(&kinds, |kind| run("xclip", &["-selection", "clipboard", "-t", kind.unwrap_or("UTF8_STRING"), "-o"]))
}

fn choose(kinds: &[u8], get: impl Fn(Option<&str>) -> Result<Vec<u8>>) -> Result<Clip> {
    let kinds = String::from_utf8_lossy(kinds);
    if let Some(kind) = TYPES.into_iter().find(|kind| kinds.lines().any(|known| known.trim() == *kind)) {
        return Ok(Clip::Image(get(Some(kind))?));
    }
    Ok(Clip::Text(String::from_utf8_lossy(&get(None)?).into_owned()))
}

fn run(program: &str, args: &[&str]) -> Result<Vec<u8>> {
    // One byte more than an image may have, so the limit on images says what is wrong.
    let limit = Some(MAX_BYTES as usize + 1);
    let out = match QueryChild::output_with_limit(Command::new(program).args(args), &[], Instant::now() + WAIT, None, limit) {
        Err(error) if error.kind() == ErrorKind::NotFound => bail!("{program} is not installed, so frag cannot read the clipboard"),
        out => out.with_context(|| format!("reading the clipboard with {program}"))?,
    };
    ensure!(out.status.success(), "the clipboard is empty");
    Ok(out.stdout)
}

/// What stands in the line for a pasted text, when that is long.
pub(super) fn mark(n: usize, text: &str) -> Option<String> {
    let (breaks, chars) = (text.trim_end().matches('\n').count(), text.chars().count());
    if breaks > 2 { Some(format!("[Pasted text #{n} +{breaks} lines]")) } else if chars > LONG { Some(format!("[Pasted text #{n} +{chars} characters]")) } else { None }
}

/// Keys that came at once, or the text they are together.
#[derive(Debug, PartialEq)]
pub(super) enum Typed { Key(KeyEvent), Text(String) }

/// A phone's keyboard, for one, types what it has in its clipboard: nobody types that fast, so an enter in it is a line break.
/// Over a slow connection a typed line can come at once too: an enter that only ends it sends.
#[derive(Default)]
pub(super) struct Bursts {
    /// The last text.
    last: Option<Instant>,
    /// The last key that writes something.
    wrote: Option<Instant>,
}

impl Bursts {
    /// How long to wait for the key after these, if they can go on. `began`: when the first was read. `asks`: one key can answer a question.
    pub fn gap(keys: &[KeyEvent], began: Instant, asks: bool) -> Option<Duration> {
        let last = keys.last().and_then(typed).filter(|_| keys.len() < MOST && began.elapsed() < TOGETHER)?;
        if asks && keys.len() < 2 { return Some(LONELY); }
        Some(Duration::from_millis(match keys.len() { ..2 => 4, 2..FAST => 20, _ if last == '\r' => 150, _ => 60 }))
    }

    /// Whether this is one key that somebody pressed for itself: nothing came with it, and no text ended right before it.
    pub fn alone(&mut self, keys: &[KeyEvent], began: Instant) -> bool {
        let new = self.wrote.is_none_or(|at| began.saturating_duration_since(at) >= PART);
        if keys.iter().any(|key| typed(key).is_some()) { self.wrote = Some(Instant::now()); }
        new && keys.len() == 1
    }

    /// `began`: when the first of the keys was read.
    pub fn split(&mut self, keys: Vec<KeyEvent>, began: Instant) -> Vec<Typed> {
        // The rest of a paste that came in parts can be short.
        let goes_on = self.last.is_some_and(|last| began.saturating_duration_since(last) < PART);
        let mut all = Vec::new();
        for run in keys.chunk_by(|a, b| typed(a).is_some() == typed(b).is_some()) {
            let text = run.iter().filter_map(typed).collect::<String>().replace("\r\n", "\n").replace('\r', "\n");
            let lines = text.strip_suffix('\n').unwrap_or(&text).contains('\n');
            if lines && run.len() >= FAST || goes_on && text.contains('\n') {
                self.last = Some(Instant::now());
                all.push(Typed::Text(text));
            } else {
                all.extend(run.iter().copied().map(Typed::Key));
            }
        }
        all
    }
}

/// The character a key gives in a text.
fn typed(key: &KeyEvent) -> Option<char> {
    match key.code {
        KeyCode::Char('j') if key.modifiers == KeyModifiers::CONTROL => Some('\n'),
        KeyCode::Char(c) if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => Some(c),
        KeyCode::Enter if key.modifiers.is_empty() => Some('\r'),
        KeyCode::Tab if key.modifiers.is_empty() => Some('\t'),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(text: &str) -> Vec<KeyEvent> {
        text.chars().map(|c| KeyEvent::new(match c { '\r' => KeyCode::Enter, '\t' => KeyCode::Tab, c => KeyCode::Char(c) }, KeyModifiers::NONE)).collect()
    }

    #[test]
    fn keys_that_come_at_once_are_a_paste() {
        let text = |text: &str| vec![Typed::Text(text.into())];
        let one_by_one = |text: &str| keys(text).into_iter().map(Typed::Key).collect::<Vec<_>>();
        let now = Instant::now();
        assert_eq!(Bursts::default().split(keys("mergni iba\rPR 22\ta verziu"), now), text("mergni iba\nPR 22\ta verziu"));
        // A line break of two characters is one.
        let mut two = keys("mergni\riba");
        two.insert(7, KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL));
        assert_eq!(Bursts::default().split(two, now), text("mergni\niba"));
        // What comes right after it is a part of it.
        let mut bursts = Bursts::default();
        assert_eq!(bursts.split(keys("mergni iba\r22\r"), now), text("mergni iba\n22\n"));
        assert_eq!(bursts.split(keys("23\r"), Instant::now()), text("23\n"));
        bursts.last = Instant::now().checked_sub(PART);
        assert_eq!(bursts.split(keys("ano\r"), Instant::now()), one_by_one("ano\r"));
        // What somebody types, also when it comes at once, and a word a phone writes at once.
        for typed in ["\r", "ano\r", "/stop\r", "mergni prosim iba 22\r", "nejednoznacne"] { assert_eq!(Bursts::default().split(keys(typed), now), one_by_one(typed)); }
        let mut bursts = Bursts::default();
        bursts.split(keys("nejednoznacne"), now);
        assert_eq!(bursts.split(keys("\r"), Instant::now()), one_by_one("\r"));
        // Other keys stay what they are.
        let up = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(Bursts::default().split([vec![up], keys("one line\rtwo")].concat(), now), [Typed::Key(up), Typed::Text("one line\ntwo".into())]);
        assert!(Bursts::gap(&[up], now, true).is_none() && Bursts::gap(&keys("a"), now, false).unwrap() < Duration::from_millis(5));
        assert!(now.checked_sub(TOGETHER).is_none_or(|began| Bursts::gap(&keys("a"), began, true).is_none()));
    }

    #[test]
    fn a_key_with_others_or_right_behind_a_text_is_not_alone() {
        let now = Instant::now();
        for text in ["12", "1. do it", "a\r1"] { assert!(!Bursts::default().alone(&keys(text), now), "{text}"); }
        let mut bursts = Bursts::default();
        assert!(bursts.alone(&keys("1"), now));
        // The next part of a paste.
        assert!(!bursts.alone(&keys("2"), Instant::now()));
        bursts.wrote = Instant::now().checked_sub(PART);
        assert!(bursts.alone(&keys("2"), Instant::now()));
        // An arrow writes nothing.
        let mut bursts = Bursts::default();
        assert!(bursts.alone(&[KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)], now) && bursts.alone(&keys("1"), Instant::now()));
    }

    #[test]
    fn only_a_long_text_gets_a_mark() {
        assert_eq!((mark(1, "one\ntwo\nthree\n"), mark(1, &"a".repeat(800))), (None, None));
        assert_eq!(mark(2, "1\n2\n3\n4\n").unwrap(), "[Pasted text #2 +3 lines]");
        assert_eq!(mark(1, &"a".repeat(801)).unwrap(), "[Pasted text #1 +801 characters]");
    }

    #[test]
    fn an_image_comes_before_text() {
        let get = |kind: Option<&str>| Ok(kind.unwrap_or("text").as_bytes().to_vec());
        assert_eq!(choose(b"text/html\nimage/jpeg\nimage/png\n", get).unwrap(), Clip::Image(b"image/png".to_vec()));
        assert_eq!(choose(b"text/plain\nimage/bmp\n", get).unwrap(), Clip::Text("text".into()));
        assert!(choose(b"image/gif", |_| bail!("gone")).is_err());
    }

    #[test]
    fn a_missing_program_is_named() {
        assert!(run("frag-no-such-program", &[]).unwrap_err().to_string().contains("not installed"));
        assert_eq!(run("printf", &["x"]).unwrap(), b"x");
        assert!(run("false", &[]).unwrap_err().to_string().contains("empty"));
    }
}
