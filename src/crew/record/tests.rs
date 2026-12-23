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
    fn paths(&self) -> Paths {
        let mut paths = Paths::with_home(&self.home);
        paths.data_dir = self.data.clone();
        paths
    }

    fn open(&self, cwd: &Path) -> Recorder { Recorder::open(cwd, &self.paths(), "s1").unwrap() }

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
    let mut recorder = Recorder::open(&tree, &f.paths(), "s2").unwrap();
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
    git(&repo.join("lib"), &["config", "status.showUntrackedFiles", "no"]);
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
    whole_job(&mut recorder, 3, &[], || put(&folder.join("b.txt"), "crew\n"));
    recorder.diff(None, Some(&folder.join("a.txt")), 0, 100).unwrap();
    let kept = recorder.outside().diff(&recorder.reference("all"), None).unwrap();
    assert!(kept.contains("b.txt"), "a diff of one file leaves the shared snapshot whole");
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

/// Every object in frag's repositories, reachable or not.
fn stored(f: &Fixture) -> String {
    let mut out = String::new();
    let sessions = fs::read_dir(f.data.join("snapshots")).unwrap().flatten().map(|entry| entry.path().join("project.git"));
    for dir in sessions.chain([f.data.join("snapshots/places.git")]).filter(|dir| dir.is_dir()) {
        // The objects of the user's repository do not count.
        let (alternates, aside) = (dir.join("objects/info/alternates"), dir.join("aside"));
        let project = fs::rename(&alternates, &aside).is_ok();
        let objects = Command::new("git").arg("--git-dir").arg(&dir).args(["cat-file", "--batch-all-objects", "--batch"]).output().unwrap();
        out.push_str(&String::from_utf8_lossy(&objects.stdout));
        if project { fs::rename(&aside, &alternates).unwrap(); }
    }
    out
}

#[test]
fn keybinding_change_is_shown_like_git() {
    let f = fixture();
    let file = f.home.join(".config/hypr/bindings.lua");
    put(&file, "one\ntwo\n");
    put(&f.home.join(".config/hypr/other.lua"), "other\n");
    let mut recorder = f.open(&f.home);
    let (files, moves) = whole_job(&mut recorder, 1, std::slice::from_ref(&file), || put(&file, "one\n2\n"));
    assert_eq!((names(&f.home, &files), moves.len()), (vec!["M .config/hypr/bindings.lua".into()], 0));
    assert_eq!((files[0].named, files[0].added, files[0].removed), (true, 1, 1));
    let text = recorder.diff(Some(1), None, 0, usize::MAX).unwrap();
    assert!(text.contains(&format!("--- {0}\n+++ {0}\n@@ -1,2 +1,2 @@\n one\n-two\n+2\n", file.display())), "{text}");
    recorder.undo(1, Path::new(".config/hypr/bindings.lua")).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"one\ntwo\n");
}

#[test]
fn script_that_names_nothing() {
    let f = fixture();
    let (config, plain) = (f.home.join(".config/app/a.conf"), f.home.join("notes/a.txt"));
    for file in [&config, &plain, &f.home.join(".profile"), &f.home.join(".config/chromium/Default/Preferences")] { put(file, "old\n"); }
    let mut recorder = f.open(&f.home);
    let (files, _) = whole_job(&mut recorder, 1, &[], || {
        put(&config, "new\n");
        put(&plain, "new\n");
        put(&f.home.join(".profile"), "new\n");
        put(&f.home.join(".config/chromium/Default/Preferences"), "new\n");
        put(&f.home.join(".config/app/Cache/x"), "new\n");
        put(&f.home.join(".local/bin/tool"), "tool\n");
    });
    assert_eq!(names(&f.home, &files), ["M .config/app/a.conf", "A .local/bin/tool", "M .profile", "M notes/a.txt"]);
    assert_eq!(files.iter().map(|file| file.named).collect::<Vec<_>>(), [false, false, false, true], "places are 'also changed'");
    assert!(diff(&recorder, 1, &config).contains("-old\n+new\n"));
    assert!(matches!(&files[0].undo, Undo::Ask(why) if why.contains("did not name")));
}

#[test]
fn from_a_git_project() {
    let f = fixture();
    let repo = f.repo();
    let (named, other) = (f.home.join(".config/app/named.conf"), f.home.join(".config/app/other.conf"));
    for file in [&named, &other] { put(file, "old content\n"); }
    put(&f.home.join(".config/app/quiet.conf"), "never touched\n");
    let mut recorder = f.open(&repo);
    let (files, _) = whole_job(&mut recorder, 1, std::slice::from_ref(&named), || {
        put(&named, "named content\n");
        put(&other, "other content\n");
        put(&repo.join("a.txt"), "project\n");
    });
    assert_eq!(names(&f.home, &files), ["M .config/app/named.conf", "M .config/app/other.conf", "M Projects/app/a.txt"]);
    assert_eq!(files.iter().map(|file| file.named).collect::<Vec<_>>(), [true, false, true]);
    assert!(matches!(files[1].undo, Undo::No(_)));
    let text = recorder.diff(Some(1), None, 0, usize::MAX).unwrap();
    assert!(text.contains("-old content\n+named content\n") && text.contains("+project\n"), "{text}");
    assert!(text.contains(&format!("M {}: ", other.display())) && !text.contains("other content"), "{text}");
    let stored = stored(&f);
    assert!(stored.contains("named content") && !stored.contains("other content") && !stored.contains("never touched"));
    recorder.undo(1, &named).unwrap();
    assert_eq!(fs::read(&named).unwrap(), b"old content\n");
}

