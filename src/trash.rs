//! Trash: frag-session trash, native transcript moves (SPEC §18) and purge.

use crate::config::{Config, Paths};
use crate::model::{AgentKind, now_ms};
use crate::store::Store;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub struct Entry {
    pub original: PathBuf,
    pub stored: PathBuf,
}

#[derive(Serialize, Deserialize, Debug, PartialEq, Default)]
pub struct Manifest {
    pub entries: Vec<Entry>,
}

pub fn session_dir(paths: &Paths, session_id: &str) -> PathBuf {
    paths.trash.join(session_id)
}

fn move_file(from: &Path, to: &Path) -> Result<()> {
    if fs::rename(from, to).is_ok() {
        return Ok(());
    }
    fs::copy(from, to).with_context(|| format!("copying {}", from.display()))?;
    fs::remove_file(from).with_context(|| format!("removing {}", from.display()))?;
    Ok(())
}

/// Moves files into `dir` and records the originals in `dir/manifest.json`.
/// An existing manifest is extended.
pub fn move_files(files: &[PathBuf], dir: &Path) -> Result<Manifest> {
    fs::create_dir_all(dir)?;
    let mut m = read_manifest(dir).unwrap_or_default();
    for (i, f) in files.iter().enumerate() {
        if !f.exists() {
            continue;
        }
        let name = f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
        let stored = dir.join(format!("{}-{}", m.entries.len() + i, name));
        move_file(f, &stored)?;
        m.entries.push(Entry { original: f.clone(), stored });
        fs::write(dir.join("manifest.json"), serde_json::to_string_pretty(&m)?)?;
    }
    Ok(m)
}

pub fn read_manifest(dir: &Path) -> Option<Manifest> {
    serde_json::from_str(&fs::read_to_string(dir.join("manifest.json")).ok()?).ok()
}

/// Moves the files of a manifest back (skipping any whose original path is taken) and removes
/// the trash directory. Returns the number restored.
pub fn restore_dir(dir: &Path) -> Result<usize> {
    let Some(m) = read_manifest(dir) else { return Ok(0) };
    let mut n = 0;
    for e in &m.entries {
        if e.stored.exists() && !e.original.exists() {
            if let Some(p) = e.original.parent() {
                fs::create_dir_all(p)?;
            }
            move_file(&e.stored, &e.original)?;
            n += 1;
        }
    }
    fs::remove_dir_all(dir)?;
    Ok(n)
}

/// Native transcript files of a session, per segment.
pub fn native_files(store: &Store, sid: &str) -> Result<Vec<(AgentKind, PathBuf)>> {
    Ok(store.session_segments(sid)?.iter().map(|s| (s.agent, PathBuf::from(&s.transcript_path))).collect())
}

/// Confirmation text for native deletion (SPEC §18): every file, restore and purge info, Codex note.
pub fn native_warning(paths: &Paths, cfg: &Config, sid: &str, files: &[(AgentKind, PathBuf)]) -> Vec<String> {
    let mut l = vec![format!("Native transcripts of session {}:", sid.chars().take(8).collect::<String>())];
    for (a, f) in files {
        l.push(format!("  [{a}] {}{}", f.display(), if f.exists() { "" } else { "  (already missing)" }));
    }
    l.push(format!("They move to {} and can be restored with `frag reopen` until the trash is purged", session_dir(paths, sid).display()));
    l.push(format!("after {} days. Purging is irreversible.", cfg.trash.purge_after_days));
    if files.iter().any(|(a, _)| *a == AgentKind::Codex) {
        l.push("Codex keeps its index row (state_5.sqlite, which frag never edits): resuming that thread reports \"no rollout found\".".into());
    }
    l
}

/// Moves the native files of a session to the trash and marks the session trashed.
/// The caller must have obtained the user's explicit confirmation. Returns the files moved.
pub fn trash_native(store: &Store, paths: &Paths, sid: &str) -> Result<usize> {
    let files: Vec<PathBuf> = native_files(store, sid)?.into_iter().map(|(_, f)| f).collect();
    let m = move_files(&files, &session_dir(paths, sid))?;
    store.set_status(sid, "trashed")?;
    Ok(m.entries.len())
}

/// Moves native files back (if trashed) and marks the session active. Returns files restored.
pub fn reopen(store: &Store, paths: &Paths, sid: &str) -> Result<usize> {
    let dir = session_dir(paths, sid);
    let n = if dir.join("manifest.json").exists() { restore_dir(&dir)? } else { 0 };
    store.set_status(sid, "active")?;
    // Reopening also shows a session that the curation rules hid, for good.
    store.set_keep(sid)?;
    Ok(n)
}

/// Deletes sessions trashed longer than `trash.purge_after_days`: store rows and trash dir.
pub fn purge_expired(store: &Store, paths: &Paths, cfg: &Config) -> Result<usize> {
    let cutoff = now_ms() - cfg.trash.purge_after_days as i64 * 86_400_000;
    let ids: Vec<String> = {
        let mut st = store
            .conn
            .prepare("SELECT id FROM sessions WHERE status='trashed' AND trashed_at IS NOT NULL AND trashed_at < ?1")?;
        st.query_map([cutoff], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
    };
    for id in &ids {
        let d = session_dir(paths, id);
        if d.exists() {
            fs::remove_dir_all(&d)?;
        }
        store.purge_session(id)?;
    }
    Ok(ids.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_and_restore() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("proj/a.jsonl");
        fs::create_dir_all(a.parent().unwrap()).unwrap();
        fs::write(&a, "data").unwrap();
        let missing = d.path().join("proj/gone.jsonl");
        let tdir = d.path().join("trash/s1");
        let m = move_files(&[a.clone(), missing], &tdir).unwrap();
        assert_eq!(m.entries.len(), 1);
        assert!(!a.exists());
        assert_eq!(fs::read_to_string(&m.entries[0].stored).unwrap(), "data");
        assert_eq!(read_manifest(&tdir).unwrap(), m);
        assert_eq!(restore_dir(&tdir).unwrap(), 1);
        assert_eq!(fs::read_to_string(&a).unwrap(), "data");
        assert!(!tdir.exists());
    }

    #[test]
    fn purge_removes_expired_only() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        paths.ensure().unwrap();
        let cfg = Config::default();
        let store = Store::open_in_memory().unwrap();
        let old = store.create_session("old", "/w", "frag").unwrap();
        let fresh = store.create_session("fresh", "/w", "frag").unwrap();
        store.set_status(&old, "trashed").unwrap();
        store.set_status(&fresh, "trashed").unwrap();
        store
            .conn
            .execute("UPDATE sessions SET trashed_at=?2 WHERE id=?1", rusqlite::params![old, now_ms() - 40 * 86_400_000])
            .unwrap();
        fs::create_dir_all(session_dir(&paths, &old)).unwrap();
        assert_eq!(purge_expired(&store, &paths, &cfg).unwrap(), 1);
        assert!(!session_dir(&paths, &old).exists());
        assert!(store.session(&old).is_err());
        assert!(store.session(&fresh).is_ok());
    }
}
