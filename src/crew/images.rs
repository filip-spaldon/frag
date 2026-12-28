//! Images of the user for the crew: private copies, so the original may go away.

use crate::config::Paths;
use crate::fs_safe;
use anyhow::{Context, Result, ensure};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// Images of one message.
pub const MAX_IMAGES: usize = 10;
pub const MAX_BYTES: u64 = 5 << 20;

/// Leave room for the agent protocol, role instructions and context around a user message.
pub(super) const MESSAGE_BYTES: usize = super::driver::MAX_SENT - (1 << 20);

/// Upper bound for the JSON string, message separator and base64 blocks.
pub(super) fn message_bytes(text: &str, images: &[PathBuf]) -> usize {
    let text_bytes: usize = text.bytes().map(|byte| match byte {
        b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 8 | 12 => 2,
        0..=31 => 6,
        _ => 1,
    }).sum();
    images.iter().fold(text_bytes.saturating_add(4), |total, image| {
        let bytes = fs::symlink_metadata(image).map_or(MAX_BYTES, |meta| meta.len().min(MAX_BYTES));
        total.saturating_add((bytes as usize).div_ceil(3) * 4 + 128)
    })
}

/// Copies an image to frag's own folder and gives the path of the copy.
pub fn keep(paths: &Paths, session: &str, source: &Path) -> Result<PathBuf> {
    let folder = folder(paths, session)?;
    // What the window has put there itself is such a copy already.
    if source.parent() == Some(&folder) { return read(source).map(|_| source.to_owned()); }
    let private = fs_safe::private(source, &fs_safe::private_places(paths));
    ensure!(!private, "protected path {}", source.display());
    fs_safe::safe_location(source)?;
    put(paths, session, &read(source)?.1)
}

fn folder(paths: &Paths, session: &str) -> Result<PathBuf> {
    ensure!(!session.is_empty() && session.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'), "invalid crew id");
    Ok(paths.data_dir.join("crew-images").join(session))
}

/// Writes an image to frag's own folder and gives its path.
pub fn put(paths: &Paths, session: &str, bytes: &[u8]) -> Result<PathBuf> {
    ensure!(bytes.len() as u64 <= MAX_BYTES, "the image is larger than 5 MB");
    let kind = kind(bytes).context("no PNG, JPEG, GIF or WebP image")?;
    let folder = folder(paths, session)?;
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&folder)?;
    let copy = folder.join(format!("{}.{kind}", uuid::Uuid::new_v4().simple()));
    fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&copy)?.write_all(bytes)?;
    Ok(copy)
}

/// Images with the numbers their text gives them. The command line gives none: those count from one.
pub fn numbered(text: &str, images: &[PathBuf], numbers: &[usize]) -> Vec<(usize, PathBuf)> {
    let marks = marks(text);
    images.iter().enumerate().map(|(at, path)| {
        let number = numbers.get(at).or(if numbers.is_empty() { marks.get(at) } else { None });
        (number.copied().unwrap_or(at + 1), path.clone())
    }).collect()
}

