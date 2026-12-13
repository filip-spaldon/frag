//! What a running task has changed so far, read without writing to the crew's repository or store.
//!
//! Git works on an index in a private temporary directory, and the blobs of new files go to an
//! object directory there. The engine can use the same repository at the same time.

use super::{LIST_FILES, Tracker, git_candidates};
use crate::crew::model::{Changes, TaskId};
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::os::unix::{ffi::{OsStrExt, OsStringExt}, process::CommandExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// A larger patch is not shown before the capture.
const MAX_OUTPUT: u64 = 8 * 1024 * 1024;

pub struct LiveFile {
    pub path: PathBuf,
    /// Added and removed lines; none for a binary file and for one Git does not read.
    pub counts: Option<(u64, u64)>,
    pub patch: String,
}

/// A scan owns its scratch directory for the lifetime of one read.
pub struct LiveScan<'a> {
    dir: tempfile::TempDir,
    alternates: std::ffi::OsString,
    cancelled: &'a AtomicBool,
}

impl<'a> LiveScan<'a> {
    pub fn new(tracker: &Tracker, data: &Path, cancelled: &'a AtomicBool, deadline: Instant) -> Result<Self> {
        Self::new_in(tracker, data, cancelled, deadline, &std::env::temp_dir())
    }

    fn new_in(tracker: &Tracker, data: &Path, cancelled: &'a AtomicBool, deadline: Instant,
              preferred: &Path) -> Result<Self> {
        Ok(Self {
            dir: scratch_dir(tracker, Some(data), preferred, "frag-live-", |args|
                tracker.read_git(args, &[], deadline, Some(cancelled)))?,
            alternates: Default::default(), cancelled,
        })
    }

