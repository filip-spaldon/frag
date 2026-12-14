use super::driver::PatchKind;
use super::model::{Changes, TaskId};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}};
use std::time::{Duration, Instant};

pub(crate) const DIFF_TIMEOUT: Duration = Duration::from_secs(10);
const GIT_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(crate) struct GitCancellation {
    flag: AtomicBool,
    capture: Mutex<()>,
    child: Mutex<()>,
}

impl GitCancellation {
    pub(crate) fn cancel(&self) { self.flag.store(true, Ordering::Relaxed); }
    pub(crate) fn wait_for_git(&self) {
        drop(self.capture.lock());
        drop(self.child.lock());
    }
}

thread_local! {
    static GIT_CANCEL: RefCell<Option<Arc<GitCancellation>>> = const { RefCell::new(None) };
    static GIT_BOUNDED: Cell<bool> = const { Cell::new(false) };
    static GIT_CLEANUP: Cell<Option<Instant>> = const { Cell::new(None) };
}

struct BoundedGit(bool);

impl BoundedGit {
    fn enter() -> Self { Self(GIT_BOUNDED.replace(true)) }
}

impl Drop for BoundedGit {
    fn drop(&mut self) { GIT_BOUNDED.set(self.0); }
}

pub(crate) fn with_git_cancellation<T>(cancel: Arc<GitCancellation>, work: impl FnOnce() -> T) -> T {
    let previous = GIT_CANCEL.replace(Some(cancel));
    let result = work();
    GIT_CANCEL.replace(previous);
    result
}

fn git_cancelled() -> Option<Arc<GitCancellation>> { GIT_CANCEL.with(|slot| slot.borrow().clone()) }

pub(crate) fn check_git_cancelled() -> Result<()> {
    ensure!(!git_cancelled().is_some_and(|cancel| cancel.flag.load(Ordering::Relaxed))
        && !super::engine::INTERRUPT.load(Ordering::Relaxed), "Git operation cancelled");
    Ok(())
}

// Ref publication and startup rollback use local Git operations with no filters or hooks.
fn git_cleanup<T>(work: impl FnOnce() -> Result<T>) -> Result<T> {
    let previous = GIT_CLEANUP.replace(Some(Instant::now() + Duration::from_secs(2)));
    let result = work();
    GIT_CLEANUP.set(previous);
    result
}

fn git_publish<T>(work: impl FnOnce() -> Result<T>) -> Result<T> {
    check_git_cancelled()?;
    git_cleanup(work)
}

#[path = "live_diff.rs"]
pub mod live_diff;

/// Lists untracked files using the worktree and repository ignore rules.
const LIST_FILES: &[&str] = &["ls-files", "--others", "--exclude-standard", "-z"];
const GIT_STATUS: &[&str] = &["status", "--porcelain", "-z", "--untracked-files=all", "--ignore-submodules=none", "--no-renames"];
// add -u can stage an intent-to-add path, so include those entries in the initial check.
const INDEX_ADDITIONS: &[&str] = &["diff", "--cached", "--ita-visible-in-index", "--name-only",
    "--diff-filter=A", "--no-renames", "-z"];
