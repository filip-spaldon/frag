use crate::config::Paths;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    ffi::CString,
    fs::{self, File},
    io::{Read, Write},
    os::{fd::{AsRawFd, FromRawFd}, unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt}},
    path::{Component, Path, PathBuf},
};

pub(crate) const MAX_IMAGES: usize = 10;
pub(crate) const MAX_BYTES: usize = 5 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Image {
    name: String,
    pub width: u32,
    pub height: u32,
}

pub(crate) struct Draft {
    pub image: Image,
    file: tempfile::NamedTempFile,
}

impl Draft {
    pub fn keep(mut self) { self.file.disable_cleanup(true); }
}

pub(crate) fn directory(paths: &Paths, sid: &str) -> PathBuf {
    paths.data_dir.join("crew-images").join(sid)
}

pub(crate) fn image_path(path: &Path) -> bool { mime(path).is_some() }

fn mime(path: &Path) -> Option<&'static str> {
    Some(match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => return None,
    })
}

pub(crate) fn safe_source(path: &Path) -> Result<()> {
    super::changes::safe_path(path)?;
    ensure!(!path.components().any(|component| component.as_os_str().to_str().is_some_and(|name|
        name == "mcp.local.toml" || name.starts_with(".env."))), "protected path {}", path.display());
    if let Ok(meta) = fs::symlink_metadata(path) {
        ensure!(!meta.is_file() || meta.nlink() == 1, "hard-linked file {}", path.display());
    }
    Ok(())
}

pub(crate) fn outside_frag_data(paths: &Paths, path: &Path) -> bool {
    [&paths.config_dir, &paths.data_dir, &paths.state_dir].iter().all(|root|
        !path.starts_with(root) && !fs::canonicalize(root).is_ok_and(|canon| path.starts_with(canon)))
}

fn safe_sid(sid: &str) -> Result<()> {
    ensure!(!sid.is_empty() && sid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'), "invalid crew id");
    Ok(())
}

pub(crate) fn from_path(paths: &Paths, sid: &str, path: &Path) -> Result<Draft> {
    safe_source(path)?;
    ensure!(outside_frag_data(paths, path), "protected path {}", path.display());
    let bytes = read_regular(path)?;
    store(paths, sid, &bytes)
}

// Open every component without following links, including if a parent changes after safe_source.
fn open_path(path: &Path, leaf_flags: libc::c_int) -> Result<File> {
    let mut components = path.components().peekable();
    ensure!(components.next() == Some(Component::RootDir), "image path must be absolute");
    let mut at = File::open("/")?;
    while let Some(Component::Normal(name)) = components.next() {
        use std::os::unix::ffi::OsStrExt;
        let name = CString::new(name.as_bytes())?;
        let flags = if components.peek().is_some() { libc::O_DIRECTORY } else { leaf_flags };
        // at owns the parent descriptor until openat has finished.
        let fd = unsafe { libc::openat(at.as_raw_fd(), name.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | flags) };
        if fd < 0 { return Err(std::io::Error::last_os_error()).with_context(|| format!("open {}", path.display())); }
        at = unsafe { File::from_raw_fd(fd) };
        if components.peek().is_none() { return Ok(at); }
    }
    anyhow::bail!("invalid image path {}", path.display())
}

fn read_regular(path: &Path) -> Result<Vec<u8>> {
    let file = open_path(path, libc::O_NONBLOCK)?;
    let meta = file.metadata()?;
    ensure!(meta.is_file() && meta.nlink() == 1, "image must be a regular file without hard links");
    ensure!(meta.len() <= MAX_BYTES as u64, "image exceeds 5 MB");
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_BYTES, "image exceeds 5 MB");
    Ok(bytes)
}

