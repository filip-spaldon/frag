//! What a job changed: the files of the project, of known places and of the paths its commands name.

pub mod paths;
pub mod places;
mod project;
mod store;
#[cfg(test)]
mod tests;

use super::JobId;
use crate::config::Paths;
use crate::fs_safe::{private, private_places, read_regular};
use anyhow::{Context, Result, bail, ensure};
use frag_privacy::{Firewall, ScanOptions, ScanPolicy};
use project::{Moment, Project};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, UNIX_EPOCH};
use store::{Hidden, Pair, Seen, State, Store, same};

const MAX_FILES: usize = 20_000;
const MAX_FILE: u64 = 5 * 1024 * 1024;
const MAX_PLACE_FILE: u64 = 1024 * 1024;
/// A named folder with more files is only listed.
const MAX_NAMED: usize = 1_000;

const IN_GIT: &str = "the project is under git, so bring it back with git";

/// Whether frag can bring back a file's old content.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Undo {
    Yes,
    /// Yes, but the diff may hold more than the crew's work. The text says so before the user confirms.
    Ask(String),
    No(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedFile {
    pub path: PathBuf,
    /// `A`, `M` or `D`, as in git.
    pub status: char,
    pub added: u32,
    pub removed: u32,
    /// The crew's own change: named by the agent or part of the project. The others also changed meanwhile.
    pub named: bool,
    pub undo: Undo,
}

/// A branch, tag or HEAD that points elsewhere after a job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefMove {
    pub name: String,
    pub from: Option<String>,
    pub to: Option<String>,
}