    /// The difference between the task baseline and the files a capture would read now.
    pub fn run(mut self, tracker: &Tracker, task: TaskId, deadline: Instant) -> Result<Vec<LiveFile>> {
        ensure!(!self.cancelled.load(Ordering::Relaxed), "live diff cancelled");
        ensure!(Instant::now() < deadline, "reading the files takes too long");
        let entry = tracker.tasks.get(&task).context("task has no changes")?;
        let before = entry.before.as_deref().context("no before ref")?;
        fs::create_dir(self.dir.path().join("objects"))?;
        let object_dir = self.repository_path(tracker, "objects", deadline)?;
        self.alternates = quoted_alternate(&object_dir);
        let git = |args: &[&str], input: Option<&[u8]>, root: Option<&Path>|
            self.git(tracker, args, input, root, deadline);

        let mut large = Vec::new();
        if tracker.mode == Changes::Git {
            self.copy_index(tracker, before, deadline)?;
            let protected = tracker.protected_index_additions(before, |args| git(args, None, None))?;
            let protected = super::path_input(protected.iter().map(PathBuf::as_path));
            if !protected.is_empty() {
                git(&["update-index", "--force-remove", "-z", "--stdin"], Some(&protected), None)?;
            }
            let names = git(LIST_FILES, None, None)?;
            let mut small = Vec::new();
            for path in git_candidates(&tracker.repo, &names) {
                let absolute = tracker.repo.join(path);
                if let Ok(meta) = fs::symlink_metadata(&absolute) {
                    if meta.len() > tracker.max_bytes { large.push(absolute); }
                    else { small.push(path); }
                }
            }
            ensure!(small.len() <= tracker.max_files, "over {} new files", tracker.max_files);
            // Disable configured clean filters. Git's built-in conversions still apply.
            let config = git(&["config", "--null", "--list"], None, None)?;
            let mut filters = BTreeSet::new();
            for entry in config.split(|byte| *byte == 0) {
                let key = entry.split(|byte| *byte == b'\n').next().unwrap_or_default();
                if let Ok(key) = std::str::from_utf8(key)
                    && let Some((filter, _)) = key.strip_prefix("filter.").and_then(|key| key.rsplit_once('.'))
                {
                    filters.insert(filter);
                }
            }
            let overrides: Vec<_> = filters.into_iter().flat_map(|filter|
                [format!("filter.{filter}.clean="), format!("filter.{filter}.process="), format!("filter.{filter}.required=false")]
            ).collect();
            let prefix: Vec<_> = overrides.iter().flat_map(|setting| ["-c", setting.as_str()]).collect();
            super::stage_git(&small, |args, input| {
                self.stage(tracker, &prefix, args, input, deadline)
            })?;
        } else {
            let (files, _) = tracker.capture_files(|root| git(LIST_FILES, None, Some(root)))?;
            git(&["read-tree", "--empty"], None, None)?;
            let paths = super::snapshot_paths(files.iter().map(PathBuf::as_path))?;
            if !paths.is_empty() {
                self.stage(tracker, &[], super::STAGE_SNAPSHOT, Some(&paths), deadline)?;
            }
        }
        let out = git(&["diff", "--cached", "--numstat", "--patch", "-z", "--no-ext-diff",
            "--no-textconv", "--no-color", "--src-prefix=a/", "--dst-prefix=b/", "--no-renames",
            "--ignore-submodules=dirty", "--submodule=short", entry.live_before.as_deref().unwrap_or(before), "--"], None, None)?;
        let root = if tracker.mode == Changes::Snapshots { Path::new("/") } else { &tracker.repo };
        let mut files = parse(&out, root)?;
        if tracker.mode == Changes::Snapshots {
            for file in &mut files { file.patch = tracker.relative_headers(&file.patch); }
        }
        files.extend(large.into_iter().map(|path| LiveFile {
            patch: format!("new file over {} MB: shown after capture\n", tracker.max_bytes / (1024 * 1024)), path, counts: None }));
        let outside = entry.edited.iter().filter(|path| tracker.mode == Changes::Git && !path.starts_with(&tracker.repo));
        let unknown: BTreeSet<_> = tracker.untracked_edits.get(&task).into_iter().flatten().chain(outside).collect();
        for path in unknown {
            let note = format!("untracked edit (no undo) {}\n", path.display());
            match files.iter_mut().find(|file| file.path == *path) {
                Some(file) => file.patch.push_str(&note),
                None => files.push(LiveFile { path: path.clone(), counts: None, patch: note }),
            }
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(files)
    }

    fn copy_index(&self, tracker: &Tracker, before: &str, deadline: Instant) -> Result<()> {
        let git = |args: &[&str]| self.git(tracker, args, None, None, deadline);
        let real = self.repository_path(tracker, "index", deadline)?;
        let index = self.dir.path().join("index");
        match fs::copy(&real, &index) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                git(&["read-tree", before])?;
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        }
        // Git freshens shared index mtimes even on reads with optional locking disabled.
        // Flatten the copy in a scratch Git directory before opening it against the real repo.
        let parent = real.parent().context("index has no parent")?;
        let shared = fs::read_dir(parent)?.filter_map(|entry| match entry {
            Ok(entry) if entry.file_name().as_encoded_bytes().starts_with(b"sharedindex.") => Some(Ok(entry)),
            Ok(_) => None,
            Err(error) => Some(Err(error)),
        });

        let format = git(&["rev-parse", "--show-object-format"])?;
        let format = std::str::from_utf8(&format)?.trim();
        let init = format!("--object-format={format}");
        let shadow = self.dir.path().join("git");
        let mut command = self.command(tracker, None);
        command.current_dir(self.dir.path()).env_remove("GIT_OBJECT_DIRECTORY")
            .args(["init", "--bare", "--template=", &init]).arg(&shadow);
        self.run_git(command, None, deadline)?;
        for entry in shared {
            let entry = entry?;
            fs::copy(entry.path(), shadow.join(entry.file_name()))?;
        }
        let mut command = self.command(tracker, None);
        command.arg("--git-dir").arg(&shadow).arg("--work-tree").arg(&tracker.repo)
            .args(["update-index", "--no-split-index"]);
        self.run_git(command, None, deadline)?;
        Ok(())
    }

    fn stage(&self, tracker: &Tracker, config: &[&str], args: &[&str], input: Option<&[u8]>,
        deadline: Instant) -> Result<()> {
        let mut cmd = self.command(tracker, None);
        // Git can freshen a matching loose object in an alternate when it writes a blob.
        cmd.env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES").args(config).args(args);
        self.run_git(cmd, input, deadline)?;
        Ok(())
    }

    fn repository_path(&self, tracker: &Tracker, name: &str, deadline: Instant) -> Result<PathBuf> {
        let mut cmd = self.command(tracker, None);
        cmd.env_remove("GIT_INDEX_FILE").env_remove("GIT_OBJECT_DIRECTORY")
            .args(["rev-parse", "--path-format=absolute", "--git-path", name]);
        Ok(git_path(&self.run_git(cmd, None, deadline)?))
    }

