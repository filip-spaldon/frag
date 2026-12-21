//! The recorder on temporary homes, folders and repositories.

use super::*;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::process::Command;

struct Fixture { _dir: tempfile::TempDir, home: PathBuf, data: PathBuf }

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let (home, data) = (root.join("home"), root.join("data"));
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&data).unwrap();
    Fixture { _dir: dir, home, data }
}

impl Fixture {
    fn open(&self, cwd: &Path) -> Recorder { Recorder::open(cwd, &self.home, &self.data, "s1").unwrap() }

    fn folder(&self, files: &[(&str, &str)]) -> PathBuf {
        let folder = self.home.join("Work/notes");
        for (name, text) in files { put(&folder.join(name), text); }
        folder
    }

    /// A repository on `main` with one commit, and a branch `other` one commit further.
    fn repo(&self) -> PathBuf {
        let repo = self.home.join("Projects/app");
        for (name, text) in [("a.txt", "a\n"), ("b.txt", "b\n"), ("other.txt", "one\n"), ("src/lib.rs", "fn a() {}\n"), (".gitignore", "*.log\n")] {
            put(&repo.join(name), text);
        }
        git(&repo, &["init", "-q", "-b", "main"]);
        commit(&repo, "first");
        git(&repo, &["switch", "-qc", "other"]);
        put(&repo.join("other.txt"), "two\n");
        put(&repo.join("more.txt"), "more\n");
        commit(&repo, "second");
        git(&repo, &["switch", "-q", "main"]);
        repo
    }
}

fn put(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let mut cmd = Command::new("git");
    crate::git::clear_git_env(&mut cmd);
    let output = cmd.current_dir(cwd).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "protocol.file.allow=always"]).args(args).output().unwrap();
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap().trim_end().to_owned()
}

fn commit(repo: &Path, title: &str) {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", title]);
}

/// Runs one allowed action of a job.
fn act(recorder: &mut Recorder, job: JobId, paths: &[PathBuf], work: impl FnOnce()) {
    recorder.before(job, paths).unwrap();
    work();
    recorder.after(job, paths).unwrap();
}

fn whole_job(recorder: &mut Recorder, job: JobId, paths: &[PathBuf], work: impl FnOnce()) -> (Vec<ChangedFile>, Vec<RefMove>) {
    recorder.begin(job).unwrap();
    act(recorder, job, paths, work);
    recorder.end(job).unwrap()
}

fn names(root: &Path, files: &[ChangedFile]) -> Vec<String> {
    files.iter().map(|file| format!("{} {}", file.status, file.path.strip_prefix(root).unwrap_or(&file.path).display())).collect()
}

fn refs(moves: &[RefMove]) -> Vec<&str> { moves.iter().map(|moved| moved.name.as_str()).collect() }

fn diff(recorder: &Recorder, job: JobId, path: &Path) -> String { recorder.diff(Some(job), Some(path), 0, usize::MAX).unwrap() }

/// Every file below `folder` with its content.
fn content(folder: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    for entry in fs::read_dir(folder).unwrap().flatten() {
        if entry.file_type().unwrap().is_dir() { out.extend(content(&entry.path())); }
        else { out.push((entry.path(), fs::read(entry.path()).unwrap_or_default())); }
    }
    out.sort();
    out
}

#[test]
fn works_with_a_dirty_tree_on_the_current_branch() {
    let f = fixture();
    let repo = f.repo();
    put(&repo.join("a.txt"), "a\nuser\n");
    put(&repo.join("staged.txt"), "staged\n");
    git(&repo, &["add", "staged.txt"]);
    put(&repo.join("notes.md"), "mine\n");
    let status = git(&repo, &["status", "--porcelain"]);
    let before = content(&repo.join(".git"));
    let mut recorder = f.open(&repo.join("src"));
    let (files, moves) = whole_job(&mut recorder, 1, &[repo.join("a.txt")], || {
        put(&repo.join("a.txt"), "a\nuser\ncrew\n");
        put(&repo.join("src/new.rs"), "one\ntwo\n");
        put(&repo.join("debug.log"), "ignored\n");
        fs::remove_file(repo.join("b.txt")).unwrap();
        fs::set_permissions(repo.join("src/lib.rs"), fs::Permissions::from_mode(0o755)).unwrap();
    });
    assert_eq!(names(&repo, &files), ["M a.txt", "D b.txt", "M src/lib.rs", "A src/new.rs"], "ignored and older changes are left out");
    assert_eq!(files.iter().map(|file| (file.added, file.removed)).collect::<Vec<_>>(), [(1, 0), (0, 1), (0, 0), (2, 0)]);
    assert!(files.iter().all(|file| file.named && file.undo == Undo::No("use git".into())));
    assert!(moves.is_empty());
    let text = diff(&recorder, 1, &repo.join("a.txt"));
    assert!(text.contains("--- a/a.txt") && text.contains("\n user\n+crew\n"), "{text}");
    assert_eq!(recorder.undo(1, &repo.join("a.txt")).unwrap_err().to_string(), "use git");
    assert!(before == content(&repo.join(".git")), "nothing in .git changed, also not the index");
    assert_eq!(git(&repo, &["branch", "--show-current"]), "main");
    fs::remove_file(repo.join("src/new.rs")).unwrap();
    git(&repo, &["checkout", "-q", "b.txt", "src/lib.rs"]);
    assert_eq!(git(&repo, &["status", "--porcelain"]), status);
}