#[test]
fn new_script_in_a_system_folder() {
    let f = fixture();
    let system = f.home.parent().unwrap().join("usr-local-bin");
    fs::create_dir(&system).unwrap();
    let script = system.join("tool");
    let mut recorder = f.open(&f.repo());
    let line = format!("install -m755 a.txt {}", script.display());
    let paths = paths::paths_in_command(&line, &f.home.join("Projects/app"), &f.home);
    let (files, _) = whole_job(&mut recorder, 1, &paths, || put(&script, "#!/bin/sh\necho hi\n"));
    assert_eq!(names(&system, &files), ["A tool"]);
    assert_eq!((files[0].added, files[0].named), (2, true));
    assert!(diff(&recorder, 1, &script).contains("+#!/bin/sh\n+echo hi\n"));
    recorder.undo(1, &script).unwrap();
    assert!(!script.exists());
}

#[test]
fn symlinked_config_folder() {
    let f = fixture();
    let real = f.home.join("dots/hypr/bindings.lua");
    put(&real, "old\n");
    put(&f.home.join("dots/bashrc"), "old\n");
    fs::create_dir_all(f.home.join(".config")).unwrap();
    symlink(f.home.join("dots/hypr"), f.home.join(".config/hypr")).unwrap();
    symlink("dots/bashrc", f.home.join(".bashrc")).unwrap();
    let link = f.home.join(".config/hypr/bindings.lua");
    let notes = f.folder(&[("a.txt", "a\n")]);
    for (session, cwd) in [("home", &f.home), ("notes", &notes)] {
        let mut recorder = Recorder::open(cwd, &f.paths(), session).unwrap();
        let (files, _) = whole_job(&mut recorder, 1, std::slice::from_ref(&link), || {
            put(&link, "new\n");
            put(&f.home.join(".bashrc"), "new\n");
        });
        assert_eq!(names(&f.home, &files), ["M dots/bashrc", "M dots/hypr/bindings.lua"], "once, under the real path");
        assert_eq!(files.iter().map(|file| file.named).collect::<Vec<_>>(), [false, true]);
        recorder.undo(1, &link).unwrap();
        recorder.undo(1, &f.home.join(".bashrc")).unwrap();
        assert_eq!((fs::read(&real).unwrap(), fs::read(f.home.join("dots/bashrc")).unwrap()), (b"old\n".to_vec(), b"old\n".to_vec()));
        assert!(f.home.join(".config/hypr").is_symlink() && f.home.join(".bashrc").is_symlink());
    }
}

#[test]
fn secret_files_have_no_content() {
    let f = fixture();
    let repo = f.repo();
    put(&repo.join(".env"), "HUNTER=committed\n");
    put(&repo.join("config.txt"), "API_KEY=hunter2-committed-1\n");
    commit(&repo, "with secrets");
    let secret = |n: u32| format!("API_KEY=hunter2-abcdefgh-{n}\n");
    let home = |name: &str| f.home.join(name);
    for name in [".netrc", ".config/app/token.json", ".config/app/notes.txt"] { put(&home(name), &format!("{}HUNTER\n", secret(1))); }
    put(&home(".config/app/later.txt"), "harmless\n");
    symlink(home(".netrc"), home(".config/app/link")).unwrap();
    for (session, cwd) in [("home", f.home.clone()), ("repo", repo.clone())] {
        let mut recorder = Recorder::open(&cwd, &f.paths(), session).unwrap();
        let mut paths: Vec<_> = [".netrc", ".config/app/token.json", ".config/app/notes.txt", ".config/app/later.txt", ".config/app/link"].map(home).into();
        paths.extend([".env", "config.txt", "new.pem"].map(|name| repo.join(name)));
        let (files, _) = whole_job(&mut recorder, 1, &paths, || {
            for path in &paths { put(path, &format!("{}HUNTER {session}\n", secret(2))); }
            put(&repo.join("config.txt"), &format!("clean for {session}\n"));
        });
        let listed = names(&f.home, &files);
        for name in ["M .netrc", "M .config/app/token.json", "M .config/app/notes.txt", "M .config/app/later.txt"] {
            assert!(listed.contains(&name.to_owned()), "{session}: no {name} in {listed:?}");
        }
        assert!(files.iter().any(|file| file.path == repo.join(".env")) && files.iter().any(|file| file.path == repo.join("new.pem")));
        for file in files.iter().filter(|file| !file.path.ends_with("config.txt")) {
            // Its old content was no secret, so that one can come back.
            let back = file.path.ends_with("later.txt") && matches!(file.undo, Undo::Ask(_));
            assert!((matches!(file.undo, Undo::No(_)) || back) && file.added + file.removed == 0, "{file:?}");
        }
        let text = recorder.diff(Some(1), None, 0, usize::MAX).unwrap() + &recorder.diff(None, None, 0, usize::MAX).unwrap();
        assert!(text.contains(".netrc: it may hold a secret") && !text.contains("hunter2") && !text.contains("HUNTER"), "{text}");
        assert!(!serde_json::to_string(&recorder).unwrap().contains("hunter2"));
        for name in [".env", "config.txt"] { git(&repo, &["checkout", "-q", name]); }
        fs::remove_file(repo.join("new.pem")).unwrap();
        put(&home(".config/app/later.txt"), "harmless\n");
    }
    for _ in 0..2 {
        let stored = stored(&f);
        assert!(stored.contains("harmless") && !stored.contains("hunter2") && !stored.contains("HUNTER"));
        f.open(&repo);
    }
}

#[test]
fn refused_action_stores_nothing() {
    let f = fixture();
    let outside = f.home.join("letters/a.txt");
    put(&outside, "private words\n");
    let mut recorder = f.open(&f.repo());
    recorder.begin(1).unwrap();
    // The user said no: the runner calls neither `before` nor `after`.
    assert!(recorder.end(1).unwrap().0.is_empty());
    assert!(!stored(&f).contains("private words"));
}

