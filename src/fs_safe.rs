//! Safe writes and exclusive renames for local files.

use crate::config::Paths;
use crate::model::AgentKind;
use anyhow::{Context, Result, ensure};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

/// Logins, the agents' homes and frag's own folders: their content is never copied. `places` is what
/// `private_places` found.
pub fn private(path: &Path, places: &[PathBuf]) -> bool {
    private_name(path) || places.iter().any(|place| path.starts_with(place))
}

/// Where the private names of a home, the agents' active homes and frag's folders lead to.
pub fn private_places(paths: &Paths) -> Vec<PathBuf> {
    let named = fs::read_dir(&paths.home).into_iter().flatten().flatten().map(|entry| entry.path()).filter(|path| private_name(path));
    let homes = AgentKind::ALL.map(|agent| paths.agent_root(agent).to_path_buf());
    let own = [&paths.config_dir, &paths.data_dir, &paths.state_dir].map(PathBuf::clone);
    named.chain(homes).chain(own).flat_map(|place| [place.canonicalize().ok(), Some(place)]).flatten().collect()
}

/// What a crew's role may not touch without a question, also where the crew was opened in home: the
/// private places, `~/.agents`, and what starts programs by itself. A crew opened right in one of the
/// latter works there as in any project, and so does one in the folder of dotfiles their links lead to.
pub fn closed_places(paths: &Paths, project: &Path) -> Vec<PathBuf> {
    let private = [".ssh", ".claude", ".claude.json", ".codex", ".gemini", ".copilot", ".aws", ".gnupg", ".agents"];
    let starts = [
        ".bashrc", ".bash_profile", ".bash_login", ".profile", ".zshrc", ".zshenv", ".zprofile", ".zlogin", ".config/fish",
        ".config/autostart", ".config/systemd", ".local/bin",
    ];
    // Both names of the home, so that a place made later is known too, and where links lead.
    let homes = [Some(paths.home.clone()), paths.home.canonicalize().ok()];
    let all = |names: &[&str]| homes.iter().flatten().flat_map(|home| names.iter().map(|name| home.join(name)))
        .map(|place| (place.canonicalize().ok(), place)).collect::<Vec<_>>();
    let real = project.canonicalize().unwrap_or_else(|_| project.into());
    let inside = |place: &Path| place.starts_with(project) || place.starts_with(&real);
    let mut places = private_places(paths);
    places.extend(all(&private).into_iter().flat_map(|(target, place)| [target, Some(place)]).flatten());
    places.extend(all(&starts).into_iter().flat_map(|(target, place)| [target.filter(|target| inside(&place) || !inside(target)), Some(place)])
        .flatten().filter(|place| !project.starts_with(place)));
    places.sort();
    places.dedup();
    places
}

pub fn private_name(path: &Path) -> bool {
    path.components().filter_map(|c| c.as_os_str().to_str()).any(|name|
        matches!(name, ".git" | ".ssh" | ".claude" | ".codex" | ".gemini" | ".copilot" | ".aws" | ".gnupg" | ".env")
            || name.starts_with(".claude.json")
            // The homes of further accounts, but not the `.claude-plugin` of a project.
            || [".claude-", ".codex-", ".copilot-"].iter().any(|start| name.starts_with(start)) && !name.ends_with("-plugin"))
        || path.ancestors().any(|p| [".config/frag", ".local/share/frag", ".local/state/frag"].iter().any(|suffix| p.ends_with(suffix)))
}

/// Where `target` really is, also when it or its last folders do not exist yet. A link into nowhere is an error.
pub fn resolve_ancestors(target: &Path) -> Result<PathBuf> {
    let mut tail = Vec::new();
    let mut cur = target;
    loop {
        match fs::symlink_metadata(cur) {
            Ok(_) => {
                let mut real = fs::canonicalize(cur).with_context(|| format!("resolving {}", cur.display()))?;
                for part in tail.into_iter().rev() {
                    real.push(part);
                }
                return Ok(real);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                tail.push(cur.file_name().context("path has no parent")?.to_os_string());
                cur = cur.parent().context("path has no parent")?;
            }
            Err(err) => return Err(err.into()),
        }
    }
}