const STAGE_SNAPSHOT: &[&str] = &["update-index", "--add", "--replace", "-z", "--stdin"];
const EXCLUDES: &str = ".git\ntarget/\nnode_modules/\n.venv/\n";

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct TaskChanges {
    pub title: String,
    pub before: Option<String>,
    pub after: Option<String>,
    pub edited: BTreeSet<PathBuf>,
    pub accepted: bool,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub protected: BTreeSet<PathBuf>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    protected_before: BTreeSet<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    live_before: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    live_after: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    index_after: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    captured_parent: Option<String>,
    #[serde(skip)]
    pub post_review: BTreeSet<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    undo: Option<SnapshotUndo>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct SnapshotUndo {
    task: TaskId,
    paths: BTreeSet<PathBuf>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Tracker {
    pub mode: Changes,
    pub cwd: PathBuf,
    pub roots: Vec<PathBuf>,
    sid: String,
    repo: PathBuf,
    pub branch: Option<String>,
    pub base: Option<String>,
    head: Option<String>,
    max_files: usize,
    max_bytes: u64,
    pub edits_only: bool,
    explicit: BTreeSet<PathBuf>,
    pub tasks: BTreeMap<TaskId, TaskChanges>,
    // Paths a task snapshot could not hold (over the size limit, not a regular file).
    // Undo refuses them, so it never deletes or overwrites content it did not record.
    #[serde(default)]
    omitted: BTreeMap<TaskId, BTreeSet<PathBuf>>,
    #[serde(default)]
    untracked_edits: BTreeMap<TaskId, BTreeSet<PathBuf>>,
    #[serde(default)]
    carry_git_changes: bool,
    /// Inactive tracking modes retain their task baselines and storage.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    earlier: Vec<Tracker>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct DiffStat {
    pub files: Vec<PathBuf>,
    pub stat: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum EndAction { Merge, Keep, Discard }

/// The folder is in a git work tree with uncommitted or untracked changes.
pub(super) fn dirty_tree_result(folder: &Path) -> Result<bool> {
    let mut git = Command::new("git");
    clear_git_env(&mut git);
    git.current_dir(folder).args(["-c", "core.fsmonitor=false"]).env("GIT_OPTIONAL_LOCKS", "0");
    let out = git_output(&mut git, GIT_STATUS, &[], None)?;
    Ok(out.status.success() && dirty_status(folder, &out.stdout))
}

impl Tracker {
    pub fn new(mode: Changes, cwd: &Path, data: &Path, sid: &str, extra: &[PathBuf],
               limits: (usize, u64)) -> Result<Self> {
        let _deadline = BoundedGit::enter();
        ensure!(!sid.is_empty() && sid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'), "invalid crew id");
        let cwd = cwd.canonicalize()?;
        ensure!(cwd.is_dir(), "crew folder must be a directory");
        let mut tracker = Self {
            mode, roots: vec![cwd.clone()], cwd, sid: sid.into(), repo: PathBuf::new(),
            branch: None, base: None, head: None, tasks: BTreeMap::new(),
            max_files: limits.0, max_bytes: limits.1.saturating_mul(1024 * 1024),
            explicit: BTreeSet::new(), edits_only: false, omitted: BTreeMap::new(), untracked_edits: BTreeMap::new(),
            carry_git_changes: false, earlier: Vec::new(),
        };
        match mode {
            Changes::Snapshots => {
                for root in extra {
                    tracker.roots.push(root.canonicalize()?);
                }
                for root in &tracker.roots {
                    safe_location(root)?;
                }
                let stores = data.join("snapshots");
                fs::DirBuilder::new().recursive(true).mode(0o700).create(&stores)?;
                ensure!(fs::symlink_metadata(&stores)?.is_dir(), "invalid snapshot directory");
                tracker.repo = stores.canonicalize()?.join(format!("{sid}.git"));
                ensure!(tracker.roots.iter().all(|r| !tracker.repo.starts_with(r)), "snapshot store is in a tracked root");
                fs::DirBuilder::new().mode(0o700).create(&tracker.repo)?;
                tracker.git(&["init", "--bare", "--template="], &[], None)?;
                fs::create_dir_all(tracker.repo.join("info"))?;
                fs::write(tracker.repo.join("info/exclude"), EXCLUDES)?;
                tracker.edits_only = tracker.scan()?.is_none();
            }
            Changes::Git => {
                ensure!(extra.is_empty(), "git mode cannot track extra roots");
                tracker.repo = PathBuf::from(tracker.git_text(&["rev-parse", "--show-toplevel"])?);
                ensure!(tracker.repo == tracker.cwd, "git mode requires the repository root");
                tracker.clean()?;
                // Without it the first accepted task could not be committed.
                for ident in ["GIT_AUTHOR_IDENT", "GIT_COMMITTER_IDENT"] {
                    tracker.git(&["var", ident], &[], None)
                        .map_err(|_| anyhow::anyhow!("git mode needs your Git name and email: set user.name and user.email, or pick snapshots"))?;
                }
                let base = tracker.git_text(&["symbolic-ref", "--short", "HEAD"])?;
                let head = tracker.git_text(&["rev-parse", "HEAD"])?;
                let branch = format!("frag/{sid}");
                tracker.branch = Some(branch);
                tracker.base = Some(base);
                tracker.head = Some(head);
                tracker.start_branch()?;
            }
            Changes::Off => ensure!(extra.is_empty(), "off mode cannot track extra roots"),
        }
        Ok(tracker)
    }

    pub fn modes(&self) -> impl Iterator<Item = &Self> {
        std::iter::once(self).chain(&self.earlier)
    }

    pub fn task_tracker(&self, task: TaskId) -> &Self {
        self.modes().find(|tracker| tracker.tasks.contains_key(&task)).unwrap_or(self)
    }

    fn task_tracker_mut(&mut self, task: TaskId) -> &mut Self {
        if self.tasks.contains_key(&task) { return self; }
        let at = self.earlier.iter().position(|tracker| tracker.tasks.contains_key(&task));
        if let Some(at) = at { &mut self.earlier[at] } else { self }
    }

    pub fn git_tracker(&self) -> Option<&Self> {
        self.modes().find(|tracker| tracker.mode == Changes::Git)
    }

    pub(super) fn switch_mode(&mut self, mode: Changes, data: &Path) -> Result<bool> {
        let _deadline = BoundedGit::enter();
        let at = self.earlier.iter().position(|tracker| tracker.mode == mode);
        let mut next = if let Some(at) = at {
            let mut next = self.earlier[at].clone();
            if mode == Changes::Git {
                next.clean()?;
                next.adopt_head()?;
            }
            next
        } else {
            Self::new(mode, &self.cwd, data, &self.sid, &[], (self.max_files, self.max_bytes / (1024 * 1024)))?
        };
        next.earlier = std::mem::take(&mut self.earlier);
        if let Some(at) = at { next.earlier.remove(at); }
        let old = std::mem::replace(self, next);
        self.earlier.push(old);
        Ok(at.is_none())
    }

    pub(super) fn abort_mode_switch(&self) -> Result<()> {
        if self.mode == Changes::Snapshots { fs::remove_dir_all(&self.repo)?; }
        self.abort_start()
    }

    pub fn begin_task(&mut self, task: TaskId, title: &str) -> Result<()> {
        let _deadline = BoundedGit::enter();
        self.check_head()?;
        if self.tasks.contains_key(&task) {
            return Ok(());
        }
        let mut protected_before = BTreeSet::new();
        let mut live_before = None;
        let before = match self.mode {
            Changes::Snapshots => {
                let (tree, omitted) = self.capture()?;
                self.omitted.insert(task, omitted);
                Some(tree)
            }
            Changes::Git => {
                let status = self.git(GIT_STATUS, &[], None)?;
                let head = self.head.as_deref().context("missing task baseline")?;
                let staged = self.protected_index_additions(head, |args| self.git(args, &[], None))?;
                if self.carry_git_changes {
                    let scratch = self.git_scratch(&std::env::temp_dir())?;
                    let private = scratch.path().join("index");
                    let index = self.index_path()?;
                    self.copy_index(&index, &private, head)?;
                    let (_, tree, _) = self.stage_capture(&private, head, &BTreeSet::new())?;
                    self.keep_tree(&tree)?;
                    live_before = Some(tree);
                } else {
                    ensure!(!dirty_status_except(&self.repo, &status, &staged), "git mode requires a clean working tree");
                }
                protected_before.extend(untracked_status(&status).filter(|path| !candidate(&self.repo, path))
                    .map(Path::to_path_buf));
                self.head.clone()
            }
            Changes::Off => None,
        };
        self.tasks.insert(task, TaskChanges { title: title.into(), before, protected_before, live_before, ..TaskChanges::default() });
        Ok(())
    }

    /// Moves a task's baseline to another id: a baseline captured before its task row exists.
    pub fn rekey_task(&mut self, from: TaskId, to: TaskId) {
        if let Some(entry) = self.tasks.remove(&from) { self.tasks.insert(to, entry); }
        if let Some(paths) = self.omitted.remove(&from) { self.omitted.insert(to, paths); }
    }

    fn start_branch(&mut self) -> Result<()> {
        let branch = self.branch.as_deref().context("missing crew branch")?;
        let head = self.head.as_deref().context("missing start commit")?;
        let reference = format!("refs/heads/{branch}");
        let probe = git_output(&mut self.command(None, false), &["show-ref", "--verify", "--quiet", &reference], &[], None)?;
        ensure!(probe.status.code() == Some(1), "cannot create {branch}: branch exists or Git could not check it");
        let scratch = self.git_scratch(&std::env::temp_dir())?;
        let private = scratch.path().join("index");
        self.copy_index(&self.index_path()?, &private, head)?;
        let result = self.private_git(&private, &["switch", "--no-overwrite-ignore", "-c", branch, head], None)
            .and_then(|_| check_git_cancelled());
        if let Err(error) = result {
            return match self.abort_start() {
                Ok(()) => Err(error),
                Err(cleanup) => Err(error.context(format!("start cleanup failed: {cleanup:#}"))),
            };
        }
        Ok(())
    }

    /// Roll back an unpublished start without checking out files or locking the user's index.
    pub fn abort_start(&self) -> Result<()> {
        let (Some(branch), Some(base), Some(head)) = (&self.branch, &self.base, &self.head) else { return Ok(()) };
        let reference = format!("refs/heads/{branch}");
        let base_ref = format!("refs/heads/{base}");
        git_cleanup(|| {
            if self.git_text(&["symbolic-ref", "-q", "HEAD"]).ok().as_deref() == Some(&reference) {
                ensure!(self.git_text(&["rev-parse", &base_ref])? == *head
                    && self.git_text(&["rev-parse", &reference])? == *head,
                    "cannot restore moved branch {base} or {branch}");
                let worktrees = self.git(&["worktree", "list", "--porcelain", "-z"], &[], None)?;
                let checked_out = format!("branch {base_ref}");
                ensure!(!worktrees.split(|byte| *byte == 0).any(|field| field == checked_out.as_bytes()),
                    "{base} is checked out: folder is still on {branch}");
                self.git(&["symbolic-ref", "HEAD", &base_ref], &[], None)?;
            }
            let probe = git_output(&mut self.command(None, false), &["show-ref", "--verify", "--quiet", &reference], &[], None)?;
            if probe.status.code() != Some(1) {
                check_git(&probe, "show-ref")?;
                self.delete_branch(branch, head)?;
            }
            Ok(())
        })
    }

    fn delete_branch(&self, branch: &str, expected: &str) -> Result<()> {
        let reference = format!("refs/heads/{branch}");
        let worktrees = self.git(&["worktree", "list", "--porcelain", "-z"], &[], None)?;
        let checked_out = format!("branch {reference}");
        ensure!(!worktrees.split(|byte| *byte == 0).any(|field| field == checked_out.as_bytes()),
            "{branch} is checked out: kept");
        self.git(&["update-ref", "-d", &reference, expected], &[], None)
            .with_context(|| format!("{branch} moved or is in use: kept"))?;
        Ok(())
    }

    // The caller must authorize the path before calling this method.
    pub fn before_edit(&mut self, task: TaskId, path: &Path) -> Result<()> {
        self.check_head()?;
        safe_path(path)?;
        ensure!(self.tasks.contains_key(&task), "task must begin before edits");
        if self.mode == Changes::Snapshots && !self.tasks[&task].edited.contains(path) {
            ensure!(!path.starts_with(&self.repo), "cannot edit the snapshot store");
            let pathspec = path.strip_prefix("/")?;
            let before = self.tasks[&task].before.as_deref().context("missing task baseline")?;
            self.git(&["read-tree", before], &[], None)?;
            let previous = self.git(&["ls-files", "-z", "--"], &[pathspec.as_os_str()], None)?;
            if previous.is_empty() {
                // The live bytes and mode join the task baseline before the edit happens.
                if self.coverable(path)? {
                    self.stage(std::iter::once(path))?;
                    self.tasks.get_mut(&task).unwrap().before = Some(self.save_tree()?);
                } else if fs::symlink_metadata(path).is_ok() {
                    self.omitted.entry(task).or_default().insert(path.to_path_buf());
                }
            }
            if self.explicit.len() < self.max_files {
                self.explicit.insert(path.to_path_buf());
            } else {
                self.omitted.entry(task).or_default().insert(path.to_path_buf());
            }
        }
        self.tasks.get_mut(&task).unwrap().edited.insert(path.to_path_buf());
        Ok(())
    }


    /// Records a reported edit even when no trustworthy preimage was available.
    pub fn observe_edit(&mut self, task: TaskId, path: &Path) -> Result<()> {
        safe_path(path)?;
        ensure!(self.tasks.contains_key(&task), "task must begin before edits");
        let uncovered = match self.mode {
            Changes::Snapshots => self.needs_preimage(task, path)?,
            Changes::Git => !path.starts_with(&self.repo),
            Changes::Off => true,
        };
        if uncovered {
            self.untracked_edits.entry(task).or_default().insert(path.to_path_buf());
        }
        self.tasks.get_mut(&task).unwrap().edited.insert(path.to_path_buf());
        Ok(())
    }

    pub(super) fn has_snapshot_baseline(&self, task: TaskId, path: &Path) -> bool {
        self.mode == Changes::Snapshots
            && self.tasks.get(&task).is_some_and(|entry| entry.before.is_some())
            && self.has_preimage(task, path)
            && self.needs_preimage(task, path).is_ok_and(|needs| !needs)
    }

    fn needs_preimage(&self, task: TaskId, path: &Path) -> Result<bool> {
        if self.tasks[&task].edited.contains(path) {
            return Ok(self.untracked_edits.get(&task).is_some_and(|paths| paths.contains(path)));
        }
        let before = self.tasks[&task].before.as_deref().context("missing task baseline")?;
        Ok(self.snapshot_entry(before, path.strip_prefix("/")?)?.is_none())
    }

    /// Adds the first verified preimage to the task's private tree. None is a verified creation.
    pub fn record_preimage(&mut self, task: TaskId, path: &Path, bytes: Option<&[u8]>) -> Result<()> {
        safe_path(path)?;
        ensure!(self.tasks.contains_key(&task), "task must begin before edits");
        if self.mode != Changes::Snapshots || !self.needs_preimage(task, path)? {
            return self.observe_edit(task, path);
        }
        ensure!(!path.starts_with(&self.repo), "cannot capture the snapshot store");
        ensure!(!self.omitted.get(&task).is_some_and(|paths| paths.contains(path)), "file was omitted at the task baseline");
        ensure!(!self.untracked_edits.get(&task).is_some_and(|paths| paths.contains(path)), "first preimage is already unavailable");
        ensure!(self.explicit.contains(path) || self.explicit.len() < self.max_files, "explicit snapshot file limit reached");
        if let Some(bytes) = bytes {
            ensure!(bytes.len() as u64 <= self.max_bytes, "preimage exceeds snapshot size limit");
            let meta = file_metadata(path)?.context("deleted file has no recorded snapshot mode")?;
            let mode = if meta.permissions().mode() & 0o111 != 0 { "100755" } else { "100644" };
            let baseline = self.tasks[&task].before.as_deref().context("missing task baseline")?;
            self.git(&["read-tree", baseline], &[], None)?;
            let hash = String::from_utf8(self.git(&["hash-object", "-w", "--stdin"], &[], Some(bytes))?)?;
            let spec = path.strip_prefix("/")?;
            self.git(&["update-index", "--add", "--cacheinfo", mode, hash.trim_end()], &[spec.as_os_str()], None)?;
            self.tasks.get_mut(&task).unwrap().before = Some(self.save_tree()?);
        }
        self.explicit.insert(path.to_path_buf());
        self.tasks.get_mut(&task).unwrap().edited.insert(path.to_path_buf());
        Ok(())
    }

    pub fn record_patch(&mut self, task: TaskId, path: &Path, kind: &PatchKind, patch: &str) -> Result<()> {
        safe_path(path)?;
        ensure!(self.tasks.contains_key(&task), "task must begin before edits");
        if self.mode != Changes::Snapshots || !self.needs_preimage(task, path)? {
            return self.observe_edit(task, path);
        }
        let captured = self.reverse_patch(path, kind, patch)
            .and_then(|bytes| self.record_preimage(task, path, bytes.as_deref()));
        if captured.is_err() { self.observe_edit(task, path)?; }
        captured
    }

    fn reverse_patch(&self, path: &Path, kind: &PatchKind, patch: &str) -> Result<Option<Vec<u8>>> {
        ensure!(!path.starts_with(&self.repo), "cannot capture the snapshot store");
        // Patch headers name one fixed scratch file, never a path supplied by the agent.
        // LIVE-CHECK: add/delete syntax is inferred. Rename and binary patches stay untracked.
        let (old, new) = match kind {
            PatchKind::Update => ("a/preimage", "b/preimage"),
            PatchKind::Add => ("/dev/null", "b/preimage"),
            PatchKind::Delete => ("a/preimage", "/dev/null"),
            PatchKind::Move { .. } => bail!("rename preimage is unavailable"),
        };
        ensure!(patch.starts_with("@@ ") && patch.lines().all(|line|
            line.starts_with("@@ ") || line.starts_with([' ', '+', '-']) || line == r"\ No newline at end of file"),
            "unsupported file patch");
        // Reject additional Git path headers even if a malformed hunk could expose them
        // to the patch parser. Such a line is ambiguous with file content.
        ensure!(!patch.lines().any(|line| line.starts_with("--- ") || line.starts_with("+++ ")),
            "patch contains unexpected paths");
        let meta = file_metadata(path)?;
        ensure!(meta.is_some() != matches!(kind, PatchKind::Delete), "patch does not match the edited path");
        let scratch = self.git_scratch(&std::env::temp_dir())?;
        let file = scratch.path().join("preimage");
        let postimage = if let Some(meta) = meta {
            ensure!(meta.len() <= self.max_bytes, "postimage exceeds snapshot size limit");
            let input = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
            use std::io::Read;
            ensure!(input.metadata()?.is_file(), "postimage changed file type");
            let mut bytes = Vec::new();
            input.take(self.max_bytes.saturating_add(1)).read_to_end(&mut bytes)?;
            ensure!(bytes.len() as u64 <= self.max_bytes, "postimage exceeds snapshot size limit");
            fs::write(&file, &bytes)?;
            Some(bytes)
        } else {
            None
        };
        let patch = format!("--- {old}\n+++ {new}\n{patch}");
        ensure!(self.apply_scratch_patch(scratch.path(), &patch, true)?,
            "patch does not reverse against the current file");
        let preimage = if matches!(kind, PatchKind::Add) {
            ensure!(!file.exists(), "creation patch did not remove the scratch file");
            None
        } else {
            ensure!(file_metadata(&file)?.is_some_and(|meta| meta.len() <= self.max_bytes), "recovered preimage exceeds snapshot size limit");
            Some(fs::read(&file)?)
        };
        ensure!(self.apply_scratch_patch(scratch.path(), &patch, false)?,
            "patch does not reapply to the recovered preimage");
        let matches_postimage = match &postimage {
            Some(bytes) => file_metadata(&file)?.is_some_and(|meta| meta.len() == bytes.len() as u64)
                && fs::read(&file)? == *bytes,
            None => !file.exists(),
        };
        ensure!(matches_postimage, "reapplied patch does not reproduce the current bytes");
        Ok(preimage)
    }

    fn apply_scratch_patch(&self, scratch: &Path, patch: &str, reverse: bool) -> Result<bool> {
        let mut cmd = Command::new("git");
        cmd.env_clear().env("PATH", std::env::var_os("PATH").unwrap_or("/usr/bin:/bin".into()))
            .env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CEILING_DIRECTORIES", scratch.parent().context("missing scratch parent")?)
            .current_dir(scratch).args(["apply", "--unidiff-zero"]);
        if reverse { cmd.arg("--reverse"); }
        Ok(git_output(&mut cmd, &["-"], &[], Some(patch.as_bytes()))?.status.success())
    }

    pub fn end_task(&mut self, task: TaskId, accepted: bool) -> Result<DiffStat> {
        self.end_task_in(task, accepted, &std::env::temp_dir(), DIFF_TIMEOUT)
    }

    pub(super) fn captured_on_old_head(&self, task: TaskId) -> bool {
        self.mode == Changes::Git && self.tasks.get(&task).is_some_and(|entry| entry.after.is_some()
            && entry.captured_parent.as_ref().or(entry.before.as_ref()) != self.head.as_ref())
    }

    fn end_task_in(&mut self, task: TaskId, accepted: bool, preferred: &Path, stats_timeout: Duration) -> Result<DiffStat> {
        let _deadline = BoundedGit::enter();
        self.check_head()?;
        let mut entry = self.tasks.get(&task).context("task has no baseline")?.clone();
        if entry.accepted {
            return Ok(self.stat(task).unwrap_or_default());
        }
        let stat = match self.mode {
            Changes::Snapshots => {
                let (tree, omitted) = self.capture()?;
                self.omitted.entry(task).or_default().extend(omitted);
                entry.after = Some(tree);
                self.stat_entry(task, &entry, Instant::now() + DIFF_TIMEOUT, None)?
            }
            Changes::Git => self.end_git_task(task, &mut entry, accepted, preferred, stats_timeout)?,
            Changes::Off => self.stat_entry(task, &entry, Instant::now() + DIFF_TIMEOUT, None)?,
        };
        entry.accepted = accepted;
        self.tasks.insert(task, entry);
        Ok(stat)
    }

    fn end_git_task(&mut self, task: TaskId, entry: &mut TaskChanges, accepted: bool, preferred: &Path,
                    stats_timeout: Duration) -> Result<DiffStat> {
        let cancellation = git_cancelled();
        let _capture = cancellation.as_ref().map(|cancel| cancel.capture.lock().unwrap());
        check_git_cancelled()?;
        ensure!(!accepted || !self.captured_on_old_head(task), "Git HEAD changed since capture; review the new tree");
        let baseline = entry.before.clone().context("missing task baseline")?;
        let parent = self.head.clone().context("missing crew HEAD")?;
        let scratch = self.git_scratch(preferred)?;
        let private = scratch.path().join("index");
        let index_path = self.index_path()?;
        let mut index = IndexLock::new(&index_path)?;
        self.copy_index(&index_path, &private, &parent)?;
        let git = |args: &[&str], input: Option<&[u8]>| self.private_git(&private, args, input);
        let (index_tree, live, protected) = self.stage_capture(&private, &parent, &entry.protected_before)?;
        let reviewed = accepted && entry.after.is_some();
        let tree = if reviewed {
            entry.after.clone().unwrap()
        } else if let Some(before) = entry.live_before.as_deref().filter(|before| *before != baseline) {
            // Apply this task's delta to HEAD, leaving the previous task's late changes out.
            let patch = self.git(&["diff", "--binary", "--full-index", "--no-ext-diff", "--no-textconv",
                "--no-renames", before, &live, "--"], &[], None)?;
            git(&["read-tree", &parent], None)?;
            if !patch.is_empty() {
                git(&["apply", "--cached", "--3way", "-"], Some(&patch))
                    .context("cannot separate this task's changes from the previous task's late changes")?;
            }
            String::from_utf8(git(&["write-tree"], None)?)?.trim_end().to_owned()
        } else {
            live.clone()
        };
        if reviewed { entry.protected.extend(protected); } else { entry.protected = protected; }
        entry.after = Some(tree.clone());
        let stat = self.stat_entry(task, entry, Instant::now() + stats_timeout,
            Some(cancellation.as_ref().map_or(&super::engine::INTERRUPT, |cancel| &cancel.flag)))
            .or_else(|error| if accepted { Ok(DiffStat::default()) } else { Err(error) })?;
        if !accepted {
            for oid in [&live, &tree, &index_tree] { self.keep_tree(oid)?; }
            entry.live_after = Some(live);
            entry.index_after = Some(index_tree);
            entry.captured_parent = Some(parent);
            return Ok(stat);
        }

        let mut preserve = entry.protected.clone();
        if reviewed {
            let checked = entry.live_after.as_deref().unwrap_or(&tree);
            entry.post_review.extend(self.git_diff_paths(checked, &live)?);
            let staged = entry.index_after.as_deref().unwrap_or(&parent);
            let index_drift = self.git_diff_paths(staged, &index_tree)?;
            entry.post_review.extend(index_drift.iter().cloned());
            preserve.extend(index_drift);
        }
        if entry.live_before.is_some() {
            preserve.extend(self.git_diff_paths(&parent, &index_tree)?);
        }
        let changed = self.git_diff_paths(&parent, &tree)?;
        let carry = !entry.post_review.is_empty() || tree != live
            || (!preserve.is_empty() && !self.git_diff_paths(&tree, &index_tree)?.is_disjoint(&preserve));
        if !changed.is_empty() {
            // Start with the user's index and update only paths covered by this commit.
            // A directory/file collision with a kept entry also leaves that part of the index alone.
            self.copy_index(&index_path, &private, &parent)?;
            let updates: BTreeSet<_> = changed.iter().filter(|path| !preserve.iter()
                .any(|kept| path.starts_with(kept) || kept.starts_with(path))).cloned().collect();
            if !updates.is_empty() {
                git(&["update-index", "--force-remove", "-z", "--stdin"], Some(&path_input(updates.iter().map(PathBuf::as_path))))?;
                let entries = self.git(&["ls-tree", "-r", "-z", &tree], &[], None)?;
                let entries: Vec<_> = entries.split_inclusive(|byte| *byte == 0).filter(|line| {
                    line.splitn(2, |byte| *byte == b'\t').nth(1).is_some_and(|path|
                        updates.contains(Path::new(OsStr::from_bytes(path.strip_suffix(b"\0").unwrap_or(path)))))
                }).flatten().copied().collect();
                git(&["update-index", "-z", "--index-info"], Some(&entries))?;
                std::io::copy(&mut fs::File::open(&private)?, &mut index.file)?;
                if let Ok(meta) = fs::metadata(&index_path) { index.file.set_permissions(meta.permissions())?; }
                index.file.sync_all()?;
            }
            let commit = self.git_text(&["commit-tree", &tree, "--no-gpg-sign", "-p", &parent, "-m", &entry.title,
                "-m", &format!("Frag-Session: {}\nFrag-Task: {task}", self.sid)])?;
            self.check_head()?;
            let branch = format!("refs/heads/{}", self.branch.as_deref().context("missing crew branch")?);
            git_publish(|| {
                self.git(&["update-ref", &branch, &commit, &parent], &[], None)?;
                if !updates.is_empty() && let Err(error) = index.publish(&index_path) {
                    self.git(&["update-ref", &branch, &parent, &commit], &[], None)
                        .with_context(|| format!("could not roll back {commit} after index publication failed: {error:#}"))?;
                    return Err(error);
                }
                Ok(())
            })?;
            self.head = Some(commit);
        }
        self.carry_git_changes = carry;
        entry.after.clone_from(&self.head);
        Ok(stat)
    }

    fn stage_capture(&self, private: &Path, baseline: &str, protected_before: &BTreeSet<PathBuf>)
                     -> Result<(String, String, BTreeSet<PathBuf>)> {
        let git = |args: &[&str], input: Option<&[u8]>| self.private_git(private, args, input);
        let staged = self.protected_index_additions(baseline, |args| git(args, None))?;
        let mut protected = BTreeSet::new();
        for path in staged {
            git(&["update-index", "--force-remove", "-z", "--stdin"], Some(&path_input([path.as_path()])))
                .with_context(|| format!("cannot exclude protected staged file {}", path.display()))?;
            protected.insert(path);
        }
        let index_tree = String::from_utf8(git(&["write-tree"], None)?)?.trim_end().to_owned();
        let names = git(LIST_FILES, None)?;
        protected.extend(nul_paths(&names).filter(|path| !candidate(&self.repo, path)
            && !protected_before.contains(*path)).map(Path::to_path_buf));
        let paths: Vec<_> = git_candidates(&self.repo, &names).collect();
        stage_git(&paths, |args, input| git(args, input).map(|_| ()))?;
        let tree = String::from_utf8(git(&["write-tree"], None)?)?.trim_end().to_owned();
        Ok((index_tree, tree, protected))
    }

    fn git_diff_paths(&self, before: &str, after: &str) -> Result<BTreeSet<PathBuf>> {
        let names = self.git(&["diff", "--name-only", "-z", "--no-renames", before, after, "--"], &[], None)?;
        Ok(nul_paths(&names).map(Path::to_path_buf).collect())
    }

    fn git_scratch(&self, preferred: &Path) -> Result<tempfile::TempDir> {
        live_diff::scratch_dir(self, None, preferred, "frag-capture-", |args| self.git(args, &[], None))
    }

    fn index_path(&self) -> Result<PathBuf> {
        let path = self.git(&["rev-parse", "--path-format=absolute", "--git-path", "index"], &[], None)?;
        Ok(PathBuf::from(OsStr::from_bytes(path.strip_suffix(b"\n").unwrap_or(&path))))
    }

    fn copy_index(&self, source: &Path, target: &Path, baseline: &str) -> Result<()> {
        match fs::copy(source, target) {
            Ok(_) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if target.exists() { fs::remove_file(target)?; }
                self.private_git(target, &["read-tree", baseline], None).map(drop)
            }
            Err(error) => Err(error.into()),
        }
    }

    fn private_git(&self, index: &Path, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>> {
        let mut cmd = self.command(None, false);
        cmd.env("GIT_INDEX_FILE", index).args(["-c", "core.splitIndex=false"]);
        run_git(cmd, args, &[], input)
    }

    fn protected_index_additions(&self, baseline: &str, git: impl FnOnce(&[&str]) -> Result<Vec<u8>>)
                                 -> Result<Vec<PathBuf>> {
        let mut args = INDEX_ADDITIONS.to_vec();
        args.extend([baseline, "--"]);
        Ok(nul_paths(&git(&args)?).filter(|path| !candidate(&self.repo, path)).map(Path::to_path_buf).collect())
    }

    pub fn diff(&self, task: TaskId, path: Option<&Path>) -> Result<String> {
        let cancel = git_cancelled();
        self.diff_until(task, path, Instant::now() + DIFF_TIMEOUT,
            Some(cancel.as_ref().map_or(&super::engine::INTERRUPT, |cancel| &cancel.flag)))
    }

    pub fn diff_since(&self, task: TaskId, since_ref: &str) -> Result<String> {
        let tracker = self.task_tracker(task);
        if tracker.mode == Changes::Off { return self.diff(task, None); }
        let cancel = git_cancelled();
        tracker.read_diff(task, None, Some(since_ref), Instant::now() + DIFF_TIMEOUT,
            Some(cancel.as_ref().map_or(&super::engine::INTERRUPT, |cancel| &cancel.flag)))
    }

    pub(crate) fn diff_until(&self, task: TaskId, path: Option<&Path>, deadline: Instant,
                            cancelled: Option<&AtomicBool>) -> Result<String> {
        self.task_tracker(task).read_diff(task, path, None, deadline, cancelled)
    }

    fn read_diff(&self, task: TaskId, path: Option<&Path>, since_ref: Option<&str>, deadline: Instant,
                 cancelled: Option<&AtomicBool>) -> Result<String> {
        let entry = self.tasks.get(&task).context("task has no changes")?;
        if self.mode == Changes::Off {
            return Ok(entry.edited.iter().filter(|p| path.is_none_or(|wanted| wanted == *p))
                .map(|p| p.display().to_string()).collect::<Vec<_>>().join("\n"));
        }
        let before = since_ref.or(entry.before.as_deref()).context("no before ref")?;
        let after = entry.after.as_deref().context("no after ref")?;
        let absolute = path.map(|path| self.absolute(path)).transpose()?;
        if self.mode == Changes::Git && let Some(file) = absolute.as_ref().filter(|file| !file.starts_with(&self.repo)) {
            return Ok(if entry.edited.contains(file) { format!("untracked edit (no undo) {}\n", file.display()) } else { String::new() });
        }
        let filter = path.map(|p| self.pathspec(p)).transpose()?;
        let bytes = self.read_git(&["diff", "--no-ext-diff", "--no-textconv", "--no-renames", before, after, "--"],
            &filter.iter().map(|p| p.as_os_str()).collect::<Vec<_>>(), deadline, cancelled)?;
        let mut text = String::from_utf8_lossy(&bytes).into_owned();
        if self.mode == Changes::Snapshots { text = self.relative_headers(&text); }
        if let Some(paths) = self.untracked_edits.get(&task) {
            for file in paths.iter().filter(|file| absolute.as_ref().is_none_or(|wanted| wanted == *file)) {
                use std::fmt::Write as _;
                let _ = writeln!(text, "untracked edit (no undo) {}", file.display());
            }
        }
        Ok(text)
    }

    pub fn stat(&self, task: TaskId) -> Result<DiffStat> {
        let cancel = git_cancelled();
        self.stat_until(task, Instant::now() + DIFF_TIMEOUT,
            Some(cancel.as_ref().map_or(&super::engine::INTERRUPT, |cancel| &cancel.flag)))
    }

    pub(crate) fn stat_until(&self, task: TaskId, deadline: Instant, cancelled: Option<&AtomicBool>) -> Result<DiffStat> {
        let tracker = self.task_tracker(task);
        if !std::ptr::eq(tracker, self) { return tracker.stat_until(task, deadline, cancelled); }
        let entry = self.tasks.get(&task).context("task has no changes")?;
        self.stat_entry(task, entry, deadline, cancelled)
    }

    fn stat_entry(&self, task: TaskId, entry: &TaskChanges, deadline: Instant,
                  cancelled: Option<&AtomicBool>) -> Result<DiffStat> {
        let outside = entry.edited.iter().filter(|p| self.mode != Changes::Git || !p.starts_with(&self.repo)).cloned();
        if self.mode == Changes::Off {
            return Ok(DiffStat { files: outside.collect(), stat: String::new() });
        }
        let (before, after) = refs(entry)?;
        let names = self.read_git(&["diff", "--name-only", "-z", "--no-renames", before, after, "--"], &[], deadline, cancelled)?;
        let root = if self.mode == Changes::Snapshots { Path::new("/") } else { &self.repo };
        let mut files: BTreeSet<_> = nul_paths(&names).map(|p| root.join(p)).collect();
        if self.mode == Changes::Git {
            files.extend(outside);
        }
        if let Some(untracked) = self.untracked_edits.get(&task) {
            files.extend(untracked.iter().cloned());
        }
        let stat = self.read_git(&["diff", "--stat", "--no-ext-diff", "--no-textconv", before, after, "--"], &[], deadline, cancelled)?;
        Ok(DiffStat { files: files.into_iter().collect(), stat: String::from_utf8_lossy(&stat).into_owned() })
    }

    pub fn has_preimage(&self, task: TaskId, file: &Path) -> bool {
        self.mode != Changes::Off
            && !(self.mode == Changes::Git && !file.starts_with(&self.repo))
            && !self.omitted.get(&task).is_some_and(|paths| paths.contains(file))
            && !self.untracked_edits.get(&task).is_some_and(|paths| paths.contains(file))
    }

    pub(super) fn snapshot_undo_statuses(&self) -> Result<BTreeMap<TaskId, &'static str>> {
        let mut history: BTreeMap<TaskId, (TaskId, bool, BTreeSet<PathBuf>)> = BTreeMap::new();
        let mut undone: BTreeMap<TaskId, BTreeSet<PathBuf>> = BTreeMap::new();
        // Snapshot undo entries are numbered -1, -2, ... in execution order.
        for (&id, entry) in self.tasks.range(..0).rev() {
            if entry.after.is_none() { continue; }
            let (parent, mut paths) = if let Some(undo) = &entry.undo {
                (undo.task, undo.paths.clone())
            } else {
                let Some(parent) = entry.title.strip_prefix("Undo task ").and_then(|task| task.parse().ok()) else { continue };
                (parent, self.stat(id)?.files.into_iter().collect())
            };
            let (task, reversing) = if parent >= 0 {
                (parent, true)
            } else {
                let Some((task, reversing, affected)) = history.get(&parent) else { continue };
                paths.retain(|path| affected.contains(path));
                (*task, !reversing)
            };
            let current = undone.entry(task).or_default();
            if reversing {
                current.extend(paths.iter().cloned());
            } else {
                current.retain(|path| !paths.contains(path));
            }
            history.insert(id, (task, reversing, paths));
        }
        let mut statuses = BTreeMap::new();
        for (task, undone) in undone.into_iter().filter(|(_, paths)| !paths.is_empty()) {
            let files = self.stat(task)?.files;
            let count = files.iter().filter(|path| undone.contains(*path)).count();
            if count > 0 {
                statuses.insert(task, if count == files.len() { "; fully undone" } else { "; partially undone" });
            }
        }
        Ok(statuses)
    }

    pub fn undo(&mut self, task: TaskId, path: Option<&Path>, confirmation: &str) -> Result<()> {
        let tracker = self.task_tracker_mut(task);
        tracker.undo_local(task, path, confirmation)
    }

    fn undo_local(&mut self, task: TaskId, path: Option<&Path>, confirmation: &str) -> Result<()> {
        ensure!(confirmation == "undo", "type undo to confirm");
        self.check_head()?;
        let entry = self.tasks.get(&task).context("task has no changes")?;
        let (before, after) = refs(entry)?;
        match self.mode {
            Changes::Snapshots => {
                let (before, after) = (before.to_owned(), after.to_owned());
                let changes = self.stat(task)?.files;
                let absolute = path.map(|p| self.absolute(p)).transpose()?;
                let files: Vec<_> = changes.into_iter().filter(|p| absolute.as_ref().is_none_or(|one| one == p)).collect();
                ensure!(!files.is_empty(), "no matching snapshot changes");
                let (current, current_omitted) = self.capture()?;
                let task_omitted = self.omitted.get(&task).cloned().unwrap_or_default();
                // Check every file before touching any of them.
                let mut restore = Vec::new();
                for file in &files {
                    safe_location(file)?;
                    ensure!(!self.untracked_edits.get(&task).is_some_and(|paths| paths.contains(file)),
                        "no preimage for untracked edit: {}", file.display());
                    ensure!(!task_omitted.contains(file) && !current_omitted.contains(file),
                        "file is not covered by the task snapshot (size limit or not a regular file): {}", file.display());
                    let spec = file.strip_prefix("/")?;
                    let expected = self.snapshot_entry(&after, spec)?;
                    let actual = self.snapshot_entry(&current, spec)?;
                    ensure!(expected == actual, "file changed after task: {}", file.display());
                    self.verify_postimage(file, expected.as_ref())?;
                    let original = self.snapshot_entry(&before, spec)?;
                    let blob = original.map(|(mode, hash)| {
                        self.git(&["cat-file", "blob", &hash], &[], None).map(|data| (mode, data))
                    }).transpose()?;
                    restore.push((file.clone(), blob, expected));
                }
                // Undo is a task of its own: its before tree holds the state it replaces.
                let id = self.tasks.keys().next().copied().unwrap_or(0).min(0) - 1;
                self.tasks.insert(id, TaskChanges {
                    title: format!("Undo task {task}"), before: Some(current), accepted: true, ..TaskChanges::default()
                });
                self.omitted.insert(id, current_omitted);
                let applied = apply_restore(&restore, |file, expected| self.verify_postimage(file, expected));
                match self.capture() {
                    Ok((restored, restored_omitted)) => {
                        self.tasks.get_mut(&id).unwrap().after = Some(restored);
                        self.omitted.entry(id).or_default().extend(restored_omitted);
                    }
                    Err(err) => {
                        self.tasks.remove(&id);
                        self.omitted.remove(&id);
                        return Err(applied.err().unwrap_or(err));
                    }
                }
                applied?;
                self.tasks.get_mut(&id).unwrap().undo = Some(SnapshotUndo { task, paths: files.into_iter().collect() });
            }
            Changes::Git => {
                ensure!(path.is_none() && entry.accepted && before != after, "git undo requires a committed task");
                self.clean()?;
                if let Err(err) = self.git(&["revert", "--no-edit", "--no-gpg-sign", after], &[], None) {
                    // A conflicted revert would leave markers and REVERT_HEAD behind and block every later step.
                    let _ = self.git(&["revert", "--abort"], &[], None);
                    return Err(err);
                }
                self.head = Some(self.git_text(&["rev-parse", "HEAD"])?);
            }
            Changes::Off => bail!("change tracking is off"),
        }
        Ok(())
    }

    pub fn finish(&mut self, action: EndAction, confirmation: Option<&str>) -> Result<()> {
        let tracker = if self.mode == Changes::Git { self } else {
            self.earlier.iter_mut().find(|tracker| tracker.mode == Changes::Git).context("no crew branch")?
        };
        tracker.finish_git(action, confirmation)
    }

    fn finish_git(&mut self, action: EndAction, confirmation: Option<&str>) -> Result<()> {
        ensure!(self.mode == Changes::Git, "no crew branch");
        self.check_head()?;
        self.clean()?;
        if action == EndAction::Discard {
            ensure!(confirmation == Some("discard"), "type discard to confirm");
        }
        let base = self.base.as_deref().context("missing base branch")?;
        let branch = self.branch.as_deref().context("missing crew branch")?;
        let expected = self.head.as_deref().context("missing crew commit")?;
        if action == EndAction::Merge {
            self.git(&["merge-base", "--is-ancestor", &format!("refs/heads/{base}"), expected], &[], None)
                .context("cannot fast-forward the base branch to the crew commit")?;
        }
        // Never let a branch switch or merge overwrite an ignored local file.
        self.git(&["switch", "--no-overwrite-ignore", "--", base], &[], None)?;
        self.finish_on_base(action, branch, expected)
    }

    fn finish_on_base(&self, action: EndAction, branch: &str, expected: &str) -> Result<()> {
        match action {
            EndAction::Merge => {
                if let Err(error) = self.git(&["merge", "--ff-only", "--no-autostash", "--no-overwrite-ignore", expected], &[], None) {
                    // A failed fast-forward leaves no merge to abort. Switch without clobbering
                    // local files introduced while the operation was running.
                    return match self.git(&["switch", "--no-overwrite-ignore", "--", branch], &[], None) {
                        Ok(_) => Err(error.context(format!("merge failed; back on {branch}"))),
                        Err(recovery) => Err(anyhow::anyhow!("merge failed: {error:#}; cannot switch back to {branch}: {recovery:#}")),
                    };
                }
            }
            EndAction::Discard => {
                self.delete_branch(branch, expected)?;
            }
            EndAction::Keep => {}
        }
        Ok(())
    }

    pub fn check_head(&self) -> Result<()> {
        if self.mode == Changes::Git {
            let branch = self.git_text(&["symbolic-ref", "--short", "HEAD"])?;
            let head = self.git_text(&["rev-parse", "HEAD"])?;
            ensure!(Some(&branch) == self.branch.as_ref() && Some(&head) == self.head.as_ref(),
                "git HEAD moved outside frag");
        }
        Ok(())
    }

    /// The user committed on the crew branch outside frag: its new tip becomes the crew's HEAD.
    pub fn adopt_head(&mut self) -> Result<()> {
        ensure!(self.mode == Changes::Git, "only git mode tracks HEAD");
        let branch = self.git_text(&["symbolic-ref", "-q", "--short", "HEAD"]).ok();
        let crew = self.branch.clone().context("crew has no branch")?;
        ensure!(branch.as_deref() == Some(crew.as_str()), "HEAD is not on {crew}: switch back or stop the crew");
        // One OID: the commit checked for ancestry is the commit recorded.
        let tip = self.git_text(&["rev-parse", "--verify", "HEAD^{commit}"])?;
        let old = self.head.clone().context("crew has no HEAD")?;
        ensure!(self.git(&["merge-base", "--is-ancestor", &old, &tip], &[], None).is_ok(),
            "{crew} no longer contains the crew's last commit (reset or rebase): \
            adopting it would lose crew work, switch back or stop the crew");
        self.head = Some(tip);
        Ok(())
    }

    /// HEAD is on the crew branch but the crew's last commit is not an ancestor of it any more
    /// (`git reset --hard HEAD~3`, a rebase): adopting it would drop crew commits.
    pub fn head_rewritten(&self) -> bool {
        if self.mode != Changes::Git { return false; }
        let branch = self.git_text(&["symbolic-ref", "-q", "--short", "HEAD"]).ok();
        let (Some(crew), Some(old)) = (self.branch.as_deref(), self.head.as_deref()) else { return false };
        branch.as_deref() == Some(crew) && self.git(&["merge-base", "--is-ancestor", old, "HEAD"], &[], None).is_err()
    }

    /// The user switched to another branch: go back to the crew branch, only when nothing can be lost
    /// (clean working tree) and the crew branch still points where the crew left it.
    pub fn switch_back(&mut self) -> Result<()> {
        ensure!(self.mode == Changes::Git, "only git mode tracks HEAD");
        let crew = self.branch.clone().context("crew has no branch")?;
        let branch = self.git_text(&["symbolic-ref", "-q", "--short", "HEAD"]).ok();
        ensure!(branch.as_deref() != Some(crew.as_str()), "HEAD is on {crew}: adopt it or stop the crew");
        let tip = self.git_text(&["rev-parse", &format!("refs/heads/{crew}")])?;
        ensure!(Some(&tip) == self.head.as_ref(), "{crew} moved too: switch to it and adopt, or stop the crew");
        self.clean()?;
        self.git(&["switch", "--no-overwrite-ignore", &crew], &[], None)?;
        Ok(())
    }

    fn clean(&self) -> Result<()> { self.clean_status().map(|_| ()) }

    fn clean_status(&self) -> Result<Vec<u8>> {
        let status = self.git(GIT_STATUS, &[], None)?;
        ensure!(!dirty_status(&self.repo, &status), "git mode requires a clean working tree");
        Ok(status)
    }

    fn capture(&mut self) -> Result<(String, BTreeSet<PathBuf>)> {
        let _deadline = BoundedGit::enter();
        let cancellation = git_cancelled();
        let _capture = cancellation.as_ref().map(|cancel| cancel.capture.lock().unwrap());
        check_git_cancelled()?;
        let (included, omitted) = self.capture_files(|root| self.git_with_worktree(LIST_FILES, &[], None, Some(root)))?;
        let scratch = self.git_scratch(&std::env::temp_dir())?;
        let index = scratch.path().join("index");
        self.private_git(&index, &["read-tree", "--empty"], None)?;
        let paths = snapshot_paths(included.iter().map(PathBuf::as_path))?;
        if !paths.is_empty() { self.private_git(&index, STAGE_SNAPSHOT, Some(&paths))?; }
        let tree = String::from_utf8(self.private_git(&index, &["write-tree"], None)?)?.trim_end().to_owned();
        self.keep_tree(&tree)?;
        Ok((tree, omitted))
    }

    /// The files a snapshot taken now holds, and those it cannot hold.
    fn capture_files(&self, list: impl Fn(&Path) -> Result<Vec<u8>>) -> Result<(Vec<PathBuf>, BTreeSet<PathBuf>)> {
        let found = if self.edits_only { None } else { self.scan_with(list)? };
        ensure!(self.edits_only || found.is_some(), "tracked file count grew past the snapshot limit");
        let (mut files, mut omitted) = found.unwrap_or_default();
        files.extend(self.explicit.iter().cloned());
        let mut included = Vec::new();
        for file in &files {
            safe_location(file)?;
            if self.coverable(file)? {
                included.push(file.clone());
            } else if fs::symlink_metadata(file).is_ok() {
                omitted.insert(file.clone());
            }
        }
        Ok((included, omitted))
    }

    // A path a snapshot can hold: a regular file within the size limit.
    fn coverable(&self, path: &Path) -> Result<bool> {
        match fs::symlink_metadata(path) {
            Ok(meta) => Ok(meta.is_file() && meta.len() <= self.max_bytes),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err.into()),
        }
    }

    fn scan(&self) -> Result<Option<(BTreeSet<PathBuf>, BTreeSet<PathBuf>)>> {
        self.scan_with(|root| self.git_with_worktree(LIST_FILES, &[], None, Some(root)))
    }

    fn scan_with(&self, list: impl Fn(&Path) -> Result<Vec<u8>>) -> Result<Option<(BTreeSet<PathBuf>, BTreeSet<PathBuf>)>> {
        let mut files = BTreeSet::new();
        let mut omitted = BTreeSet::new();
        for root in &self.roots {
            // With / as the worktree Git lists a nested repository as one directory entry.
            // Enumerate each tracked root in its own worktree with an empty private index.
            let paths = if root.is_dir() {
                let names = list(root)?;
                nul_paths(&names).map(|p| root.join(p)).collect()
            } else {
                vec![root.clone()]
            };
            for path in paths.into_iter().filter(|p| candidate(root, p.strip_prefix(root).unwrap_or(p))) {
                match fs::symlink_metadata(&path) {
                    Ok(meta) if meta.is_file() && meta.len() <= self.max_bytes => {
                        files.insert(path);
                        if files.len() > self.max_files {
                            return Ok(None);
                        }
                    }
                    Ok(_) => { omitted.insert(path); }
                    Err(_) => {}
                }
            }
        }
        Ok(Some((files, omitted)))
    }

    fn stage<'a>(&self, files: impl IntoIterator<Item = &'a Path>) -> Result<()> {
        let input = snapshot_paths(files)?;
        if !input.is_empty() {
            self.git(STAGE_SNAPSHOT, &[], Some(&input))?;
        }
        Ok(())
    }

    fn save_tree(&self) -> Result<String> {
        let tree = self.git_text(&["write-tree"])?;
        self.keep_tree(&tree)?;
        Ok(tree)
    }

    fn keep_tree(&self, tree: &str) -> Result<()> {
        self.git(&["update-ref", &format!("refs/frag/trees/{tree}"), tree], &[], None)?;
        Ok(())
    }

    fn snapshot_entry(&self, tree: &str, path: &Path) -> Result<Option<SnapshotEntry>> {
        let bytes = self.git(&["ls-tree", "-z", tree, "--"], &[path.as_os_str()], None)?;
        if bytes.is_empty() {
            return Ok(None);
        }
        let header = bytes.split(|b| *b == b'\t').next().context("missing tree entry")?;
        let mut fields = std::str::from_utf8(header)?.split_whitespace();
        let mode = fields.next().context("missing tree mode")?;
        ensure!(fields.next() == Some("blob"), "snapshot path is not a regular file");
        let mode = match mode { "100644" => 0o644, "100755" => 0o755, _ => bail!("unsupported snapshot file mode") };
        Ok(Some((mode, fields.next().context("missing blob id")?.into())))
    }

    fn verify_postimage(&self, file: &Path, expected: Option<&SnapshotEntry>) -> Result<()> {
        let live = file_metadata(file)?;
        let matches = match (expected, live) {
            (None, None) => true,
            (Some((mode, hash)), Some(meta)) if meta.len() <= self.max_bytes => {
                let executable = meta.permissions().mode() & 0o100 != 0;
                let data = self.git(&["cat-file", "blob", hash], &[], None)?;
                let mut live = Vec::new();
                let input = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(file)?;
                ensure!(input.metadata()?.is_file(), "not a regular file: {}", file.display());
                input.take(data.len() as u64 + 1).read_to_end(&mut live)?;
                executable == (*mode == 0o755) && live == data
            }
            _ => false,
        };
        ensure!(matches, "file changed after task: {}", file.display());
        Ok(())
    }

    /// Snapshot trees are rooted at `/`, so git names files `a/dev/shm/...`. Show them relative to
    /// the tracked root; a file outside every root keeps its absolute path and is marked.
    fn relative_headers(&self, text: &str) -> String {
        let name = |absolute: &str| -> Option<(String, bool)> {
            let path = Path::new(absolute);
            std::iter::once(&self.cwd).chain(&self.roots).find_map(|root| path.strip_prefix(root).ok())
                .map(|relative| (relative.display().to_string(), true)).or(Some((absolute.to_owned(), false)))
        };
        let mut out = String::with_capacity(text.len());
        let mut hunk = false;
        for line in text.split_inclusive('\n') {
            let body = line.trim_end_matches('\n');
            if body.starts_with("@@") { hunk = true; }
            if body.starts_with("diff --git ") { hunk = false; }
            let rewritten = if hunk { None } else if let Some(rest) = body.strip_prefix("diff --git a/") {
                rest.split_once(" b/").filter(|(old, new)| old == new && !old.contains('"')).and_then(|(path, _)| {
                    let (shown, inside) = name(&format!("/{path}"))?;
                    Some(if inside { format!("diff --git a/{shown} b/{shown}") }
                        else { format!("diff --git {shown} [outside tracked root]") })
                })
            } else {
                ["--- a/", "+++ b/"].into_iter().find_map(|prefix| body.strip_prefix(prefix).filter(|path| !path.contains('"')).and_then(|path| {
                    let (shown, inside) = name(&format!("/{path}"))?;
                    Some(if inside { format!("{prefix}{shown}") } else { format!("{}{shown} [outside tracked root]", &prefix[..4]) })
                }))
            };
            match rewritten {
                Some(line) => { out.push_str(&line); out.push('\n'); }
                None => out.push_str(line),
            }
        }
        out
    }

    fn absolute(&self, path: &Path) -> Result<PathBuf> {
        let absolute = self.cwd.join(path);
        ensure!(absolute.components().all(|c| matches!(c, Component::RootDir | Component::Normal(_))),
            "invalid change path");
        Ok(absolute)
    }

    fn pathspec(&self, path: &Path) -> Result<PathBuf> {
        let absolute = self.absolute(path)?;
        let root = if self.mode == Changes::Snapshots { Path::new("/") } else { &self.repo };
        Ok(absolute.strip_prefix(root)?.to_path_buf())
    }

    fn git_text(&self, args: &[&str]) -> Result<String> {
        Ok(String::from_utf8(self.git(args, &[], None)?)?.trim_end_matches('\n').to_owned())
    }

    fn git(&self, args: &[&str], paths: &[&OsStr], input: Option<&[u8]>) -> Result<Vec<u8>> {
        self.git_with_worktree(args, paths, input, None)
    }

    fn git_with_worktree(&self, args: &[&str], paths: &[&OsStr], input: Option<&[u8]>,
                         worktree: Option<&Path>) -> Result<Vec<u8>> {
        run_git(self.command(worktree, args.first() == Some(&"init")), args, paths, input)
    }

    pub(crate) fn read_git(&self, args: &[&str], paths: &[&OsStr], deadline: Instant,
                           cancelled: Option<&AtomicBool>) -> Result<Vec<u8>> {
        let active = git_cancelled();
        let _child = active.as_ref().map(|cancel| cancel.child.lock().unwrap());
        let mut cmd = self.command(None, false);
        read_only_git(&mut cmd);
        let output = crate::query_child::QueryChild::output_cancellable(cmd.args(args).args(paths), &[], deadline, cancelled)
            .with_context(|| format!("git {} read failed", args[0]))?;
        check_git(&output, args[0])?;
        Ok(output.stdout)
    }

    /// `git` for the crew's repository, up to its subcommand.
    fn command(&self, worktree: Option<&Path>, init: bool) -> Command {
        let mut cmd = Command::new("git");
        clear_git_env(&mut cmd);
        cmd.env("GIT_OPTIONAL_LOCKS", "0").env("GIT_TERMINAL_PROMPT", "0");
        cmd.args(["--literal-pathspecs", "-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false",
            "-c", "core.attributesFile=/dev/null", "-c", "core.excludesFile=/dev/null", "-c", "core.quotePath=false",
            "-c", "gc.auto=0", "-c", "maintenance.auto=false", "-c", "core.logAllRefUpdates=false"]);
        if self.mode == Changes::Snapshots {
            cmd.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_ATTR_NOSYSTEM", "1").current_dir("/").arg("--git-dir").arg(&self.repo);
            if let Some(root) = worktree {
                cmd.current_dir(root).arg("--work-tree").arg(root)
                    .env("GIT_INDEX_FILE", self.repo.join("scan-index"));
            } else if !init {
                cmd.arg("--work-tree=/");
            }
        } else {
            cmd.current_dir(&self.cwd);
        }
        cmd
    }
}

fn read_only_git(cmd: &mut Command) {
    // Older Git versions can ignore GIT_NO_LAZY_FETCH. Block transport there as well.
    cmd.env("GIT_OPTIONAL_LOCKS", "0").env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "").env("GIT_TERMINAL_PROMPT", "0");
}