#[test]
fn prune_waits_for_a_capture_of_another_crew() {
    let f = fixture();
    let repo = f.repo();
    let file = f.home.join(".config/a.conf");
    put(&file, "first\n");
    let mut recorder = f.open(&f.home);
    whole_job(&mut recorder, 1, &[], || put(&file, "second\n"));
    let store = recorder.outside();
    let lock = store.lock().unwrap();
    let (done, opened) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(|| { Recorder::open(&repo, &f.paths(), "s2").unwrap(); done.send(()).unwrap(); });
        put(&f.home.join("new"), "in the middle of a capture\n");
        let dir = store.dir.to_str().unwrap();
        let id = git(&f.home, &["--git-dir", dir, "hash-object", "-w", "new"]);
        assert!(opened.recv_timeout(std::time::Duration::from_millis(300)).is_err(), "the prune waits");
        git(&f.home, &["--git-dir", dir, "update-ref", "refs/frag/s1/blob", &id]);
        drop(lock);
        opened.recv_timeout(std::time::Duration::from_secs(20)).unwrap();
    });
    assert!(stored(&f).contains("in the middle of a capture"));
}

#[test]
fn snapshots_are_deleted_after_30_days() {
    let f = fixture();
    let file = f.home.join(".config/a.conf");
    put(&file, "first words\n");
    let mut recorder = f.open(&f.home);
    whole_job(&mut recorder, 1, &[], || put(&file, "second words\n"));
    let dir = f.data.join("snapshots/places.git");
    let age = |name: &str| {
        let tree = git(&f.home, &["--git-dir", dir.to_str().unwrap(), "rev-parse", &format!("{name}^{{tree}}")]);
        let mut cmd = Command::new("git");
        cmd.arg("--git-dir").arg(&dir).args(["-c", "user.name=t", "-c", "user.email=t@t", "commit-tree", &tree, "-m", "old"]);
        let old = cmd.env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z").output().unwrap().stdout;
        git(&f.home, &["--git-dir", dir.to_str().unwrap(), "update-ref", name, String::from_utf8(old).unwrap().trim()]);
    };
    for name in ["live", "1/before", "1/after"] { age(&format!("refs/frag/s1/{name}")); }
    let old = f.data.join("snapshots/s0");
    put(&old.join("seen.json"), "{}");
    let long_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(31 * 24 * 3600);
    let foreign = f.data.join("snapshots/74e9c5.git");
    fs::create_dir_all(&foreign).unwrap();
    for folder in [&old, &foreign] { fs::File::open(folder).unwrap().set_modified(long_ago).unwrap(); }
    assert!(stored(&f).contains("first words"));
    Recorder::open(&f.home, &f.paths(), "s2").unwrap();
    assert!(!stored(&f).contains("words") && !old.exists() && f.data.join("snapshots/s1").exists());
    assert!(foreign.exists(), "the old crews' snapshots are not this recorder's to delete");
    assert!(format!("{:#}", recorder.diff(Some(1), None, 0, 100).unwrap_err()).contains("30 days"));
    assert!(format!("{:#}", recorder.undo(1, &file).unwrap_err()).contains("30 days"));
    let (files, _) = whole_job(&mut recorder, 2, &[], || put(&file, "third words\n"));
    assert_eq!(names(&f.home, &files), ["M .config/a.conf"], "the crew goes on with a new snapshot");
    assert!(diff(&recorder, 2, &file).contains("-second words\n+third words\n"));
}

#[test]
fn unwritable_file_explains_the_restore_command() {
    if unsafe { libc::geteuid() } == 0 { return; }
    let f = fixture();
    let system = f.home.parent().unwrap().join("it's etc");
    let (changed, removed) = (system.join("a.conf"), system.join("b.conf"));
    for file in [&changed, &removed] { put(file, "old\n"); }
    let skill = f.home.join(".agents/skills/a/SKILL.md");
    put(&skill, "old\n");
    let mut recorder = f.open(&f.home);
    let (files, _) = whole_job(&mut recorder, 1, &[changed.clone(), removed.clone()], || {
        put(&changed, "new\n");
        fs::remove_file(&removed).unwrap();
        put(&skill, "new\n");
        fs::set_permissions(&system, fs::Permissions::from_mode(0o555)).unwrap();
    });
    assert_eq!(files.len(), 3);
    let command = |path: &Path| match &files.iter().find(|file| file.path == path).unwrap().undo {
        Undo::No(why) => why.split_once("To restore it: ").unwrap().1.to_owned(),
        other => panic!("{other:?}"),
    };
    assert!(command(&changed).contains("sudo tee") && command(&removed).contains("sudo chmod 644"));
    assert!(recorder.undo(1, &changed).unwrap_err().to_string().contains("sudo tee"));
    assert!(diff(&recorder, 1, &changed).contains("-old\n+new\n"));
    fs::set_permissions(&system, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!command(&skill).contains("sudo"), "frag itself writes nothing in ~/.agents");
    for path in [&changed, &removed, &skill] {
        assert!(Command::new("sh").args(["-c", &command(path).replace("sudo ", "")]).status().unwrap().success());
        assert_eq!(fs::read(path).unwrap(), b"old\n");
    }
}

#[test]
fn named_folders_show_their_files() {
    let f = fixture();
    let (small, big) = (f.home.join("letters"), f.home.join("Pictures"));
    for name in ["a.txt", "sub/b.txt"] { put(&small.join(name), "old\n"); }
    for n in 0..=MAX_NAMED { put(&big.join(n.to_string()), "picture\n"); }
    let repo = f.repo();
    let mut recorder = f.open(&repo);
    recorder.begin(1).unwrap();
    act(&mut recorder, 1, std::slice::from_ref(&small), || fs::remove_dir_all(&small).unwrap());
    act(&mut recorder, 1, std::slice::from_ref(&big), || fs::remove_file(big.join("7")).unwrap());
    act(&mut recorder, 1, &[f.home.join("made")], || put(&f.home.join("made/deep/c.txt"), "new\n"));
    act(&mut recorder, 1, &[repo.join(".git")], || { git(&repo, &["tag", "v1"]); });
    let (files, _) = recorder.end(1).unwrap();
    assert_eq!(names(&f.home, &files), ["D Pictures/7", "D letters/a.txt", "D letters/sub/b.txt", "A made/deep/c.txt"]);
    assert!(files.iter().all(|file| file.named));
    assert!(matches!(files[0].undo, Undo::No(_)) && !stored(&f).contains("picture"), "a large folder is only listed");
    recorder.undo(1, &small.join("sub/b.txt")).unwrap();
    assert_eq!(fs::read(small.join("sub/b.txt")).unwrap(), b"old\n");
}

