//! What a running task has changed so far, read without writing to the crew's repository or store.
//!
//! Git works on an index in a private temporary directory, and the blobs of new files go to an
//! object directory there. The engine can use the same repository at the same time.

use super::{LIST_FILES, Tracker, nul_paths};
use crate::crew::model::{Changes, TaskId};
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::os::unix::{ffi::{OsStrExt, OsStringExt}, process::CommandExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

/// A larger patch is not shown before the capture.
const MAX_OUTPUT: u64 = 8 * 1024 * 1024;

pub struct LiveFile {
    pub path: PathBuf,
    /// Added and removed lines; none for a binary file and for one Git does not read.
    pub counts: Option<(u64, u64)>,
    pub patch: String,
}

/// The temporary directory. It is kept between runs: its index remembers which files are unchanged.
pub struct LiveScan { dir: tempfile::TempDir }

/// Where a command's new objects go and come from.
#[derive(Clone, Copy, PartialEq)]
enum Objects {
    /// Reads the repository and the temporary objects.
    Read,
    /// Writes temporary objects. The repository's are out of reach, so not even a time changes there.
    Write,
}

impl LiveScan {
    pub fn new() -> Result<Self> {
        Ok(Self { dir: tempfile::Builder::new().prefix("frag-live-").tempdir()? })
    }

    /// The difference between the task's baseline and the files on disk: the files `end_task`
    /// would capture now.
    pub fn run(&mut self, tracker: &Tracker, task: TaskId, deadline: Instant) -> Result<Vec<LiveFile>> {
        let entry = tracker.tasks.get(&task).context("task has no changes")?;
        let before = entry.before.as_deref().context("no before ref")?;
        let objects = self.dir.path().join("objects");
        if objects.exists() { fs::remove_dir_all(&objects)?; }
        fs::create_dir(&objects)?;
        // Left by a run that was stopped.
        let _ = fs::remove_file(self.dir.path().join("index.lock"));
        let git = |args: &[&str], input: Option<&[u8]>, objects, root: Option<&Path>|
            self.git(tracker, args, input, objects, root, deadline);

        let index = self.dir.path().join("index");
        if !index.exists() && tracker.mode == Changes::Git {
            // The real index knows which files are unchanged: without it every file is read once.
            let real = git(&["rev-parse", "--git-path", "index"], None, Objects::Read, None)?;
            let real = tracker.cwd.join(OsStr::from_bytes(real.strip_suffix(b"\n").unwrap_or(&real)));
            let _ = fs::copy(real, &index);
        }
        if git(&["read-tree", "--reset", before], None, Objects::Read, None).is_err() {
            let _ = fs::remove_file(&index);
            git(&["read-tree", before], None, Objects::Read, None)?;
        }

        let mut large = Vec::new();
        let new: Vec<PathBuf> = if tracker.mode == Changes::Git {
            let names = git(LIST_FILES, None, Objects::Read, None)?;
            // A nested repository is listed as a directory.
            let (small, over): (Vec<_>, Vec<_>) = nul_paths(&names).filter(|path| !path.as_os_str().as_bytes().ends_with(b"/"))
                .map(Path::to_path_buf).partition(|path| fs::symlink_metadata(tracker.repo.join(path))
                    .is_ok_and(|meta| meta.len() <= tracker.max_bytes));
            large = over.into_iter().map(|path| tracker.repo.join(path)).filter(|path| fs::symlink_metadata(path).is_ok()).collect();
            ensure!(small.len() <= tracker.max_files, "over {} new files", tracker.max_files);
            small
        } else {
            let (files, _) = tracker.capture_files(|root| git(LIST_FILES, None, Objects::Read, Some(root)))?;
            let files: BTreeSet<PathBuf> = files.iter().map(|path| Ok(path.strip_prefix("/")?.to_path_buf())).collect::<Result<_>>()?;
            let names = git(&["ls-files", "-z"], None, Objects::Read, None)?;
            let known: BTreeSet<PathBuf> = nul_paths(&names).map(Path::to_path_buf).collect();
            // A capture leaves these out although they still exist.
            let dropped = known.difference(&files).filter(|path| fs::symlink_metadata(Path::new("/").join(path)).is_ok());
            let dropped = nul_list(dropped);
            if !dropped.is_empty() {
                git(&["update-index", "--force-remove", "-z", "--stdin"], Some(&dropped), Objects::Write, None)?;
            }
            files.difference(&known).cloned().collect()
        };
        // Remembers unchanged files. It fails when a file did change.
        let _ = git(&["update-index", "-q", "--refresh"], None, Objects::Read, None);
        ensure!(Instant::now() < deadline, "reading the files takes too long");
        if !new.is_empty() {
            // `--remove`: a file can be gone again since the listing.
            git(&["update-index", "--add", "--replace", "--remove", "-z", "--stdin"], Some(&nul_list(new.iter())), Objects::Write, None)?;
        }
        let big = format!("core.bigFileThreshold={}", tracker.max_bytes.max(1));
        let out = git(&["-c", &big, "diff", "--numstat", "--patch", "-z", "--no-ext-diff", "--no-textconv",
            "--no-color", "--src-prefix=a/", "--dst-prefix=b/", "--no-renames", "--ignore-submodules=dirty", before, "--"], None, Objects::Read, None)?;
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

    fn git(&self, tracker: &Tracker, args: &[&str], input: Option<&[u8]>, objects: Objects,
        root: Option<&Path>, deadline: Instant) -> Result<Vec<u8>> {
        let dir = self.dir.path();
        let mut cmd = tracker.command(root, false);
        // `scan-index` does not exist: the listing of a root sees every file as new, as a capture does.
        cmd.env("GIT_INDEX_FILE", dir.join(if root.is_some() { "scan-index" } else { "index" }))
            .env("GIT_OPTIONAL_LOCKS", "0").env("GIT_NO_LAZY_FETCH", "1").env("GIT_TERMINAL_PROMPT", "0")
            .args(["-c", "core.splitIndex=false", "-c", "core.untrackedCache=false"]);
        if objects == Objects::Write { cmd.env("GIT_OBJECT_DIRECTORY", dir.join("objects")); }
        else { cmd.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", dir.join("objects")); }
        // Files instead of pipes: nothing blocks, so the deadline holds.
        let (stdout, stderr) = (dir.join("out"), dir.join("err"));
        let stdin = match input {
            Some(bytes) => {
                let path = dir.join("in");
                fs::File::create(&path)?.write_all(bytes)?;
                Stdio::from(fs::File::open(path)?)
            }
            None => Stdio::null(),
        };
        let mut child = cmd.args(args).stdin(stdin).stdout(fs::File::create(&stdout)?).stderr(fs::File::create(&stderr)?)
            .process_group(0).spawn()?;
        let mut pause = Duration::from_millis(1);
        let status = loop {
            if let Some(status) = child.try_wait()? { break status; }
            let large = fs::metadata(&stdout).is_ok_and(|meta| meta.len() > 4 * MAX_OUTPUT);
            if large || Instant::now() >= deadline {
                // SAFETY: plain syscall on the group of a child that has not been waited for yet.
                unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL); }
                let _ = child.wait();
                bail!("{}", if large { "the changes are too large to show live" } else { "reading the files takes too long" });
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_millis(20));
        };
        ensure!(status.success(), "git: {}", fs::read_to_string(&stderr).unwrap_or_default().lines().next().unwrap_or("failed"));
        ensure!(args.first() == Some(&"ls-files") || fs::metadata(&stdout)?.len() <= MAX_OUTPUT, "the changes are too large to show live");
        Ok(fs::read(&stdout)?)
    }
}

fn nul_list<'a>(paths: impl Iterator<Item = &'a PathBuf>) -> Vec<u8> {
    let mut list = Vec::new();
    for path in paths {
        list.extend(path.as_os_str().as_bytes());
        list.push(0);
    }
    list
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

    fn git(dir: &Path, args: &[&str]) {
        let mut cmd = std::process::Command::new("git");
        super::super::clear_git_env(&mut cmd);
        let out = cmd.current_dir(dir).args(["-c", "user.name=F", "-c", "user.email=f@example.invalid", "-c", "commit.gpgsign=false"])
            .args(args).output().unwrap();
        assert!(out.status.success(), "{args:?} {}", String::from_utf8_lossy(&out.stderr));
    }

    fn fixture(mode: Changes, limits: (usize, u64)) -> (tempfile::TempDir, Tracker, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap().join("work");
        fs::create_dir_all(cwd.join("src")).unwrap();
        fs::write(cwd.join(".gitignore"), "*.log\n").unwrap();
        fs::write(cwd.join("src/a.rs"), "one\ntwo\n").unwrap();
        fs::write(cwd.join("gone.txt"), "bye\n").unwrap();
        fs::write(cwd.join("same.txt"), "same\n").unwrap();
        if mode == Changes::Git {
            git(&cwd, &["init", "-q", "-b", "main"]);
            git(&cwd, &["add", "."]);
            git(&cwd, &["commit", "-q", "-m", "Base"]);
        }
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
            let (_dir, mut tracker, cwd) = fixture(mode, (100, 1));
            change(&cwd);
            let repo = if mode == Changes::Git { cwd.clone() } else { tracker.repo.clone() };
            let before = (bytes(&repo), bytes(&cwd));
            let mut scan = LiveScan::new().unwrap();
            let files = scan.run(&tracker, 1, soon()).unwrap();
            assert_eq!(summary(&files, &cwd), [("copy.txt".into(), Some((1, 0))), ("empty".into(), Some((0, 0))),
                ("gone.txt".into(), Some((0, 1))), ("src/a.rs".into(), Some((2, 1))), ("src/new file.rs".into(), Some((1, 0)))], "{mode:?}");
            assert_eq!(files.len(), scan.run(&tracker, 1, soon()).unwrap().len());
            assert!(before == (bytes(&repo), bytes(&cwd)), "{mode:?}: the repository or the store changed");
            let shown = files.iter().map(|file| file.patch.as_str()).collect::<String>();
            // A run with the kept index sees a later edit and a file that is back.
            fs::write(cwd.join("gone.txt"), "bye\n").unwrap();
            fs::remove_file(cwd.join("empty")).unwrap();
            fs::write(cwd.join("src/a.rs"), "one\ntwo\n").unwrap();
            assert_eq!(scan.run(&tracker, 1, soon()).unwrap().len(), 2);
            change(&cwd);
            let stat = tracker.end_task(1, false).unwrap();
            assert_eq!(stat.files, files.iter().map(|file| file.path.clone()).collect::<Vec<_>>());
            assert_eq!(shown, tracker.diff(1, None).unwrap(), "{mode:?}");
        }
    }

    #[test]
    fn an_edits_only_crew_shows_only_edited_files() {
        let (_dir, mut tracker, cwd) = fixture(Changes::Snapshots, (2, 1));
        assert!(tracker.edits_only);
        tracker.before_edit(1, &cwd.join("src/a.rs")).unwrap();
        tracker.before_edit(1, &cwd.join("gone.txt")).unwrap();
        change(&cwd);
        let files = LiveScan::new().unwrap().run(&tracker, 1, soon()).unwrap();
        assert_eq!(summary(&files, &cwd), [("gone.txt".into(), Some((0, 1))), ("src/a.rs".into(), Some((2, 1)))]);
    }

    #[test]
    fn limits_hold_for_size_count_and_time() {
        let (_dir, tracker, cwd) = fixture(Changes::Git, (2, 1));
        fs::write(cwd.join("big.bin"), vec![b'x'; 1024 * 1024 + 1]).unwrap();
        let mut scan = LiveScan::new().unwrap();
        let files = scan.run(&tracker, 1, soon()).unwrap();
        assert!(files.len() == 1 && files[0].counts.is_none() && files[0].patch.contains("new file over 1 MB"));
        for n in 0..3 { fs::write(cwd.join(format!("n{n}")), "x").unwrap(); }
        assert!(scan.run(&tracker, 1, soon()).err().unwrap().to_string().contains("over 2 new files"));
        assert!(scan.run(&tracker, 1, Instant::now()).err().unwrap().to_string().contains("too long"));
        // A run that was stopped leaves nothing that breaks the next one.
        for n in 0..3 { fs::remove_file(cwd.join(format!("n{n}"))).unwrap(); }
        assert_eq!(scan.run(&tracker, 1, soon()).unwrap().len(), 1);
    }
}