// Reserve the real Git index while building and committing a private copy.
struct IndexLock {
    path: Option<PathBuf>,
    file: fs::File,
}

impl IndexLock {
    fn new(index: &Path) -> Result<Self> {
        let mut path = index.as_os_str().to_os_string();
        path.push(".lock");
        let path = PathBuf::from(path);
        let file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?;
        Ok(Self { path: Some(path), file })
    }

    fn publish(&mut self, index: &Path) -> Result<()> {
        fs::rename(self.path.as_ref().unwrap(), index)?;
        self.path = None;
        Ok(())
    }
}

impl Drop for IndexLock {
    fn drop(&mut self) {
        if let Some(path) = &self.path { let _ = fs::remove_file(path); }
    }
}

fn run_git(mut cmd: Command, args: &[&str], paths: &[&OsStr], input: Option<&[u8]>) -> Result<Vec<u8>> {
    let command = args.first().copied().unwrap_or("git");
    // Capture and start stage through private indexes. Leave worktree-changing commands such
    // as revert and merge to Git's own cleanup instead of killing them while they own locks.
    let output = if GIT_BOUNDED.get() || GIT_CLEANUP.get().is_some() {
        git_output(&mut cmd, args, paths, input)?
    } else {
        cmd.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() });
        let mut child = cmd.args(args).args(paths).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        let written = input.map(|bytes| child.stdin.take().unwrap().write_all(bytes)).transpose();
        let output = child.wait_with_output()?;
        check_git(&output, command)?;
        written?;
        return Ok(output.stdout);
    };
    check_git(&output, command)?;
    Ok(output.stdout)
}

