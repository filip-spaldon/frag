//! What a job changed: the files of the project, of known places and of the paths its commands name.

pub mod paths;
mod project;
mod store;
#[cfg(test)]
mod tests;

use super::JobId;
use anyhow::{Context, Result, bail, ensure};
use frag_privacy::{Firewall, ScanOptions, ScanPolicy};
use project::{Moment, Project};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use store::{Hidden, Pair, Seen, State, Store, same};

const MAX_FILES: usize = 20_000;
const MAX_FILE: u64 = 5 * 1024 * 1024;
/// A named folder with more files is only listed.
const MAX_NAMED: usize = 1_000;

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
    /// None when the crew was opened outside git.
    project: Option<Project>,
    max_files: usize,
    /// The folder has more files than that: only the subfolders a job touches are captured, if they are small enough.
    wide: bool,
    subfolders: BTreeMap<PathBuf, bool>,
    jobs: BTreeMap<JobId, Job>,
    /// The files outside git as they were last seen. A copy from the start of the last job is on disk.
    #[serde(skip)]
    seen: Option<State>,
    /// The same for files of the project that differ from HEAD.
    #[serde(skip)]
    dirty: State,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Job {
    running: bool,
    start: Option<Moment>,
    named: BTreeSet<PathBuf>,
    /// Named folders with too many files to look at.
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
    fn names(&self, path: &Path) -> bool { path.ancestors().any(|path| self.named.contains(path)) }
}