pub(crate) fn store(paths: &Paths, sid: &str, bytes: &[u8]) -> Result<Draft> {
    safe_sid(sid)?;
    ensure!(bytes.len() <= MAX_BYTES, "image exceeds 5 MB");
    let (ext, width, height) = dimensions(bytes).filter(|(_, w, h)| *w > 0 && *h > 0)
        .context("expected a PNG, JPEG, WebP or GIF image")?;
    let dir = directory(paths, sid);
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    open_path(&dir, libc::O_DIRECTORY)?;
    let mut file = tempfile::Builder::new().suffix(&format!(".{ext}")).tempfile_in(dir)?;
    file.as_file().set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(bytes)?;
    file.as_file().sync_data()?;
    let name = file.path().file_name().and_then(|name| name.to_str()).context("invalid image filename")?.to_owned();
    Ok(Draft { image: Image { name, width, height }, file })
}

impl Image {
    pub fn path(&self, paths: &Paths, sid: &str) -> Result<PathBuf> {
        safe_sid(sid)?;
        let name = Path::new(&self.name);
        ensure!(name.file_name() == Some(name.as_os_str()) && mime(name).is_some(), "invalid stored image name");
        let path = directory(paths, sid).join(name);
        let file = open_path(&path, libc::O_NONBLOCK)?;
        let meta = file.metadata()?;
        ensure!(meta.is_file() && meta.nlink() == 1 && meta.len() <= MAX_BYTES as u64 && meta.permissions().mode() & 0o777 == 0o600,
            "invalid stored image");
        Ok(path)
    }
}

fn read_verified(path: &Path) -> Result<(&'static str, Vec<u8>)> {
    let mime = mime(path).context("invalid stored image format")?;
    let bytes = read_regular(path)?;
    dimensions(&bytes).filter(|(_, w, h)| *w > 0 && *h > 0)
        .context("expected a PNG, JPEG, WebP or GIF image")?;
    Ok((mime, bytes))
}

pub(super) fn verify(path: &Path) -> Result<()> {
    read_verified(path)?;
    Ok(())
}

pub(super) fn data(path: &Path) -> Result<(&'static str, String)> {
    let (mime, bytes) = read_verified(path)?;
    Ok((mime, base64(&bytes)))
}

pub(crate) fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let a = chunk[0];
        let b = chunk.get(1).copied().unwrap_or(0);
        let c = chunk.get(2).copied().unwrap_or(0);
        text.push(ALPHABET[(a >> 2) as usize] as char);
        text.push(ALPHABET[(((a & 3) << 4) | (b >> 4)) as usize] as char);
        text.push(if chunk.len() > 1 { ALPHABET[(((b & 15) << 2) | (c >> 6)) as usize] as char } else { '=' });
        text.push(if chunk.len() > 2 { ALPHABET[(c & 63) as usize] as char } else { '=' });
    }
    text
}