    fn command(&self, tracker: &Tracker, root: Option<&Path>) -> std::process::Command {
        let dir = self.dir.path();
        let mut cmd = tracker.command(root, false);
        cmd.env("GIT_INDEX_FILE", dir.join(if root.is_some() { "scan-index" } else { "index" }))
            .env("GIT_OBJECT_DIRECTORY", dir.join("objects"))
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &self.alternates)
            .args(["-c", "core.splitIndex=false", "-c", "core.untrackedCache=false"]);
        super::read_only_git(&mut cmd);
        cmd
    }

    fn git(&self, tracker: &Tracker, args: &[&str], input: Option<&[u8]>,
        root: Option<&Path>, deadline: Instant) -> Result<Vec<u8>> {
        let mut cmd = self.command(tracker, root);
        cmd.args(args);
        self.run_git(cmd, input, deadline)
    }

    fn run_git(&self, mut cmd: std::process::Command, input: Option<&[u8]>, deadline: Instant) -> Result<Vec<u8>> {
        ensure!(!self.cancelled.load(Ordering::Relaxed), "live diff cancelled");
        ensure!(Instant::now() < deadline, "reading the files takes too long");
        let dir = self.dir.path();
        // Scratch files let the worker poll the child without blocking on its output.
        let (stdout, stderr) = (dir.join("out"), dir.join("err"));
        let stdin = match input {
            Some(bytes) => {
                let path = dir.join("in");
                fs::File::create(&path)?.write_all(bytes)?;
                Stdio::from(fs::File::open(path)?)
            }
            None => Stdio::null(),
        };
        let mut child = cmd.stdin(stdin).stdout(fs::File::create(&stdout)?).stderr(fs::File::create(&stderr)?)
            .process_group(0).spawn()?;
        let mut pause = Duration::from_millis(1);
        let status = loop {
            let waited = child.try_wait();
            if let Ok(Some(status)) = waited { break status; }
            let large = [&stdout, &stderr].iter().any(|path| fs::metadata(path).is_ok_and(|meta| meta.len() > MAX_OUTPUT));
            let cancelled = self.cancelled.load(Ordering::Relaxed);
            if waited.is_err() || large || Instant::now() >= deadline || cancelled {
                // SAFETY: plain syscall on the group of a child that has not been waited for yet.
                unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL); }
                let _ = child.wait();
                waited?;
                ensure!(!cancelled, "live diff cancelled");
                bail!("{}", if large { "the changes are too large to show live" } else { "reading the files takes too long" });
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_millis(20));
        };
        ensure!(fs::metadata(&stdout)?.len() <= MAX_OUTPUT && fs::metadata(&stderr)?.len() <= MAX_OUTPUT,
            "the changes are too large to show live");
        ensure!(status.success(), "git: {}", fs::read_to_string(&stderr).unwrap_or_default().lines().next().unwrap_or("failed"));
        Ok(fs::read(&stdout)?)
    }
}

pub(super) fn scratch_dir(tracker: &Tracker, data: Option<&Path>, preferred: &Path, prefix: &str,
                          git: impl Fn(&[&str]) -> Result<Vec<u8>>) -> Result<tempfile::TempDir> {
    let mut forbidden = tracker.roots.clone();
    forbidden.push(tracker.repo.clone());
    if let Some(data) = data { forbidden.push(data.canonicalize().unwrap_or_else(|_| data.to_path_buf())); }
    if tracker.mode == Changes::Git {
        for flag in ["--git-dir", "--git-common-dir"] {
            forbidden.push(git_path(&git(&["rev-parse", "--path-format=absolute", flag])?).canonicalize()?);
        }
    } else if let Some(store) = tracker.repo.parent().and_then(Path::parent) {
        forbidden.push(store.to_path_buf());
    }
    scratch_outside(preferred, prefix, &forbidden)
}

pub(super) fn scratch_outside(preferred: &Path, prefix: &str, forbidden: &[PathBuf]) -> Result<tempfile::TempDir> {
    let location = [preferred, Path::new("/tmp")].into_iter()
        .filter_map(|path| path.canonicalize().ok())
        .find(|path| forbidden.iter().all(|root| !path.starts_with(root)))
        .context("no temporary directory outside the tracked folder and Git or frag stores")?;
    Ok(tempfile::Builder::new().prefix(prefix).tempdir_in(location)?)
}