pub(super) fn git_output(cmd: &mut Command, args: &[&str], paths: &[&OsStr], input: Option<&[u8]>) -> Result<Output> {
    let cleanup = GIT_CLEANUP.get();
    let cancellation = git_cancelled();
    let _child = cancellation.as_ref().map(|cancel| cancel.child.lock().unwrap());
    let cancelled = cleanup.is_none().then(|| cancellation.as_ref().map_or(&super::engine::INTERRUPT, |cancel| &cancel.flag));
    crate::query_child::QueryChild::output_with_limit(cmd.args(args).args(paths), input.unwrap_or_default(),
        cleanup.unwrap_or_else(|| Instant::now() + GIT_TIMEOUT), cancelled, None)
        .with_context(|| format!("git {} failed", args.first().copied().unwrap_or("git")))
}

fn check_git(output: &Output, command: &str) -> Result<()> {
    ensure!(output.status.success(), "git {command}: {}", String::from_utf8_lossy(&output.stderr).trim());
    Ok(())
}

fn refs(entry: &TaskChanges) -> Result<(&str, &str)> {
    Ok((entry.before.as_deref().context("no before ref")?, entry.after.as_deref().context("no after ref")?))
}

fn nul_paths(bytes: &[u8]) -> impl Iterator<Item = &Path> {
    use std::os::unix::ffi::OsStrExt;
    bytes.split(|b| *b == 0).filter(|s| !s.is_empty()).map(|s| Path::new(OsStr::from_bytes(s)))
}

