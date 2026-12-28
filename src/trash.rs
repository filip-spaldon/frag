//! Trash: frag-session trash, native transcript moves (SPEC §18) and purge.

use crate::running::{self, Running};
use crate::config::{Config, Paths};
use crate::model::{AgentKind, now_ms};
use crate::store::Store;
use anyhow::{Context, Result, bail};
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

/// A transcript as it was when it was looked at.
#[derive(Clone, Debug, PartialEq)]
pub struct NativeFile {
    pub agent: AgentKind,
    pub path: PathBuf,
    native: String,
    /// None: there is no such file.
    seen: Option<(PathBuf, Stamp)>,
}

impl NativeFile {
    fn new(agent: AgentKind, native: &str, path: PathBuf) -> Self {
        NativeFile { agent, native: native.into(), seen: look(&path), path }
    }
}

fn look(path: &Path) -> Option<(PathBuf, Stamp)> {
    let found = Stamp::of(&fs::symlink_metadata(path).ok()?);
    Some((path.parent().and_then(|folder| folder.canonicalize().ok()).unwrap_or_default(), found))
}

/// Which file it is, and whether anybody wrote to it since.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Stamp { id: (u64, u64), len: u64, modified: (i64, i64), changed: (i64, i64) }

impl Stamp {
    fn of(meta: &fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Stamp { id: (meta.dev(), meta.ino()), len: meta.len(), modified: (meta.mtime(), meta.mtime_nsec()), changed: (meta.ctime(), meta.ctime_nsec()) }
    }
}

pub fn session_dir(paths: &Paths, session_id: &str) -> PathBuf {
    paths.trash.join(session_id)
}

fn safe_session_id(id: &str) -> Result<()> {
    if id.is_empty() || id == "." || id == ".." || id.contains('/') || id.contains('\\') || id.contains('\0') {
        bail!("invalid session id: {id:?}");
    }
    Ok(())
}

fn inside_agent_roots(paths: &Paths, agent: AgentKind, p: &Path) -> Result<()> {
    let md = fs::symlink_metadata(p).with_context(|| format!("inspecting {}", p.display()))?;
    if md.file_type().is_symlink() || !md.is_file() {
        bail!("refusing to move non-regular file {}", p.display());
    }
    if !crate::homes::in_account(paths, agent, p) {
        bail!("refusing to move file outside the agents' transcript folders: {}", p.display());
    }
    Ok(())
}

/// What a move left at the old place.
#[derive(Debug)]
enum Moved {
    Whole,
    /// The new place has a complete copy, and the file is still at the old one.
    Both(anyhow::Error),
}

fn move_file(from: &Path, to: &Path) -> Result<Moved> {
    finish_move(from, to, crate::fs_safe::rename_exclusive(from, to))
}

/// An error means that nothing is at `to`.
fn finish_move(from: &Path, to: &Path, renamed: std::io::Result<()>) -> Result<Moved> {
    match renamed {
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) || crate::fs_safe::unsupported(&e) => {}
        result => return result.map(|()| Moved::Whole).with_context(|| format!("moving {} to {}", from.display(), to.display())),
    }
    use std::os::unix::fs::OpenOptionsExt;
    let input = fs::File::options().read(true).custom_flags(libc::O_NOFOLLOW).open(from)?;
    let source = input.metadata()?;
    anyhow::ensure!(source.is_file(), "expected a regular file at {}", from.display());
    copy_and_remove(from, to, input, Stamp::of(&source))
}

fn copy_and_remove(from: &Path, to: &Path, mut input: impl std::io::Read, source: Stamp) -> Result<Moved> {
    // An agent may go on writing meanwhile; what it wrote is only in the source then.
    let unchanged = || {
        anyhow::ensure!(Stamp::of(&fs::symlink_metadata(from)?) == source, "{} changed while it was copied; it stays there", from.display());
        anyhow::Ok(())
    };
    let folder = to.parent().context("missing destination folder")?;
    let mut tmp = tempfile::NamedTempFile::new_in(folder)?;
    let copied = std::io::copy(&mut input, &mut tmp)?;
    tmp.as_file().sync_all()?;
    unchanged()?;
    anyhow::ensure!(copied == source.len, "{} was not read to its end; it stays there", from.display());
    // The destination may also lack exclusive rename. Publish the completed copy
    // with an exclusive link, or create a fresh file on volumes without links.
    match fs::hard_link(tmp.path(), to) {
        Err(e) if e.raw_os_error() == Some(libc::EPERM) || crate::fs_safe::unsupported(&e) => {
            use std::io::Seek;
            tmp.as_file_mut().rewind()?;
            copy_without_links(tmp.as_file_mut(), to)?;
        }
        result => result?,
    }
    let removed = fs::File::open(folder).and_then(|folder| folder.sync_all()).map_err(Into::into).and_then(|()| unchanged())
        .and_then(|()| fs::remove_file(from).with_context(|| format!("removing {}", from.display())));
    Ok(removed.map_or_else(Moved::Both, |()| Moved::Whole))
}

fn copy_without_links(input: &mut impl std::io::Read, to: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let mut output = crate::adapters::create_private(to)?;
    let result = std::io::copy(input, &mut output).and_then(|_| output.sync_all());
    if result.is_err()
        && let (Ok(created), Ok(current)) = (output.metadata(), fs::symlink_metadata(to))
        && (created.dev(), created.ino()) == (current.dev(), current.ino())
    {
        fs::remove_file(to).with_context(|| format!("removing incomplete copy at {}", to.display()))?;
    }
    result.with_context(|| format!("copying to {}", to.display()))
}