/// Records what the jobs of one crew change. Contents go to git repositories of frag's own in `<data>/snapshots`.
#[derive(Debug, Serialize, Deserialize)]
pub struct Recorder {
    cwd: PathBuf,
    home: PathBuf,
    data: PathBuf,
    session: String,
    /// Places whose content is never kept, as they were when the crew was opened, and what links with secret names lead to.
    private: Vec<PathBuf>,
    /// None when the crew was opened outside git.
    project: Option<Project>,
    max_files: usize,
    /// The folder has more files than that: only the subfolders a job touches are captured, if they are small enough.
    wide: bool,
    subfolders: BTreeMap<PathBuf, bool>,
    /// The known places with their real paths, and what symlinks in them lead to.
    places: BTreeSet<PathBuf>,
    left_out: BTreeSet<PathBuf>,
    jobs: BTreeMap<JobId, Job>,
    /// The files outside git as they were last seen. A copy for a restart is on disk.
    #[serde(skip)]
    seen: Option<State>,
    /// The same for files of the project that differ from HEAD.
    #[serde(skip)]
    dirty: State,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Job {
    running: bool,
    /// Since 1970.
    begun: Duration,
    start: Option<Moment>,
    /// frag restarted and could not read what it knew of the files. Nothing of this job can be undone.
    lost: bool,
    named: BTreeSet<PathBuf>,
    /// Paths of actions that nobody has said yes to: kept, but not named by the job.
    #[serde(default)]
    looked_at: BTreeSet<PathBuf>,
    /// Named folders with many files, which are only listed, and with too many to look at.
    listed: BTreeSet<PathBuf>,
    unseen: BTreeSet<PathBuf>,
    /// Outside git: files before the job, as the last action on them left them, and touched by someone else since.
    first: BTreeMap<PathBuf, Option<Seen>>,
    left: BTreeMap<PathBuf, Left>,
    others: BTreeSet<PathBuf>,
    changes: BTreeMap<PathBuf, Change>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Left { seen: Option<Seen>, exact: bool }

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Change { before: Option<Seen>, after: Option<Seen>, in_git: bool, undo: Undo }

impl Change {
    fn sides(&self) -> impl Iterator<Item = &Seen> { self.before.iter().chain(&self.after) }

    /// Why only the name can be shown. A submodule that moved to another commit shows that.
    fn hidden(&self) -> Option<Hidden> {
        let commit = |seen: &Option<Seen>| seen.as_ref().and_then(|seen| seen.oid.clone());
        self.sides().find_map(|seen| seen.hidden).filter(|hidden| *hidden != Hidden::Submodule || commit(&self.before) == commit(&self.after))
    }

    fn status(&self) -> char {
        match (&self.before, &self.after) { (None, _) => 'A', (_, None) => 'D', _ => 'M' }
    }
}

impl Job {
    fn names(&self, path: &Path) -> bool { within(path, &self.named) }

    /// What to take for a file's state before the job. `known`: frag had looked where it lies, so without `old` there
    /// was none. Otherwise it may be older than the job, and counts only if it was written since.
    fn earlier(&self, path: &Path, old: Option<Seen>, known: bool) -> Option<Option<Seen>> {
        if old.is_some() || known { return Some(old); }
        let changed = path.symlink_metadata().is_ok_and(|meta| Duration::new(meta.ctime() as u64, meta.ctime_nsec() as u32) >= self.begun);
        changed.then(|| Some(Seen::hidden(0, Hidden::Unseen)))
    }
}

fn within(path: &Path, folders: &BTreeSet<PathBuf>) -> bool { path.ancestors().any(|path| folders.contains(path)) }

fn leads_into(path: &Path, folders: &BTreeSet<PathBuf>) -> bool { within(path, folders) || within(&leads_to(path, 40), folders) }

/// Where a path leads, also when the file or what a link names is gone.
fn leads_to(path: &Path, hops: u8) -> PathBuf {
    if let Ok(real) = path.canonicalize() { return real; }
    let (Some(folder), Some(name)) = (path.parent(), path.file_name()) else { return path.into() };
    let folder = leads_to(folder, hops);
    let own = folder.join(name);
    match fs::read_link(&own) {
        Ok(target) if hops > 0 => leads_to(&folder.join(target), hops - 1),
        _ => own,
    }
}

impl Recorder {
    pub fn open(cwd: &Path, paths: &Paths, session: &str) -> Result<Self> {
        ensure!(is_session(session), "invalid session id");
        let (cwd, home) = (cwd.canonicalize()?, paths.home.canonicalize()?);
        fs::DirBuilder::new().recursive(true).mode(0o700).create(paths.data_dir.join("snapshots"))?;
        let recorder = Self { project: Project::find(&cwd, &home), cwd, home, data: paths.data_dir.canonicalize()?, session: session.into(),
            private: private_places(paths), max_files: MAX_FILES, wide: false, subfolders: BTreeMap::new(), places: BTreeSet::new(),
            left_out: BTreeSet::new(), jobs: BTreeMap::new(), seen: None, dirty: State::new() };
        recorder.delete_old()?;
        Ok(recorder)
    }

    /// The folder the crew was opened in.
    pub fn cwd(&self) -> &Path { &self.cwd }

    /// The folder whose files are the crew's work: the repository, or the folder the crew was opened in.
    pub fn project(&self) -> &Path { self.project.as_ref().map_or(&self.cwd, |project| project.top()) }

    /// The turns that have begun and not ended.
    pub fn open_turns(&self) -> Vec<JobId> { self.jobs.iter().filter(|(_, job)| job.running).map(|(id, _)| *id).collect() }

    /// Folders with too many files, where changes can be missed. The window has to say so.
    pub fn left_out(&self) -> BTreeSet<&Path> {
        let large = self.subfolders.iter().filter(|(_, small)| !**small).map(|(folder, _)| folder);
        self.left_out.iter().chain(large).chain(self.jobs.values().flat_map(|job| &job.unseen))
            .chain(self.wide.then_some(&self.cwd)).map(PathBuf::as_path).collect()
    }

    /// Snapshots are kept for 30 days: the ones of known places by their age, the rest with the last job of a crew.
    fn delete_old(&self) -> Result<()> {
        for entry in fs::read_dir(self.data.join("snapshots"))?.flatten().filter(|entry| entry.file_name().to_str().is_some_and(is_session)) {
            // Another crew may delete the same folder.
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() && meta.modified()?.elapsed().is_ok_and(|age| age > store::KEPT) { let _ = fs::remove_dir_all(entry.path()); }
        }
        self.outside().expire(true).map(drop)
    }

    pub fn begin(&mut self, job: JobId) -> Result<()> {
        ensure!(!self.jobs.contains_key(&job), "job {job} has already begun");
        // The times of files lag behind the clock by up to a tick.
        let begun = UNIX_EPOCH.elapsed()?.saturating_sub(Duration::from_millis(20));
        self.load();
        if !self.jobs.values().any(|job| job.running) {
            // Older contents may go once no job needs them. What was let go must be read again.
            if !self.outside().renew(&self.live(), self.seen())? { self.seen = Some(State::new()); }
            if let Some(store) = self.inside() && store.expire(false)? { self.dirty.clear(); }
        }
        let start = self.moment()?;
        self.look_again()?;
        self.remember()?;
        self.jobs.insert(job, Job { running: true, begun, start, ..Job::default() });
        Ok(())
    }

    /// Call it once an action is allowed and before it runs, with the paths it may touch.
    pub fn before(&mut self, job: JobId, paths: &[PathBuf]) -> Result<()> { self.keep(job, paths, true) }

    /// The same for an action that may still be refused. Only `confirm` or `after` make its paths the job's.
    pub fn look(&mut self, job: JobId, paths: &[PathBuf]) -> Result<()> { self.keep(job, paths, false) }

    /// Whether frag could bring all these files back if they were changed now. They are looked at first.
    pub fn keeps(&mut self, job: JobId, paths: &[PathBuf]) -> Result<bool> {
        self.look(job, paths)?;
        let (entry, shared) = (&self.jobs[&job], self.shared());
        Ok(!entry.lost && !paths.is_empty() && paths.iter().all(|path| {
            // Neither through a link, nor in a folder that is not there: of these frag knows too little.
            let real = paths::resolved(&self.cwd.join(path));
            let [real] = &real[..] else { return false };
            if self.in_project(real) { return true; }
            // What someone else wrote during the job is not undone (`undo_of`).
            if entry.others.contains(real) { return false; }
            let kept = entry.first.get(real).is_some_and(|first| first.as_ref().is_none_or(|seen| seen.oid.is_some() && seen.hidden.is_none() && !seen.is_link()));
            let folder = real.parent().and_then(|folder| std::ffi::CString::new(folder.as_os_str().as_encoded_bytes()).ok());
            kept && !real.is_dir() && !private(real, &self.private) && !leads_into(real, &shared)
                && folder.is_some_and(|folder| unsafe { libc::access(folder.as_ptr(), libc::W_OK) } == 0)
        }))
    }

    pub fn confirm(&mut self, job: JobId, paths: &[PathBuf]) -> Result<()> {
        self.running(job)?;
        self.name(job, paths, true);
        Ok(())
    }

    fn keep(&mut self, job: JobId, paths: &[PathBuf], sure: bool) -> Result<()> {
        self.running(job)?;
        self.load();
        let paths = self.name(job, paths, sure);
        self.capture_subfolders(&paths)?;
        let listed = self.jobs[&job].listed.len();
        let files = self.files(job, &paths);
        for (path, now) in self.observe(files)? {
            let captured = self.captured(&path);
            let old = self.put(&path, now.clone());
            let entry = self.running(job)?;
            let changed = match entry.left.get(&path) {
                Some(left) => !same(left.seen.as_ref(), now.as_ref()),
                None => (old.is_some() || captured && !entry.lost) && !same(old.as_ref(), now.as_ref()),
            };
            let first = if changed && old.as_ref().is_none_or(|old| old.oid.is_some()) { old } else { now };
            if changed { entry.others.insert(path.clone()); }
            if first.as_ref().is_none_or(|first| first.hidden != Some(Hidden::Listed)) { entry.first.entry(path).or_insert(first); }
        }
        // The files of a listed folder are only known from here: a restart must not lose them.
        if self.jobs[&job].listed.len() > listed { self.remember()?; }
        Ok(())
    }

    /// Call it when the action ended: remembers what the agent left.
    pub fn after(&mut self, job: JobId, paths: &[PathBuf]) -> Result<()> {
        self.load();
        let entry = self.running(job)?;
        let looked_at: BTreeSet<PathBuf> = entry.named.union(&entry.looked_at).cloned().collect();
        let paths = self.name(job, paths, true);
        let files = self.files(job, &paths);
        for (path, now) in self.observe(files)? {
            let captured = self.captured(&path);
            let old = self.put(&path, now.clone());
            let entry = self.running(job)?;
            if !entry.first.contains_key(&path) {
                // A lost record knew the files of a listed folder only itself.
                let looked = within(&path, &looked_at) && !within(&path, &entry.unseen) && !(entry.lost && within(&path, &entry.listed));
                let known = captured && !entry.lost || looked;
                let Some(first) = entry.earlier(&path, old, known) else { continue };
                entry.first.insert(path.clone(), first);
            }
            if !same(entry.first[&path].as_ref(), now.as_ref()) || entry.left.contains_key(&path) {
                entry.left.insert(path, Left { seen: now, exact: false });
            }
        }
        Ok(())
    }

    /// `after` for an edit tool that wrote `content` to `path`. What someone else wrote meanwhile is told apart.
    pub fn wrote(&mut self, job: JobId, path: &Path, content: &[u8]) -> Result<()> {
        self.after(job, &[path.to_path_buf()])?;
        let tracked = |path: &PathBuf| self.project.as_ref().is_some_and(|project| project.holds(path));
        let Some(path) = paths::resolved(&self.cwd.join(path)).pop().filter(|path| !tracked(path)) else { return Ok(()) };
        let mut seen = self.seen().get(&path).cloned();
        if !read_regular(&path, MAX_FILE).is_ok_and(|(_, bytes)| bytes == content) {
            let mode = seen.as_ref().map_or(0o100644, |seen| seen.mode);
            seen = if content.len() as u64 > MAX_FILE {
                Some(Seen::hidden(mode, Hidden::Large))
            } else if !store_allowed(&path, &path, content, &self.private) {
                Some(Seen::hidden(mode, Hidden::Secret))
            } else {
                self.outside().add(Some(&self.live()), &[(&path, mode, content)])?.pop().map(|oid| Seen::stored(mode, oid))
            };
        }
        self.running(job)?.left.insert(path, Left { seen, exact: true });
        Ok(())
    }

    /// Ends a job and gives its changes, sorted by path, and the refs that moved.
    pub fn end(&mut self, job: JobId) -> Result<(Vec<ChangedFile>, Vec<RefMove>)> {
        self.running(job)?;
        self.load();
        self.look_again()?;
        let now = self.moment()?;
        let entry = &self.jobs[&job];
        let (mut changes, mut moves) = (BTreeMap::new(), Vec::new());
        for (path, before) in &entry.first {
            let after = entry.left.get(path).map_or(self.seen().get(path), |left| left.seen.as_ref());
            if same(before.as_ref(), after) { continue; }
            changes.insert(path.clone(), Change { before: before.clone(), after: after.cloned(), in_git: false, undo: Undo::Yes });
        }
        if let (Some(project), Some(start), Some(now)) = (&self.project, &entry.start, &now) {
            moves = project::ref_moves(start, now);
            for (path, (before, after)) in project.changes(start, now)? {
                // Files named inside a submodule say more than the submodule.
                let told = after.as_ref().is_some_and(|after| after.hidden == Some(Hidden::Submodule))
                    && changes.keys().any(|file: &PathBuf| file.starts_with(&path));
                if !told { changes.insert(path, Change { before, after, in_git: true, undo: Undo::Yes }); }
            }
        }
        for (in_git, store) in self.stores() {
            store.check(changes.iter_mut().filter(|(_, change)| change.in_git == in_git).flat_map(|(path, change)|
                change.before.iter_mut().chain(&mut change.after).map(|seen| (path.as_path(), seen))))?;
        }
        let shared = self.shared();
        for (path, change) in &mut changes { change.undo = self.undo_of(path, change, entry, &shared); }
        let counts = self.save(&job.to_string(), &changes)?;
        let files = changes.iter().map(|(path, change)| {
            let (added, removed) = counts.get(path).copied().unwrap_or_default();
            ChangedFile { path: path.clone(), status: change.status(), added, removed, undo: change.undo.clone(),
                named: self.in_project(path) || self.in_folder(path) || entry.names(path) }
        }).collect();
        let unseen = entry.unseen.clone();
        self.jobs.insert(job, Job { changes, unseen, ..Job::default() });
        Ok((files, moves))
    }

    /// The unified diff of one ended job, or of all of them together, of one file or of all: `limit` bytes from
    /// `offset`. Files without stored content are named.
    pub fn diff(&self, job: Option<JobId>, path: Option<&Path>, offset: usize, limit: usize) -> Result<String> {
        let mut changes: BTreeMap<PathBuf, Change> = BTreeMap::new();
        let jobs: Vec<_> = match job {
            Some(job) => vec![self.jobs.get(&job).filter(|job| !job.running).with_context(|| format!("job {job} has not ended"))?],
            None => self.jobs.values().filter(|job| !job.running).collect(),
        };
        for (path, change) in jobs.iter().flat_map(|job| &job.changes) {
            changes.entry(path.clone()).and_modify(|all| all.after = change.after.clone()).or_insert_with(|| change.clone());
        }
        let base = match job { Some(job) => job.to_string(), None => { self.save("all", &changes)?; "all".into() } };
        let wanted = path.map(|path| self.changed_path(path));
        changes.retain(|path, _| wanted.as_ref().is_none_or(|wanted| wanted == path));
        let mut text = String::new();
        for (in_git, store) in self.stores() {
            if changes.values().any(|change| change.in_git == in_git && change.hidden().is_none()) {
                text.push_str(&store.diff(&self.reference(&base), wanted.as_deref())?);
            }
        }
        for (path, change) in &changes {
            if let Some(hidden) = change.hidden() { text.push_str(&format!("{} {}: {}\n", change.status(), path.display(), hidden.reason())); }
        }
        let start = text.ceil_char_boundary(offset);
        Ok(text[start..text.floor_char_boundary(start.saturating_add(limit)).max(start)].to_owned())
    }

    /// Brings one file back to what it was before the job, if it still is what the crew left.
    pub fn undo(&mut self, job: JobId, path: &Path) -> Result<PathBuf> {
        let path = self.changed_path(path);
        if self.in_project(&path) { bail!(IN_GIT); }
        let change = self.jobs.get(&job).filter(|job| !job.running).with_context(|| format!("job {job} has not ended"))?
            .changes.get(&path).with_context(|| format!("job {job} did not change {}", path.display()))?;
        if let Undo::No(why) = &change.undo { bail!("{}: {why}", path.display()); }
        ensure!(!private(&path, &self.private), "{} is private", path.display());
        // A link may have been made since the job ended.
        if leads_into(&path, &self.shared()) { bail!("{}: {}", path.display(), self.left_to_the_user(&path, change, true)); }
        let store = self.outside();
        let content = |seen: &Option<Seen>| seen.as_ref().and_then(|seen| Some((seen.mode, seen.oid.as_ref()?)))
            .map(|(mode, oid)| Ok::<_, anyhow::Error>((mode, store.read(oid)?))).transpose();
        let left = content(&change.after)?;
        store::restore(&path, content(&change.before)?, |file| {
            let unchanged = match &left {
                // Of content that frag may not keep it knows the size and the time.
                None if change.after.is_some() => file.symlink_metadata().is_ok_and(|meta| change.after.as_ref().is_some_and(|after| after.is(&meta))),
                Some((mode, left)) => read_regular(file, left.len() as u64)
                    .is_ok_and(|(meta, bytes)| bytes == *left && (meta.mode() ^ mode) & 0o7777 == 0),
                None => file.symlink_metadata().is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound),
            };
            ensure!(unchanged, "{} changed after the job; frag leaves it alone", path.display());
            Ok(())
        })?;
        self.load();
        for (path, now) in self.observe(BTreeMap::from([(path.clone(), Some(MAX_FILE))]))? { self.put(&path, now); }
        self.remember()?;
        Ok(path)
    }

    fn undo_of(&self, path: &Path, change: &Change, job: &Job, shared: &BTreeSet<PathBuf>) -> Undo {
        if self.in_project(path) { return Undo::No(IN_GIT.into()); }
        // Only the new content is missing: the old one can still come back.
        let replaced = store_allowed(path, path, b"", &self.private) && change.after.as_ref().is_some_and(|after| matches!(after.hidden, Some(Hidden::Secret | Hidden::Large)))
            && change.before.as_ref().is_none_or(|before| before.oid.is_some() && before.hidden.is_none());
        if let Some(hidden) = change.hidden().filter(|_| !replaced) { return Undo::No(hidden.reason().into()); }
        if job.lost { return Undo::No(Hidden::Unseen.reason().into()); }
        let left = job.left.get(path);
        let others = job.others.contains(path) || left.is_some_and(|left| !same(left.seen.as_ref(), self.seen().get(path)));
        let born = path.symlink_metadata().and_then(|meta| meta.created()).ok().and_then(|time| time.duration_since(UNIX_EPOCH).ok());
        if change.before.is_none() && born.is_some_and(|born| born < job.begun) {
            return Undo::No("it is older than the job, so frag does not delete it".into());
        }
        if change.sides().any(Seen::is_link) { return Undo::No("it is a symbolic link".into()); }
        if others { return Undo::No("someone else changed it during the job".into()); }
        let folder = path.ancestors().skip(1).find(|folder| folder.exists()).unwrap_or(path);
        let writable = std::ffi::CString::new(folder.as_os_str().as_encoded_bytes())
            .is_ok_and(|folder| unsafe { libc::access(folder.as_ptr(), libc::W_OK) } == 0);
        if !writable || leads_into(path, shared) { return Undo::No(self.left_to_the_user(path, change, writable)); }
        if replaced { return Undo::Ask(if change.before.is_some() { "frag kept only its old content, not what the crew wrote" } else { "frag kept nothing of it, and undo deletes it" }.into()); }
        match (left.is_some_and(|left| left.exact), job.names(path)) {
            (true, _) => Undo::Yes,
            (_, true) => Undo::Ask("a command changed it, and others may have written to it meanwhile".into()),
            _ => Undo::Ask("the crew did not name it, so others may have written to it".into()),
        }
    }

    /// `~/.agents`, the links in it and in the folders they lead to, and what all of them name: frag writes nothing
    /// that shows there.
    fn shared(&self) -> BTreeSet<PathBuf> {
        let (mut places, mut waiting) = (BTreeSet::new(), vec![self.home.join(".agents")]);
        while let Some(path) = waiting.pop() {
            let real = leads_to(&path, 40);
            // A link to the home or above it is a shortcut, not something shared.
            if self.home.starts_with(&real) { continue; }
            let new = places.insert(real.clone());
            places.insert(path);
            if new { waiting.extend(places::walk(&real, usize::MAX, |_| false).into_iter().flatten().filter(|path| path.is_symlink())); }
        }
        places
    }

    fn left_to_the_user(&self, path: &Path, change: &Change, writable: bool) -> String {
        format!("frag does not write there. To restore it: {}", self.by_hand(path, change, writable))
    }

    /// The shell command that does what undo cannot.
    fn by_hand(&self, path: &Path, change: &Change, writable: bool) -> String {
        let quoted = |path: &Path| format!("'{}'", path.display().to_string().replace('\'', r"'\''"));
        let (path, sudo) = (quoted(path), if writable { "" } else { "sudo " });
        let Some((mode, oid)) = change.before.as_ref().and_then(|seen| Some((seen.mode & 0o7777, seen.oid.as_ref()?))) else {
            return format!("{sudo}rm {path}");
        };
        // Without the first check a snapshot that is gone would empty the file.
        let git = format!("git --git-dir={} cat-file", quoted(&self.outside().dir));
        format!("{git} -e {oid} && {git} blob {oid} | {sudo}tee {path} >/dev/null && {sudo}chmod {mode:o} {path}")
    }

    fn running(&mut self, job: JobId) -> Result<&mut Job> {
        self.jobs.get_mut(&job).filter(|job| job.running).with_context(|| format!("job {job} is not running"))
    }

    fn folder(&self) -> PathBuf { self.data.join("snapshots").join(&self.session) }

    fn reference(&self, name: &str) -> String { format!("refs/frag/{}/{name}", self.session) }

    /// Keeps the contents seen since the job began.
    fn live(&self) -> String { self.reference("live") }

    fn outside(&self) -> Store {
        Store { dir: self.data.join("snapshots/places.git"), root: "/".into(), objects: None, format: "sha1".into(), private: self.private.clone() }
    }

    fn inside(&self) -> Option<Store> {
        self.project.as_ref().map(|project| Store { dir: self.folder().join("project.git"), root: project.top.clone(),
            objects: Some(project.objects.clone()), format: project.format.clone(), private: self.private.clone() })
    }

    /// The stores with whether they hold the project.
    fn stores(&self) -> Vec<(bool, Store)> {
        self.inside().map(|store| (true, store)).into_iter().chain([(false, self.outside())]).collect()
    }

    fn moment(&mut self) -> Result<Option<Moment>> {
        let (Some(project), Some(store)) = (&self.project, self.inside()) else { return Ok(None) };
        let moment = project.moment(&store, &self.dirty)?;
        self.dirty = moment.known();
        Ok(Some(moment))
    }

    fn in_project(&self, path: &Path) -> bool { self.project.as_ref().is_some_and(|project| path.starts_with(&project.top)) }

    /// Whether a path lies in the folder of a crew that was opened outside git, and not in a known place there.
    fn in_folder(&self, path: &Path) -> bool { self.project.is_none() && path.starts_with(&self.cwd) && !self.in_place(path) }

    /// What the user opened is no place, unless it is the home around them.
    fn in_place(&self, path: &Path) -> bool {
        let opened = self.project.is_none() && !self.home.starts_with(&self.cwd) && path.starts_with(&self.cwd);
        !opened && self.places.iter().any(|place| self.is_below(path, place))
    }

    /// The home as a place stands only for the files directly in it.
    fn is_below(&self, path: &Path, place: &Path) -> bool {
        if place == self.home { path.parent() == Some(place) } else { path.starts_with(place) }
    }

    /// How large a file may be to keep its content. None: only its numbers are kept.
    fn limit(&self, path: &Path) -> Option<u64> {
        let running = |found: &dyn Fn(&Job, &Path) -> bool| self.jobs.values().filter(|job| job.running)
            .any(|job| path.ancestors().any(|path| found(job, path)));
        if running(&|job, path| (job.named.contains(path) || job.looked_at.contains(path)) && !job.listed.contains(path)) { return Some(MAX_FILE); }
        if self.in_place(path) { return self.project.is_none().then_some(MAX_PLACE_FILE); }
        let listed = running(&|job, path| job.listed.contains(path))
            || self.seen().get(path).is_some_and(|seen| seen.hidden == Some(Hidden::Listed));
        (self.in_folder(path) || !listed).then_some(MAX_FILE)
    }

    fn seen(&self) -> &State { self.seen.as_ref().expect("loaded before use") }

    /// Writes down what frag knows of the files, as they were before the running jobs changed them.
    fn remember(&self) -> Result<()> {
        // A record that was lost stays lost for the job: half of one would pass for the whole.
        if self.jobs.values().any(|job| job.running && job.lost) { return Ok(()); }
        let first: BTreeMap<_, _> = self.jobs.values().rev().filter(|job| job.running).flat_map(|job| &job.first).collect();
        let now = self.seen().iter().filter(|(path, _)| !first.contains_key(path));
        let files: BTreeMap<_, _> = now.chain(first.iter().filter_map(|(path, seen)| Some((*path, seen.as_ref()?)))).collect();
        fs::DirBuilder::new().recursive(true).mode(0o700).create(self.folder())?;
        let mut file = tempfile::NamedTempFile::new_in(self.folder())?;
        file.write_all(&serde_json::to_vec(&files)?)?;
        file.persist(self.folder().join("seen.json"))?;
        Ok(())
    }

    /// After a restart: what `remember` wrote, and what the actions of the running jobs left since.
    fn load(&mut self) {
        if self.seen.is_some() { return; }
        let saved = fs::read(self.folder().join("seen.json")).ok().and_then(|file| serde_json::from_slice(&file).ok());
        if saved.is_none() { for job in self.jobs.values_mut().filter(|job| job.running) { job.lost = true; } }
        self.seen = Some(saved.unwrap_or_default());
        let actions: Vec<_> = self.jobs.values().filter(|job| job.running).flat_map(|job| job.first.iter()
            .map(|(path, first)| (path.clone(), job.left.get(path).map_or(first, |left| &left.seen).clone()))).collect();
        for (path, seen) in actions { self.put(&path, seen); }
    }

    fn put(&mut self, path: &Path, seen: Option<Seen>) -> Option<Seen> {
        let all = self.seen.get_or_insert_default();
        match seen { Some(seen) => all.insert(path.into(), seen), None => all.remove(path) }
    }

    fn observe(&self, files: BTreeMap<PathBuf, Option<u64>>) -> Result<Vec<(PathBuf, Option<Seen>)>> {
        self.outside().observe(Some(&self.live()), files, self.seen())
    }

    /// Looks at every captured file and notes for the running jobs what is not as it was.
    fn look_again(&mut self) -> Result<()> {
        let avoid = |path: &Path| path == self.data || self.project.as_ref().is_some_and(|project| project.holds(path));
        let scan = places::scan(&self.home, self.max_files, avoid, |path| private(path, &self.private));
        for (link, real) in &scan.links { self.distrust(link, real); }
        self.left_out = scan.left_out;
        let before = std::mem::replace(&mut self.places, scan.roots);
        let mut files = scan.files;
        files.extend(self.jobs.values().filter(|job| job.running).flat_map(|job| job.first.keys()).chain(self.seen().keys()).cloned());
        if self.project.is_none() && !self.wide {
            match self.walk(&self.cwd, self.max_files) {
                Some(found) => files.extend(found),
                None => self.wide = true,
            }
        }
        for (folder, found) in self.small_subfolders().map(|folder| (folder.clone(), self.walk(folder, self.max_files))).collect::<Vec<_>>() {
            self.subfolders.insert(folder, found.is_some());
            files.extend(found.into_iter().flatten());
        }
        let files = self.limits(files);
        // A place that has just come into view was not seen before.
        let now = std::mem::replace(&mut self.places, before);
        self.note(files)?;
        self.places = now;
        Ok(())
    }

    fn limits(&self, files: impl IntoIterator<Item = PathBuf>) -> BTreeMap<PathBuf, Option<u64>> {
        files.into_iter().map(|path| { let limit = self.limit(&path); (path, limit) }).collect()
    }

    fn note(&mut self, files: BTreeMap<PathBuf, Option<u64>>) -> Result<()> {
        for (path, now) in self.observe(files)? {
            let old = self.put(&path, now.clone());
            if same(old.as_ref(), now.as_ref()) { continue; }
            let captured = self.captured(&path);
            for job in self.jobs.values_mut().filter(|job| job.running && !job.first.contains_key(&path)) {
                if let Some(first) = job.earlier(&path, old.clone(), captured && !job.lost) { job.first.insert(path.clone(), first); }
            }
        }
        Ok(())
    }

    /// In a folder with too many files: captures the first-level subfolder of each path when it is first seen.
    fn capture_subfolders(&mut self, paths: &[PathBuf]) -> Result<()> {
        if self.project.is_some() || !self.wide { return Ok(()); }
        let known = self.subfolders.len();
        for path in paths {
            let Some(first) = path.strip_prefix(&self.cwd).ok().and_then(|inside| inside.components().next()) else { continue };
            let folder = self.cwd.join(first);
            if !folder.is_dir() || folder.is_symlink() || self.skips(&self.cwd)(&folder) || self.subfolders.contains_key(&folder) { continue; }
            let found = self.walk(&folder, self.max_files);
            self.subfolders.insert(folder, found.is_some());
            let files = self.limits(found.into_iter().flatten().filter(|path| !self.seen().contains_key(path)));
            for (path, now) in self.observe(files)? { self.put(&path, now); }
        }
        if self.subfolders.len() > known { self.remember()?; }
        Ok(())
    }

    fn small_subfolders(&self) -> impl Iterator<Item = &PathBuf> {
        self.subfolders.iter().filter(|(_, small)| **small).map(|(folder, _)| folder)
    }

    /// Whether frag would have seen a file at this path when the job began.
    fn captured(&self, path: &Path) -> bool {
        let mut roots = self.places.iter().chain(self.small_subfolders()).chain((self.project.is_none() && !self.wide).then_some(&self.cwd));
        roots.any(|root| self.is_below(path, root) && !path.ancestors().skip(1).take_while(|folder| folder != root).any(self.skips(root)))
    }

    /// Folders that are left out below `root`. An agent writes in its own home all the time.
    fn skips(&self, root: &Path) -> impl Fn(&Path) -> bool {
        let (place, own) = (self.places.iter().any(|place| self.is_below(root, place)), private(root, &self.private));
        move |folder| if place { places::is_skipped(folder) } else { places::is_artifact(folder) || !own && private(folder, &self.private) }
    }

    /// Notes the paths an action names and gives the ones outside the project.
    fn name(&mut self, job: JobId, paths: &[PathBuf], sure: bool) -> Vec<PathBuf> {
        let mut found = Vec::new();
        for path in paths {
            let named = self.cwd.join(path);
            for path in paths::resolved(&named) {
                if path.to_str().is_none() || self.cwd.starts_with(&path) || self.home.starts_with(&path) || path.starts_with(&self.data) { continue; }
                self.distrust(&named, &path);
                found.push(path);
            }
        }
        if let Some(job) = self.jobs.get_mut(&job) { if sure { &mut job.named } else { &mut job.looked_at }.extend(found.iter().cloned()); }
        found.into_iter().filter(|path| !self.project.as_ref().is_some_and(|project| project.holds(path))).collect()
    }

    /// What a secret name leads to is secret as well, whatever its own name is.
    fn distrust(&mut self, named: &Path, real: &Path) {
        // Of a folder's name only what it says about the files in it counts.
        let secret = |path: &Path| secret_name(&if real.is_dir() { path.join("file") } else { path.into() }, &self.private);
        if secret(named) && !secret(real) { self.private.push(real.into()); }
    }

    /// The files behind named paths, also the ones that were in a folder and are gone.
    fn files(&mut self, job: JobId, paths: &[PathBuf]) -> BTreeMap<PathBuf, Option<u64>> {
        let mut files = BTreeSet::new();
        for path in paths {
            files.extend(self.seen().range(path.clone()..).take_while(|(file, _)| file.starts_with(path)).map(|(file, _)| file.clone()));
            if !path.is_dir() || path.is_symlink() {
                files.insert(path.clone());
                continue;
            }
            // What git keeps there shows in the refs.
            if path.components().any(|part| part.as_os_str() == ".git") { continue; }
            let found = self.walk(path, self.max_files);
            let Some(job) = self.jobs.get_mut(&job) else { continue };
            match found {
                Some(found) => {
                    if found.len() > MAX_NAMED { job.listed.insert(path.clone()); }
                    files.extend(found);
                }
                None => { job.unseen.insert(path.clone()); }
            }
        }
        self.limits(files)
    }

    /// The files below a folder. Known places inside it are looked at on their own.
    fn walk(&self, root: &Path, max: usize) -> Option<Vec<PathBuf>> {
        let skips = self.skips(root);
        places::walk(root, max, |path| skips(path) || path == self.data || self.places.contains(path) && path != self.home)
    }

    /// The path under which a change was recorded.
    fn changed_path(&self, path: &Path) -> PathBuf {
        let path = self.cwd.join(path);
        let known = |path: &PathBuf| self.jobs.values().any(|job| job.changes.contains_key(path));
        paths::resolved(&path).into_iter().find(known).unwrap_or(path)
    }

    /// Saves both sides of the changes with stored content and counts their lines.
    fn save(&self, name: &str, changes: &BTreeMap<PathBuf, Change>) -> Result<BTreeMap<PathBuf, (u32, u32)>> {
        let mut counts = BTreeMap::new();
        for (in_git, store) in self.stores() {
            let pairs: Vec<Pair> = changes.iter().filter(|(_, change)| change.in_git == in_git && change.hidden().is_none())
                .map(|(path, change)| (path.as_path(), change.before.as_ref(), change.after.as_ref())).collect();
            if pairs.is_empty() { continue; }
            store.save(&self.reference(name), &pairs)?;
            counts.extend(store.counts(&self.reference(name))?);
        }
        Ok(counts)
    }
}

/// A session's folder has its id as name. Old crews left `<id>.git` beside them, which stays.
fn is_session(name: &str) -> bool { !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') }

/// The one filter before any content is stored or shown: `path` as it was named, `real` as symlinks resolve it,
/// `places` from `private_places`.
pub fn store_allowed(path: &Path, real: &Path, bytes: &[u8], places: &[PathBuf]) -> bool {
    static FIREWALL: OnceLock<Firewall> = OnceLock::new();
    let firewall = FIREWALL.get_or_init(|| Firewall::new(ScanOptions::default()));
    !secret_name(path, places) && !secret_name(real, places) && firewall.scan(&ascii(bytes), ScanPolicy::Strict).allowed
}

/// The text with a stand-in of the same kind for every other character: a word boundary next to them makes the
/// patterns 15 times slower, which is seconds for the pictures in a config folder.
fn ascii(bytes: &[u8]) -> Cow<'_, str> {
    let text = String::from_utf8_lossy(bytes);
    if text.is_ascii() { return text; }
    text.chars().map(|c| match c {
        c if c.is_ascii() => c,
        c if c.is_alphanumeric() => 'x',
        c if c.is_whitespace() => ' ',
        _ => '~',
    }).collect()
}

fn secret_name(path: &Path, places: &[PathBuf]) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    private(path, places)
        || path.components().any(|c| matches!(c.as_os_str().to_str(), Some("keyrings" | "gcloud" | "secrets" | ".secrets" | "credentials")))
        || ["token", "secret", "credential"].iter().any(|part| name.contains(part))
        || [".env", "id_", "cookies"].iter().any(|start| name.starts_with(start))
        || [".key", ".pem", "_history", ".local.toml"].iter().any(|end| name.ends_with(end))
        || matches!(name.as_str(), "hosts.yml" | "auth.json" | ".netrc" | ".npmrc" | ".pypirc" | ".pgpass" | "rclone.conf")
}