/// Whether snapshots of `root` would track only edited files: more than `max_files` files of at
/// most `max_bytes` after the tracker's excludes. Lists the folder the way `scan` does, in a
/// throwaway Git dir under the temp dir, and stops reading at the limit.
pub fn too_many_files(root: &Path, max_files: usize, max_bytes: u64) -> Result<bool> {
    use std::io::{BufRead, BufReader};
    use std::os::unix::ffi::OsStrExt;
    let root = root.canonicalize()?;
    let mut forbidden = vec![root.clone()];
    for flag in ["--show-toplevel", "--git-dir", "--git-common-dir"] {
        let mut cmd = Command::new("git");
        clear_git_env(&mut cmd);
        let output = git_output(cmd.current_dir(&root), &["rev-parse", "--path-format=absolute", flag], &[], None)?;
        if output.status.success() {
            let path = OsStr::from_bytes(output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout));
            forbidden.push(Path::new(path).canonicalize()?);
        }
    }
    let scratch = live_diff::scratch_outside(&std::env::temp_dir(), "frag-scan-", &forbidden)?;
    let dir = scratch.path();
    (|| {
        let git = |args: &[&str]| {
            let mut cmd = Command::new("git");
            for (key, _) in std::env::vars_os().filter(|(key, _)| key.as_encoded_bytes().starts_with(b"GIT_")) {
                cmd.env_remove(key);
            }
            cmd.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_INDEX_FILE", dir.join("index")).current_dir(&root)
                .args(["-c", "core.fsmonitor=false", "-c", "core.excludesFile=/dev/null", "--git-dir"]).arg(dir.join("git"))
                .args(args).stdin(Stdio::null()).stderr(Stdio::null());
            cmd
        };
        ensure!(git(&["init", "--bare", "--quiet", "--template="]).stdout(Stdio::null()).status()?.success(), "git init failed");
        fs::create_dir_all(dir.join("git/info"))?;
        fs::write(dir.join("git/info/exclude"), EXCLUDES)?;
        let mut child = git(&["--work-tree", "."]).args(["ls-files", "--others", "--exclude-standard", "-z"])
            .stdout(Stdio::piped()).spawn()?;
        let mut count = 0;
        let mut big = false;
        for name in BufReader::new(child.stdout.take().context("no git output")?).split(0) {
            let path = root.join(OsStr::from_bytes(&name?));
            if candidate(&root, path.strip_prefix(&root)?) && fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file() && meta.len() <= max_bytes) {
                count += 1;
                if count > max_files { big = true; break; }
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        Ok(big)
    })()
}

fn snapshot_paths<'a>(files: impl IntoIterator<Item = &'a Path>) -> Result<Vec<u8>> {
    let mut input = Vec::new();
    for file in files {
        input.extend_from_slice(file.strip_prefix("/")?.as_os_str().as_encoded_bytes());
        input.push(0);
    }
    Ok(input)
}

fn untracked_status(status: &[u8]) -> impl Iterator<Item = &Path> {
    nul_paths(status).filter_map(|line| line.as_os_str().as_bytes().strip_prefix(b"?? ")
        .map(|path| Path::new(OsStr::from_bytes(path))))
}

pub(crate) fn dirty_status(root: &Path, status: &[u8]) -> bool {
    dirty_status_except(root, status, &[])
}

fn dirty_status_except(root: &Path, status: &[u8], staged: &[PathBuf]) -> bool {
    nul_paths(status).any(|line| {
        let bytes = line.as_os_str().as_bytes();
        let Some(path) = bytes.get(3..) else { return true };
        let path = Path::new(OsStr::from_bytes(path));
        if bytes.starts_with(b"?? ") { candidate(root, path) } else { !staged.iter().any(|entry| entry == path) }
    })
}

fn git_candidates<'a>(root: &'a Path, names: &'a [u8]) -> impl Iterator<Item = &'a Path> {
    nul_paths(names).filter(|path| candidate(root, path))
}