#[test]
fn a_folder_too_large_to_look_at_does_not_hide_a_named_file() {
    let f = fixture();
    let folder = f.home.join("Pictures");
    for n in 0..60 { put(&folder.join(n.to_string()), "x\n"); }
    let mut recorder = f.open(&f.repo());
    recorder.max_files = 50;
    recorder.begin(1).unwrap();
    // More than a named folder may have is played by the same limit here.
    recorder.jobs.get_mut(&1).unwrap().unseen.insert(folder.clone());
    recorder.jobs.get_mut(&1).unwrap().named.insert(folder.clone());
    let (old, new) = (folder.join("5"), folder.join("new"));
    act(&mut recorder, 1, &[old.clone(), new.clone()], || { put(&old, "crew\n"); put(&new, "crew\n"); });
    put(&old, "user\n");
    let (files, _) = recorder.end(1).unwrap();
    assert_eq!(names(&folder, &files), ["M 5", "A new"]);
    assert!(matches!(&files[0].undo, Undo::No(why) if why.contains("someone else")));
}

#[test]
fn the_opened_folder_comes_before_places_and_agents_homes_stay_out() {
    let f = fixture();
    let (dots, transcript, settings) = (f.home.join("dots"), f.home.join(".claude/projects/a.jsonl"), f.home.join(".claude/settings.json"));
    for file in [&dots.join("hypr/a.conf"), &transcript, &settings] { put(file, "old\n"); }
    fs::create_dir_all(f.home.join(".config")).unwrap();
    symlink(dots.join("hypr"), f.home.join(".config/hypr")).unwrap();
    let mut recorder = f.open(&dots);
    let (files, _) = whole_job(&mut recorder, 1, &[], || put(&dots.join("hypr/a.conf"), "new\n"));
    assert_eq!((names(&dots, &files), files[0].named), (vec!["M hypr/a.conf".into()], true));
    for (session, limit) in [("s2", MAX_FILES), ("s3", 2)] {
        let mut recorder = Recorder::open(&f.home, &f.paths(), session).unwrap();
        recorder.max_files = limit;
        let (files, _) = whole_job(&mut recorder, 1, std::slice::from_ref(&settings), || {
            for file in [&transcript, &settings] { put(file, session); }
        });
        assert_eq!(names(&f.home, &files), ["M .claude/settings.json"], "an agent writes its own transcripts all the time");
        assert!(matches!(files[0].undo, Undo::No(_)));
    }
}

#[test]
fn an_exact_edit_survives_the_next_job() {
    let f = fixture();
    let file = f.home.join(".config/a.conf");
    put(&file, "old\n");
    let mut recorder = f.open(&f.home);
    recorder.begin(1).unwrap();
    recorder.before(1, std::slice::from_ref(&file)).unwrap();
    put(&file, "crew\nuser\n");
    // Old enough that frag need not read it again.
    fs::File::open(&file).unwrap().set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(10)).unwrap();
    recorder.wrote(1, &file, b"crew\n").unwrap();
    recorder.end(1).unwrap();
    recorder.begin(2).unwrap();
    Recorder::open(&f.home, &f.paths(), "s2").unwrap();
    act(&mut recorder, 2, std::slice::from_ref(&file), || put(&file, "last\n"));
    recorder.end(2).unwrap();
    assert!(diff(&recorder, 2, &file).contains("-crew\n-user\n+last\n"), "the prune kept what the crew still needs");
    assert!(diff(&recorder, 1, &file).contains("-old\n+crew\n"));
}

#[test]
fn a_missing_object_does_not_stop_the_end() {
    let f = fixture();
    let repo = f.repo();
    let id = git(&repo, &["rev-parse", "HEAD:a.txt"]);
    let mut recorder = f.open(&repo);
    recorder.begin(1).unwrap();
    put(&repo.join("a.txt"), "crew\n");
    fs::remove_file(repo.join(".git/objects").join(&id[..2]).join(&id[2..])).unwrap();
    let (files, _) = recorder.end(1).unwrap();
    assert_eq!(names(&repo, &files), ["M a.txt"]);
    assert!(diff(&recorder, 1, &repo.join("a.txt")).contains("M ") && files[0].added == 0, "named, with the reason");
    fs::remove_dir_all(f.data.join("snapshots/s1")).unwrap();
    assert_eq!(names(&repo, &whole_job(&mut recorder, 2, &[], || put(&repo.join("b.txt"), "crew\n")).0), ["M b.txt"]);
}

/// The same recorder after a restart of frag.
fn restarted(recorder: &Recorder) -> Recorder { serde_json::from_str(&serde_json::to_string(recorder).unwrap()).unwrap() }

/// Files older than a job must not carry the time of its start.
fn settle() { std::thread::sleep(std::time::Duration::from_millis(50)); }

fn pipe(path: &Path) {
    let _ = fs::remove_file(path);
    let name = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
}

/// Fails instead of waiting for ever when frag opens a pipe.
fn in_time<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, result) = std::sync::mpsc::channel();
    std::thread::spawn(move || done.send(work()));
    result.recv_timeout(std::time::Duration::from_secs(10)).expect("frag waits for a pipe")
}