fn dimensions(bytes: &[u8]) -> Option<(&'static str, u32, u32)> {
    let le16 = |at| Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?) as u32);
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") && bytes.get(12..16)? == b"IHDR" {
        let be32 = |at| Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
        Some(("png", be32(16)?, be32(20)?))
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(("gif", le16(6)?, le16(8)?))
    } else if bytes.starts_with(b"\xff\xd8") {
        let mut at = 2;
        while *bytes.get(at)? == 0xff {
            while *bytes.get(at)? == 0xff { at += 1; }
            let marker = bytes[at];
            if matches!(marker, 0xd9 | 0xda) { break; }
            if matches!(marker, 0x01 | 0xd0..=0xd8) { at += 1; continue; }
            if marker == 0x00 { return None; }
            let length = u16::from_be_bytes(bytes.get(at + 1..at + 3)?.try_into().ok()?) as usize;
            if length < 2 { return None; }
            if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) && length >= 8 {
                let be16 = |at| Some(u16::from_be_bytes(bytes.get(at..at + 2)?.try_into().ok()?) as u32);
                return Some(("jpg", be16(at + 6)?, be16(at + 4)?));
            }
            at += 1 + length;
        }
        None
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12)? == b"WEBP" {
        match bytes.get(12..16)? {
            b"VP8X" => {
                let le24 = |at| Some(u32::from_le_bytes([*bytes.get(at)?, *bytes.get(at + 1)?, *bytes.get(at + 2)?, 0]));
                Some(("webp", le24(24)? + 1, le24(27)? + 1))
            }
            b"VP8L" if bytes.get(20) == Some(&0x2f) => {
                let bits = u32::from_le_bytes(bytes.get(21..25)?.try_into().ok()?);
                Some(("webp", (bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
            }
            b"VP8 " if bytes.get(23..26)? == b"\x9d\x01\x2a" =>
                Some(("webp", le16(26)? & 0x3fff, le16(28)? & 0x3fff)),
            _ => None,
        }
    } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dimensions_and_refuses_oversize_or_protected_image_sources() -> Result<()> {
        let png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\0\x02\0\0\0\x03";
        let jpeg = b"\xff\xd8\xff\xc0\0\x08\x08\0\x03\0\x02\x01";
        let webp = b"RIFF\x16\0\0\0WEBPVP8X\x0a\0\0\0\0\0\0\0\x01\0\0\x02\0\0";
        let gif = b"GIF89a\x02\0\x03\0";
        for (contents, ext) in [(png.as_slice(), "png"), (jpeg.as_slice(), "jpg"), (webp.as_slice(), "webp"), (gif.as_slice(), "gif")] {
            assert_eq!(dimensions(contents), Some((ext, 2, 3)));
        }
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let paths = Paths::with_home(root);
        let source = root.join("preview.gif");
        fs::write(&source, gif)?;
        let link = root.join("alias.gif");
        std::os::unix::fs::symlink(&source, &link)?;
        assert!(from_path(&paths, "fixture", &link).is_err());
        let dot = root.join(".env.preview.gif");
        fs::write(&dot, gif)?;
        assert!(from_path(&paths, "fixture", &dot).is_err());
        assert!(store(&paths, "fixture", b"no image").is_err());
        assert!(store(&paths, "fixture", &vec![0; MAX_BYTES + 1]).is_err());
        let draft = from_path(&paths, "fixture", &source)?;
        let path = draft.image.path(&paths, "fixture")?;
        assert_eq!(read_regular(&path)?, gif);
        drop(draft);
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn hard_links_cannot_alias_protected_or_stored_images() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let paths = Paths::with_home(root);
        let gif = b"GIF89a\x01\0\x01\0";
        let secret = root.join(".env.secret.gif");
        fs::write(&secret, gif)?;
        let alias = root.join("public.gif");
        fs::hard_link(secret, &alias)?;
        assert!(safe_source(&alias).is_err());
        assert!(from_path(&paths, "fixture", &alias).is_err());
        let draft = store(&paths, "fixture", gif)?;
        let path = draft.image.path(&paths, "fixture")?;
        fs::hard_link(&path, root.join("copy.gif"))?;
        assert!(draft.image.path(&paths, "fixture").is_err());
        assert!(verify(&path).is_err());
        Ok(())
    }

    #[test]
    fn symlinked_data_root_standalone_jpeg_markers_and_invalid_inputs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let real_data = root.join("real-data");
        fs::create_dir_all(&real_data)?;
        let link_data = root.join("link-data");
        std::os::unix::fs::symlink(&real_data, &link_data)?;
        let mut paths = Paths::with_home(&root);
        paths.data_dir = link_data;
        let stored = real_data.join("secret.gif");
        fs::write(&stored, b"GIF89a\x01\0\x01\0")?;
        assert!(!outside_frag_data(&paths, &stored));
        assert!(from_path(&paths, "fixture", &stored).is_err());

        let jpeg = b"\xff\xd8\xff\x01\xff\xd0\xff\xc0\0\x08\x08\0\x03\0\x02\x01";
        assert_eq!(dimensions(jpeg), Some(("jpg", 2, 3)));

        let fake_png = root.join("fake.png");
        fs::write(&fake_png, b"not a png")?;
        assert!(verify(&fake_png).is_err());
        assert!(data(&fake_png).is_err());

        assert!(store(&paths, "../x", b"GIF89a\x01\0\x01\0").is_err());
        let bad = Image { name: "x.gif".into(), width: 1, height: 1 };
        assert!(bad.path(&paths, "../x").is_err());
        Ok(())
    }
}