impl Recorder {
    pub fn open(cwd: &Path, home: &Path, data: &Path, session: &str) -> Result<Self> {
        ensure!(!session.is_empty() && session.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'), "invalid session id");
        let (cwd, home) = (cwd.canonicalize()?, home.canonicalize()?);
        fs::DirBuilder::new().recursive(true).mode(0o700).create(data.join("snapshots").join(session))?;
        Ok(Self { project: Project::find(&cwd, &home), cwd, home, data: data.canonicalize()?, session: session.into(), max_files: MAX_FILES,
            wide: false, subfolders: BTreeMap::new(), jobs: BTreeMap::new(), seen: None, dirty: State::new() })
    }

    pub fn begin(&mut self, job: JobId) -> Result<()> {
        ensure!(!self.jobs.contains_key(&job), "job {job} has already begun");
        let start = self.moment()?;
        self.load();
        // Older contents may go once no job needs them. If all are gone, the files must be read again.
        if !self.jobs.values().any(|job| job.running) && !self.outside().renew(&self.live(), self.seen())? { self.seen = Some(State::new()); }
        self.look_again()?;
        let mut file = tempfile::NamedTempFile::new_in(self.folder())?;
        file.write_all(&serde_json::to_vec(self.seen())?)?;
        file.persist(self.folder().join("seen.json"))?;
        self.jobs.insert(job, Job { running: true, start, ..Job::default() });
        Ok(())
    }

    /// Call it once an action is allowed and before it runs, with the paths it may touch.
    pub fn before(&mut self, job: JobId, paths: &[PathBuf]) -> Result<()> {
        self.running(job)?;
        self.load();
        let paths = self.name(job, paths);
        self.capture_subfolders(&paths)?;
        let files = self.files(job, &paths);
        for (path, now) in self.observe(files)? {
            let known = self.seen().contains_key(&path) || self.captured(&path);
            let old = self.put(&path, now.clone());
            let entry = self.running(job)?;
            let changed = match entry.left.get(&path) {
                Some(left) => !same(left.seen.as_ref(), now.as_ref()),
                None => known && !same(old.as_ref(), now.as_ref()),
            };
            let first = if changed && old.as_ref().is_none_or(|old| old.oid.is_some()) { old } else { now };
            if changed { entry.others.insert(path.clone()); }
            if first.as_ref().is_none_or(|first| first.hidden != Some(Hidden::Listed)) { entry.first.entry(path).or_insert(first); }
        }
        Ok(())
    }

    /// Call it when the action ended: remembers what the agent left.
    pub fn after(&mut self, job: JobId, paths: &[PathBuf]) -> Result<()> {
        self.load();
        let named = self.running(job)?.named.clone();
        let paths = self.name(job, paths);
        let files = self.files(job, &paths);
        for (path, now) in self.observe(files)? {
            let known = self.seen().contains_key(&path) || self.captured(&path) || path.ancestors().any(|path| named.contains(path));
            let old = self.put(&path, now.clone());
            let entry = self.running(job)?;
            if path.ancestors().any(|path| entry.unseen.contains(path)) { continue; }
            let old = if known { old } else { Some(Seen::hidden(0, Hidden::Unseen)) };
            let first = entry.first.entry(path.clone()).or_insert(old);
            if !same(first.as_ref(), now.as_ref()) || entry.left.contains_key(&path) {
                entry.left.insert(path, Left { seen: now, exact: false });
            }
        }
        Ok(())
    }

    /// `after` for an edit tool that wrote `content` to `path`. What someone else wrote meanwhile is told apart.
    pub fn wrote(&mut self, job: JobId, path: &Path, content: &[u8]) -> Result<()> {
        self.after(job, &[path.to_path_buf()])?;
        let Some(path) = paths::resolved(&self.cwd.join(path)).pop().filter(|path| !self.in_project(path)) else { return Ok(()) };
        let mut seen = self.seen().get(&path).cloned();
        if fs::read(&path).ok().as_deref() != Some(content) {
            if !store_allowed(&path, &path, content) { return Ok(()); }
            let mode = seen.as_ref().map_or(0o100644, |seen| seen.mode);
            seen = self.outside().add(Some(&self.live()), &[(&path, mode, content)])?.pop().map(|oid| Seen::stored(mode, oid));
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
            let now = self.seen().get(path);
            let left = entry.left.get(path);
            let after = left.map_or(now, |left| left.seen.as_ref());
            if same(before.as_ref(), after) { continue; }
            let mut change = Change { before: before.clone(), after: after.cloned(), in_git: false, undo: Undo::Yes };
            let others = entry.others.contains(path) || !same(after, now);
            change.undo = self.undo_of(path, &change, others, left.is_some_and(|left| left.exact), entry.names(path));
            changes.insert(path.clone(), change);
        }
        if let (Some(project), Some(start), Some(now)) = (&self.project, &entry.start, &now) {
            moves = project::ref_moves(start, now);
            for (path, (before, after)) in project.changes(start, now)? {
                // Files named inside a submodule say more than the submodule.
                let told = after.as_ref().is_some_and(|after| after.hidden == Some(Hidden::Submodule))
                    && changes.keys().any(|file: &PathBuf| file.starts_with(&path));
                if !told { changes.insert(path, Change { before, after, in_git: true, undo: Undo::No("use git".into()) }); }
            }
        }
        let counts = self.save(&job.to_string(), changes.iter())?;
        let entry = &self.jobs[&job];
        let files = changes.iter().map(|(path, change)| {
            let (added, removed) = counts.get(path).copied().unwrap_or_default();
            ChangedFile { path: path.clone(), status: change.status(), added, removed, undo: change.undo.clone(),
                named: self.in_project(path) || self.in_folder(path) || entry.names(path) }
        }).collect();
        self.jobs.insert(job, Job { changes, ..Job::default() });
        Ok((files, moves))
    }

    /// The unified diff of one ended job, or of all of them together, of one file or of all: `limit` bytes from
    /// `offset`. Files without stored content are named.
    pub fn diff(&self, job: Option<JobId>, path: Option<&Path>, offset: usize, limit: usize) -> Result<String> {
        let wanted = path.map(|path| self.changed_path(path));
        let mut changes: BTreeMap<PathBuf, Change> = BTreeMap::new();
        let jobs: Vec<_> = match job {
            Some(job) => vec![self.jobs.get(&job).filter(|job| !job.running).with_context(|| format!("job {job} has not ended"))?],
            None => self.jobs.values().filter(|job| !job.running).collect(),
        };
        for (path, change) in jobs.iter().flat_map(|job| &job.changes).filter(|(path, _)| wanted.as_ref().is_none_or(|wanted| wanted == *path)) {
            changes.entry(path.clone()).and_modify(|all| all.after = change.after.clone()).or_insert_with(|| change.clone());
        }
        let base = match job { Some(job) => job.to_string(), None => { self.save("all", changes.iter())?; "all".into() } };
        let mut text = String::new();
        for (in_git, store) in self.stores() {
            if !changes.values().any(|change| change.in_git == in_git && change.hidden().is_none()) { continue; }
            // The old content can come from the user's repository, which nothing has filtered.
            for part in split_files(&store.diff(&self.reference(&base), wanted.as_deref())?) {
                match store_allowed(Path::new(""), Path::new(""), part.as_bytes()) {
                    true => text.push_str(part),
                    false => text.push_str(&format!("{}: {}\n", part.lines().next().unwrap_or_default(), Hidden::Secret.reason())),
                }
            }
        }
        for (path, change) in &changes {
            if let Some(hidden) = change.hidden() { text.push_str(&format!("{} {}: {}\n", change.status(), path.display(), hidden.reason())); }
        }
        let start = text.ceil_char_boundary(offset);
        Ok(text[start..text.floor_char_boundary(start.saturating_add(limit)).max(start)].to_owned())
    }

    /// Brings one file back to what it was before the job, if it still is what the crew left.
    pub fn undo(&mut self, job: JobId, path: &Path) -> Result<()> {
        let path = self.changed_path(path);
        if self.in_project(&path) { bail!("use git"); }
        let change = self.jobs.get(&job).filter(|job| !job.running).with_context(|| format!("job {job} has not ended"))?
            .changes.get(&path).with_context(|| format!("job {job} did not change {}", path.display()))?;
        if let Undo::No(why) = &change.undo { bail!("{}: {why}", path.display()); }
        let store = self.outside();
        let content = |seen: &Option<Seen>| seen.as_ref().and_then(|seen| Some((seen.mode, seen.oid.as_ref()?)))
            .map(|(mode, oid)| Ok::<_, anyhow::Error>((mode, store.read(oid)?))).transpose();
        let left = content(&change.after)?;
        store::restore(&path, content(&change.before)?, |file| {
            let now = file.symlink_metadata().ok().map(|meta| Ok::<_, anyhow::Error>((meta, fs::read(file)?))).transpose()?;
            let unchanged = match (&now, &left) {
                (Some((meta, bytes)), Some((mode, left))) => {
                    use std::os::unix::fs::MetadataExt;
                    meta.is_file() && bytes == left && (meta.mode() ^ mode) & 0o100 == 0
                }
                (now, left) => now.is_none() && left.is_none(),
            };
            ensure!(unchanged, "{} changed after the job; frag leaves it alone", path.display());
            Ok(())
        })?;
        self.load();
        for (path, now) in self.observe(BTreeMap::from([(path, Some(MAX_FILE))]))? { self.put(&path, now); }
        Ok(())
    }

    fn undo_of(&self, path: &Path, change: &Change, others: bool, exact: bool, named: bool) -> Undo {
        if self.in_project(path) { return Undo::No("use git".into()); }
        if let Some(hidden) = change.hidden() { return Undo::No(hidden.reason().into()); }
        if change.sides().any(Seen::is_link) { return Undo::No("it is a symbolic link".into()); }
        if others { return Undo::No("someone else changed it during the job".into()); }
        match (exact, named) {
            (true, _) => Undo::Yes,
            (_, true) => Undo::Ask("a command changed it, and others may have written to it meanwhile".into()),
            _ => Undo::Ask("the crew did not name it, so others may have written to it".into()),
        }
    }

    fn running(&mut self, job: JobId) -> Result<&mut Job> {
        self.jobs.get_mut(&job).filter(|job| job.running).with_context(|| format!("job {job} is not running"))
    }

    fn folder(&self) -> PathBuf { self.data.join("snapshots").join(&self.session) }

    fn reference(&self, name: &str) -> String { format!("refs/frag/{}/{name}", self.session) }

    /// Keeps the contents seen since the job began.
    fn live(&self) -> String { self.reference("live") }

    fn outside(&self) -> Store {
        Store { dir: self.data.join("snapshots/places.git"), root: "/".into(), objects: None, format: "sha1".into() }
    }

    /// The stores with whether they hold the project.
    fn stores(&self) -> Vec<(bool, Store)> {
        let project = self.project.as_ref().map(|project| (true, Store { dir: self.folder().join("project.git"), root: project.top.clone(),
            objects: Some(project.objects.clone()), format: project.format.clone() }));
        project.into_iter().chain([(false, self.outside())]).collect()
    }

    fn moment(&mut self) -> Result<Option<Moment>> {
        let Some(project) = &self.project else { return Ok(None) };
        let moment = project.moment(&self.stores()[0].1, &self.dirty)?;
        self.dirty = moment.known();
        Ok(Some(moment))
    }

    fn in_project(&self, path: &Path) -> bool { self.project.as_ref().is_some_and(|project| path.starts_with(&project.top)) }

    /// Whether a path lies in the folder of a crew that was opened outside git.
    fn in_folder(&self, path: &Path) -> bool { self.project.is_none() && path.starts_with(&self.cwd) }

    fn seen(&self) -> &State { self.seen.as_ref().expect("loaded before use") }

    /// After a restart: the files as they were when the last job began, and what its actions left since.
    fn load(&mut self) {
        if self.seen.is_some() { return; }
        let file = fs::read(self.folder().join("seen.json")).unwrap_or_default();
        self.seen = Some(serde_json::from_slice(&file).unwrap_or_default());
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
        let mut files: BTreeMap<_, _> = self.jobs.values().filter(|job| job.running).flat_map(|job| job.first.keys())
            .chain(self.seen().keys()).map(|path| (path.clone(), Some(MAX_FILE))).collect();
        if self.project.is_none() && !self.wide {
            match self.walk(&self.cwd, self.max_files) {
                Some(found) => files.extend(found.into_iter().map(|path| (path, Some(MAX_FILE)))),
                None => self.wide = true,
            }
        }
        for folder in self.small_subfolders() {
            files.extend(self.walk(folder, self.max_files).into_iter().flatten().map(|path| (path, Some(MAX_FILE))));
        }
        self.note(files, |_| true)
    }

    fn note(&mut self, files: BTreeMap<PathBuf, Option<u64>>, counts: impl Fn(&Option<Seen>) -> bool) -> Result<()> {
        for (path, now) in self.observe(files)? {
            let old = self.put(&path, now.clone());
            if same(old.as_ref(), now.as_ref()) || !counts(&old) { continue; }
            for job in self.jobs.values_mut().filter(|job| job.running) { job.first.entry(path.clone()).or_insert_with(|| old.clone()); }
        }
        Ok(())
    }

    /// In a folder with too many files: captures the first-level subfolder of each path when it is first seen.
    fn capture_subfolders(&mut self, paths: &[PathBuf]) -> Result<()> {
        if self.project.is_some() || !self.wide { return Ok(()); }
        for path in paths {
            let Some(first) = path.strip_prefix(&self.cwd).ok().and_then(|inside| inside.components().next()) else { continue };
            let folder = self.cwd.join(first);
            if !folder.is_dir() || folder.is_symlink() || self.subfolders.contains_key(&folder) { continue; }
            let found = self.walk(&folder, self.max_files);
            self.subfolders.insert(folder, found.is_some());
            self.note(found.into_iter().flatten().map(|path| (path, Some(MAX_FILE))).collect(), Option::is_some)?;
        }
        Ok(())
    }

    fn small_subfolders(&self) -> impl Iterator<Item = &PathBuf> {
        self.subfolders.iter().filter(|(_, small)| **small).map(|(folder, _)| folder)
    }

    /// Whether frag would have seen a file at this path when the job began.
    fn captured(&self, path: &Path) -> bool {
        let folder = self.small_subfolders().find(|folder| path.starts_with(folder))
            .or((self.project.is_none() && !self.wide && path.starts_with(&self.cwd)).then_some(&self.cwd));
        folder.and_then(|folder| path.strip_prefix(folder).ok()?.parent()).is_some_and(|inside|
            !inside.components().any(|part| part.as_os_str().to_str().is_none_or(is_artifact)))
    }

    /// Notes the paths an action names and gives the ones outside the project.
    fn name(&mut self, job: JobId, paths: &[PathBuf]) -> Vec<PathBuf> {
        let paths: Vec<_> = paths.iter().flat_map(|path| paths::resolved(&self.cwd.join(path))).filter(|path| path.to_str().is_some()
            && !self.cwd.starts_with(path) && !self.home.starts_with(path) && !path.starts_with(&self.data)).collect();
        if let Some(job) = self.jobs.get_mut(&job) { job.named.extend(paths.iter().cloned()); }
        paths.into_iter().filter(|path| !self.project.as_ref().is_some_and(|project| project.holds(path))).collect()
    }

    /// The files behind named paths, also the ones that were in a folder and are gone.
    fn files(&mut self, job: JobId, paths: &[PathBuf]) -> BTreeMap<PathBuf, Option<u64>> {
        let mut files = BTreeMap::new();
        for path in paths {
            files.extend(self.seen().range(path.clone()..).take_while(|(file, _)| file.starts_with(path)).map(|(file, _)| (file.clone(), Some(MAX_FILE))));
            if !path.is_dir() || path.is_symlink() {
                files.insert(path.clone(), Some(MAX_FILE));
            } else if let Some(found) = self.walk(path, MAX_NAMED) {
                files.extend(found.into_iter().map(|path| (path, Some(MAX_FILE))));
            } else if let Some(found) = self.walk(path, self.max_files) {
                files.extend(found.into_iter().map(|path| (path, None)));
            } else if let Some(job) = self.jobs.get_mut(&job) {
                job.unseen.insert(path.clone());
            }
        }
        files
    }

    /// The files and links below a folder, without build output. None if there are more than `max`.
    fn walk(&self, root: &Path, max: usize) -> Option<Vec<PathBuf>> {
        let (mut files, mut folders, mut visited) = (Vec::new(), vec![root.to_path_buf()], 0);
        while let Some(folder) = folders.pop() {
            visited += 1;
            for entry in fs::read_dir(&folder).into_iter().flatten().flatten() {
                let (Ok(kind), Some(name)) = (entry.file_type(), entry.file_name().to_str().map(str::to_owned)) else { continue };
                let path = folder.join(&name);
                if kind.is_dir() {
                    if !is_artifact(&name) && path != self.data { folders.push(path); }
                } else if kind.is_file() || kind.is_symlink() {
                    files.push(path);
                }
                if files.len() > max || visited + folders.len() > max { return None; }
            }
        }
        Some(files)
    }

    /// The path under which a change was recorded.
    fn changed_path(&self, path: &Path) -> PathBuf {
        let path = self.cwd.join(path);
        let known = |path: &PathBuf| self.jobs.values().any(|job| job.changes.contains_key(path));
        paths::resolved(&path).into_iter().find(known).unwrap_or(path)
    }

    /// Saves both sides of the changes with stored content and counts their lines.
    fn save<'a>(&self, name: &str, changes: impl Iterator<Item = (&'a PathBuf, &'a Change)> + Clone) -> Result<BTreeMap<PathBuf, (u32, u32)>> {
        let mut counts = BTreeMap::new();
        for (in_git, store) in self.stores() {
            let pairs: Vec<Pair> = changes.clone().filter(|(_, change)| change.in_git == in_git && change.hidden().is_none())
                .map(|(path, change)| (path.as_path(), change.before.as_ref(), change.after.as_ref())).collect();
            if pairs.is_empty() { continue; }
            store.save(&self.reference(name), &pairs)?;
            counts.extend(store.counts(&self.reference(name))?);
        }
        Ok(counts)
    }
}