#[test]
fn a_restart_keeps_the_captured_subfolder() {
    let f = fixture();
    let folder = f.folder(&[("sub/a.txt", "a\n"), ("sub/b.txt", "b\n")]);
    for n in 0..60 { put(&folder.join(format!("big/{n}")), "x\n"); }
    let mut recorder = f.open(&folder);
    recorder.max_files = 50;
    recorder.begin(1).unwrap();
    recorder.before(1, &[folder.join("sub/a.txt")]).unwrap();
    let mut recorder = restarted(&recorder);
    put(&folder.join("sub/a.txt"), "crew\n");
    let (files, _) = recorder.end(1).unwrap();
    assert_eq!(names(&folder, &files), ["M sub/a.txt"], "files that were there are not new");
}

#[test]
fn a_lost_record_is_an_error_for_the_job() {
    for damage in ["none", "missing", "broken", "store"] {
        let f = fixture();
        let [named, unnamed, untouched] = ["named", "unnamed", "untouched"].map(|name| f.home.join(".config").join(name));
        for file in [&named, &unnamed, &untouched] { put(file, &format!("old {}\n", file.display())); }
        settle();
        let mut recorder = f.open(&f.home);
        recorder.begin(1).unwrap();
        act(&mut recorder, 1, std::slice::from_ref(&named), || put(&named, "crew\n"));
        put(&unnamed, "crew\n");
        let mut recorder = restarted(&recorder);
        let record = f.data.join("snapshots/s1/seen.json");
        match damage {
            "missing" => fs::remove_file(record).unwrap(),
            "broken" => fs::write(record, "{\"/a").unwrap(),
            "store" => fs::remove_dir_all(f.data.join("snapshots/places.git")).unwrap(),
            _ => {}
        }
        let (files, _) = recorder.end(1).unwrap();
        assert_eq!(names(&f.home, &files), ["M .config/named", "M .config/unnamed"], "{damage}");
        assert_eq!(files.iter().all(|file| matches!(file.undo, Undo::No(_))), damage != "none", "{damage}: {files:?}");
        if damage == "none" { continue; }
        assert!(recorder.undo(1, &unnamed).is_err() && fs::read(&unnamed).unwrap() == b"crew\n");
        let (files, _) = whole_job(&mut recorder, 2, &[], || put(&unnamed, "again\n"));
        assert_eq!(names(&f.home, &files), ["M .config/unnamed"], "{damage}");
        assert!(diff(&recorder, 2, &unnamed).contains("-crew\n+again\n"), "{damage}: the next job is recorded again");
    }
}

#[test]
fn undo_and_exact_edits_do_not_wait_for_a_pipe() {
    let f = fixture();
    let folder = f.folder(&[("a.txt", "old\n"), ("b.txt", "old\n")]);
    let (a, b) = (folder.join("a.txt"), folder.join("b.txt"));
    let mut recorder = f.open(&folder);
    whole_job(&mut recorder, 1, std::slice::from_ref(&a), || put(&a, "crew\n"));
    pipe(&a);
    let file = a.clone();
    let (result, mut recorder) = in_time(move || (recorder.undo(1, &file), recorder));
    assert!(result.unwrap_err().to_string().contains("changed") && !fs::symlink_metadata(&a).unwrap().is_file());
    recorder.begin(2).unwrap();
    recorder.before(2, std::slice::from_ref(&b)).unwrap();
    pipe(&b);
    let (result, mut recorder) = in_time(move || (recorder.wrote(2, &b, b"crew\n"), recorder));
    result.unwrap();
    assert!(recorder.end(2).unwrap().0.iter().all(|file| matches!(file.undo, Undo::No(_))));
}

#[test]
fn a_file_swapped_for_something_else_is_not_read() {
    let f = fixture();
    let file = f.home.join("a.txt");
    for swap in [pipe, |path: &Path| { fs::remove_file(path).unwrap(); symlink("/dev/zero", path).unwrap(); }] {
        let _ = fs::remove_file(&file);
        put(&file, "old\n");
        let meta = file.symlink_metadata().unwrap();
        swap(&file);
        let (seen, bytes) = f.open(&f.home).outside().look(&file, &meta, 100);
        assert_eq!((seen.hidden, bytes), (Some(Hidden::Unreadable), None));
    }
}

#[test]
fn every_agent_home_is_private() {
    let f = fixture();
    let account = f.home.join("accounts/work");
    let files = [account.join("notes.md"), f.home.join(".codex-two/notes.md"), f.home.join(".claude.json.bak.1"), f.home.join("dots/ssh/config")];
    for file in &files { put(file, "private words\n"); }
    symlink(&account, f.home.join(".agent-home")).unwrap();
    symlink(f.home.join("dots/ssh"), f.home.join(".ssh")).unwrap();
    let paths = f.paths().with_agent_root(crate::model::AgentKind::Claude, f.home.join(".agent-home"));
    let mut recorder = Recorder::open(&f.home, &paths, "s1").unwrap();
    let (changed, _) = whole_job(&mut recorder, 1, &files, || for file in &files { put(file, "private words again\n"); });
    assert_eq!(changed.len(), files.len(), "listed by name");
    assert!(changed.iter().all(|file| matches!(&file.undo, Undo::No(why) if why.contains("secret"))), "{changed:?}");
    assert!(!stored(&f).contains("private words") && !recorder.diff(None, None, 0, usize::MAX).unwrap().contains("private words"));
}

