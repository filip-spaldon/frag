//! What a job changed in the project's git. Outside git frag records nothing: it keeps no copies there and brings nothing back.

pub mod paths;
mod project;
mod store;
#[cfg(test)]
mod tests;

use super::JobId;
use crate::config::Paths;
use crate::fs_safe::{private, private_places};
use anyhow::{Context, Result, ensure};
use frag_privacy::{Firewall, ScanOptions, ScanPolicy};
pub(crate) use project::worktrees;
use project::{Moment, Project};
use serde::{Deserialize, Deserializer, Serialize};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use store::{Hidden, Pair, Seen, State, Store};

const MAX_FILE: u64 = 5 * 1024 * 1024;

/// One scan of current secret aliases, shared by the diffs of a single visit to Changes.
#[derive(Default)]
pub(crate) struct DiffScan(OnceLock<Vec<PathBuf>>);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedFile {
    pub path: PathBuf,
    /// `A`, `M` or `D`, as in git.
    pub status: char,
    pub added: u32,
    pub removed: u32,
}

/// A branch, tag or HEAD that points elsewhere after a job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefMove {
    pub name: String,
    pub from: Option<String>,
    pub to: Option<String>,
    /// Of a branch that only went on: how many commits came to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commits: Option<u32>,
}

/// Branches whose new commits are counted after a job.
const COUNTED: usize = 20;