fn git_path(output: &[u8]) -> PathBuf {
    PathBuf::from(OsStr::from_bytes(output.strip_suffix(b"\n").unwrap_or(output)))
}

fn quoted_alternate(path: &Path) -> std::ffi::OsString {
    let mut quoted = vec![b'"'];
    for &byte in path.as_os_str().as_bytes() {
        match byte {
            b'"' | b'\\' => quoted.extend([b'\\', byte]),
            _ => quoted.push(byte),
        }
    }
    quoted.push(b'"');
    std::ffi::OsString::from_vec(quoted)
}

/// `--numstat --patch -z`: the counts, an empty record, then one `diff --git` section per file in
/// the same order.
fn parse(out: &[u8], root: &Path) -> Result<Vec<LiveFile>> {
    let mut files = Vec::new();
    let mut rest = out;
    while let Some(end) = rest.iter().position(|byte| *byte == 0).filter(|end| *end > 0) {
        let mut fields = rest[..end].splitn(3, |byte| *byte == b'\t');
        let mut number = || std::str::from_utf8(fields.next()?).ok()?.parse::<u64>().ok();
        let (added, removed) = (number(), number());
        let name = fields.next().context("unexpected git diff output")?;
        files.push(LiveFile { path: root.join(std::ffi::OsString::from_vec(name.to_vec())), counts: added.zip(removed), patch: String::new() });
        rest = &rest[end + 1..];
    }
    let text = String::from_utf8_lossy(rest.strip_prefix(b"\0").unwrap_or(rest));
    let mut at = None;
    for line in text.split_inclusive('\n') {
        if line.starts_with("diff --git ") { at = Some(at.map_or(0, |at| at + 1)); }
        if let Some(file) = at.and_then(|at: usize| files.get_mut(at)) { file.patch.push_str(line); }
    }
    ensure!(at.map_or(0, |at| at + 1) == files.len(), "unexpected git diff output");
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    static RUN: AtomicBool = AtomicBool::new(false);
    use std::os::unix::fs::MetadataExt;

    /// Every file below `dir` with its bytes and modification time.
    fn bytes(dir: &Path) -> BTreeMap<PathBuf, (Vec<u8>, i64, i64)> {
        let mut out = BTreeMap::new();
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() { out.extend(bytes(&path)); }
            let data = if meta.is_file() { fs::read(&path).unwrap() } else { Vec::new() };
            out.insert(path, (data, meta.mtime(), meta.mtime_nsec()));
        }
        out
    }

    fn git(dir: &Path, args: &[&str]) -> Vec<u8> {
        let mut cmd = std::process::Command::new("git");
        super::super::clear_git_env(&mut cmd);
        let out = cmd.current_dir(dir).env("GIT_OPTIONAL_LOCKS", "0").args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null", "-c", "user.name=F", "-c", "user.email=f@example.invalid", "-c", "commit.gpgsign=false"])
            .args(args).output().unwrap();
        assert!(out.status.success(), "{args:?} {}", String::from_utf8_lossy(&out.stderr));
        out.stdout
    }

    fn fixture(mode: Changes, limits: (usize, u64)) -> (tempfile::TempDir, Tracker, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap().join("work");
        fs::create_dir_all(cwd.join("src")).unwrap();
        fs::write(cwd.join(".gitignore"), "*.log\n").unwrap();
        fs::write(cwd.join("src/a.rs"), "one\ntwo\n").unwrap();
        fs::write(cwd.join("gone.txt"), "bye\n").unwrap();
        fs::write(cwd.join("same.txt"), "same\n").unwrap();
        git(&cwd, &["init", "-q", "-b", "main"]);
        git(&cwd, &["add", "."]);
        git(&cwd, &["commit", "-q", "-m", "Base"]);
        let mut tracker = Tracker::new(mode, &cwd, &dir.path().join("data"), "x", &[], limits).unwrap();
        tracker.begin_task(1, "Task").unwrap();
        (dir, tracker, cwd)
    }

    fn change(cwd: &Path) {
        fs::write(cwd.join("src/a.rs"), "one\n2\nthree\n").unwrap();
        fs::write(cwd.join("src/new file.rs"), "fresh\n").unwrap();
        // The same content as a stored object: its time must not change either.
        fs::write(cwd.join("copy.txt"), "same\n").unwrap();
        fs::write(cwd.join("empty"), "").unwrap();
        fs::write(cwd.join("debug.log"), "noise\n").unwrap();
        fs::remove_file(cwd.join("gone.txt")).unwrap();
    }

    fn soon() -> Instant { Instant::now() + Duration::from_secs(20) }

    fn summary(files: &[LiveFile], cwd: &Path) -> Vec<(String, Option<(u64, u64)>)> {
        files.iter().map(|file| (file.path.strip_prefix(cwd).unwrap_or(&file.path).display().to_string(), file.counts)).collect()
    }

    #[test]
    fn both_modes_show_what_a_capture_records_and_write_nothing() {
        for mode in [Changes::Git, Changes::Snapshots] {
            let (dir, mut tracker, cwd) = fixture(mode, (100, 1));
            let data = dir.path().join("data");
            if mode == Changes::Git {
                let mut snapshot = Tracker::new(Changes::Snapshots, &cwd, &data, "untouched", &[], (100, 1)).unwrap();
                snapshot.begin_task(1, "Existing snapshot").unwrap();
            }
            change(&cwd);
            fs::write(cwd.join("staged.rs"), "staged change\n").unwrap();
            git(&cwd, &["add", "staged.rs", "src/a.rs"]);
            fs::write(cwd.join(".env"), "protected\n").unwrap();
            git(&cwd, &["update-index", "--split-index"]);
            let store = data.join("snapshots");
            let git_state = || [
                git(&cwd, &["status", "--porcelain=v1", "--untracked-files=all", "--ignored"]),
                fs::read(cwd.join(".git/index")).unwrap(),
                git(&cwd, &["count-objects", "-v"]),
                git(&cwd, &["show-ref", "--head"]),
            ];
            let state = git_state();
            let before = (bytes(&cwd), bytes(&store));
            let scan = || LiveScan::new(&tracker, &data, &RUN, soon()).unwrap();
            let files = scan().run(&tracker, 1, soon()).unwrap();
            assert_eq!(summary(&files, &cwd), [("copy.txt".into(), Some((1, 0))), ("empty".into(), Some((0, 0))),
                ("gone.txt".into(), Some((0, 1))), ("src/a.rs".into(), Some((2, 1))),
                ("src/new file.rs".into(), Some((1, 0))), ("staged.rs".into(), Some((1, 0)))], "{mode:?}");
            assert_eq!(files.len(), scan().run(&tracker, 1, soon()).unwrap().len());
            let after = (bytes(&cwd), bytes(&store));
            for (before, after) in [(&before.0, &after.0), (&before.1, &after.1)] {
                let paths: BTreeSet<_> = before.keys().chain(after.keys()).collect();
                for path in paths {
                    assert!(before.get(path) == after.get(path), "{mode:?}: {} changed", path.display());
                }
            }
            assert_eq!(state, git_state(), "{mode:?}: git state changed");
            let shown = files.iter().map(|file| file.patch.as_str()).collect::<String>();
            // A later scan sees a later edit and a file that is back.
            fs::write(cwd.join("gone.txt"), "bye\n").unwrap();
            fs::remove_file(cwd.join("empty")).unwrap();
            fs::write(cwd.join("src/a.rs"), "one\ntwo\n").unwrap();
            assert_eq!(scan().run(&tracker, 1, soon()).unwrap().len(), 3);
            change(&cwd);
            let stat = tracker.end_task(1, false).unwrap();
            assert_eq!(stat.files, files.iter().map(|file| file.path.clone()).collect::<Vec<_>>());
            assert_eq!(shown, tracker.diff(1, None).unwrap(), "{mode:?}");
            if mode == Changes::Git {
                tracker.end_task(1, true).unwrap();
                assert!(!super::super::dirty_tree_result(&cwd).unwrap());
                tracker.begin_task(2, "Next task").unwrap();
            }
        }
    }

    #[test]
    fn scratch_location_excludes_the_data_root_and_the_external_git_common_dir() {
        let (dir, tracker, cwd) = fixture(Changes::Snapshots, (100, 1));
        let data = dir.path().join("data");
        let snapshots = data.join("snapshots");
        let scan = LiveScan::new_in(&tracker, &data, &RUN, soon(), &snapshots).unwrap();
        assert!(!scan.dir.path().starts_with(data.canonicalize().unwrap()));

        let checkout = dir.path().join("linked");
        git(&cwd, &["worktree", "add", "-b", "linked", checkout.to_str().unwrap()]);
        let linked = Tracker::new(Changes::Git, &checkout, &data, "linked", &[], (100, 1)).unwrap();
        let common = cwd.join(".git");
        let scan = LiveScan::new_in(&linked, &data, &RUN, soon(), &common).unwrap();
        assert!(!scan.dir.path().starts_with(common.canonicalize().unwrap()));
    }

    #[test]
    fn live_diff_skips_git_programs_and_removes_scratch_on_success_and_error() {
        let (_dir, mut tracker, cwd) = fixture(Changes::Git, (100, 1));
        let touched = cwd.join("external-ran");
        let probe = format!("touch '{}'; cat", touched.display());
        fs::write(cwd.join(".gitattributes"), "*.rs filter=probe diff=probe\n").unwrap();
        fs::write(cwd.join("src/new.rs"), "new\n").unwrap();
        for setting in ["filter.probe.clean", "filter.probe.process", "diff.probe.command", "diff.probe.textconv", "core.fsmonitor"] {
            git(&cwd, &["config", setting, &probe]);
        }
        git(&cwd, &["config", "filter.probe.required", "true"]);
        let hook = cwd.join(".git/hooks/post-index-change");
        fs::write(&hook, format!("#!/bin/sh\n{probe}\n")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(hook, fs::Permissions::from_mode(0o700)).unwrap();
        let scan = LiveScan::new(&tracker, Path::new("/nonexistent-frag-data"), &RUN, soon()).unwrap();
        let scratch = scan.dir.path().to_owned();
        assert!(scan.run(&tracker, 1, soon()).unwrap().iter().any(|file| file.patch.contains("+new")));
        assert!(!scratch.exists() && !touched.exists());
        tracker.tasks.get_mut(&1).unwrap().before = Some("invalid-ref".into());
        let scan = LiveScan::new(&tracker, Path::new("/nonexistent-frag-data"), &RUN, soon()).unwrap();
        let scratch = scan.dir.path().to_owned();
        assert!(scan.run(&tracker, 1, soon()).is_err());
        assert!(!scratch.exists() && !touched.exists());
    }

    #[test]
    fn an_edits_only_crew_shows_only_edited_files() {
        let (_dir, mut tracker, cwd) = fixture(Changes::Snapshots, (2, 1));
        assert!(tracker.edits_only);
        tracker.before_edit(1, &cwd.join("src/a.rs")).unwrap();
        tracker.before_edit(1, &cwd.join("gone.txt")).unwrap();
        change(&cwd);
        let files = LiveScan::new(&tracker, Path::new("/nonexistent-frag-data"), &RUN, soon()).unwrap().run(&tracker, 1, soon()).unwrap();
        assert_eq!(summary(&files, &cwd), [("gone.txt".into(), Some((0, 1))), ("src/a.rs".into(), Some((2, 1)))]);
    }

    #[test]
    fn limits_hold_for_size_count_and_time() {
        let (_dir, tracker, cwd) = fixture(Changes::Git, (2, 1));
        fs::write(cwd.join("big.bin"), vec![b'x'; 1024 * 1024 + 1]).unwrap();
        let scan = || LiveScan::new(&tracker, Path::new("/nonexistent-frag-data"), &RUN, soon()).unwrap();
        let files = scan().run(&tracker, 1, soon()).unwrap();
        assert!(files.len() == 1 && files[0].counts.is_none() && files[0].patch.contains("new file over 1 MB"));
        for n in 0..3 { fs::write(cwd.join(format!("n{n}")), "x").unwrap(); }
        assert!(scan().run(&tracker, 1, soon()).err().unwrap().to_string().contains("over 2 new files"));
        assert!(scan().run(&tracker, 1, Instant::now()).err().unwrap().to_string().contains("too long"));
        // A run that was stopped leaves nothing that breaks the next one.
        for n in 0..3 { fs::remove_file(cwd.join(format!("n{n}"))).unwrap(); }
        assert_eq!(scan().run(&tracker, 1, soon()).unwrap().len(), 1);
    }
}