#[test]
fn places_have_one_limit_and_tell_what_is_left_out() {
    let f = fixture();
    let (project, bashrc) = (f.home.join("Work/project/a.txt"), f.home.join("dots/bashrc"));
    for file in [&project, &bashrc] { put(file, "old\n"); }
    symlink(f.home.join("Work/project"), f.home.join("current")).unwrap();
    symlink(&bashrc, f.home.join(".bashrc")).unwrap();
    for n in 0..30 { for place in [".config/a", ".agents/b"] { put(&f.home.join(place).join(n.to_string()), "x\n"); } }
    settle();
    let mut recorder = f.open(&f.repo());
    recorder.max_files = 50;
    recorder.begin(1).unwrap();
    assert!(recorder.left_out().contains(f.home.join(".agents").as_path()));
    for file in [&project, &bashrc, &f.home.join(".config/a/1"), &f.home.join(".agents/b/1")] { put(file, "new\n"); }
    // Now it fits, but frag did not see its files before.
    for n in 2..25 { fs::remove_file(f.home.join(".agents/b").join(n.to_string())).unwrap(); }
    let (files, _) = recorder.end(1).unwrap();
    assert_eq!(names(&f.home, &files), ["M .agents/b/1", "M .config/a/1", "M dots/bashrc"], "a link to a folder in home is not followed");
    assert!(matches!(&files[0].undo, Undo::No(why) if why.contains("did not see")));
    assert!(!recorder.left_out().contains(f.home.join(".agents").as_path()));
}

#[test]
fn files_that_only_come_into_view_are_not_new() {
    let f = fixture();
    let (library, moved) = (f.home.join("library/a.txt"), f.home.join("Downloads/b.conf"));
    for file in [&library, &moved, &f.home.join(".config/x")] { put(file, "the user's\n"); }
    settle();
    let mut recorder = f.open(&f.repo());
    let target = f.home.join(".config/b.conf");
    let (files, _) = whole_job(&mut recorder, 1, &[f.home.join(".config/lib"), target.clone()], || {
        symlink(library.parent().unwrap(), f.home.join(".config/lib")).unwrap();
        fs::rename(&moved, &target).unwrap();
    });
    assert_eq!(names(&f.home, &files), ["A .config/b.conf", "A .config/lib"]);
    assert!(recorder.undo(1, &target).unwrap_err().to_string().contains("older than the job") && target.exists());
}

#[test]
fn undo_refuses_other_permissions_and_makes_no_folder() {
    let f = fixture();
    let folder = f.folder(&[("a.txt", "old\n"), ("sub/b.txt", "old\n")]);
    let (a, b) = (folder.join("a.txt"), folder.join("sub/b.txt"));
    let mut recorder = f.open(&folder);
    whole_job(&mut recorder, 1, &[a.clone(), b.clone()], || for file in [&a, &b] { put(file, "crew\n"); });
    fs::set_permissions(&a, fs::Permissions::from_mode(0o600)).unwrap();
    fs::remove_dir_all(folder.join("sub")).unwrap();
    for file in [&a, &b] { assert!(recorder.undo(1, file).unwrap_err().to_string().contains("changed")); }
    assert_eq!((fs::metadata(&a).unwrap().permissions().mode() & 0o777, folder.join("sub").exists()), (0o600, false));
}

#[test]
fn exact_edits_keep_the_limits() {
    let f = fixture();
    let (repo, library) = (f.repo(), f.home.join("library"));
    put(&library.join("lib.c"), "int a;\n");
    git(&library, &["init", "-q", "-b", "main"]);
    commit(&library, "library");
    git(&repo, &["submodule", "--quiet", "add", library.to_str().unwrap(), "lib"]);
    commit(&repo, "with a library");
    let (large, plain, link, inside) = (f.home.join("large"), f.home.join("plain.txt"), f.home.join("token.txt"), repo.join("lib/lib.c"));
    for file in [&large, &plain] { put(file, "old\n"); }
    symlink(&plain, &link).unwrap();
    let mut recorder = f.open(&repo);
    recorder.begin(1).unwrap();
    let much = "crew words\n".repeat(MAX_FILE as usize / 11 + 1);
    for (file, content) in [(&large, much.as_str()), (&link, "secret words\n"), (&inside, "int b;\n")] {
        recorder.before(1, std::slice::from_ref(file)).unwrap();
        fs::write(file, "someone else\n").unwrap();
        recorder.wrote(1, file, content.as_bytes()).unwrap();
    }
    let (files, _) = recorder.end(1).unwrap();
    assert_eq!(names(&f.home, &files), ["M Projects/app/lib/lib.c", "M large", "M plain.txt"]);
    assert!(matches!(&files[1].undo, Undo::No(why) if why.contains("someone else")), "{files:?}");
    assert!(matches!(&files[2].undo, Undo::No(why) if why.contains("secret")), "{files:?}");
    let text = stored(&f);
    assert!(!text.contains("crew words") && !text.contains("secret words"));
    assert!(diff(&recorder, 1, &inside).contains("-int a;\n+int b;\n"), "only what the agent wrote, also in a submodule");
}

#[test]
fn commits_that_equal_the_first_branch_and_odd_names() {
    use std::os::unix::ffi::OsStrExt;
    let f = fixture();
    let repo = f.repo();
    let mut recorder = f.open(&repo);
    let (files, _) = whole_job(&mut recorder, 1, &[], || {
        git(&repo, &["switch", "-q", "other"]);
        put(&repo.join("other.txt"), "one\n");
        fs::write(repo.join(std::ffi::OsStr::from_bytes(b"\xff.txt")), "odd\n").unwrap();
        commit(&repo, "as on main");
    });
    assert_eq!(names(&repo, &files), ["M other.txt"]);
    assert!(diff(&recorder, 1, &repo.join("other.txt")).contains("-two\n+one\n"));
    assert!(serde_json::to_string(&recorder).is_ok());
}

