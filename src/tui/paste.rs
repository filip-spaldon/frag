//! Reads the desktop's clipboard for ctrl+v: an image, else text. The terminal itself only pastes text.

use crate::crew::images::MAX_BYTES;
use crate::query_child::QueryChild;
use anyhow::{Context, Result, bail, ensure};
use std::io::ErrorKind;
use std::process::Command;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(5);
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

#[cfg(test)]
mod tests {
    use super::*;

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