/// The only way into `~/.agents`: refuses `path` unless it lies inside the shared memory folder
/// `root`, without `..`, `.git` or a link below it. `root` itself may be a link (dotfiles), but not
/// into the rest of `~/.agents` or another protected place: `places` is what `private_places` found.
pub fn memory_file_allowed(root: &Path, places: &[PathBuf], path: &Path) -> Result<()> {
    let refused = || format!("outside the shared memory: {}", path.display());
    ensure!(root.is_absolute() && root.components().all(|c| matches!(c, Component::RootDir | Component::Normal(_))), refused());
    let rest = path.strip_prefix(root).with_context(refused)?;
    ensure!(!rest.as_os_str().is_empty() && rest.components().all(|c| matches!(c, Component::Normal(name) if name != ".git")), refused());
    let parent = root.parent().context("memory folder has no parent")?;
    let name = root.file_name().context("memory folder has no name")?;
    let real = resolve_ancestors(root).with_context(refused)?;
    let real_parent = resolve_ancestors(parent).with_context(refused)?;
    ensure!(!private_name(&real) && !private_name(&real_parent), refused());
    ensure!(!private(&real.join(rest), places), refused());
    ensure!(real == real_parent.join(name) || !real.starts_with(&real_parent), refused());
    let mut prefix = root.to_path_buf();
    for component in rest.components() {
        prefix.push(component);
        match fs::symlink_metadata(&prefix) {
            Ok(meta) => ensure!(if prefix == path { meta.is_file() } else { meta.is_dir() }, refused()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

/// [`memory_file_allowed`], then creates the parent folders of `path`.
pub fn memory_file(root: &Path, places: &[PathBuf], path: &Path) -> Result<()> {
    memory_file_allowed(root, places, path)?;
    let parent = path.parent().context("file has no parent")?;
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))
}

fn artifact_name(path: &Path) -> bool {
    path.components().any(|c| matches!(c.as_os_str().to_str(), Some("target" | "node_modules" | ".venv")))
}

/// A path frag may write to: in no private place, and not in `.agents`, which it may show.
pub fn safe_path(path: &Path, places: &[PathBuf]) -> Result<()> {
    let agents = path.components().any(|c| c.as_os_str() == ".agents");
    ensure!(!private(path, places) && !agents && !artifact_name(path), "protected path {}", path.display());
    safe_location(path)
}

/// An absolute path without a symlink on the way.
pub fn safe_location(path: &Path) -> Result<()> {
    ensure!(path.is_absolute(), "relative path {}", path.display());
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

/// The only way to open a file that a command named. A link, a pipe or a device is an error, also when it takes the
/// file's place meanwhile. One byte more than `max` comes back from a larger file.
pub fn read_regular(path: &Path, max: u64) -> std::io::Result<(fs::Metadata, Vec<u8>)> {
    let regular = |meta: fs::Metadata| if meta.is_file() { Ok(meta) } else { Err(std::io::Error::other("not a regular file")) };
    regular(path.symlink_metadata()?)?;
    let file = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
    let (meta, mut bytes) = (regular(file.metadata()?)?, Vec::new());
    file.take(max.saturating_add(1)).read_to_end(&mut bytes)?;
    Ok((meta, bytes))
}

pub fn write_file(path: &Path, places: &[PathBuf], bytes: &[u8], mode: Option<u32>) -> Result<()> {
    safe_path(path, places)?;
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

/// Whether the file system lacks the call. macOS says ENOTSUP, which on Linux is the same number as EOPNOTSUPP.
pub fn unsupported(error: &std::io::Error) -> bool {
    error.raw_os_error().is_some_and(|code| [libc::EINVAL, libc::ENOSYS, libc::EOPNOTSUPP, libc::ENOTSUP].contains(&code))
}

/// [`rename_exclusive`] inside one folder, also on a volume that has none.
pub fn publish_new(from: &Path, to: &Path) -> std::io::Result<()> {
    match rename_exclusive(from, to) {
        Err(e) if unsupported(&e) => {
            fs::hard_link(from, to)?;
            fs::remove_file(from)
        }
        result => result,
    }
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
                && safe_path(&canon, &[]).is_ok()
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
        assert!(safe_path(&link.join("file"), &[]).is_err());
        assert!(safe_path(&root.join(".git/config"), &[]).is_err());
        assert!(safe_path(&root.join("agent/file"), &[]).is_ok() && safe_path(&root.join("agent/file"), &[root.join("agent")]).is_err());
        assert!(safe_path(Path::new("relative"), &[]).is_err());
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
        memory_file(&memory, &[], &memory.join("projects/x/note.md"))?;
        assert!(memory.join("projects/x").is_dir());
        for bad in [agents.join("skills/s.md"), agents.join("AGENTS.md"), memory.clone(),
            memory.join("../skills/s.md"), memory.join("a/../../x"), memory.join(".git/config")] {
            assert!(memory_file(&memory, &[], &bad).is_err(), "{}", bad.display());
        }
        symlink(agents.join("skills"), memory.join("link"))?;
        symlink(agents.join("AGENTS.md"), memory.join("file.md"))?;
        assert!(memory_file(&memory, &[], &memory.join("link/sub/s.md")).is_err());
        assert!(memory_file(&memory, &[], &memory.join("file.md")).is_err());
        assert!(!agents.join("skills/sub").exists());
        // The folder itself may be a link (dotfiles), but not into another protected place.
        fs::remove_dir_all(&memory)?;
        for target in [agents.join("skills"), home.join(".claude/memory")] {
            fs::create_dir_all(&target)?;
            symlink(&target, &memory)?;
            assert!(memory_file(&memory, &[], &memory.join("n.md")).is_err(), "{}", target.display());
            fs::remove_file(&memory)?;
        }
        symlink(home.join("missing"), &memory)?;
        assert!(memory_file(&memory, &[], &memory.join("n.md")).is_err());
        fs::remove_file(&memory)?;
        fs::create_dir_all(home.join("dotfiles/memory"))?;
        symlink(home.join("dotfiles/memory"), &memory)?;
        memory_file(&memory, &[], &memory.join("n.md"))?;
        // Nor into an account of an agent that has a name of its own.
        assert!(memory_file(&memory, &[home.join("dotfiles")], &memory.join("n.md")).is_err());
        // A pipe in the place of a note would hold whoever reads it.
        let pipe = std::ffi::CString::new(home.join("dotfiles/memory/pipe.md").as_os_str().as_bytes())?;
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        assert!(memory_file(&memory, &[], &memory.join("pipe.md")).is_err());
        // The general writers keep refusing all of ~/.agents.
        assert!(safe_path(&agents.join("memory/n.md"), &[]).is_err());

        // Finding 2: absent memory root under symlinked ~/.agents -> ~/.claude must be refused.
        let dir2 = tempfile::tempdir_in(safe_temp_root()?)?;
        let home2 = dir2.path().canonicalize()?;
        fs::create_dir_all(home2.join(".claude"))?;
        symlink(home2.join(".claude"), home2.join(".agents"))?;
        let bad_mem = home2.join(".agents/memory");
        assert!(memory_file(&bad_mem, &[], &bad_mem.join("n.md")).is_err());
        assert!(!home2.join(".claude/memory").exists());
        assert!(memory_file_allowed(Path::new(".agents/memory"), &[], Path::new(".agents/memory/n.md")).is_err());
        Ok(())
    }

    #[test]
    fn writes_privately_and_preserves_existing_permissions() -> Result<()> {
        let dir = tempfile::tempdir_in(safe_temp_root()?)?;
        let file = dir.path().canonicalize()?.join("script");
        write_file(&file, &[], b"before", Some(0o755))?;
        assert_eq!(fs::metadata(&file)?.permissions().mode() & 0o777, 0o700);
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640))?;
        write_file(&file, &[], b"after", None)?;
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

    #[test]
    fn reads_only_regular_files_up_to_the_limit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (file, link, pipe) = (dir.path().join("file"), dir.path().join("link"), dir.path().join("pipe"));
        fs::write(&file, "words")?;
        symlink(&file, &link)?;
        let name = std::ffi::CString::new(pipe.as_os_str().as_bytes())?;
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert_eq!((read_regular(&file, 5)?.1, read_regular(&file, 2)?.1), (b"words".to_vec(), b"wor".to_vec()));
        fs::OpenOptions::new().write(true).open(&file)?.set_len(1 << 40)?;
        assert_eq!(read_regular(&file, 10)?.1.len(), 11);
        for path in [link.as_path(), &pipe, dir.path(), Path::new("/dev/zero")] { assert!(read_regular(path, 10).is_err()); }
        Ok(())
    }
}
