//! Known places outside a project, where programs keep their settings.

use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

/// The known places. The home itself stands only for the files directly in it.
pub fn places(home: &Path) -> Vec<PathBuf> {
    vec![home.join(".config"), home.join(".local/bin"), home.join(".agents"), home.into(), "/usr/local".into()]
}

#[derive(Default)]
pub(super) struct Scan {
    pub files: Vec<PathBuf>,
    /// The folders and files they were found under, with their real paths.
    pub roots: BTreeSet<PathBuf>,
    /// The symlinks that were followed, with what they lead to.
    pub links: Vec<(PathBuf, PathBuf)>,
    /// Folders that would bring more than `max` files together.
    pub left_out: BTreeSet<PathBuf>,
}

/// Looks through the known places. A symlink to something in the home (dotfiles) is followed, unless it is private.
/// Directly in the home only links to files are: a folder there is a shortcut, not a setting.
pub(super) fn scan(home: &Path, max: usize, avoid: impl Fn(&Path) -> bool, private: impl Fn(&Path) -> bool) -> Scan {
    let mut scan = Scan::default();
    // One that does not exist yet is an empty place.
    let mut waiting: VecDeque<_> = places(home).into_iter().map(|place| place.canonicalize().unwrap_or(place)).collect();
    while let Some(root) = waiting.pop_front() {
        let known = |known: &PathBuf| *known == root || known != home && root.starts_with(known);
        if avoid(&root) || scan.roots.iter().chain(&scan.left_out).any(known) { continue; }
        let skip = |path: &Path| root == home || is_skipped(path) || avoid(path) || scan.roots.contains(path);
        let left = max.saturating_sub(scan.files.len());
        let Some(found) = (if root.is_file() { (left > 0).then(|| vec![root.clone()]) } else { walk(&root, left, skip) }) else {
            scan.left_out.insert(root);
            continue;
        };
        for link in found.iter().filter(|path| path.is_symlink()) {
            let Some(real) = link.canonicalize().ok().filter(|real| real.starts_with(home) && real != home && !private(real)) else { continue };
            if root == home && !real.is_file() { continue; }
            scan.links.push((link.clone(), real.clone()));
            // A linked settings file comes before the places that are still waiting.
            if real.is_file() { waiting.push_front(real) } else { waiting.push_back(real) }
        }
        scan.files.extend(found);
        scan.roots.insert(root);
    }
    scan
}

/// The files and links below a folder, without folders to skip. None if there are more than `max`.
pub(super) fn walk(root: &Path, max: usize, skip: impl Fn(&Path) -> bool) -> Option<Vec<PathBuf>> {
    let (mut files, mut folders, mut visited) = (Vec::new(), vec![root.to_path_buf()], 0);
    while let Some(folder) = folders.pop() {
        visited += 1;
        for entry in fs::read_dir(&folder).into_iter().flatten().flatten() {
            let (Ok(kind), Some(name)) = (entry.file_type(), entry.file_name().to_str().map(str::to_owned)) else { continue };
            let path = folder.join(name);
            if kind.is_dir() {
                if !skip(&path) { folders.push(path); }
            } else if kind.is_file() || kind.is_symlink() {
                files.push(path);
            }
            if files.len() > max || visited + folders.len() > max { return None; }
        }
    }
    Some(files)
}

/// Build output and git's own folders: never captured.
pub(super) fn is_artifact(folder: &Path) -> bool {
    matches!(folder.file_name().and_then(|name| name.to_str()), Some(".git" | "target" | "node_modules" | ".venv"))
}

/// In known places also browsers, and what programs built on them keep: caches, storage, logs.
pub(super) fn is_skipped(folder: &Path) -> bool {
    let name = folder.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    is_artifact(folder) || name.contains("cache")
        || ["google-chrome", "chromium", "bravesoftware", "microsoft-edge", "vivaldi", "opera", "mozilla", "firefox", "librewolf"]
            .iter().any(|browser| name.starts_with(browser))
        || matches!(name.as_str(), "logs" | "crashpad" | "crash reports" | "blob_storage" | "indexeddb" | "local storage"
            | "session storage" | "service worker" | "webstorage")
}