/// Moves files into `dir` and records the originals in `dir/manifest.json`, each before it moves: a move
/// that is cut short leaves an entry without a file, never a file without an entry.
/// An existing manifest is extended. A file that is no longer the one that was looked at stops it.
pub fn move_files(files: &[NativeFile], dir: &Path) -> Result<Manifest> {
    move_files_by(files, dir, move_file)
}

fn move_files_by(files: &[NativeFile], dir: &Path, move_file: impl Fn(&Path, &Path) -> Result<Moved>) -> Result<Manifest> {
    fs::create_dir_all(dir)?;
    let mut m = read_manifest(dir)?.unwrap_or_default();
    for (i, NativeFile { path: f, seen, .. }) in files.iter().enumerate() {
        if seen.is_none() {
            continue;
        }
        let name = f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
        let stored = dir.join(format!("{}-{}", m.entries.len() + i, name));
        m.entries.push(Entry { original: f.clone(), stored: stored.clone() });
        write_manifest(dir, &m)?;
        let same = if look(f) == *seen { Ok(()) } else { Err(changed()) };
        match same.and_then(|()| move_file(f, &stored)) {
            Ok(Moved::Whole) => {}
            Ok(Moved::Both(e)) => return Err(e.context(format!("the file is still there, with a copy at {}", stored.display()))),
            Err(e) => {
                m.entries.pop();
                write_manifest(dir, &m)?;
                return Err(e);
            }
        }
    }
    Ok(m)
}

fn changed() -> anyhow::Error {
    anyhow::anyhow!("the session's transcript files changed since you confirmed; delete again to see the new list")
}

fn write_manifest(dir: &Path, m: &Manifest) -> Result<()> {
    crate::config::write_private_file(&dir.join("manifest.json"), &serde_json::to_string_pretty(m)?)
}

/// None: there is no manifest. One that cannot be read is an error: it may name files.
pub fn read_manifest(dir: &Path) -> Result<Option<Manifest>> {
    let file = dir.join("manifest.json");
    let text = match fs::read_to_string(&file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        text => text.with_context(|| format!("reading {}", file.display()))?,
    };
    serde_json::from_str(&text).map(Some)
        .with_context(|| format!("{} is damaged; the transcripts are still beside it", file.display()))
}

/// What a restore did: files moved back, and the originals whose path was taken (their files
/// stay in the trash with their manifest entries).
#[derive(Debug, Default, PartialEq)]
pub struct Restored {
    pub moved: usize,
    pub kept: Vec<PathBuf>,
    /// Files in the trash that no entry names: frag does not know where they were.
    pub unknown: Vec<PathBuf>,
    /// Entries that name a file outside this trash folder, or a place that is in no transcript folder of an agent.
    pub refused: Vec<Entry>,
}

/// Moves the files of a manifest back. A file whose original path is taken stays in the trash,
/// and so does the directory until nothing is left in it. The manifest is a file anybody may have
/// changed: files move only from this directory, and only into the agents' transcript folders.
pub fn restore_dir(paths: &Paths, dir: &Path) -> Result<Restored> {
    let Some(m) = read_manifest(dir)? else { return Ok(Restored::default()) };
    let mut r = Restored::default();
    let mut left = Vec::new();
    for e in m.entries {
        let Ok(stored) = fs::symlink_metadata(&e.stored) else { continue };
        let ours = e.stored.parent() == Some(dir) && stored.is_file() && e.stored.file_name() != Some("manifest.json".as_ref());
        if !ours || !crate::homes::takes_transcript(paths, &e.original) {
            r.refused.push(Entry { original: e.original.clone(), stored: e.stored.clone() });
            left.push(e);
            continue;
        }
        if fs::symlink_metadata(&e.original).is_ok() {
            r.kept.push(e.original.clone());
            left.push(e);
            continue;
        }
        if let Some(p) = e.original.parent() {
            fs::create_dir_all(p)?;
        }
        if let Moved::Both(e) = move_file(&e.stored, &e.original)? {
            return Err(e.context("restored, but a copy is still in the trash"));
        }
        r.moved += 1;
    }
    let named = |path: &Path| path.file_name() == Some("manifest.json".as_ref()) || left.iter().any(|e| e.stored.file_name() == path.file_name());
    r.unknown = fs::read_dir(dir)?.map(|entry| Ok(entry?.path())).collect::<Result<Vec<_>>>()?.into_iter().filter(|path| !named(path)).collect();
    if left.is_empty() && r.unknown.is_empty() {
        fs::remove_file(dir.join("manifest.json"))?;
        fs::remove_dir(dir)?;
    } else {
        write_manifest(dir, &Manifest { entries: left })?;
    }
    Ok(r)
}

/// Native transcript files of a session, per segment.
pub fn native_files(store: &Store, sid: &str) -> Result<Vec<NativeFile>> {
    Ok(store.session_segments(sid)?.into_iter()
        .filter(|s| !s.transcript_path.is_empty())
        .map(|s| NativeFile::new(s.agent, s.id.split_once(':').map_or("", |(_, native)| native), s.transcript_path.into()))
        .collect())
}