#[test]
fn a_committed_secret_is_not_shown_in_pieces() {
    let f = fixture();
    let repo = f.repo();
    let key = |middle: &str| {
        let lines: String = (0..20).map(|n| format!("MIIEpAIBAAKCAQEA{n:02}{}\n", if n == 10 { middle } else { "abcdefgh" })).collect();
        format!("-----BEGIN RSA PRIVATE KEY-----\n{lines}-----END RSA PRIVATE KEY-----\n")
    };
    let header = |last: &str| format!("text\ndiff --git API_KEY=abcdef1234567890\n{last}\n");
    let (notes, odd) = (repo.join("notes.txt"), repo.join("odd.txt"));
    put(&notes, &key("old"));
    put(&odd, &header("old"));
    commit(&repo, "secrets");
    let mut recorder = f.open(&repo);
    whole_job(&mut recorder, 1, &[], || {
        put(&notes, &key("new"));
        put(&odd, &header("new"));
        commit(&repo, "more secrets");
    });
    let text = recorder.diff(Some(1), None, 0, usize::MAX).unwrap() + &recorder.diff(None, None, 0, usize::MAX).unwrap();
    assert!(text.contains("notes.txt: it may hold a secret") && !text.contains("MIIE") && !text.contains("abcdef"), "{text}");
}

#[test]
fn odd_folders_and_an_interrupted_start() {
    let f = fixture();
    let (plain, repo) = (f.repo(), f.home.join("Projects/two\nlines \"x\""));
    fs::rename(plain, &repo).unwrap();
    fs::create_dir_all(f.data.join("snapshots/s1/project.git")).unwrap();
    fs::create_dir_all(f.data.join("snapshots/places.git")).unwrap();
    let mut recorder = f.open(&repo);
    let outside = f.home.join("letter.txt");
    let (files, _) = whole_job(&mut recorder, 1, std::slice::from_ref(&outside), || {
        put(&repo.join("a.txt"), "crew\n");
        put(&outside, "crew\n");
    });
    assert_eq!(files.iter().map(|file| file.undo == Undo::No("use git".into())).collect::<Vec<_>>(), [true, false]);
    assert!(diff(&recorder, 1, &repo.join("a.txt")).contains("-a\n+crew\n"));
}

#[test]
fn a_folder_that_was_closed_is_not_deleted() {
    if unsafe { libc::geteuid() } == 0 { return; }
    let f = fixture();
    let folder = f.folder(&[("sub/a.txt", "a\n")]);
    let mode = |mode| fs::set_permissions(folder.join("sub"), fs::Permissions::from_mode(mode)).unwrap();
    let mut recorder = f.open(&folder);
    let (files, _) = whole_job(&mut recorder, 1, &[], || mode(0o000));
    assert_eq!(names(&folder, &files), ["M sub/a.txt"]);
    assert!(matches!(&files[0].undo, Undo::No(why) if why.contains("cannot read")));
    let (files, _) = whole_job(&mut recorder, 2, &[], || {});
    assert!(files.is_empty());
    mode(0o755);
}

#[test]
fn a_subfolder_that_outgrows_the_limit_is_told() {
    let f = fixture();
    let folder = f.folder(&[("sub/a.txt", "a\n")]);
    for n in 0..60 { put(&folder.join(format!("big/{n}")), "x\n"); }
    let mut recorder = f.open(&folder);
    recorder.max_files = 50;
    let sub = folder.join("sub");
    whole_job(&mut recorder, 1, &[sub.join("a.txt")], || for n in 0..60 { put(&sub.join(n.to_string()), "x\n"); });
    assert!(recorder.left_out().contains(sub.as_path()));
}

#[test]
fn a_listed_folder_is_never_new() {
    for damage in ["none", "missing"] {
        let f = fixture();
        let big = f.home.join("Pictures");
        for n in 0..=MAX_NAMED { put(&big.join(n.to_string()), "picture\n"); }
        settle();
        let mut recorder = f.open(&f.repo());
        recorder.begin(1).unwrap();
        recorder.before(1, std::slice::from_ref(&big)).unwrap();
        let mut recorder = restarted(&recorder);
        if damage == "missing" { fs::remove_file(f.data.join("snapshots/s1/seen.json")).unwrap(); }
        put(&big.join("7"), "another picture\n");
        recorder.after(1, std::slice::from_ref(&big)).unwrap();
        let (files, _) = recorder.end(1).unwrap();
        assert_eq!(names(&f.home, &files), ["M Pictures/7"], "{damage}");
        let why = if damage == "none" { "only its name" } else { "did not see" };
        assert!(matches!(&files[0].undo, Undo::No(text) if text.contains(why)), "{damage}: {files:?}");
    }
}

#[test]
fn undo_writes_nothing_that_the_shared_folder_links_to() {
    for whole in [true, false] {
        let f = fixture();
        let (agents, dots) = (f.home.join(".agents"), f.home.join("dots"));
        let files = ["agents/AGENTS.md", "rules.md", "skills/a.md", "mine/SKILL.md", "gone.md"].map(|name| dots.join(name));
        for file in &files { put(file, "old\n"); }
        if whole {
            symlink(dots.join("agents"), &agents).unwrap();
            for (name, target) in [("rules.md", "rules.md"), ("skills", "skills"), ("gone.md", "gone.md")] {
                symlink(dots.join(target), agents.join(name)).unwrap();
            }
            symlink(dots.join("mine"), dots.join("skills/mine")).unwrap();
        } else {
            fs::create_dir_all(&agents).unwrap();
            for (name, target) in [("AGENTS.md", "agents/AGENTS.md"), ("rules.md", "rules.md"), ("skills", "skills"), ("gone.md", "gone.md")] {
                symlink(dots.join(target), agents.join(name)).unwrap();
            }
            symlink(dots.join("mine"), dots.join("skills/mine")).unwrap();
        }
        let mut recorder = f.open(&f.repo());
        let (changed, _) = whole_job(&mut recorder, 1, &files, || {
            for file in &files[..4] { put(file, "new\n"); }
            fs::remove_file(&files[4]).unwrap();
        });
        assert_eq!(changed.len(), files.len());
        for file in &changed {
            assert!(matches!(&file.undo, Undo::No(why) if why.contains("does not write there. To restore it: git")), "{whole}: {file:?}");
            assert!(recorder.undo(1, &file.path).is_err());
        }
        for file in &files[..4] { assert_eq!(fs::read(file).unwrap(), b"new\n"); }
        assert!(!files[4].exists());
    }
}