#[test]
fn commit_tag_and_fast_forward_are_refs_not_files() {
    let f = fixture();
    let repo = f.repo();
    let mut recorder = f.open(&repo);
    let (files, moves) = whole_job(&mut recorder, 1, &[], || {
        put(&repo.join("a.txt"), "crew\n");
        commit(&repo, "crew");
        git(&repo, &["tag", "v1"]);
        put(&repo.join("b.txt"), "later\n");
    });
    assert_eq!(names(&repo, &files), ["M a.txt", "M b.txt"]);
    assert_eq!(refs(&moves), ["refs/heads/main", "refs/tags/v1"]);
    assert_eq!((moves[0].to.as_deref(), &moves[1].from), (Some(git(&repo, &["rev-parse", "main"]).as_str()), &None));
    assert!(diff(&recorder, 1, &repo.join("a.txt")).contains("-a\n+crew\n"));

    // The user's change goes along into the branch, and into a commit of the job.
    let (files, moves) = whole_job(&mut recorder, 2, &[], || {
        git(&repo, &["switch", "-q", "other"]);
        put(&repo.join("other.txt"), "three\n");
        git(&repo, &["commit", "-qam", "on the other branch"]);
    });
    assert_eq!(names(&repo, &files), ["M other.txt"], "not the difference of the branches");
    assert!(diff(&recorder, 2, &repo.join("other.txt")).contains("-two\n+three\n"));
    assert_eq!(refs(&moves), ["HEAD", "refs/heads/other"]);
    assert_eq!((moves[0].from.as_deref(), moves[0].to.as_deref()), (Some("refs/heads/main"), Some("refs/heads/other")));

    // A commit on a branch the job left again still counts.
    let (files, _) = whole_job(&mut recorder, 3, &[], || {
        put(&repo.join("more.txt"), "even more\n");
        commit(&repo, "one more");
        git(&repo, &["switch", "-q", "main"]);
    });
    assert_eq!(names(&repo, &files), ["M more.txt"]);

    let (files, moves) = whole_job(&mut recorder, 4, &[], || {
        put(&repo.join("a.txt"), "amended\n");
        git(&repo, &["commit", "-qa", "--amend", "--no-edit"]);
    });
    assert_eq!((names(&repo, &files), refs(&moves)), (vec!["M a.txt".into()], vec!["refs/heads/main"]));
}

#[test]
fn fast_forward_lists_only_the_jobs_own_files() {
    let f = fixture();
    let repo = f.repo();
    put(&repo.join("b.txt"), "the user's\n");
    let mut recorder = f.open(&repo);
    let (files, moves) = whole_job(&mut recorder, 1, &[], || {
        git(&repo, &["merge", "-q", "--ff-only", "other"]);
        put(&repo.join("more.txt"), "crew\n");
    });
    assert_eq!((names(&repo, &files), refs(&moves)), (vec!["M more.txt".into()], vec!["refs/heads/main"]));
    let (files, _) = whole_job(&mut recorder, 2, &[], || { git(&repo, &["checkout", "-q", "b.txt"]); });
    assert_eq!(names(&repo, &files), ["M b.txt"], "a user's change that is gone is a change");
    assert!(diff(&recorder, 2, &repo.join("b.txt")).contains("-the user's\n+b\n"));
}