/// Confirmation text for native deletion (SPEC §18): every file, restore and purge info, Codex note.
pub fn native_warning(paths: &Paths, cfg: &Config, sid: &str, files: &[NativeFile]) -> Vec<String> {
    let mut l = vec![format!("Transcripts of session {}:", sid.chars().take(8).collect::<String>())];
    for f in files {
        l.push(format!("  [{}] {}{}", f.agent, crate::cli::exact_path(&f.path), if f.seen.is_some() { "" } else { "  (already missing)" }));
    }
    if files.iter().any(|f| f.agent == AgentKind::Agy) {
        l.push("This session has an Antigravity database. Only frag-only trash is available.".into());
        return l;
    }
    if files.iter().any(|f| f.agent == AgentKind::Copilot) {
        l.push("Copilot keeps a session in a folder and in its own index. Only frag-only trash is available.".into());
        return l;
    }
    l.push(format!("They move to {} and can be restored with `frag reopen` until the trash is purged", crate::cli::exact_path(&session_dir(paths, sid))));
    l.push(format!("after {} days. Purging is irreversible.", cfg.trash.purge_after_days));
    if files.iter().any(|f| f.agent == AgentKind::Codex) {
        l.push("Codex keeps its index row (state_5.sqlite, which frag never edits): resuming that thread reports \"no rollout found\".".into());
    }
    l
}

/// Moves the native files of a session to the trash and marks the session trashed.
/// `approved` is what the user confirmed; if the session's files or what is in them changed since,
/// nothing is moved and the user has to confirm again. Nothing moves while an agent has the session: the locks
/// of a start are held from the check, which asks `running` again, to the end of the move.
/// Returns the files moved.
pub fn trash_native(store: &Store, paths: &Paths, sid: &str, approved: &[NativeFile],
                    running: impl FnOnce() -> Result<Vec<Running>>) -> Result<usize> {
    safe_session_id(sid)?;
    let _starts = hold(paths, sid).context("an agent is starting in this session")?;
    if let Some(agent) = crate::launch::running_agents(paths, sid).first() {
        bail!("{} still runs this session; stop it first", agent.name());
    }
    let running = running()?;
    running::refuse(&running, sid)?;
    for f in approved {
        running::refuse_native(store, &running, f.agent, &f.native)?;
    }
    if native_files(store, sid)? != approved {
        return Err(changed());
    }
    if approved.iter().any(|f| f.agent == AgentKind::Agy) {
        bail!("Antigravity manages its own SQLite conversations; use frag-only trash or agy conversations clean");
    }
    if approved.iter().any(|f| f.agent == AgentKind::Copilot) {
        bail!("Copilot keeps a session in a folder and in its own index; use frag-only trash or delete it in copilot");
    }
    for f in approved.iter().filter(|f| f.seen.is_some()) {
        inside_agent_roots(paths, f.agent, &f.path)?;
    }
    let m = move_files(approved, &session_dir(paths, sid))?;
    store.set_status(sid, "trashed")?;
    Ok(m.entries.len())
}

/// The locks of a start, for each agent: nothing starts in the session, and only one at a time moves or
/// deletes its files.
fn hold(paths: &Paths, sid: &str) -> Result<Vec<crate::launch::ActiveSessionLock>> {
    AgentKind::ALL.into_iter().map(|agent| crate::launch::ActiveSessionLock::try_acquire_start(paths, sid, agent)).collect()
}

/// Moves native files back (if trashed) and marks the session active.
pub fn reopen(store: &Store, paths: &Paths, sid: &str) -> Result<Restored> {
    safe_session_id(sid)?;
    let _held = hold(paths, sid).context("an agent is starting in this session, or its files are moving; try again")?;
    // It may have been purged while this waited.
    store.session(sid)?;
    let dir = session_dir(paths, sid);
    let n = restore_dir(paths, &dir)?;
    store.set_status(sid, "active")?;
    // Reopening also shows a session that the curation rules hid, for good.
    store.set_keep(sid)?;
    Ok(n)
}

