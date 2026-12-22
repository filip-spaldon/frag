//! Safe writes and exclusive renames for local files.

use anyhow::{Context, Result, ensure};
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

/// Logins, the agents' homes and frag's own folders: their content is never copied.
pub fn private(path: &Path) -> bool { private_name(path) || private_location(path) }

fn private_name(path: &Path) -> bool {
    path.components().any(|c| matches!(c.as_os_str().to_str(), Some(".git" | ".ssh" | ".claude" | ".codex"
        | ".gemini" | ".aws" | ".gnupg" | ".env" | ".claude.json")))
        || path.ancestors().any(|p| [".config/frag", ".local/share/frag", ".local/state/frag"].iter().any(|suffix| p.ends_with(suffix)))
}

fn private_location(path: &Path) -> bool {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else { return false };
    [".ssh", ".claude", ".codex", ".gemini", ".aws", ".gnupg", ".claude.json"]
        .iter().any(|name| path.starts_with(home.join(name)))
        || ["CLAUDE_CONFIG_DIR", "CODEX_HOME"].iter().any(|key| std::env::var_os(key).filter(|v| !v.is_empty())
            .is_some_and(|dir| path.starts_with(dir)))
        || [("XDG_CONFIG_HOME", ".config"), ("XDG_DATA_HOME", ".local/share"), ("XDG_STATE_HOME", ".local/state")]
            .into_iter().any(|(key, fallback)| {
                let base = std::env::var_os(key).filter(|v| !v.is_empty())
                    .map_or_else(|| home.join(fallback), PathBuf::from);
                path.starts_with(base.join("frag"))
            })
}

/// frag writes in none of these, also not in `~/.agents`, which it may show.
fn protected_name(path: &Path) -> bool {
    private_name(path) || path.components().any(|c| c.as_os_str() == ".agents")
}

fn protected_location(path: &Path) -> bool {
    private_location(path) || std::env::var_os("HOME").is_some_and(|home| path.starts_with(Path::new(&home).join(".agents")))
}

