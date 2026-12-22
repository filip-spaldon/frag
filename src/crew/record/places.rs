//! Known places outside a project, where programs keep their settings.

use crate::fs_safe::private;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// The known places. The home itself stands only for the files directly in it.
pub fn places(home: &Path) -> Vec<PathBuf> {
    vec![home.join(".config"), home.join(".local/bin"), home.join(".agents"), home.into(), "/usr/local".into()]
}

/// The files in the known places, and the folders and files they were found under: a symlink to something in the
/// home (dotfiles) is followed. A place with more than `max` files is left out.
pub(super) fn scan(home: &Path, max: usize, avoid: impl Fn(&Path) -> bool) -> (Vec<PathBuf>, BTreeSet<PathBuf>) {
    let (mut files, mut roots) = (Vec::new(), BTreeSet::new());
    let mut waiting: Vec<_> = places(home).iter().filter_map(|place| place.canonicalize().ok()).collect();
    while let Some(root) = waiting.pop() {
        if avoid(&root) || roots.iter().any(|known| root.starts_with(known)) { continue; }
        let found = if root.is_file() {
            vec![root.clone()]
        } else {
            let skip = |path: &Path| root == home || is_skipped(path) || avoid(path);
            let Some(found) = walk(&root, max, skip) else { continue };
            found
        };
        waiting.extend(found.iter().filter(|path| path.is_symlink()).filter_map(|path| path.canonicalize().ok())
            .filter(|real| real.starts_with(home) && real != home && !private(real)));
        if root != home { roots.insert(root); }
        files.extend(found);
    }
    (files, roots)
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