#[test]
fn a_link_made_after_the_job_is_not_undone_through() {
    let f = fixture();
    let folder = f.folder(&[("a.md", "old\n")]);
    let file = folder.join("a.md");
    let mut recorder = f.open(&folder);
    let (files, _) = whole_job(&mut recorder, 1, std::slice::from_ref(&file), || put(&file, "new\n"));
    assert!(matches!(files[0].undo, Undo::Ask(_)));
    fs::create_dir_all(f.home.join(".agents")).unwrap();
    symlink(&file, f.home.join(".agents/AGENTS.md")).unwrap();
    assert!(recorder.undo(1, &file).unwrap_err().to_string().contains("To restore it: git"));
    assert_eq!(fs::read(&file).unwrap(), b"new\n");
}

#[test]
fn a_file_deleted_during_undo_stays_deleted() {
    let f = fixture();
    let file = f.folder(&[("a.txt", "crew\n")]).join("a.txt");
    let mut looks = 0;
    let result = super::store::restore(&file, Some((0o100644, b"old\n".to_vec())), |path| {
        looks += 1;
        anyhow::ensure!(path.exists(), "changed");
        if looks == 1 { fs::remove_file(path)?; }
        Ok(())
    });
    assert!(result.is_err() && !file.exists());
}

#[test]
fn commits_on_a_new_branch_or_a_detached_head_are_listed() {
    for switch in [&["switch", "-qc", "fix-other", "other"][..], &["checkout", "-q", "--detach", "other"]] {
        let f = fixture();
        let repo = f.repo();
        let mut recorder = f.open(&repo);
        let (files, _) = whole_job(&mut recorder, 1, &[], || {
            git(&repo, switch);
            put(&repo.join("other.txt"), "one\n");
            git(&repo, &["commit", "-qam", "back to one"]);
        });
        assert_eq!(names(&repo, &files), ["M other.txt"], "{switch:?}");
        assert!(diff(&recorder, 1, &repo.join("other.txt")).contains("-two\n+one\n"));
    }
    // A commit that is only rewritten there brings its files along unchanged.
    let f = fixture();
    let repo = f.repo();
    git(&repo, &["switch", "-q", "other"]);
    let mut recorder = f.open(&repo);
    let (files, _) = whole_job(&mut recorder, 1, &[], || {
        git(&repo, &["switch", "-qc", "rewrite"]);
        put(&repo.join("a.txt"), "amended\n");
        git(&repo, &["commit", "-qa", "--amend", "--no-edit"]);
    });
    assert_eq!(names(&repo, &files), ["M a.txt"]);
}

#[test]
fn linked_files_count_to_the_limit_of_the_places() {
    let f = fixture();
    let targets: Vec<_> = (0..5).map(|n| f.home.join(format!("dots/{n}"))).collect();
    fs::create_dir_all(f.home.join(".config")).unwrap();
    for (n, target) in targets.iter().enumerate() {
        put(target, "x\n");
        symlink(target, f.home.join(".config").join(n.to_string())).unwrap();
    }
    let scan = places::scan(&f.home, 5, |path| path.starts_with("/usr/local"), |_| false);
    assert_eq!(scan.files.len(), 5);
    assert!(targets.iter().all(|target| scan.left_out.contains(target)), "{:?}", scan.left_out);
}

/// `keeps` lets an edit run without a question, so what it says must hold at the end of the job.
#[test]
fn what_frag_says_it_keeps_can_be_brought_back() {
    let f = fixture();
    let repo = f.repo();
    let folder = f.folder(&[("key.md", "old\n"), ("large.md", "old\n"), ("shared.md", "old\n"), ("late.md", "old\n")]);
    let [key, large, shared, late, new] = ["key.md", "large.md", "shared.md", "late.md", "new.md"].map(|name| folder.join(name));
    let mut recorder = f.open(&repo);
    recorder.begin(1).unwrap();
    let much = "x".repeat(MAX_FILE as usize + 1);
    for (file, content) in [(&key, "key is sk-ant-api03-abcdef1234567890\n"), (&large, much.as_str()), (&shared, "crew\n"), (&late, much.as_str()), (&new, "key is sk-ant-api03-abcdef1234567890\n")] {
        assert!(recorder.keeps(1, std::slice::from_ref(file)).unwrap(), "{}", file.display());
        act(&mut recorder, 1, std::slice::from_ref(file), || put(file, content));
        assert!(recorder.keeps(1, std::slice::from_ref(file)).unwrap(), "its own edit is no reason: {}", file.display());
    }
    // The user's own words would be lost with the next edit.
    put(&shared, "the user's\n");
    assert!(!recorder.keeps(1, std::slice::from_ref(&shared)).unwrap() && !recorder.keeps(1, &[key.clone(), shared.clone()]).unwrap());
    act(&mut recorder, 1, std::slice::from_ref(&shared), || put(&shared, "crew again\n"));
    assert!(!recorder.keeps(1, std::slice::from_ref(&shared)).unwrap(), "it stays so");
    let (files, _) = recorder.end(1).unwrap();
    for file in &files { assert_eq!(matches!(file.undo, Undo::Ask(_)), file.path != shared, "{file:?}"); }
    put(&late, &"y".repeat(MAX_FILE as usize + 1));
    assert!(recorder.undo(1, &late).unwrap_err().to_string().contains("changed after the job") && late.metadata().unwrap().len() > MAX_FILE);
    for file in [&key, &large, &new] { recorder.undo(1, file).unwrap(); }
    assert_eq!((fs::read_to_string(&key).unwrap(), fs::read_to_string(&large).unwrap(), new.exists()), ("old\n".into(), "old\n".into(), false));
    assert!(!stored(&f).contains("sk-ant") && !recorder.diff(None, None, 0, usize::MAX).unwrap().contains("sk-ant"));
}