#[test]
fn works_without_commits_and_in_a_worktree() {
    let f = fixture();
    let fresh = f.home.join("fresh");
    put(&fresh.join("old.txt"), "old\n");
    git(&fresh, &["init", "-q", "-b", "main"]);
    let mut recorder = f.open(&fresh);
    let (files, moves) = whole_job(&mut recorder, 1, &[], || {
        put(&fresh.join("new.txt"), "new\n");
        commit(&fresh, "first");
        put(&fresh.join("old.txt"), "changed\n");
    });
    assert_eq!((names(&fresh, &files), refs(&moves)), (vec!["A new.txt".into(), "M old.txt".into()], vec!["refs/heads/main"]));

    let repo = f.repo();
    let tree = f.home.join("Work/tree");
    git(&repo, &["worktree", "add", "-q", "-b", "side", tree.to_str().unwrap()]);
    let mut recorder = Recorder::open(&tree, &f.home, &f.data, "s2").unwrap();
    let (files, moves) = whole_job(&mut recorder, 1, &[], || {
        put(&tree.join("a.txt"), "side\n");
        commit(&tree, "side");
        put(&repo.join("b.txt"), "elsewhere\n");
        commit(&repo, "somebody else in the main folder");
    });
    assert_eq!(names(&tree, &files), ["M a.txt"]);
    assert_eq!(refs(&moves), ["refs/heads/main", "refs/heads/side"]);
}

#[test]
fn submodules_show_their_commit_and_the_files_named() {
    let f = fixture();
    let (repo, library) = (f.repo(), f.home.join("library"));
    put(&library.join("lib.c"), "int a;\n");
    git(&library, &["init", "-q", "-b", "main"]);
    commit(&library, "library");
    git(&repo, &["submodule", "--quiet", "add", library.to_str().unwrap(), "lib"]);
    commit(&repo, "with a library");
    let mut recorder = f.open(&repo);
    let file = repo.join("lib/lib.c");
    let (files, _) = whole_job(&mut recorder, 1, std::slice::from_ref(&file), || put(&file, "int b;\n"));
    assert_eq!(names(&repo, &files), ["M lib/lib.c"]);
    assert!(diff(&recorder, 1, &file).contains("-int a;\n+int b;\n"));
    let (files, _) = whole_job(&mut recorder, 2, &[], || { git(&repo.join("lib"), &["commit", "-qam", "b"]); });
    assert_eq!(names(&repo, &files), ["M lib"]);
    assert!(diff(&recorder, 2, &repo.join("lib")).contains("+Subproject commit"));
    let (files, _) = whole_job(&mut recorder, 3, &[], || put(&repo.join("lib/new.c"), "int c;\n"));
    assert_eq!(names(&repo, &files), ["M lib"], "a change nobody named inside is at least told");
}

#[test]
fn undo_refuses_a_file_someone_else_touched() {
    let f = fixture();
    let folder = f.folder(&[("after.txt", "old\n"), ("between.txt", "old\n"), ("fine.txt", "old\n")]);
    let (after, between, fine) = (folder.join("after.txt"), folder.join("between.txt"), folder.join("fine.txt"));
    let mut recorder = f.open(&folder);
    recorder.begin(1).unwrap();
    for file in [&after, &between, &fine] { act(&mut recorder, 1, std::slice::from_ref(file), || put(file, "crew\n")); }
    put(&between, "crew\nuser\n");
    act(&mut recorder, 1, std::slice::from_ref(&between), || put(&between, "crew\nuser\ncrew again\n"));
    let (files, _) = recorder.end(1).unwrap();
    assert_eq!(names(&folder, &files), ["M after.txt", "M between.txt", "M fine.txt"]);
    assert!(matches!(&files[1].undo, Undo::No(why) if why.contains("someone else")), "{files:?}");
    assert!(recorder.undo(1, &between).unwrap_err().to_string().contains("someone else"));
    put(&after, "user\n");
    assert!(recorder.undo(1, &after).unwrap_err().to_string().contains("changed"));
    assert_eq!((fs::read(&after).unwrap(), fs::read(&between).unwrap()), (b"user\n".to_vec(), b"crew\nuser\ncrew again\n".to_vec()));
    recorder.undo(1, &fine).unwrap();
    assert_eq!(fs::read(&fine).unwrap(), b"old\n");
    assert!(recorder.undo(1, &fine).is_err(), "it is undone already");
    assert!(recorder.undo(1, &folder.join("none.txt")).unwrap_err().to_string().contains("did not change"));
}