/// Folders that are never captured.
fn is_artifact(name: &str) -> bool { matches!(name, ".git" | "target" | "node_modules" | ".venv") }

/// The parts of a diff, one per file.
fn split_files(diff: &str) -> impl Iterator<Item = &str> {
    let starts: Vec<_> = std::iter::once(0).chain(diff.match_indices("\ndiff --git ").map(|(at, _)| at + 1)).chain([diff.len()]).collect();
    (1..starts.len()).map(move |at| &diff[starts[at - 1]..starts[at]])
}

/// The one filter before any content is stored: `path` as it was named, `real` as symlinks resolve it.
pub fn store_allowed(path: &Path, real: &Path, bytes: &[u8]) -> bool {
    static FIREWALL: OnceLock<Firewall> = OnceLock::new();
    let firewall = FIREWALL.get_or_init(|| Firewall::new(ScanOptions::default()));
    !secret_name(path) && !secret_name(real) && firewall.scan(&String::from_utf8_lossy(bytes), ScanPolicy::Strict).allowed
}

fn secret_name(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    crate::fs_safe::private(path)
        || path.components().any(|c| matches!(c.as_os_str().to_str(), Some("keyrings" | "gcloud" | "secrets" | ".secrets" | "credentials")))
        || ["token", "secret", "credential"].iter().any(|part| name.contains(part))
        || [".env", "id_", "cookies"].iter().any(|start| name.starts_with(start))
        || [".key", ".pem", "_history", ".local.toml"].iter().any(|end| name.ends_with(end))
        || matches!(name.as_str(), "hosts.yml" | "auth.json" | ".netrc" | ".npmrc" | ".pypirc" | ".pgpass" | "rclone.conf")
}