fn stage_git(paths: &[&Path], mut git: impl FnMut(&[&str], Option<&[u8]>) -> Result<()>) -> Result<()> {
    git(&["add", "-u"], None)?;
    if !paths.is_empty() {
        let input = path_input(paths.iter().copied());
        git(&["add", "--pathspec-from-file=-", "--pathspec-file-nul"], Some(&input))?;
    }
    Ok(())
}

fn path_input<'a>(paths: impl IntoIterator<Item = &'a Path>) -> Vec<u8> {
    let mut input = Vec::new();
    for path in paths {
        input.extend_from_slice(path.as_os_str().as_encoded_bytes());
        input.push(0);
    }
    input
}

fn protected_name(path: &Path) -> bool {
    path.components().any(|c| matches!(c.as_os_str().to_str(), Some(".git" | ".ssh" | ".claude" | ".codex"
        | ".agents" | ".gemini" | ".aws" | ".gnupg" | ".env" | ".claude.json")))
        || path.ancestors().any(|p| [".config/frag", ".local/share/frag", ".local/state/frag"].iter().any(|suffix| p.ends_with(suffix)))
}

fn protected_location(path: &Path) -> bool {
    crate::config::Paths::from_env().is_ok_and(|paths| {
        [".ssh", ".claude", ".codex", ".gemini", ".agents", ".aws", ".gnupg", ".claude.json"]
            .iter().any(|name| path.starts_with(paths.home.join(name)))
            || [&paths.config_dir, &paths.data_dir, &paths.state_dir].iter().any(|dir| path.starts_with(dir))
    })
}

fn artifact_name(path: &Path) -> bool {
    path.components().any(|c| matches!(c.as_os_str().to_str(), Some("target" | "node_modules" | ".venv")))
}

fn candidate(root: &Path, path: &Path) -> bool {
    !protected_name(path) && !artifact_name(path) && !protected_location(&root.join(path))
}

pub fn safe_path(path: &Path) -> Result<()> {
    ensure!(!protected_name(path) && !artifact_name(path), "protected path {}", path.display());
    safe_location(path)
}