#[test]
fn undo_puts_back_a_save_that_comes_in_the_middle() {
    let f = fixture();
    let file = f.home.join("a.txt");
    for old in [Some((0o644, b"old".to_vec())), None] {
        put(&file, "crew");
        let mut calls = 0;
        let result = store::restore(&file, old, |path| {
            calls += 1;
            let same = fs::read(path)? == b"crew";
            if calls == 1 { fs::write(&file, "user")?; }
            anyhow::ensure!(same, "changed");
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!((calls, fs::read(&file).unwrap()), (2, b"user".to_vec()));
        assert_eq!(fs::read_dir(&f.home).unwrap().count(), 1, "no temporary file is left");
    }
}

#[test]
fn edit_saved_before_the_command_ended_is_shown() {
    let f = fixture();
    let folder = f.folder(&[("a.txt", "old\n"), ("b.txt", "old\n"), ("c.txt", "old\n")]);
    let (command, tool, clean) = (folder.join("a.txt"), folder.join("b.txt"), folder.join("c.txt"));
    let mut recorder = f.open(&folder);
    recorder.begin(1).unwrap();
    act(&mut recorder, 1, std::slice::from_ref(&command), || put(&command, "old\ncrew\nuser\n"));
    for (file, text) in [(&tool, "old\ncrew\nuser\n"), (&clean, "old\ncrew\n")] {
        recorder.before(1, std::slice::from_ref(file)).unwrap();
        put(file, text);
        recorder.wrote(1, file, b"old\ncrew\n").unwrap();
    }
    let (files, _) = recorder.end(1).unwrap();
    assert!(matches!(&files[0].undo, Undo::Ask(why) if why.contains("others may have written")), "{files:?}");
    assert!(diff(&recorder, 1, &command).contains(" old\n+crew\n+user\n"), "all that undo would take away");
    assert!(matches!(&files[1].undo, Undo::No(why) if why.contains("someone else")), "{files:?}");
    let text = diff(&recorder, 1, &tool);
    assert!(text.contains("+crew\n") && !text.contains("user"), "only what the agent wrote: {text}");
    assert_eq!(files[2].undo, Undo::Yes);
    recorder.undo(1, &command).unwrap();
    assert_eq!(fs::read(&command).unwrap(), b"old\n");
}

#[test]
fn undo_restores_mode_and_deleted_files() {
    let f = fixture();
    let folder = f.folder(&[("run.sh", "old\n"), ("sub/gone.txt", "gone\n"), ("mode", "same\n")]);
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let (run, gone, only, new) = (folder.join("run.sh"), folder.join("sub/gone.txt"), folder.join("mode"), folder.join("new"));
    fs::set_permissions(&run, fs::Permissions::from_mode(0o750)).unwrap();
    fs::set_permissions(&gone, fs::Permissions::from_mode(0o640)).unwrap();
    let mut recorder = f.open(&folder);
    let (files, _) = whole_job(&mut recorder, 1, &[], || {
        put(&run, "crew\n");
        fs::set_permissions(&run, fs::Permissions::from_mode(0o600)).unwrap();
        fs::remove_dir_all(folder.join("sub")).unwrap();
        fs::set_permissions(&only, fs::Permissions::from_mode(0o755)).unwrap();
        put(&new, "new\n");
    });
    assert_eq!(names(&folder, &files), ["M mode", "A new", "M run.sh", "D sub/gone.txt"]);
    for file in &files { recorder.undo(1, &file.path).unwrap(); }
    assert_eq!((fs::read(&run).unwrap(), mode(&run)), (b"old\n".to_vec(), 0o750));
    assert_eq!((fs::read(&gone).unwrap(), mode(&gone)), (b"gone\n".to_vec(), 0o640));
    assert_eq!((mode(&only) & 0o100, new.exists()), (0, false));
    let (files, _) = whole_job(&mut recorder, 2, &[], || {});
    assert!(files.is_empty(), "the undo is no change of the next job: {files:?}");
}

#[test]
fn a_symlink_that_moved_is_refused() {
    let f = fixture();
    let folder = f.folder(&[("one/a.txt", "old\n"), ("two/a.txt", "crew\n")]);
    let link = folder.join("current");
    symlink(folder.join("one"), &link).unwrap();
    let mut recorder = f.open(&folder);
    let file = link.join("a.txt");
    let (files, _) = whole_job(&mut recorder, 1, std::slice::from_ref(&file), || put(&file, "crew\n"));
    assert_eq!(names(&folder, &files), ["M one/a.txt"], "under its real path, once");
    fs::remove_file(&link).unwrap();
    symlink(folder.join("two"), &link).unwrap();
    assert!(recorder.undo(1, &file).unwrap_err().to_string().contains("did not change"));
    fs::rename(folder.join("one"), folder.join("three")).unwrap();
    symlink(folder.join("three"), folder.join("one")).unwrap();
    assert!(recorder.undo(1, &folder.join("one/a.txt")).is_err());
    assert_eq!(fs::read(folder.join("three/a.txt")).unwrap(), b"crew\n");
    let (files, _) = whole_job(&mut recorder, 2, std::slice::from_ref(&link), || {
        fs::remove_file(&link).unwrap();
        symlink("three", &link).unwrap();
    });
    assert_eq!(names(&folder, &files), ["M current"], "a link is a change of its own");
    assert!(recorder.undo(2, &link).unwrap_err().to_string().contains("link"));
}

#[test]
fn big_folder_captures_the_touched_subfolder() {
    let f = fixture();
    let folder = f.folder(&[("small/a.txt", "a\n"), ("small/b.txt", "b\n"), ("top.txt", "top\n")]);
    for n in 0..60 { put(&folder.join(format!("big/{n}")), "x\n"); }
    let mut recorder = f.open(&folder);
    recorder.max_files = 50;
    recorder.begin(1).unwrap();
    assert!(!f.data.join("snapshots/places.git/objects/pack").read_dir().is_ok_and(|mut dir| dir.next().is_some()));
    act(&mut recorder, 1, &[folder.join("small/a.txt")], || {
        put(&folder.join("small/a.txt"), "crew\n");
        put(&folder.join("small/b.txt"), "not named\n");
        put(&folder.join("big/1"), "nobody sees this\n");
    });
    act(&mut recorder, 1, &[folder.join("big/2")], || put(&folder.join("big/2"), "named\n"));
    let (files, _) = recorder.end(1).unwrap();
    assert_eq!(names(&folder, &files), ["M big/2", "M small/a.txt", "M small/b.txt"]);
    let (files, _) = whole_job(&mut recorder, 2, &[], || put(&folder.join("small/new.txt"), "new\n"));
    assert_eq!(names(&folder, &files), ["A small/new.txt"], "the subfolder stays captured");
}

#[test]
fn a_restored_recorder_goes_on() {
    let f = fixture();
    let folder = f.folder(&[("a.txt", "a\n"), ("b.txt", "b\n"), ("c.txt", "c\n")]);
    let mut recorder = f.open(&folder);
    recorder.begin(1).unwrap();
    act(&mut recorder, 1, &[folder.join("a.txt")], || put(&folder.join("a.txt"), "one\n"));
    recorder.before(1, &[folder.join("b.txt")]).unwrap();
    put(&folder.join("b.txt"), "two\n");
    put(&folder.join("c.txt"), "three\n");
    let saved = serde_json::to_string(&recorder).unwrap();
    let mut recorder: Recorder = serde_json::from_str(&saved).unwrap();
    let (files, _) = recorder.end(1).unwrap();
    assert_eq!(names(&folder, &files), ["M a.txt", "M b.txt", "M c.txt"]);
    let mut recorder: Recorder = serde_json::from_str(&serde_json::to_string(&recorder).unwrap()).unwrap();
    recorder.undo(1, &folder.join("a.txt")).unwrap();
    let (files, _) = whole_job(&mut recorder, 2, &[], || put(&folder.join("b.txt"), "four\n"));
    assert_eq!(names(&folder, &files), ["M b.txt"]);
    assert!(recorder.begin(2).is_err() && recorder.end(2).is_err() && recorder.before(3, &[]).is_err());
}

#[test]
fn diff_pages_and_spans_jobs() {
    let f = fixture();
    let folder = f.folder(&[("a.txt", "a\n"), ("b.txt", "b\n")]);
    let mut recorder = f.open(&folder);
    whole_job(&mut recorder, 1, &[], || put(&folder.join("a.txt"), "\u{e1}\n"));
    put(&folder.join("b.txt"), "the user's\n");
    whole_job(&mut recorder, 2, &[], || put(&folder.join("a.txt"), "last\n"));
    let all = recorder.diff(None, None, 0, usize::MAX).unwrap();
    assert!(all.contains("-a\n+last\n") && !all.contains("b.txt"), "the net change of the files the jobs changed: {all}");
    let whole = recorder.diff(Some(1), None, 0, usize::MAX).unwrap();
    assert!(whole.contains(&format!("+++ {}", folder.join("a.txt").display())), "{whole}");
    let (mut pages, mut offset) = (String::new(), 0);
    loop {
        let page = recorder.diff(Some(1), None, offset, 7).unwrap();
        if page.is_empty() { break; }
        offset += page.len();
        pages.push_str(&page);
    }
    assert_eq!(pages, whole);
    assert!(recorder.diff(Some(1), Some(Path::new("b.txt")), 0, 100).unwrap().is_empty());
    assert!(recorder.diff(Some(7), None, 0, 100).is_err());
}