/// Records what the jobs of one crew change in the project. New contents go to a git repository of frag's own in
/// `<data>/snapshots/<session>`.
#[derive(Debug, Serialize, Deserialize)]
pub struct Recorder {
    cwd: PathBuf,
    data: PathBuf,
    session: String,
    /// Places whose content is never kept, including targets seen at either end of a job.
    private: Vec<PathBuf>,
    /// None when the crew was opened outside git: then nothing is recorded.
    project: Option<Project>,
    jobs: BTreeMap<JobId, Job>,
    /// The files that differ from HEAD, as they were last seen.
    #[serde(skip)]
    dirty: State,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Job {
    running: bool,
    start: Option<Moment>,
    #[serde(deserialize_with = "of_git")]
    changes: BTreeMap<PathBuf, Change>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Change { before: Option<Seen>, after: Option<Seen> }

/// Earlier versions also recorded files outside git. Their copies are not used any more.
fn of_git<'de, D: Deserializer<'de>>(from: D) -> Result<BTreeMap<PathBuf, Change>, D::Error> {
    let all = BTreeMap::<PathBuf, serde_json::Value>::deserialize(from)?;
    all.into_iter().filter(|(_, change)| change["in_git"] != false)
        .map(|(path, change)| Ok((path, serde_json::from_value(change).map_err(serde::de::Error::custom)?))).collect()
}

/// The changed files an event or a job holds. Earlier versions also listed what had only changed meanwhile.
pub fn listed<'de, D: Deserializer<'de>>(from: D) -> Result<Vec<ChangedFile>, D::Error> {
    let all = Vec::<serde_json::Value>::deserialize(from)?;
    all.into_iter().filter(|file| file["named"] != false).map(|file| serde_json::from_value(file).map_err(serde::de::Error::custom)).collect()
}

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

impl Recorder {
    pub fn open(cwd: &Path, paths: &Paths, session: &str) -> Result<Self> {
        ensure!(is_session(session), "invalid session id");
        let (cwd, home) = (cwd.canonicalize()?, paths.home.canonicalize()?);
        fs::DirBuilder::new().recursive(true).mode(0o700).create(paths.data_dir.join("snapshots"))?;
        let recorder = Self { project: Project::find(&cwd, &home), cwd, data: paths.data_dir.canonicalize()?, session: session.into(),
            private: private_places(paths), jobs: BTreeMap::new(), dirty: State::new() };
        recorder.delete_old()?;
        Ok(recorder)
    }

    /// The folder the crew was opened in.
    pub fn cwd(&self) -> &Path { &self.cwd }

    /// The folder whose files are the crew's work: the repository, or the folder the crew was opened in.
    pub fn project(&self) -> &Path { self.project.as_ref().map_or(&self.cwd, |project| project.top()) }

    pub fn in_git(&self) -> bool { self.project.is_some() }

    /// Whether the project's git can tell that this file changed.
    pub fn holds(&self, path: &Path) -> bool { self.project.as_ref().is_some_and(|project| project.holds(path)) }

    /// Whether git lists a change of this file: it holds it and no rule ignores it.
    pub fn follows(&self, path: &Path) -> bool { self.project.as_ref().is_some_and(|project| project.holds(path) && !project.ignores(path)) }

    /// The turns that have begun and not ended.
    pub fn open_turns(&self) -> Vec<JobId> { self.jobs.iter().filter(|(_, job)| job.running).map(|(id, _)| *id).collect() }

    /// The contents a crew has kept go 30 days after its last job.
    fn delete_old(&self) -> Result<()> {
        for entry in fs::read_dir(self.data.join("snapshots"))?.flatten().filter(|entry| entry.file_name().to_str().is_some_and(is_session)) {
            // Another crew may delete the same folder.
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() && meta.modified()?.elapsed().is_ok_and(|age| age > store::KEPT) { let _ = fs::remove_dir_all(entry.path()); }
        }
        Ok(())
    }

    pub fn begin(&mut self, job: JobId) -> Result<()> {
        ensure!(!self.jobs.contains_key(&job), "job {job} has already begun");
        if !self.jobs.values().any(|job| job.running) && let Some(store) = self.store() {
            // Its age counts from its last job.
            fs::DirBuilder::new().recursive(true).mode(0o700).create(self.folder())?;
            fs::File::open(self.folder())?.set_modified(std::time::SystemTime::now())?;
            // Older contents may go once no job needs them. What was let go must be read again.
            if store.expire()? { self.dirty.clear(); }
        }
        let start = self.moment()?;
        self.jobs.insert(job, Job { running: true, start, ..Job::default() });
        Ok(())
    }

    /// Ends a job and gives its changes, sorted by path, and the refs that moved.
    pub fn end(&mut self, job: JobId) -> Result<(Vec<ChangedFile>, Vec<RefMove>)> {
        ensure!(self.jobs.get(&job).is_some_and(|job| job.running), "job {job} is not running");
        let now = self.moment()?;
        let (mut changes, mut moves) = (BTreeMap::new(), Vec::new());
        if let (Some(project), Some(store), Some(start), Some(now)) = (&self.project, self.store(), &self.jobs[&job].start, &now) {
            moves = project::ref_moves(start, now);
            for moved in moves.iter_mut().filter(|moved| moved.name.starts_with("refs/heads/")).take(COUNTED) {
                moved.commits = moved.from.as_deref().zip(moved.to.as_deref()).and_then(|(from, to)| project.commits_between(from, to));
            }
            changes = project.changes(start, now)?.into_iter().map(|(path, (before, after))| (path, Change { before, after })).collect();
            store.check(changes.iter_mut().flat_map(|(path, change)|
                change.before.iter_mut().chain(&mut change.after).map(|seen| (path.as_path(), seen))))?;
        }
        let base = self.reference(&job.to_string());
        let counts = match self.save(&base, &changes)? {
            Some(store) => store.counts(&base)?,
            None => BTreeMap::new(),
        };
        let files = changes.iter().map(|(path, change)| {
            let (added, removed) = counts.get(path).copied().unwrap_or_default();
            ChangedFile { path: path.clone(), status: change.status(), added, removed }
        }).collect();
        self.jobs.insert(job, Job { changes, ..Job::default() });
        Ok((files, moves))
    }

    /// The unified diff of one ended job, or of all of them together, of one file or of all: `limit` bytes from
    /// `offset`. Files without stored content are named.
    pub fn diff(&self, job: Option<JobId>, path: Option<&Path>, offset: usize, limit: usize) -> Result<String> {
        self.diff_with_scan(&DiffScan::default(), job, path, offset, limit)
    }

    pub(crate) fn diff_with_scan(&self, scan: &DiffScan, job: Option<JobId>, path: Option<&Path>, offset: usize, limit: usize) -> Result<String> {
        let mut changes: BTreeMap<PathBuf, Change> = BTreeMap::new();
        let jobs: Vec<_> = match job {
            Some(job) => vec![self.jobs.get(&job).filter(|job| !job.running).with_context(|| format!("job {job} has not ended"))?],
            None => self.jobs.values().filter(|job| !job.running).collect(),
        };
        for (path, change) in jobs.iter().flat_map(|job| &job.changes) {
            changes.entry(path.clone()).and_modify(|all| all.after = change.after.clone()).or_insert_with(|| change.clone());
        }
        // An alias may have appeared since the snapshot. Do not show its target in older diffs either.
        let aliases = scan.0.get_or_init(|| {
            let mut places = self.private.clone();
            if let Some(project) = &self.project { store::secret_targets(&project.top, &mut places); }
            places
        });
        let wanted = path.map(|path| self.changed_path(path));
        let mut filtered = false;
        for (path, change) in &mut changes {
            // A renewed recorder may know additional private places since this visit began.
            if change.hidden().is_none() && (secret_name(path, aliases) || private(path, &self.private)) {
                for side in change.before.iter_mut().chain(&mut change.after) { side.hidden = Some(Hidden::Secret); }
                // A literal git pathspec also matches descendants if a file became a directory.
                filtered |= wanted.as_ref().is_none_or(|wanted| path.starts_with(wanted));
            }
        }
        let selected = |path: &Path| wanted.as_ref().is_none_or(|wanted| wanted == path);
        let mut text = String::new();
        if changes.iter().any(|(path, change)| selected(path) && change.hidden().is_none()) {
            let base = self.reference(&match job {
                Some(job) if !filtered => job.to_string(),
                Some(job) => format!("filtered-{job}"),
                None => "all".into(),
            });
            let store = if job.is_none() || filtered { self.save(&base, &changes)? } else { self.store() };
            if let Some(store) = store { text.push_str(&store.diff(&base, wanted.as_deref())?); }
        }
        for (path, change) in changes.iter().filter(|(path, _)| selected(path)) {
            if let Some(hidden) = change.hidden() { text.push_str(&format!("{} {}: {}\n", change.status(), path.display(), hidden.reason())); }
        }
        let start = text.ceil_char_boundary(offset);
        Ok(text[start..text.floor_char_boundary(start.saturating_add(limit)).max(start)].to_owned())
    }

    fn folder(&self) -> PathBuf { self.data.join("snapshots").join(&self.session) }

    fn reference(&self, name: &str) -> String { format!("refs/frag/{}/{name}", self.session) }

    fn store(&self) -> Option<Store> {
        self.project.as_ref().map(|project| Store { dir: self.folder().join("project.git"), root: project.top.clone(),
            objects: project.objects.clone(), format: project.format.clone(), private: self.private.clone() })
    }

    fn moment(&mut self) -> Result<Option<Moment>> {
        let Some(project) = &self.project else { return Ok(None) };
        store::secret_targets(&project.top, &mut self.private);
        let store = self.store().unwrap();
        let moment = project.moment(&store, &self.dirty)?;
        self.dirty = moment.known();
        Ok(Some(moment))
    }

    /// The path under which a change was recorded.
    fn changed_path(&self, path: &Path) -> PathBuf {
        let path = self.cwd.join(path);
        let known = |path: &PathBuf| self.jobs.values().any(|job| job.changes.contains_key(path));
        paths::resolved(&path).into_iter().find(known).unwrap_or(path)
    }

    /// Saves both sides of the changes with stored content.
    fn save(&self, base: &str, changes: &BTreeMap<PathBuf, Change>) -> Result<Option<Store>> {
        let pairs: Vec<Pair> = changes.iter().filter(|(_, change)| change.hidden().is_none())
            .map(|(path, change)| (path.as_path(), change.before.as_ref(), change.after.as_ref())).collect();
        let Some(store) = self.store().filter(|_| !pairs.is_empty()) else { return Ok(None) };
        store.save(base, &pairs)?;
        Ok(Some(store))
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