/// The only way into `~/.agents`: refuses `path` unless it lies inside the shared memory folder
/// `root`, without `..`, `.git` or a link below it. `root` itself may be a link (dotfiles), but not
/// into the rest of `~/.agents` or another protected place.
pub fn memory_file_allowed(root: &Path, path: &Path) -> Result<()> {
    let refused = || format!("outside the shared memory: {}", path.display());
    let rest = path.strip_prefix(root).with_context(refused)?;
    ensure!(!rest.as_os_str().is_empty() && rest.components().all(|c| matches!(c, Component::Normal(name) if name != ".git")), refused());
    if fs::symlink_metadata(root).is_ok() {
        let real = fs::canonicalize(root).with_context(refused)?;
        if real != root {
            let agents = fs::canonicalize(root.parent().context("memory folder has no parent")?)?;
            let name = root.file_name().context("memory folder has no name")?;
            ensure!(!private(&real) && (real == agents.join(name) || !real.starts_with(&agents)), refused());
        }
    }
    let mut prefix = root.to_path_buf();
    for component in rest.components() {
        prefix.push(component);
        match fs::symlink_metadata(&prefix) {
            Ok(meta) => ensure!(!meta.is_symlink() && (meta.is_dir() != (prefix == path)), refused()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

/// [`memory_file_allowed`], then creates the parent folders of `path`.
pub fn memory_file(root: &Path, path: &Path) -> Result<()> {
    memory_file_allowed(root, path)?;
    let parent = path.parent().context("file has no parent")?;
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))
}

fn artifact_name(path: &Path) -> bool {
    path.components().any(|c| matches!(c.as_os_str().to_str(), Some("target" | "node_modules" | ".venv")))
}

pub fn safe_path(path: &Path) -> Result<()> {
    ensure!(!protected_name(path) && !artifact_name(path), "protected path {}", path.display());
    safe_location(path)
}

/// An absolute path without a symlink on the way, outside the protected places.
pub fn safe_location(path: &Path) -> Result<()> {
    ensure!(path.is_absolute() && !protected_location(path), "protected or relative path {}", path.display());
    let mut prefix = PathBuf::new();
    for component in path.components() {
        ensure!(matches!(component, Component::RootDir | Component::Normal(_)), "unsafe path component");
        prefix.push(component);
        match fs::symlink_metadata(&prefix) {
            Ok(meta) => ensure!(!meta.is_symlink() && (prefix == path || meta.is_dir()), "unsafe path {}", prefix.display()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

fn file_metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            ensure!(meta.is_file() && !meta.is_symlink(), "not a regular file: {}", path.display());
            Ok(Some(meta))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

pub fn write_file(path: &Path, bytes: &[u8], mode: Option<u32>) -> Result<()> {
    safe_path(path)?;
    write_safe_file(path, bytes, mode)
}

fn write_safe_file(path: &Path, bytes: &[u8], mode: Option<u32>) -> Result<()> {
    let parent = path.parent().context("file has no parent")?;
    ensure!(parent.is_dir(), "file parent must already exist");
    let existing = file_metadata(path)?;
    // An existing file keeps its permissions, including during undo; a restore only
    // brings back the executable bit the snapshot recorded.
    let mode = match (existing, mode) {
        (Some(meta), Some(snapshot)) => restore_exec(meta.permissions().mode() & 0o777, snapshot),
        (Some(meta), None) => meta.permissions().mode() & 0o777,
        (None, _) => if mode == Some(0o755) { 0o700 } else { 0o600 },
    };
    let tmp = parent.join(format!(".frag-write-{}", uuid::Uuid::new_v4()));
    let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    let result = (|| -> Result<()> {
        file.write_all(bytes)?;
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        file.sync_all()?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn restore_exec(perms: u32, snapshot: u32) -> u32 {
    if snapshot == 0o755 { perms | ((perms & 0o444) >> 2) } else { perms & !0o111 }
}

pub fn rename_exclusive(from: &Path, to: &Path) -> std::io::Result<()> {
    let c_path = |path: &Path| std::ffi::CString::new(path.as_os_str().as_bytes());
    let (from, to) = (c_path(from)?, c_path(to)?);
    // Both names are in the same directory tree. Never replace a new entry at the original name.
    #[cfg(target_os = "linux")]
    let result = unsafe { libc::renameat2(libc::AT_FDCWD, from.as_ptr(), libc::AT_FDCWD, to.as_ptr(), libc::RENAME_NOREPLACE) };
    #[cfg(target_os = "macos")]
    let result = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    if result == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// Returns a writable temp root outside the repository that satisfies `safe_path`
    /// (even when a build sandbox sets `TMPDIR` under `target/`).
    fn safe_temp_root() -> Result<PathBuf> {
        for candidate in [std::env::temp_dir(), PathBuf::from("/tmp")] {
            if let Ok(canon) = candidate.canonicalize()
                && safe_path(&canon).is_ok()
            {
                return Ok(canon);
            }
        }
        anyhow::bail!("no safe temp root available outside the repository")
    }

    #[test]
    fn rejects_protected_paths_and_symlink_ancestors() -> Result<()> {
        let dir = tempfile::tempdir_in(safe_temp_root()?)?;
        let root = dir.path().canonicalize()?;
        let link = root.join("alias");
        symlink(&root, &link)?;
        assert!(safe_path(&link.join("file")).is_err());
        assert!(safe_path(&root.join(".git/config")).is_err());
        assert!(safe_path(Path::new("relative")).is_err());
        assert!(!root.join("file").exists());
        Ok(())
    }

    #[test]
    fn only_the_memory_folder_of_agents_is_writable() -> Result<()> {
        let dir = tempfile::tempdir_in(safe_temp_root()?)?;
        let home = dir.path().canonicalize()?;
        let agents = home.join(".agents");
        let memory = agents.join("memory");
        fs::create_dir_all(agents.join("skills"))?;
        memory_file(&memory, &memory.join("projects/x/note.md"))?;
        assert!(memory.join("projects/x").is_dir());
        for bad in [agents.join("skills/s.md"), agents.join("AGENTS.md"), memory.clone(),
            memory.join("../skills/s.md"), memory.join("a/../../x"), memory.join(".git/config")] {
            assert!(memory_file(&memory, &bad).is_err(), "{}", bad.display());
        }
        symlink(agents.join("skills"), memory.join("link"))?;
        symlink(agents.join("AGENTS.md"), memory.join("file.md"))?;
        assert!(memory_file(&memory, &memory.join("link/sub/s.md")).is_err());
        assert!(memory_file(&memory, &memory.join("file.md")).is_err());
        assert!(!agents.join("skills/sub").exists());
        // The folder itself may be a link (dotfiles), but not into another protected place.
        fs::remove_dir_all(&memory)?;
        for target in [agents.join("skills"), home.join(".claude/memory")] {
            fs::create_dir_all(&target)?;
            symlink(&target, &memory)?;
            assert!(memory_file(&memory, &memory.join("n.md")).is_err(), "{}", target.display());
            fs::remove_file(&memory)?;
        }
        symlink(home.join("missing"), &memory)?;
        assert!(memory_file(&memory, &memory.join("n.md")).is_err());
        fs::remove_file(&memory)?;
        fs::create_dir_all(home.join("dotfiles/memory"))?;
        symlink(home.join("dotfiles/memory"), &memory)?;
        memory_file(&memory, &memory.join("n.md"))?;
        // The general writers keep refusing all of ~/.agents.
        assert!(safe_path(&agents.join("memory/n.md")).is_err());
        Ok(())
    }

    #[test]
    fn writes_privately_and_preserves_existing_permissions() -> Result<()> {
        let dir = tempfile::tempdir_in(safe_temp_root()?)?;
        let file = dir.path().canonicalize()?.join("script");
        write_file(&file, b"before", Some(0o755))?;
        assert_eq!(fs::metadata(&file)?.permissions().mode() & 0o777, 0o700);
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640))?;
        write_file(&file, b"after", None)?;
        assert_eq!(fs::read(&file)?, b"after");
        assert_eq!(fs::metadata(&file)?.permissions().mode() & 0o777, 0o640);
        Ok(())
    }

    #[test]
    fn exclusive_rename_preserves_both_files_on_collision() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let from = dir.path().join("from");
        let to = dir.path().join("to");
        fs::write(&from, "source")?;
        fs::write(&to, "destination")?;
        assert_eq!(rename_exclusive(&from, &to).unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&from)?, b"source");
        assert_eq!(fs::read(&to)?, b"destination");
        Ok(())
    }
}