#[cfg(test)]
mod filter_tests {
    use super::*;

    fn store_allowed(path: &Path, real: &Path, bytes: &[u8]) -> bool { super::store_allowed(path, real, bytes, &["/accounts/one".into()]) }

    #[test]
    fn secrets_are_never_stored() {
        let dir = Path::new("/work/app");
        let refused = ["api_token.txt", "Client-Secret.json", "credentials", ".env", ".env.local", "hosts.yml", "server.key",
            "cert.PEM", "id_ed25519", "auth.json", "cookies.sqlite", "Cookies", "keyrings/login", ".netrc", ".npmrc", ".pypirc",
            ".pgpass", "rclone.conf", "gcloud/config", ".bash_history", "fish_history", "mcp.local.toml", ".git/config",
            ".ssh/config", ".claude/settings.json", ".claude.json", ".codex/config.toml", ".gemini/settings.json", ".aws/config",
            ".gnupg/x", "secrets/db.txt", ".config/frag/config.toml", ".local/share/frag/frag.db", ".local/state/frag/x",
            ".claude-work/notes.md", ".codex-two/notes.md", ".claude.json.bak.1", "/accounts/one/notes.md"];
        for name in refused {
            let path = dir.join(name);
            assert!(!store_allowed(&path, &path, b"plain"), "{name}");
            assert!(!store_allowed(&dir.join("notes.txt"), &path, b"plain"), "a harmless name that leads to {name}");
        }
        let notes = dir.join("notes.txt");
        for name in ["notes.txt", "main.rs", ".gitignore", ".agents/skills/a/SKILL.md", "environment.md", "keyboard.lua", ".claude-plugin/plugin.json"] {
            assert!(store_allowed(&dir.join(name), &dir.join(name), b"plain"), "{name}");
        }
        assert!(store_allowed(&notes, &notes, b"\xff\0binary"));
        assert!(!store_allowed(&notes, &notes, b"notes\nkey is sk-ant-api03-abcdef1234567890"));
        assert!(!store_allowed(&notes, &notes, b"\xff\nAPI_KEY=abcdef1234567890\n"));
        for text in ["\u{17e}lt\u{fd} API_KEY=k\u{f4}\u{148}12\u{20ac}34", "\u{201c}sk-ant-api03-abcdef1234567890\u{201d}", "heslo\u{a0}password: \"\u{17e}lt\u{fd}\""] {
            assert!(!store_allowed(&notes, &notes, text.as_bytes()), "{text}");
        }
        assert!(store_allowed(&notes, &notes, "\u{17e}lt\u{fd} k\u{f4}\u{148} \u{2014} token".as_bytes()));
    }
}