/// Deletes sessions trashed longer than `trash.purge_after_days`, including their trash directories.
pub fn purge_expired(store: &Store, paths: &Paths, cfg: &Config) -> Result<usize> {
    let cutoff = now_ms() - cfg.trash.purge_after_days as i64 * 86_400_000;
    let ids: Vec<String> = {
        let mut st = store
            .conn
            .prepare("SELECT id FROM sessions WHERE status='trashed' AND trashed_at IS NOT NULL AND trashed_at < ?1")?;
        st.query_map([cutoff], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
    };
    let mut purged = 0;
    for id in &ids {
        purged += usize::from(purge(store, paths, id, cutoff)?);
    }
    Ok(purged)
}

/// False for a session that was reopened since it was found, or that somebody reopens now.
fn purge(store: &Store, paths: &Paths, id: &str, cutoff: i64) -> Result<bool> {
    safe_session_id(id)?;
    let Ok(_held) = hold(paths, id) else { return Ok(false) };
    let tx = store.immediate_tx()?;
    if !tx.query_row("SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1 AND status='trashed' AND trashed_at < ?2)",
        rusqlite::params![id, cutoff], |r| r.get(0))? {
        return Ok(false);
    }
    let d = session_dir(paths, id);
    if d.exists() {
        fs::remove_dir_all(&d)?;
    }
    crate::crew::images::remove(paths, id)?;
    store.purge_rows(id)?;
    tx.commit()?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A home, its Claude transcript folder and a trash folder of a session.
    fn places() -> (tempfile::TempDir, Paths, PathBuf, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        paths.ensure().unwrap();
        let (projects, trash) = (paths.agent_root(AgentKind::Claude).join("projects/p"), session_dir(&paths, "s1"));
        fs::create_dir_all(&projects).unwrap();
        (d, paths, projects, trash)
    }

    fn seen(files: &[&PathBuf]) -> Vec<NativeFile> {
        files.iter().map(|f| NativeFile::new(AgentKind::Claude, "n", (*f).clone())).collect()
    }

    #[test]
    fn a_source_written_during_its_copy_stays() {
        use std::io::{Read, Write};
        let (_d, _, projects, trash) = places();
        fs::create_dir_all(&trash).unwrap();
        let file = projects.join("a.jsonl");
        fs::write(&file, "first\n").unwrap();
        // The agent writes once the copy has read all there was.
        struct Agent<'a>(fs::File, &'a Path, bool);
        impl Read for Agent<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.0.read(buf)?;
                if n == 0 && !std::mem::replace(&mut self.2, true) {
                    fs::File::options().append(true).open(self.1)?.write_all(b"second\n")?;
                }
                Ok(n)
            }
        }
        let input = Agent(fs::File::open(&file).unwrap(), &file, false);
        let to = trash.join("0-a.jsonl");
        let err = copy_and_remove(&file, &to, input, Stamp::of(&fs::metadata(&file).unwrap())).unwrap_err();
        assert!(err.to_string().contains("changed while it was copied"), "{err:#}");
        assert_eq!(fs::read_to_string(&file).unwrap(), "first\nsecond\n");
        assert!(!to.exists(), "half a transcript is no copy");
    }

    #[test]
    fn a_copy_whose_source_cannot_go_keeps_its_entry() {
        use std::os::unix::fs::PermissionsExt;
        let (_d, _, projects, trash) = places();
        let file = projects.join("a.jsonl");
        fs::write(&file, "data").unwrap();
        fs::set_permissions(&projects, fs::Permissions::from_mode(0o555)).unwrap();
        let moved = move_files_by(&seen(&[&file]), &trash, |from, to| finish_move(from, to, Err(std::io::Error::from_raw_os_error(libc::EXDEV))));
        fs::set_permissions(&projects, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(moved.unwrap_err().to_string().contains("with a copy at"));
        let entries = read_manifest(&trash).unwrap().unwrap().entries;
        assert_eq!((entries.len(), fs::read_to_string(&entries[0].stored).unwrap()), (1, "data".into()));
        assert_eq!(fs::read_to_string(&file).unwrap(), "data");
    }

    #[test]
    fn a_manifest_moves_nothing_from_or_to_elsewhere() {
        let (d, paths, projects, trash) = places();
        fs::create_dir_all(&trash).unwrap();
        let (mine, link) = (d.path().join("diary.txt"), projects.parent().unwrap().join("linked"));
        fs::write(&mine, "mine").unwrap();
        fs::create_dir_all(d.path().join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(d.path().join("elsewhere"), &link).unwrap();
        std::os::unix::fs::symlink(&mine, trash.join("4-e")).unwrap();
        for n in 1..=3 { fs::write(trash.join(format!("{n}-x")), "session").unwrap(); }
        let entry = |original: PathBuf, stored: PathBuf| Entry { original, stored };
        let bad = || vec![
            entry(projects.join("a.jsonl"), mine.clone()),
            entry(projects.join("b.jsonl"), trash.join("../../../../../diary.txt")),
            entry(d.path().join("b.jsonl"), trash.join("1-x")),
            entry(link.join("deep/c.jsonl"), trash.join("2-x")),
            entry(projects.join("../../settings.json"), trash.join("3-x")),
            entry(projects.join("e.jsonl"), trash.join("4-e")),
        ];
        let present = |entries: Vec<Entry>| entries.into_iter().filter(|e| fs::symlink_metadata(&e.stored).is_ok()).collect::<Vec<_>>();
        write_manifest(&trash, &Manifest { entries: bad() }).unwrap();
        let r = restore_dir(&paths, &trash).unwrap();
        assert_eq!((r.moved, r.refused), (0, present(bad())));
        assert_eq!(fs::read_to_string(&mine).unwrap(), "mine");
        assert!((1..=3).all(|n| trash.join(format!("{n}-x")).exists()) && trash.join("manifest.json").exists());
        assert!(!d.path().join("elsewhere/deep").exists() && !projects.join("a.jsonl").exists());
    }

    #[test]
    fn a_manifest_names_no_other_file_as_taken_and_not_itself() {
        let (d, paths, projects, trash) = places();
        fs::create_dir_all(&trash).unwrap();
        let settings = d.path().join(".claude/settings.json");
        fs::write(&settings, "{}").unwrap();
        fs::write(trash.join("1-x"), "session").unwrap();
        let bad = vec![
            Entry { original: settings.clone(), stored: trash.join("1-x") },
            Entry { original: projects.join("m.jsonl"), stored: trash.join("manifest.json") },
        ];
        write_manifest(&trash, &Manifest { entries: bad }).unwrap();
        let r = restore_dir(&paths, &trash).unwrap();
        assert_eq!((r.moved, r.kept, r.refused.iter().map(|e| e.original.clone()).collect()), (0, vec![], vec![settings, projects.join("m.jsonl")]));
        assert!(trash.join("manifest.json").exists() && !projects.join("m.jsonl").exists());
    }

    #[test]
    fn a_file_that_changed_during_the_question_stays() {
        use crate::model::SegmentMeta;
        use crate::store::SegmentUpsert;
        let (_d, paths, projects, _) = places();
        let store = Store::open_in_memory().unwrap();
        let file = projects.join("a.jsonl");
        let segment = store.upsert_segment(&SegmentUpsert {
            agent: AgentKind::Claude, native_id: "n1", transcript_path: &file.to_string_lossy(), cwd: "/w", meta: &SegmentMeta::default() }).unwrap();
        let sid = store.ensure_session_for_segment(&segment).unwrap();
        // Shown as missing, there now; then another file of the same length; then one that grew.
        let mut shown = native_files(&store, &sid).unwrap();
        let other = projects.join("other");
        for step in 0..3 {
            match step {
                0 => fs::write(&file, "one").unwrap(),
                1 => { fs::write(&other, "two").unwrap(); fs::rename(&other, &file).unwrap(); }
                _ => fs::write(&file, "longer").unwrap(),
            }
            let err = trash_native(&store, &paths, &sid, &shown, || Ok(Vec::new())).unwrap_err();
            assert!(err.to_string().contains("changed since you confirmed") && file.exists(), "{step}: {err:#}");
            assert!(move_files(&shown, &session_dir(&paths, &sid)).is_err() == shown[0].seen.is_some() && file.exists(), "{step}");
            shown = native_files(&store, &sid).unwrap();
        }
        assert_eq!(trash_native(&store, &paths, &sid, &shown, || Ok(Vec::new())).unwrap(), 1);
    }

    #[test]
    fn a_session_reopened_meanwhile_is_not_purged() {
        let (_d, paths, projects, _) = places();
        let store = Store::open_in_memory().unwrap();
        let sid = store.create_session("old", "/w", "frag").unwrap();
        let (file, dir) = (projects.join("a.jsonl"), session_dir(&paths, &sid));
        fs::write(&file, "data").unwrap();
        move_files(&seen(&[&file]), &dir).unwrap();
        store.set_status(&sid, "trashed").unwrap();
        let later = now_ms() + 1000;
        // Somebody reopens it now.
        let held = hold(&paths, &sid).unwrap();
        assert!(!purge(&store, &paths, &sid, later).unwrap() && dir.exists());
        assert!(reopen(&store, &paths, &sid).unwrap_err().to_string().contains("files are moving"));
        drop(held);
        // It was reopened after the purge had listed it.
        reopen(&store, &paths, &sid).unwrap();
        assert!(!purge(&store, &paths, &sid, later).unwrap());
        assert!(file.exists() && store.session(&sid).is_ok());
        store.set_status(&sid, "trashed").unwrap();
        assert!(purge(&store, &paths, &sid, later).unwrap() && reopen(&store, &paths, &sid).is_err());
    }

    #[test]
    fn move_copies_exclusively_when_rename_is_unavailable() -> Result<()> {
        for code in [libc::EINVAL, libc::ENOSYS, libc::EOPNOTSUPP, libc::ENOTSUP, libc::EXDEV] {
            let d = tempfile::tempdir()?;
            let src = d.path().join("session");
            let dest = d.path().join("stored");
            let fallback = || finish_move(&src, &dest, Err(std::io::Error::from_raw_os_error(code)));
            fs::write(&src, "transcript")?;
            fallback()?;
            assert_eq!(fs::read_to_string(&dest)?, "transcript");
            assert!(!src.exists());
            fs::write(&src, "new")?;
            assert!(fallback().is_err());
            assert_eq!(fs::read_to_string(&src)?, "new");
            assert_eq!(fs::read_to_string(&dest)?, "transcript");
            let link = d.path().join("link");
            std::os::unix::fs::symlink("missing", &link)?;
            assert!(finish_move(&src, &link, Err(std::io::Error::from_raw_os_error(code))).is_err());
            assert_eq!(fs::read_link(link)?, Path::new("missing"));
            assert!(!d.path().join("missing").exists());
            assert_eq!(fs::read_to_string(&src)?, "new");
        }
        Ok(())
    }

    #[test]
    fn copy_without_hard_links_still_requires_a_free_name() -> Result<()> {
        let d = tempfile::tempdir()?;
        let mut input = b"first".as_slice();
        let dest = d.path().join("dest");
        copy_without_links(&mut input, &dest)?;
        input = b"second".as_slice();
        assert!(copy_without_links(&mut input, &dest).is_err());
        assert_eq!(fs::read_to_string(&dest)?, "first");
        let link = d.path().join("link");
        std::os::unix::fs::symlink("missing", &link)?;
        assert!(copy_without_links(&mut input, &link).is_err());
        assert!(!d.path().join("missing").exists());
        Ok(())
    }

    #[test]
    fn failed_exclusive_copy_cleans_up_only_its_own_file() -> Result<()> {
        use std::io::{self, Read};
        struct Failure<'a>(Option<&'a Path>);
        impl Read for Failure<'_> {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                if let Some(path) = self.0 {
                    fs::rename(path, path.with_extension("old"))?;
                    fs::write(path, "replacement")?;
                }
                Err(io::Error::other("copy interrupted"))
            }
        }
        let d = tempfile::tempdir()?;
        let dest = d.path().join("dest");
        let mut input = b"partial".as_slice().chain(Failure(None));
        assert!(copy_without_links(&mut input, &dest).is_err());
        assert!(!dest.exists(), "a retry needs the name to remain free");
        let mut input = b"partial".as_slice().chain(Failure(Some(&dest)));
        assert!(copy_without_links(&mut input, &dest).is_err());
        assert_eq!(fs::read_to_string(dest)?, "replacement");
        Ok(())
    }

    #[test]
    fn move_propagates_rename_errors_unrelated_to_support() -> Result<()> {
        let d = tempfile::tempdir()?;
        let src = d.path().join("original");
        let dest = d.path().join("dest");
        fs::write(&src, "sample")?;
        for code in [libc::EACCES, libc::EEXIST] {
            assert!(finish_move(&src, &dest, Err(std::io::Error::from_raw_os_error(code))).is_err());
            assert_eq!(fs::read_to_string(&src)?, "sample");
            assert!(!dest.exists());
        }
        Ok(())
    }

    #[test]
    fn restore_keeps_an_occupied_directory_entry() -> Result<()> {
        let (_d, paths, projects, trash) = places();
        let file = projects.join("session.jsonl");
        fs::write(&file, "session")?;
        let manifest = move_files(&seen(&[&file]), &trash)?;
        std::os::unix::fs::symlink("pending", &file)?;
        let result = restore_dir(&paths, &trash)?;
        assert_eq!(result.kept, vec![file.clone()]);
        assert_eq!(fs::read_link(file)?, Path::new("pending"));
        assert_eq!(read_manifest(&trash)?, Some(manifest));
        Ok(())
    }

    #[test]
    fn move_and_restore() {
        let (_d, paths, projects, tdir) = places();
        let a = projects.join("a.jsonl");
        fs::write(&a, "data").unwrap();
        let missing = projects.join("gone.jsonl");
        let m = move_files(&seen(&[&a, &missing]), &tdir).unwrap();
        // The project's folder went with its last transcript.
        fs::remove_dir(&projects).unwrap();
        assert_eq!(m.entries.len(), 1);
        assert!(!a.exists());
        assert_eq!(fs::read_to_string(&m.entries[0].stored).unwrap(), "data");
        assert_eq!(read_manifest(&tdir).unwrap(), Some(m));
        assert_eq!(restore_dir(&paths, &tdir).unwrap(), Restored { moved: 1, ..Default::default() });
        assert_eq!(fs::read_to_string(&a).unwrap(), "data");
        assert!(!tdir.exists());
    }

    #[test]
    fn restore_keeps_a_file_whose_path_is_taken() {
        let (_d, paths, projects, tdir) = places();
        let (a, b) = (projects.join("a.jsonl"), projects.join("b.jsonl"));
        fs::write(&a, "newer").unwrap();
        fs::write(&b, "b").unwrap();
        move_files(&seen(&[&a, &b]), &tdir).unwrap();
        // Sync brought back an older copy of a.
        fs::write(&a, "older").unwrap();
        let r = restore_dir(&paths, &tdir).unwrap();
        assert_eq!(r, Restored { moved: 1, kept: vec![a.clone()], ..Default::default() });
        assert_eq!(fs::read_to_string(&a).unwrap(), "older");
        assert_eq!(fs::read_to_string(&b).unwrap(), "b");
        // The newer copy is still in the trash, and only it is listed.
        let m = read_manifest(&tdir).unwrap().unwrap();
        assert_eq!(m.entries.len(), 1);
        assert_eq!(fs::read_to_string(&m.entries[0].stored).unwrap(), "newer");
        // Once the path is free, it comes back.
        fs::remove_file(&a).unwrap();
        assert_eq!(restore_dir(&paths, &tdir).unwrap().moved, 1);
        assert_eq!(fs::read_to_string(&a).unwrap(), "newer");
        assert!(!tdir.exists());
    }

    #[test]
    fn a_file_is_named_before_it_moves() {
        let (_d, paths, projects, tdir) = places();
        let a = projects.join("a.jsonl");
        fs::write(&a, "data").unwrap();
        fs::create_dir_all(&tdir).unwrap();
        // The move fails: its place is taken. Nothing is left of its entry.
        fs::write(tdir.join("0-a.jsonl"), "taken").unwrap();
        assert!(move_files(&seen(&[&a]), &tdir).is_err());
        assert_eq!(read_manifest(&tdir).unwrap(), Some(Manifest::default()));
        // Cut short between the entry and the move: a restore finds nothing to do.
        write_manifest(&tdir, &Manifest { entries: vec![Entry { original: a.clone(), stored: tdir.join("2-a.jsonl") }] }).unwrap();
        fs::remove_file(tdir.join("0-a.jsonl")).unwrap();
        assert_eq!(restore_dir(&paths, &tdir).unwrap(), Restored::default());
        assert_eq!(fs::read_to_string(&a).unwrap(), "data");
        assert!(!tdir.exists());
    }

    #[test]
    fn restore_never_deletes_a_file_no_entry_names() {
        let (_d, paths, projects, tdir) = places();
        let a = projects.join("a.jsonl");
        fs::write(&a, "data").unwrap();
        move_files(&seen(&[&a]), &tdir).unwrap();
        let stray = tdir.join("2-b.jsonl");
        fs::write(&stray, "other").unwrap();
        assert_eq!(restore_dir(&paths, &tdir).unwrap(), Restored { moved: 1, unknown: vec![stray.clone()], ..Default::default() });
        assert_eq!(fs::read_to_string(&stray).unwrap(), "other");
    }

    #[test]
    fn a_damaged_manifest_stops_the_restore() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();
        let sid = store.create_session("test", "/w", "external").unwrap();
        store.set_status(&sid, "trashed").unwrap();
        let (a, tdir) = (d.path().join("a.jsonl"), session_dir(&paths, &sid));
        fs::write(&a, "data").unwrap();
        move_files(&seen(&[&a]), &tdir).unwrap();
        fs::write(tdir.join("manifest.json"), "{\"entries\": [").unwrap();
        assert!(reopen(&store, &paths, &sid).unwrap_err().to_string().contains("manifest.json is damaged"));
        assert_eq!(store.session(&sid).unwrap().status, "trashed");
        assert_eq!(fs::read_to_string(tdir.join("0-a.jsonl")).unwrap(), "data");
        fs::write(&a, "newer").unwrap();
        assert!(move_files(&seen(&[&a]), &tdir).is_err(), "the names in it are not overwritten");
    }

    #[test]
    fn a_folder_name_cannot_hide_a_line_of_the_warning() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        let files = seen(&[&PathBuf::from("/p/a\u{1b}[2K\u{1b}[1A\n  [claude] /safe\tx\u{202e}y/a.jsonl")]);
        let warning = native_warning(&paths, &Config::default(), "019f0000", &files);
        assert_eq!(warning[1], "  [claude] /p/a\\u{1b}[2K\\u{1b}[1A\\n  [claude] /safe\\tx\\u{202e}y/a.jsonl  (already missing)");
        assert!(warning.iter().all(|line| !line.chars().any(char::is_control)));
    }

    #[test]
    fn trash_native_moves_only_the_approved_list() {
        use crate::model::SegmentMeta;
        use crate::store::SegmentUpsert;
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();
        fs::create_dir_all(paths.agent_root(AgentKind::Claude).join("projects")).unwrap();
        let f = paths.agent_root(AgentKind::Claude).join("projects/a.jsonl");
        fs::write(&f, "x").unwrap();
        let meta = SegmentMeta::default();
        let path = f.to_string_lossy().into_owned();
        let seg = store.upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "n1", transcript_path: &path, cwd: "/w", meta: &meta }).unwrap();
        let sid = store.ensure_session_for_segment(&seg).unwrap();
        // The user saw no file at all: nothing moves.
        assert!(trash_native(&store, &paths, &sid, &[], || Ok(Vec::new())).is_err());
        assert!(f.exists());
        let shown = native_files(&store, &sid).unwrap();
        assert_eq!(trash_native(&store, &paths, &sid, &shown, || Ok(Vec::new())).unwrap(), 1);
        assert!(!f.exists());
    }

    #[test]
    fn running_session_cannot_be_trashed() {
        use crate::model::SegmentMeta;
        use crate::running::tests::{info, put};
        use crate::store::SegmentUpsert;
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();
        fs::create_dir_all(paths.agent_root(AgentKind::Claude).join("projects")).unwrap();
        let f = paths.agent_root(AgentKind::Claude).join("projects/a.jsonl");
        fs::write(&f, "x").unwrap();
        let meta = SegmentMeta::default();
        let path = f.to_string_lossy().into_owned();
        let seg = store.upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "n1", transcript_path: &path, cwd: "/w", meta: &meta }).unwrap();
        let sid = store.ensure_session_for_segment(&seg).unwrap();
        let hosts = d.path().join("hosts");
        put(&hosts, &info("h1", Some(&sid), AgentKind::Claude, d.path()));
        let running = running::collect(&store, Some(&hosts), None).unwrap();
        let shown = native_files(&store, &sid).unwrap();
        let err = trash_native(&store, &paths, &sid, &shown, || Ok(running)).unwrap_err();
        assert_eq!(err.to_string(), "Claude still runs this session; stop it first");
        assert!(f.exists() && store.session(&sid).unwrap().status == "active");
    }

    #[test]
    fn a_copilot_session_is_never_deleted_natively() {
        use crate::model::SegmentMeta;
        use crate::store::SegmentUpsert;
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();
        let folder = paths.agent_root(AgentKind::Copilot).join("session-state/s");
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join("events.jsonl");
        fs::write(&file, "x").unwrap();
        let path = file.to_string_lossy().into_owned();
        let seg = store.upsert_segment(&SegmentUpsert { agent: AgentKind::Copilot, native_id: "n1", transcript_path: &path, cwd: "/w", meta: &SegmentMeta::default() }).unwrap();
        let sid = store.ensure_session_for_segment(&seg).unwrap();
        let shown = native_files(&store, &sid).unwrap();
        assert!(native_warning(&paths, &Config::default(), &sid, &shown).last().unwrap().contains("Only frag-only trash"));
        let err = trash_native(&store, &paths, &sid, &shown, || Ok(Vec::new())).unwrap_err();
        assert!(err.to_string().starts_with("Copilot keeps a session in a folder"), "{err}");
        assert!(file.exists() && store.session(&sid).unwrap().status == "active");
    }

    #[test]
    fn a_session_locked_after_confirmation_cannot_be_trashed() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();
        let sid = store.create_session("test", "/w", "external").unwrap();
        let shown = native_files(&store, &sid).unwrap();
        let _held = crate::launch::ActiveSessionLock::try_acquire_agent(&paths, &sid, AgentKind::Claude).unwrap();
        assert!(trash_native(&store, &paths, &sid, &shown, || Ok(Vec::new())).is_err());
        assert_eq!(store.session(&sid).unwrap().status, "active");
        drop(_held);
        // A start under way, before any agent has its lock.
        let _start = crate::launch::ActiveSessionLock::try_acquire_start(&paths, &sid, AgentKind::Codex).unwrap();
        let err = trash_native(&store, &paths, &sid, &shown, || Ok(Vec::new())).unwrap_err();
        assert_eq!(err.to_string(), "an agent is starting in this session");
    }

    #[test]
    fn session_in_a_herdr_tab_cannot_be_trashed() {
        use crate::model::SegmentMeta;
        use crate::store::SegmentUpsert;
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();
        let meta = SegmentMeta::default();
        let seg = store.upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "n1", transcript_path: "n1", cwd: "/w", meta: &meta }).unwrap();
        let sid = store.ensure_session_for_segment(&seg).unwrap();
        let stub = crate::herdr::tests::Stub::new();
        stub.list(&[(2, &format!("frag-{}-claude", &sid[..8]), "idle", None)]);
        running::record(&store, &running::Start {
            id: "w1:p2".into(), session: Some(sid.clone()), agent: AgentKind::Claude, native: None, cwd: "/w".into(),
            tab: Some("w1:t2".into()), before: Vec::new(), workspace: "personal".into(), started_at: 1, process: None,
        }).unwrap();
        let running = running::collect(&store, None, Some(&crate::running::Tabs { list: stub.herdr().agents().unwrap(), asked_at: i64::MAX })).unwrap();
        let shown = native_files(&store, &sid).unwrap();
        let err = trash_native(&store, &paths, &sid, &shown, || Ok(running)).unwrap_err();
        assert_eq!(err.to_string(), "Claude still runs this session; stop it first");
        assert_eq!(store.session(&sid).unwrap().status, "active");
    }

    #[test]
    fn linked_transcript_folders_are_allowed_and_other_links_refused() {
        use std::os::unix::fs::symlink;
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        let claude = paths.agent_root(AgentKind::Claude).to_path_buf();
        let codex = paths.agent_root(AgentKind::Codex).to_path_buf();
        fs::create_dir_all(&claude).unwrap();
        fs::create_dir_all(&codex).unwrap();
        // As Omarchy links an added account into the primary home.
        for (root, name) in [(&claude, "projects"), (&codex, "sessions"), (&codex, "archived_sessions")] {
            let shared = d.path().join("primary").join(name);
            fs::create_dir_all(&shared).unwrap();
            symlink(&shared, root.join(name)).unwrap();
            let file = root.join(name).join("a.jsonl");
            fs::write(&file, "x").unwrap();
            let agent = if root == &claude { AgentKind::Claude } else { AgentKind::Codex };
            inside_agent_roots(&paths, agent, &file).unwrap();
        }
        // A link to a folder which is no transcript folder of an agent, beside or inside one.
        let other = d.path().join("other");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("a.jsonl"), "x").unwrap();
        for link in [claude.join("escape"), claude.join("projects/escape"), codex.join("sessions/escape")] {
            symlink(&other, &link).unwrap();
            assert!(inside_agent_roots(&paths, if link.starts_with(&claude) { AgentKind::Claude } else { AgentKind::Codex }, &link.join("a.jsonl")).is_err(), "{}", link.display());
        }
        // A file of the agent home outside its transcript folders.
        fs::write(codex.join("auth.json"), "x").unwrap();
        assert!(inside_agent_roots(&paths, AgentKind::Codex, &codex.join("auth.json")).is_err());
    }

    #[test]
    fn native_removal_stays_inside_agent_roots() {
        use crate::model::SegmentMeta;
        use crate::store::SegmentUpsert;
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();
        let claude_root = d.path().join(".claude/projects");
        fs::create_dir_all(&claude_root).unwrap();

        // 1. A path outside agent_root is refused.
        let outside = d.path().join("outside.jsonl");
        fs::write(&outside, "secret").unwrap();
        let meta = SegmentMeta::default();
        let out_path = outside.to_string_lossy().into_owned();
        let seg_out = store.upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "n-out", transcript_path: &out_path, cwd: "/w", meta: &meta }).unwrap();
        let sid_out = store.ensure_session_for_segment(&seg_out).unwrap();
        let shown_out = native_files(&store, &sid_out).unwrap();
        assert!(trash_native(&store, &paths, &sid_out, &shown_out, || Ok(Vec::new())).is_err());
        assert!(outside.exists());

        // 2. A symlink inside agent_root is refused (even when pointing inside agent_root),
        // and a file reached through a symlinked directory pointing outside is also refused.
        let target = claude_root.join("real.jsonl");
        fs::write(&target, "real").unwrap();
        let link = claude_root.join("link.jsonl");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let link_path = link.to_string_lossy().into_owned();
        let seg_link = store.upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "n-link", transcript_path: &link_path, cwd: "/w", meta: &meta }).unwrap();
        let sid_link = store.ensure_session_for_segment(&seg_link).unwrap();
        let shown_link = native_files(&store, &sid_link).unwrap();
        assert!(trash_native(&store, &paths, &sid_link, &shown_link, || Ok(Vec::new())).is_err());
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert!(target.exists());

        let escaped_dir = d.path().join("escaped");
        fs::create_dir_all(&escaped_dir).unwrap();
        let escaped_file = escaped_dir.join("escape.jsonl");
        fs::write(&escaped_file, "secret").unwrap();
        std::os::unix::fs::symlink(&escaped_dir, claude_root.join("escape-dir")).unwrap();
        let via_dir = claude_root.join("escape-dir/escape.jsonl");
        let via_dir_path = via_dir.to_string_lossy().into_owned();
        let seg_esc = store.upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "n-esc", transcript_path: &via_dir_path, cwd: "/w", meta: &meta }).unwrap();
        let sid_esc = store.ensure_session_for_segment(&seg_esc).unwrap();
        let shown_esc = native_files(&store, &sid_esc).unwrap();
        assert!(trash_native(&store, &paths, &sid_esc, &shown_esc, || Ok(Vec::new())).is_err());
        assert!(escaped_file.exists());

        // 3. A regular file inside agent_root still needs interactive confirmation, then moves.
        let target_path = target.to_string_lossy().into_owned();
        let seg_ok = store.upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "n-ok", transcript_path: &target_path, cwd: "/w", meta: &meta }).unwrap();
        let sid_ok = store.ensure_session_for_segment(&seg_ok).unwrap();
        assert!(trash_native(&store, &paths, &sid_ok, &[], || Ok(Vec::new())).is_err());
        assert!(target.exists());
        let shown_ok = native_files(&store, &sid_ok).unwrap();
        assert_eq!(trash_native(&store, &paths, &sid_ok, &shown_ok, || Ok(Vec::new())).unwrap(), 1);
        assert!(!target.exists());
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