/// Deletes copies that no message of the crew has and none on its way.
pub fn drop_unused(conn: &rusqlite::Connection, session: &str, copies: impl IntoIterator<Item = PathBuf>) {
    for copy in copies {
        let Some(name) = copy.file_name().and_then(|name| name.to_str()) else { continue };
        let used = conn.query_row("SELECT EXISTS(SELECT 1 FROM crew_events WHERE session_id=?1 AND instr(payload_json,?2))
            OR EXISTS(SELECT 1 FROM crew_inbox WHERE session_id=?1 AND instr(payload_json,?2))
            OR EXISTS(SELECT 1 FROM crews WHERE session_id=?1 AND instr(runtime_json,?2))", [session, name], |row| row.get(0));
        if used.is_ok_and(|used: bool| !used) { let _ = fs::remove_file(copy); }
    }
}

/// Deletes all copies of a crew.
pub fn remove(paths: &Paths, session: &str) -> Result<()> {
    match fs::remove_dir_all(folder(paths, session)?) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Width and height of a PNG in pixels; none for other files.
pub fn png_size(path: &Path) -> Option<(u32, u32)> {
    let mut head = [0; 24];
    std::io::Read::read_exact(&mut fs::File::open(path).ok()?, &mut head).ok()?;
    let number = |at: usize| u32::from_be_bytes(head[at..at + 4].try_into().unwrap());
    (kind(&head) == Some("png") && &head[12..16] == b"IHDR").then(|| (number(16), number(20))).filter(|(width, height)| *width > 0 && *height > 0)
}

/// The type of an image and its content in base64, as the agents take it.
pub fn data(path: &Path) -> Result<(String, String)> {
    let (kind, bytes) = read(path)?;
    Ok((format!("image/{kind}"), base64(&bytes)))
}

fn read(path: &Path) -> Result<(&'static str, Vec<u8>)> {
    let (_, bytes) = fs_safe::read_regular(path, MAX_BYTES).with_context(|| format!("reading {}", path.display()))?;
    ensure!(bytes.len() as u64 <= MAX_BYTES, "{} is larger than 5 MB", path.display());
    let kind = kind(&bytes).with_context(|| format!("{} is no PNG, JPEG, GIF or WebP image", path.display()))?;
    Ok((kind, bytes))
}

fn kind(bytes: &[u8]) -> Option<&'static str> {
    Some(match bytes {
        [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', ..] => "png",
        [0xff, 0xd8, 0xff, ..] => "jpeg",
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => "gif",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "webp",
        _ => return None,
    })
}

/// What stands for an image in the text of a message.
pub fn mark(n: usize) -> String { format!("[Image #{n}]") }

/// The numbers of the marks in a text, each once.
pub fn marks(text: &str) -> Vec<usize> {
    let mut found = Vec::new();
    for part in text.split("[Image #").skip(1) {
        let number = part.split_once(']').and_then(|(number, _)| number.parse().ok());
        if let Some(n) = number.filter(|n| !found.contains(n)) { found.push(n); }
    }
    found
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let bits = chunk.iter().fold(0, |bits, byte| bits << 8 | u32::from(*byte)) << (8 * (3 - chunk.len()));
        for at in 0..4 {
            text.push(if at <= chunk.len() { ALPHABET[(bits >> (18 - 6 * at)) as usize & 63] as char } else { '=' });
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    const GIF: &[u8] = b"GIF89a\x01\0\x01\0";

    #[test]
    fn a_kept_image_is_a_private_copy() -> Result<()> {
        let home = tempfile::tempdir()?;
        let root = home.path().canonicalize()?;
        let paths = Paths::with_home(&root);
        let source = root.join("shot.gif");
        fs::write(&source, GIF)?;
        let kept = keep(&paths, "crew1", &source)?;
        fs::remove_file(&source)?;
        assert!(kept.starts_with(paths.data_dir.join("crew-images/crew1")));
        assert_eq!(fs::metadata(&kept)?.permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(kept.parent().unwrap())?.permissions().mode() & 0o777, 0o700);
        assert_eq!(data(&kept)?, ("image/gif".into(), "R0lGODlhAQABAA==".into()));
        Ok(())
    }

    #[test]
    fn only_images_the_user_can_mean_are_kept() -> Result<()> {
        let home = tempfile::tempdir()?;
        let root = home.path().canonicalize()?;
        let paths = Paths::with_home(&root);
        for (name, content) in [("text.png", b"no image".to_vec()), ("large.gif", [GIF, &vec![0; MAX_BYTES as usize]].concat())] {
            fs::write(root.join(name), content)?;
            assert!(keep(&paths, "crew1", &root.join(name)).is_err(), "{name}");
        }
        fs::create_dir(root.join(".ssh"))?;
        fs::write(root.join(".ssh/key.gif"), GIF)?;
        symlink(root.join(".ssh/key.gif"), root.join("link.gif"))?;
        for name in [".ssh/key.gif", "link.gif"] { assert!(keep(&paths, "crew1", &root.join(name)).is_err(), "{name}"); }
        fs::write(root.join("shot.gif"), GIF)?;
        assert!(keep(&paths, "../crew", &root.join("shot.gif")).is_err());
        Ok(())
    }
}