fn safe_location(path: &Path) -> Result<()> {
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

// Prepare every replacement before displacing and checking the live files.
type SnapshotEntry = (u32, String);
type Restore = (PathBuf, Option<(u32, Vec<u8>)>, Option<SnapshotEntry>);

fn apply_restore(restore: &[Restore], verify: impl Fn(&Path, Option<&SnapshotEntry>) -> Result<()>) -> Result<()> {
    let mut staged = Vec::new();
    let prepared = (|| -> Result<()> {
        for (file, blob, _) in restore {
            if let Some((mode, data)) = blob {
                let parent = file.parent().context("file has no parent")?;
                if !parent.exists() {
                    safe_location(parent)?;
                    fs::DirBuilder::new().recursive(true).mode(0o700).create(parent)?;
                }
                let tmp = parent.join(format!(".frag-undo-{}", uuid::Uuid::new_v4()));
                staged.push(tmp.clone());
                write_safe_file(&tmp, data, Some(*mode))?;
                if let Some(meta) = file_metadata(file)? {
                    fs::set_permissions(&tmp, fs::Permissions::from_mode(restore_exec(meta.permissions().mode() & 0o777, *mode)))?;
                }
            }
        }
        Ok(())
    })();
    if let Err(err) = prepared {
        for tmp in &staged {
            let _ = fs::remove_file(tmp);
        }
        return Err(err);
    }
    let mut staged = staged.into_iter();
    let mut done = Vec::new();
    for (file, blob, expected) in restore {
        let replacement = blob.as_ref().map(|_| staged.next().expect("prepared undo file"));
        let step = (|| -> Result<()> {
            safe_location(file)?;
            verify(file, expected.as_ref())?;
            let install = || replacement.as_ref().map(|tmp| fs::hard_link(tmp, file)).transpose();
            if expected.is_none() {
                install()?;
                return Ok(());
            }
            let dir = tempfile::Builder::new().prefix(".frag-displaced-")
                .tempdir_in(file.parent().context("file has no parent")?)?;
            let displaced = dir.path().join("original");
            fs::rename(file, &displaced)?;
            let result = verify(&displaced, expected.as_ref()).and_then(|()| install().map(drop).map_err(Into::into));
            if let Err(err) = result {
                if let Err(recovery) = rename_exclusive(&displaced, file) {
                    let _ = dir.keep();
                    return Err(err.context(format!("cannot put displaced file back ({recovery}); saved at {}", displaced.display())));
                }
                return Err(err);
            }
            Ok(())
        })();
        if let Some(tmp) = replacement { let _ = fs::remove_file(tmp); }
        if let Err(err) = step {
            for tmp in staged {
                let _ = fs::remove_file(tmp);
            }
            let done: Vec<_> = done.iter().map(|p: &&PathBuf| p.display().to_string()).collect();
            return Err(err.context(format!("undo stopped at {}; restored: {}", file.display(),
                if done.is_empty() { "none".into() } else { done.join(", ") })));
        }
        done.push(file);
    }
    Ok(())
}

pub(crate) fn rename_exclusive(from: &Path, to: &Path) -> std::io::Result<()> {
    let c_path = |path: &Path| std::ffi::CString::new(path.as_os_str().as_bytes());
    let (from, to) = (c_path(from)?, c_path(to)?);
    // Both names are in the same directory tree. Never replace a new entry at the original name.
    #[cfg(target_os = "linux")]
    let result = unsafe { libc::renameat2(libc::AT_FDCWD, from.as_ptr(), libc::AT_FDCWD, to.as_ptr(), libc::RENAME_NOREPLACE) };
    #[cfg(target_os = "macos")]
    let result = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    if result == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

/// Drops every inherited `GIT_*` variable (`GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE`, ...): a git
/// command frag runs must see the crew folder, not the caller's repository or index.
pub fn clear_git_env(cmd: &mut Command) {
    for key in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] { cmd.env_remove(key); }
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"GIT_") {
            cmd.env_remove(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_track_ignored_and_outside_edits_selectively_and_undo_safely() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let cwd = root.join("work");
        fs::create_dir(&cwd)?;
        fs::write(cwd.join(".gitignore"), "ignored\n")?;
        fs::write(cwd.join("ignored"), "hidden")?;
        fs::write(cwd.join("main"), "old\n")?;
        fs::write(cwd.join("unchanged"), "keep")?;
        let outside = root.join("extra");
        fs::write(&outside, "outside old\n")?;
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o600))?;

        let mut t = Tracker::new(Changes::Snapshots, &cwd, &root.join("data"), "test", &[], (50, 5))?;
        t.begin_task(1, "Change files")?;
        t.before_edit(1, &outside)?;
        fs::write(&outside, "outside new\n")?;
        fs::write(cwd.join("main"), "new\n")?;
        fs::write(cwd.join("ignored"), "ignored update\n")?;
        fs::write(cwd.join("added"), "added\n")?;
        assert_eq!(t.end_task(1, true)?.files, [outside.clone(), cwd.join("added"), cwd.join("main")]);
        assert!(t.diff(1, Some(&outside))?.contains("-outside old"));
        assert!(!t.diff(1, None)?.contains("ignored update"));
        assert!(t.undo(1, None, "").is_err());
        t.undo(1, Some(&outside), "undo")?;
        assert_eq!(fs::read_to_string(&outside)?, "outside old\n");
        assert_eq!(fs::metadata(&outside)?.permissions().mode() & 0o777, 0o600);
        t.undo(-1, None, "undo")?;
        assert_eq!(fs::read_to_string(&outside)?, "outside new\n");
        t.undo(1, None, "undo")?;
        assert!(!cwd.join("added").exists());
        assert_eq!(fs::read_to_string(cwd.join("main"))?, "old\n");
        assert_eq!(fs::read_to_string(cwd.join("unchanged"))?, "keep");
        Ok(())
    }

    #[test]
    fn diff_since_returns_only_changes_after_previous_check_ref() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let cwd = root.join("work");
        fs::create_dir(&cwd)?;
        let mut tracker = Tracker::new(Changes::Snapshots, &cwd, &root.join("data"), "test", &[], (50, 5))?;
        tracker.begin_task(1, "Fix validation")?;
        fs::write(cwd.join("earlier"), "already checked\n")?;
        fs::write(cwd.join("main"), "broken\n")?;
        tracker.end_task(1, false)?;
        let since = tracker.tasks[&1].after.clone().unwrap();
        fs::write(cwd.join("main"), "fixed\n")?;
        tracker.end_task(1, false)?;
        assert!(tracker.diff(1, None)?.contains("+already checked"));
        let diff = tracker.diff_since(1, &since)?;
        assert!(diff.contains("diff --git a/main b/main") && diff.contains("-broken\n+fixed"), "{diff}");
        assert!(!diff.contains("earlier") && !diff.contains("already checked"), "{diff}");
        Ok(())
    }

    #[test]
    fn snapshot_diff_headers_are_relative_and_mark_files_outside_the_root() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let cwd = root.join("work");
        fs::create_dir(&cwd)?;
        fs::write(cwd.join("main"), "old\n")?;
        let outside = root.join("extra");
        fs::write(&outside, "outside old\n")?;
        let mut t = Tracker::new(Changes::Snapshots, &cwd, &root.join("data"), "test", &[], (50, 5))?;
        t.begin_task(1, "Change files")?;
        t.before_edit(1, &outside)?;
        fs::write(&outside, "outside new\n")?;
        fs::write(cwd.join("main"), "-- a/x\n")?;
        t.end_task(1, true)?;
        let inside = t.diff(1, Some(&cwd.join("main")))?;
        assert!(inside.contains("diff --git a/main b/main") && inside.contains("--- a/main") && inside.contains("+++ b/main"), "{inside}");
        assert!(!inside.contains(root.to_str().unwrap().trim_start_matches('/')), "{inside}");
        let far = t.diff(1, Some(&outside))?;
        let shown = outside.display().to_string();
        assert!(far.contains(&format!("+++ {shown} [outside tracked root]")), "{far}");
        Ok(())
    }

    #[test]
    fn snapshots_cover_shell_edits_in_a_git_worktree() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let cwd = root.join("repo");
        fs::create_dir(&cwd)?;
        let readme = cwd.join("README.md");
        let extra = root.join("outside.txt");
        fs::write(&readme, "# Fixture\n")?;
        fs::write(&extra, "outside before\n")?;
        let init = Command::new("git").current_dir(&cwd).args(["init", "--template=", "-q"]).output()?;
        check_git(&init, "init")?;
        let mut tracker = Tracker::new(Changes::Snapshots, &cwd, &root.join("data"), "test", std::slice::from_ref(&extra), (50, 5))?;
        tracker.begin_task(1, "Edit fixture")?;
        fs::write(&readme, "# Fixture\nCrew verified.\n")?;
        fs::write(&extra, "outside after\n")?;
        assert_eq!(tracker.end_task(1, true)?.files, [extra.clone(), readme.clone()]);
        tracker.undo(1, None, "undo")?;
        assert_eq!(fs::read_to_string(readme)?, "# Fixture\n");
        assert_eq!(fs::read_to_string(extra)?, "outside before\n");
        Ok(())
    }

    #[test]
    fn undo_refuses_files_the_snapshot_could_not_hold() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let cwd = root.join("work");
        fs::create_dir(&cwd)?;
        let big = vec![b'x'; 1024 * 1024 + 1];
        fs::write(cwd.join("big"), &big)?;
        fs::write(cwd.join("grows"), "small\n")?;
        let mut t = Tracker::new(Changes::Snapshots, &cwd, &root.join("data"), "big", &[], (50, 1))?;
        t.begin_task(1, "Shrink and grow")?;
        fs::write(cwd.join("big"), "now small\n")?;
        fs::write(cwd.join("grows"), &big)?;
        let files = t.end_task(1, true)?.files;
        assert!(files.contains(&cwd.join("big")) && files.contains(&cwd.join("grows")));
        for path in ["big", "grows"] {
            assert!(t.undo(1, Some(Path::new(path)), "undo").is_err());
        }
        assert!(t.undo(1, None, "undo").is_err());
        assert_eq!(fs::read(cwd.join("big"))?, b"now small\n");
        assert_eq!(fs::read(cwd.join("grows"))?, big);
        Ok(())
    }

    #[test]
    fn undo_restores_outside_file_bytes_and_mode_and_removes_only_created_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let cwd = root.join("work");
        fs::create_dir(&cwd)?;
        fs::write(cwd.join("keep"), "keep\n")?;
        let outside = root.join("tool.sh");
        fs::write(&outside, b"#!/bin/sh\necho old\n\x00\xff")?;
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o750))?;
        let mut t = Tracker::new(Changes::Snapshots, &cwd, &root.join("data"), "modes", &[], (50, 5))?;
        t.begin_task(1, "Edit outside")?;
        t.before_edit(1, &outside)?;
        fs::write(&outside, "echo new\n")?;
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o640))?;
        fs::write(cwd.join("created"), "created\n")?;
        t.end_task(1, true)?;
        t.undo(1, Some(Path::new("created")), "undo")?;
        assert!(!cwd.join("created").exists());
        assert_eq!(fs::read_to_string(cwd.join("keep"))?, "keep\n");
        assert_eq!(fs::read_to_string(&outside)?, "echo new\n");
        t.undo(1, Some(&outside), "undo")?;
        assert_eq!(fs::read(&outside)?, b"#!/bin/sh\necho old\n\x00\xff");
        assert_eq!(fs::metadata(&outside)?.permissions().mode() & 0o777, 0o750);
        // Each undo is a task that can be undone in turn.
        t.undo(-2, None, "undo")?;
        assert_eq!(fs::read_to_string(&outside)?, "echo new\n");
        t.undo(-1, None, "undo")?;
        assert_eq!(fs::read_to_string(cwd.join("created"))?, "created\n");
        Ok(())
    }

    #[test]
    fn undo_refuses_a_recreated_ignored_file_before_restoring_any_file() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cwd = temp.path().join("repo");
        fs::create_dir(&cwd)?;
        fs::write(cwd.join("a"), "before")?;
        let deleted = cwd.join("removed");
        fs::write(&deleted, "old")?;
        let mut tracker = Tracker::new(Changes::Snapshots, &cwd, &temp.path().join("data"), "ignored", &[], (50, 5))?;
        tracker.begin_task(1, "Delete or change files")?;
        fs::write(cwd.join("a"), "after")?;
        fs::remove_file(&deleted)?;
        tracker.end_task(1, true)?;
        fs::write(&deleted, "user data")?;
        fs::write(cwd.join(".gitignore"), "removed\n")?;
        let error = tracker.undo(1, None, "undo").unwrap_err().to_string();
        assert!(error.contains("file changed after task") && error.contains("removed"), "{error}");
        assert_eq!(fs::read(&deleted)?, b"user data");
        assert_eq!(fs::read(cwd.join("a"))?, b"after");
        Ok(())
    }

    #[test]
    fn private_git_capture_excludes_staged_protected_additions_but_keeps_baseline_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cwd = temp.path();
        repo(cwd)?;
        let mut tracker = Tracker::new(Changes::Git, cwd, cwd, "stage", &[], (50, 5))?;
        fs::write(cwd.join(".claude.json"), "tracked baseline\n")?;
        tracker.git(&["add", "--", ".claude.json"], &[], None)?;
        tracker.git(&["commit", "-m", "Track existing file"], &[], None)?;
        tracker.adopt_head()?;
        tracker.begin_task(1, "Capture only reviewed files")?;
        fs::write(cwd.join(".env"), "staged secret\n")?;
        fs::create_dir(cwd.join("nested"))?;
        fs::write(cwd.join("nested/.env"), "intent to add secret\n")?;
        fs::write(cwd.join(".claude.json"), "tracked update\n")?;
        fs::write(cwd.join("source"), "ordinary file\n")?;
        fs::write(cwd.join(".git/info/exclude"), ".env\n")?;
        tracker.git(&["add", "-f", "--", ".env"], &[], None)?;
        tracker.git(&["add", "-f", "-N", "--", "nested/.env"], &[], None)?;
        tracker.git(&["update-index", "--split-index"], &[], None)?;
        let index = fs::read(cwd.join(".git/index"))?;
        tracker.end_task(1, false)?;
        assert_eq!(fs::read(cwd.join(".git/index"))?, index);
        assert!(!tracker.diff(1, None)?.contains("staged secret"));
        assert_eq!(tracker.tasks[&1].protected, [PathBuf::from(".env"), PathBuf::from("nested/.env")].into());
        let captured = tracker.end_task(1, true)?;
        assert_eq!(captured.files, [cwd.canonicalize()?.join(".claude.json"), cwd.canonicalize()?.join("source")]);
        assert_eq!(tracker.git_text(&["show", "HEAD:.claude.json"])?, "tracked update");
        assert!(tracker.git_text(&["show", "HEAD:.env"]).is_err());
        assert_eq!(tracker.git_text(&["show", ":.env"])?, "staged secret");
        assert_eq!(tracker.git_text(&["diff", "--cached", "--ita-invisible-in-index", "--name-only"])?, ".env");
        assert_eq!(tracker.git_text(&["diff", "--cached", "--ita-visible-in-index", "--name-only"])?, ".env\nnested/.env");
        assert_eq!(fs::read(cwd.join(".env"))?, b"staged secret\n");
        assert_eq!(fs::read(cwd.join("nested/.env"))?, b"intent to add secret\n");
        tracker.begin_task(2, "Clean index")?;
        Ok(())
    }

    #[test]
    fn capture_keeps_a_protected_blob_when_the_index_has_the_only_copy() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cwd = temp.path();
        repo(cwd)?;
        let mut tracker = Tracker::new(Changes::Git, cwd, cwd, "only-copy", &[], (50, 5))?;
        tracker.begin_task(1, "Exclude protected addition")?;
        fs::write(cwd.join(".env"), b"index only\n")?;
        tracker.git(&["add", "--", ".env"], &[], None)?;
        fs::remove_file(cwd.join(".env"))?;
        let original = fs::read(tracker.index_path()?)?;
        let head = tracker.head.clone();
        let cancelled = AtomicBool::new(false);
        let deadline = Instant::now() + DIFF_TIMEOUT;
        assert!(live_diff::LiveScan::new(&tracker, cwd, &cancelled, deadline)?.run(&tracker, 1, deadline)?.is_empty());
        assert!(tracker.end_task(1, true)?.files.is_empty());
        assert_eq!(tracker.head, head);
        assert_eq!(fs::read(tracker.index_path()?)?, original);
        assert_eq!(tracker.git_text(&["show", ":.env"])?, "index only");
        assert!(tracker.diff(1, None)?.is_empty());
        tracker.begin_task(2, "Commit a regular file")?;
        fs::write(cwd.join("source"), b"source\n")?;
        tracker.end_task(2, true)?;
        assert_eq!(tracker.git_text(&["show", ":.env"])?, "index only");
        assert!(tracker.git_text(&["show", "HEAD:.env"]).is_err());
        Ok(())
    }

    #[test]
    fn capture_uses_no_scratch_files_inside_an_unignored_tmpdir() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cwd = temp.path();
        repo(cwd)?;
        let mut tracker = Tracker::new(Changes::Git, cwd, cwd, "tmpdir", &[], (50, 5))?;
        let preferred = cwd.join("tmp");
        fs::create_dir(&preferred)?;
        tracker.begin_task(1, "Add source")?;
        fs::write(cwd.join("source"), b"reviewed\n")?;
        tracker.end_task_in(1, true, &preferred, DIFF_TIMEOUT)?;
        assert_eq!(tracker.git_text(&["ls-tree", "-r", "--name-only", "HEAD"])?, "source");
        assert_eq!(tracker.git_text(&["status", "--short"])?, "");
        assert_eq!(preferred.read_dir()?.count(), 0);
        Ok(())
    }

    #[test]
    fn acceptance_commits_the_reviewed_tree_and_next_task_excludes_late_edits() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cwd = temp.path().canonicalize()?;
        repo(&cwd)?;
        let mut tracker = Tracker::new(Changes::Git, &cwd, &cwd, "reviewed", &[], (50, 5))?;
        tracker.begin_task(1, "Review original change")?;
        for path in ["reviewed", "late-staged"] { fs::write(cwd.join(path), "reviewed\n")?; }
        tracker.end_task(1, false)?;
        let tree = tracker.tasks[&1].after.clone().unwrap();
        fs::write(cwd.join("reviewed"), "late save\n")?;
        fs::write(cwd.join("late-staged"), "late staged\n")?;
        tracker.git(&["add", "--", "late-staged"], &[], None)?;
        fs::write(cwd.join("late-staged"), "later unstaged\n")?;
        fs::write(cwd.join("unrelated"), "user addition\n")?;
        tracker.end_task(1, true)?;
        assert_eq!(tracker.git_text(&["rev-parse", "HEAD^{tree}"])?, tree);
        assert_eq!(tracker.git_text(&["show", "HEAD:reviewed"])?, "reviewed");
        assert_eq!(tracker.git_text(&["show", ":reviewed"])?, "reviewed");
        assert_eq!(tracker.git_text(&["show", ":late-staged"])?, "late staged");
        assert_eq!(fs::read_to_string(cwd.join("late-staged"))?, "later unstaged\n");
        assert_eq!(fs::read_to_string(cwd.join("reviewed"))?, "late save\n");
        assert_eq!(tracker.tasks[&1].post_review, ["reviewed", "late-staged", "unrelated"].map(PathBuf::from).into());
        tracker.begin_task(2, "Add another file")?;
        fs::write(cwd.join("next"), "next task\n")?;
        let cancelled = AtomicBool::new(false);
        let deadline = Instant::now() + DIFF_TIMEOUT;
        let live = live_diff::LiveScan::new(&tracker, temp.path(), &cancelled, deadline)?.run(&tracker, 2, deadline)?;
        assert_eq!(live.into_iter().map(|file| file.path).collect::<Vec<_>>(), [cwd.join("next")]);
        assert_eq!(tracker.end_task(2, false)?.files, [cwd.join("next")]);
        tracker.end_task(2, true)?;
        assert_eq!(tracker.git_text(&["diff", "HEAD^", "HEAD", "--name-only"])?, "next");
        assert_eq!(tracker.git_text(&["show", ":late-staged"])?, "late staged");
        assert_eq!(fs::read_to_string(cwd.join("unrelated"))?, "user addition\n");
        tracker.begin_task(3, "Late files still present")?;
        Ok(())
    }

    #[test]
    fn acceptance_requires_a_new_capture_after_adopting_an_external_commit() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cwd = temp.path();
        repo(cwd)?;
        let mut tracker = Tracker::new(Changes::Git, cwd, cwd, "adopt", &[], (50, 5))?;
        tracker.begin_task(1, "Add source")?;
        fs::write(cwd.join("source"), b"reviewed\n")?;
        tracker.end_task(1, false)?;
        fs::write(cwd.join("external"), b"user commit\n")?;
        tracker.git(&["add", "external"], &[], None)?;
        tracker.git(&["commit", "-m", "External commit"], &[], None)?;
        tracker.adopt_head()?;
        let adopted = tracker.head.clone().unwrap();
        assert!(tracker.end_task(1, true).unwrap_err().to_string().contains("review the new tree"));
        assert_eq!(tracker.git_text(&["rev-parse", "HEAD"])?, adopted);
        tracker.end_task(1, false)?;
        tracker.end_task(1, true)?;
        assert_eq!(tracker.git_text(&["rev-parse", "HEAD^"])?, adopted);
        assert_eq!(tracker.git_text(&["diff", "HEAD^", "HEAD", "--name-only"])?, "source");
        Ok(())
    }

    #[test]
    fn stats_unavailable_after_commit_do_not_reject_an_accepted_task() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let cwd = temp.path();
        repo(cwd)?;
        let mut tracker = Tracker::new(Changes::Git, cwd, cwd, "stats", &[], (50, 5))?;
        tracker.begin_task(1, "Add source")?;
        fs::write(cwd.join("source"), b"reviewed\n")?;
        tracker.end_task(1, false)?;
        assert!(tracker.end_task_in(1, true, &std::env::temp_dir(), Duration::ZERO)?.files.is_empty());
        assert_eq!(tracker.git_text(&["show", "HEAD:source"])?, "reviewed");
        let head = tracker.head.clone();
        tracker.tasks.get_mut(&1).unwrap().before = Some("unavailable-ref".into());
        assert!(tracker.stat(1).is_err());
        assert!(tracker.end_task(1, true)?.files.is_empty());
        assert!(tracker.tasks[&1].accepted);
        assert_eq!(head, tracker.head);
        Ok(())
    }

    #[test]
    fn undo_preserves_a_save_after_verifying_both_replacements_and_deletions() -> Result<()> {
        let temp = tempfile::tempdir()?;
        for replacement in [Some((0o644, b"before".to_vec())), None] {
            let file = temp.path().join("live");
            let new = temp.path().join("save");
            fs::write(&file, b"after")?;
            fs::write(&new, b"user data")?;
            let restore = [(file.clone(), replacement, Some((0o644, "unused".into())))];
            let result = apply_restore(&restore, |path, _| {
                ensure!(fs::read(path)? == b"after", "file changed after task");
                if path == file { fs::rename(&new, &file)?; }
                Ok(())
            });
            assert!(format!("{:#}", result.unwrap_err()).contains("file changed after task"));
            assert_eq!(fs::read(&file)?, b"user data");
            assert_eq!(temp.path().read_dir()?.count(), 1);
        }
        Ok(())
    }

    #[test]
    fn discard_keeps_a_branch_advanced_after_the_switch_to_base() -> Result<()> {
        let temp = tempfile::tempdir()?;
        repo(temp.path())?;
        let tracker = Tracker::new(Changes::Git, temp.path(), temp.path(), "discard-race", &[], (50, 5))?;
        let confirmed = tracker.head.as_deref().unwrap();
        let branch = tracker.branch.as_deref().unwrap();
        tracker.git(&["switch", "base"], &[], None)?;
        tracker.git(&["commit", "--allow-empty", "-m", "Concurrent commit"], &[], None)?;
        let advanced = tracker.git_text(&["rev-parse", "HEAD"])?;
        tracker.git(&["branch", "-f", branch, &advanced], &[], None)?;
        let error = tracker.finish_on_base(EndAction::Discard, branch, confirmed).unwrap_err();
        assert!(error.to_string().contains("moved"));
        assert_eq!(tracker.git_text(&["rev-parse", branch])?, advanced);
        Ok(())
    }

    #[test]
    fn merge_failure_returns_to_the_clean_crew_branch() -> Result<()> {
        let temp = tempfile::tempdir()?;
        repo(temp.path())?;
        let mut tracker = Tracker::new(Changes::Git, temp.path(), temp.path(), "merge-failure", &[], (50, 5))?;
        tracker.begin_task(1, "Add a file")?;
        fs::write(temp.path().join("crew-file"), "crew work")?;
        tracker.end_task(1, true)?;
        // Signed tips are required by the base checkout, so its merge rejects the unsigned tip.
        tracker.git(&["config", "merge.verifySignatures", "true"], &[], None)?;
        let error = format!("{:#}", tracker.finish(EndAction::Merge, None).err().context("merge should fail")?);
        assert!(error.contains("merge failed; back on frag/merge-failure") && error.contains("signature"), "{error}");
        tracker.check_head()?;
        tracker.clean()?;
        assert!(!temp.path().join(".git/MERGE_HEAD").exists());
        assert_eq!(fs::read(temp.path().join("crew-file"))?, b"crew work");
        tracker.git(&["config", "merge.verifySignatures", "false"], &[], None)?;
        tracker.finish(EndAction::Merge, None)?;
        Ok(())
    }

    #[test]
    fn artifact_names_only_exclude_paths_inside_the_tracked_root() -> Result<()> {
        for mode in [Changes::Git, Changes::Snapshots] {
            let temp = tempfile::tempdir()?;
            let cwd = temp.path().join("target/work");
            fs::create_dir_all(cwd.join("target"))?;
            fs::write(cwd.join("target/cache"), "artifact")?;
            if mode == Changes::Git { repo(&cwd)?; }
            let mut tracker = Tracker::new(mode, &cwd, &temp.path().join("data"), "relative", &[], (50, 5))?;
            tracker.begin_task(1, "Write ordinary source")?;
            fs::write(cwd.join("source"), "source")?;
            let mut expected = cwd.canonicalize()?;
            expected.push("source");
            assert_eq!(tracker.end_task(1, true)?.files, [expected]);
            assert!(too_many_files(&cwd, 0, 1024)?);
        }
        let paths = crate::config::Paths::from_env()?;
        assert!(!candidate(&paths.home.join(".ssh"), Path::new("source")));
        assert!(!candidate(&paths.data_dir, Path::new("source")));
        Ok(())
    }

    #[test]
    fn captured_reads_do_not_fetch_missing_promisor_blobs() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let origin = temp.path().join("origin");
        let cwd = temp.path().join("partial");
        fs::create_dir(&origin)?;
        repo(&origin)?;
        let source = Tracker::new(Changes::Off, &origin, temp.path(), "source", &[], (50, 5))?;
        source.git(&["config", "uploadpack.allowFilter", "true"], &[], None)?;
        let before = source.git_text(&["rev-parse", "HEAD"])?;
        fs::write(origin.join("blob"), "missing blob\n")?;
        source.git(&["add", "blob"], &[], None)?;
        source.git(&["commit", "-m", "Add blob"], &[], None)?;
        let after = source.git_text(&["rev-parse", "HEAD"])?;
        let url = format!("file://{}", origin.display());
        check_git(&Command::new("git").args(["clone", "--no-checkout", "--filter=blob:none", &url])
            .arg(&cwd).output()?, "clone")?;
        let mut tracker = Tracker::new(Changes::Off, &cwd, temp.path(), "partial", &[], (50, 5))?;
        tracker.mode = Changes::Git;
        tracker.repo = tracker.cwd.clone();
        tracker.tasks.insert(1, TaskChanges { before: Some(before), after: Some(after), ..TaskChanges::default() });
        let packs = || -> Result<BTreeSet<_>> {
            Ok(fs::read_dir(cwd.join(".git/objects/pack"))?.map(|entry| entry.map(|entry| entry.file_name()))
                .collect::<std::io::Result<_>>()?)
        };
        let original = packs()?;
        assert!(tracker.stat(1).is_err());
        assert!(tracker.diff(1, None).is_err());
        assert_eq!(packs()?, original);
        assert_eq!(tracker.git_text(&["show", "HEAD:blob"])?, "missing blob");
        assert_ne!(packs()?, original, "the fixture can fetch the missing blob");
        Ok(())
    }

    #[test]
    fn captured_git_reads_respect_deadlines_and_cancel_running_children() -> Result<()> {
        use std::sync::atomic::Ordering;
        let temp = tempfile::tempdir()?;
        repo(temp.path())?;
        let tracker = Tracker::new(Changes::Off, temp.path(), temp.path(), "read", &[], (50, 5))?;
        let args = ["-c", "alias.slow=!sleep 30 & echo $! > helper; wait", "slow"];
        let error = tracker.read_git(&args, &[], Instant::now() + Duration::from_millis(350), None).unwrap_err();
        assert_eq!(error.downcast_ref::<std::io::Error>().unwrap().kind(), std::io::ErrorKind::TimedOut);
        let helper = temp.path().join("helper");
        crate::query_child::tests::assert_process_stopped(fs::read_to_string(&helper)?.trim());
        fs::remove_file(&helper)?;
        let cancelled = AtomicBool::new(false);
        std::thread::scope(|scope| -> Result<()> {
            let read = scope.spawn(|| tracker.read_git(&args, &[], Instant::now() + Duration::from_secs(3), Some(&cancelled)));
            let end = Instant::now() + Duration::from_secs(2);
            while fs::metadata(&helper).is_err() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(10));
            }
            cancelled.store(true, Ordering::Relaxed);
            let error = read.join().unwrap().unwrap_err();
            assert!(format!("{error:#}").contains("query cancelled"));
            crate::query_child::tests::assert_process_stopped(fs::read_to_string(helper)?.trim());
            Ok(())
        })
    }

    #[test]
    fn finishing_never_overwrites_an_ignored_local_file() -> Result<()> {
        let temp = tempfile::tempdir()?;
        repo(temp.path())?;
        fs::write(temp.path().join("settings"), "base\n")?;
        check_git(&Command::new("git").current_dir(temp.path()).args(["add", "settings"]).output()?, "add")?;
        check_git(&Command::new("git").current_dir(temp.path()).args(["commit", "-m", "Settings"]).output()?, "commit")?;
        let mut t = Tracker::new(Changes::Git, temp.path(), temp.path(), "ignore", &[], (50, 5))?;
        t.begin_task(1, "Untrack settings")?;
        fs::remove_file(temp.path().join("settings"))?;
        fs::write(temp.path().join(".gitignore"), "settings\n")?;
        t.end_task(1, true)?;
        fs::write(temp.path().join("settings"), "local secret\n")?;
        for action in [EndAction::Keep, EndAction::Discard] {
            assert!(t.finish(action, Some("discard")).is_err());
            assert_eq!(fs::read_to_string(temp.path().join("settings"))?, "local secret\n");
        }
        Ok(())
    }

    #[test]
    fn conflicted_git_revert_is_aborted() -> Result<()> {
        let temp = tempfile::tempdir()?;
        repo(temp.path())?;
        let mut t = Tracker::new(Changes::Git, temp.path(), temp.path(), "revert", &[], (50, 5))?;
        t.begin_task(1, "Add main")?;
        fs::write(temp.path().join("main"), "one\n")?;
        t.end_task(1, true)?;
        t.begin_task(2, "Change main")?;
        fs::write(temp.path().join("main"), "two\n")?;
        t.end_task(2, true)?;
        assert!(t.undo(1, None, "undo").is_err());
        assert!(!temp.path().join(".git/REVERT_HEAD").exists());
        assert_eq!(fs::read_to_string(temp.path().join("main"))?, "two\n");
        t.begin_task(3, "Still works")?;
        Ok(())
    }

    #[test]
    fn a_failed_git_start_returns_to_the_base_branch() -> Result<()> {
        let temp = tempfile::tempdir()?;
        repo(temp.path())?;
        let mut t = Tracker::new(Changes::Git, temp.path(), temp.path(), "abort", &[], (50, 5))?;
        // Another process edits a file during preparation: the edit stays, the crew branch goes.
        fs::write(temp.path().join("edit"), "x")?;
        assert!(t.begin_task(0, "Review").is_err());
        t.abort_start()?;
        assert_eq!(t.git_text(&["symbolic-ref", "--short", "HEAD"])?, "base");
        assert!(t.git_text(&["rev-parse", "--verify", "-q", "refs/heads/frag/abort"]).is_err());
        assert_eq!(fs::read_to_string(temp.path().join("edit"))?, "x");
        Ok(())
    }

    #[test]
    fn a_failed_git_start_keeps_a_branch_it_cannot_safely_delete() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("repo");
        fs::create_dir(&path)?;
        repo(&path)?;
        // The base is checked out elsewhere: the switch back fails and says where the folder is.
        let t = Tracker::new(Changes::Git, &path, &path, "busy", &[], (50, 5))?;
        let other = temp.path().join("other");
        t.git(&["worktree", "add", "--detach", other.to_str().unwrap()], &[], None)?;
        check_git(&Command::new("git").current_dir(&other).args(["switch", "base"]).output()?, "switch")?;
        let error = format!("{:#}", t.abort_start().unwrap_err());
        assert!(error.contains("still on frag/busy"), "{error}");
        assert!(t.git_text(&["rev-parse", "--verify", "-q", "refs/heads/frag/busy"]).is_ok());
        check_git(&Command::new("git").current_dir(&other).args(["switch", "--detach"]).output()?, "switch")?;
        // The crew branch moved after the switch: the expected-old-OID deletion keeps it.
        t.git(&["switch", "--", "base"], &[], None)?;
        t.git(&["update-ref", "refs/heads/frag/busy", &t.git_text(&["commit-tree", "-m", "moved", "HEAD^{tree}"])?], &[], None)?;
        assert!(format!("{:#}", t.abort_start().unwrap_err()).contains("moved"));
        assert!(t.git_text(&["rev-parse", "--verify", "-q", "refs/heads/frag/busy"]).is_ok());
        Ok(())
    }

    fn repo(path: &Path) -> Result<()> {
        for args in [
            &["init", "-b", "base"][..], &["config", "user.name", "Fixture"],
            &["config", "user.email", "fixture@example.test"],
            &["commit", "--allow-empty", "-m", "Base"],
        ] {
            check_git(&Command::new("git").current_dir(path).args(args).output()?, args[0])?;
        }
        Ok(())
    }

    #[test]
    fn moved_head_is_adopted_on_the_crew_branch_or_switched_back_when_safe() -> Result<()> {
        let temp = tempfile::tempdir()?;
        repo(temp.path())?;
        let mut t = Tracker::new(Changes::Git, temp.path(), temp.path(), "test", &[], (50, 5))?;
        // Another branch: adopt refuses, switch back refuses a dirty tree, then goes back.
        t.git(&["switch", "base"], &[], None)?;
        assert!(t.adopt_head().is_err());
        fs::write(temp.path().join("dirty"), "x")?;
        assert!(t.switch_back().is_err());
        fs::remove_file(temp.path().join("dirty"))?;
        t.switch_back()?;
        t.check_head()?;
        // A user commit on the crew branch: switch back refuses, adopt takes the new tip.
        t.git(&["-c", "user.name=T", "-c", "user.email=t@example.invalid", "commit", "-q", "--allow-empty", "-m", "Mine"], &[], None)?;
        assert!(t.check_head().is_err());
        assert!(t.switch_back().is_err());
        t.adopt_head()?;
        t.check_head()?;
        // A reset or rebase drops crew commits: adopt refuses and keeps the old head.
        let old = t.head.clone();
        t.git(&["reset", "-q", "--hard", "HEAD~1"], &[], None)?;
        assert!(t.head_rewritten());
        let error = t.adopt_head().unwrap_err().to_string();
        assert!(error.contains("reset or rebase"), "{error}");
        assert_eq!(t.head, old);
        Ok(())
    }

    #[test]
    fn git_mode_without_an_identity_does_not_start() -> Result<()> {
        let temp = tempfile::tempdir()?;
        repo(temp.path())?;
        assert!(Command::new("git").current_dir(temp.path()).args(["config", "user.name", ""]).status()?.success());
        let error = Tracker::new(Changes::Git, temp.path(), temp.path(), "test", &[], (50, 5)).unwrap_err();
        assert!(format!("{error:#}").contains("Git name and email"), "{error:#}");
        let branch = Command::new("git").current_dir(temp.path()).args(["branch", "--list", "frag/*"]).output()?;
        assert!(branch.stdout.is_empty());
        Ok(())
    }

    #[test]
    fn git_commits_reverts_and_finishes_each_way() -> Result<()> {
        for action in [EndAction::Merge, EndAction::Keep, EndAction::Discard] {
            let temp = tempfile::tempdir()?;
            repo(temp.path())?;
            let mut t = Tracker::new(Changes::Git, temp.path(), temp.path(), "test", &[], (50, 5))?;
            t.begin_task(1, "Add a file")?;
            fs::write(temp.path().join("main"), "new\n")?;
            t.end_task(1, false)?;
            assert!(t.diff(1, None)?.contains("+new"));
            assert!(!t.git_text(&["log", "-1", "--format=%B"])?.contains("Frag-Session"));
            t.end_task(1, true)?;
            assert!(t.git_text(&["log", "-1", "--format=%B"])?.contains("Frag-Session: test"));
            t.git(&["switch", "base"], &[], None)?;
            assert!(t.check_head().is_err());
            t.git(&["switch", "frag/test"], &[], None)?;
            if action == EndAction::Keep {
                t.undo(1, None, "undo")?;
                assert!(!temp.path().join("main").exists());
            }
            if action == EndAction::Discard {
                assert!(t.finish(action, None).is_err());
            }
            t.finish(action, Some("discard"))?;
            assert_eq!(t.git_text(&["branch", "--show-current"])?, "base");
            assert_eq!(temp.path().join("main").exists(), action == EndAction::Merge);
            assert_eq!(t.git_text(&["branch", "--list", "frag/test"])?.is_empty(), action == EndAction::Discard);
        }
        Ok(())
    }
}