#[cfg(test)]
mod filter_tests {
    use super::*;

    #[test]
    fn secrets_are_never_stored() {
        let dir = Path::new("/work/app");
        let refused = ["api_token.txt", "Client-Secret.json", "credentials", ".env", ".env.local", "hosts.yml", "server.key",
            "cert.PEM", "id_ed25519", "auth.json", "cookies.sqlite", "Cookies", "keyrings/login", ".netrc", ".npmrc", ".pypirc",
            ".pgpass", "rclone.conf", "gcloud/config", ".bash_history", "fish_history", "mcp.local.toml", ".git/config",
            ".ssh/config", ".claude/settings.json", ".claude.json", ".codex/config.toml", ".gemini/settings.json", ".aws/config",
            ".gnupg/x", "secrets/db.txt", ".config/frag/config.toml", ".local/share/frag/frag.db", ".local/state/frag/x"];
        for name in refused {
            let path = dir.join(name);
            assert!(!store_allowed(&path, &path, b"plain"), "{name}");
            assert!(!store_allowed(&dir.join("notes.txt"), &path, b"plain"), "a harmless name that leads to {name}");
        }
        let notes = dir.join("notes.txt");
        for name in ["notes.txt", "main.rs", ".gitignore", ".agents/skills/a/SKILL.md", "environment.md", "keyboard.lua"] {
            assert!(store_allowed(&dir.join(name), &dir.join(name), b"plain"), "{name}");
        }
        assert!(store_allowed(&notes, &notes, b"\xff\0binary"));
        assert!(!store_allowed(&notes, &notes, b"notes\nkey is sk-ant-api03-abcdef1234567890"));
        assert!(!store_allowed(&notes, &notes, b"\xff\nAPI_KEY=abcdef1234567890\n"));
    }
}
