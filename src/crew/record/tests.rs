//! The recorder on temporary homes, folders and repositories.

use super::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;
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

fn whole_job(recorder: &mut Recorder, job: JobId, work: impl FnOnce()) -> (Vec<ChangedFile>, Vec<RefMove>) {
    recorder.begin(job).unwrap();
    work();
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
    let (files, moves) = whole_job(&mut recorder, 1, || {
        put(&repo.join("a.txt"), "a\nuser\ncrew\n");
        put(&repo.join("src/new.rs"), "one\ntwo\n");
        put(&repo.join("debug.log"), "ignored\n");
        fs::remove_file(repo.join("b.txt")).unwrap();
        fs::set_permissions(repo.join("src/lib.rs"), fs::Permissions::from_mode(0o755)).unwrap();
    });
    assert_eq!(names(&repo, &files), ["M a.txt", "D b.txt", "M src/lib.rs", "A src/new.rs"], "ignored and older changes are left out");
    assert_eq!(files.iter().map(|file| (file.added, file.removed)).collect::<Vec<_>>(), [(1, 0), (0, 1), (0, 0), (2, 0)]);
    assert!(moves.is_empty());
    let text = diff(&recorder, 1, &repo.join("a.txt"));
    assert!(text.contains("--- a/a.txt") && text.contains("\n user\n+crew\n"), "{text}");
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
    let (files, moves) = whole_job(&mut recorder, 1, || {
        put(&repo.join("a.txt"), "crew\n");
        commit(&repo, "crew");
        git(&repo, &["tag", "v1"]);
        put(&repo.join("b.txt"), "later\n");
    });
    assert_eq!(names(&repo, &files), ["M a.txt", "M b.txt"]);
    assert_eq!(refs(&moves), ["refs/heads/main", "refs/tags/v1"]);
    assert_eq!((moves[0].commits, moves[1].commits), (Some(1), None));
    assert_eq!((moves[0].to.as_deref(), &moves[1].from), (Some(git(&repo, &["rev-parse", "main"]).as_str()), &None));
    assert!(diff(&recorder, 1, &repo.join("a.txt")).contains("-a\n+crew\n"));

    // The user's change goes along into the branch, and into a commit of the job.
    let (files, moves) = whole_job(&mut recorder, 2, || {
        git(&repo, &["switch", "-q", "other"]);
        put(&repo.join("other.txt"), "three\n");
        git(&repo, &["commit", "-qam", "on the other branch"]);
    });
    assert_eq!(names(&repo, &files), ["M other.txt"], "not the difference of the branches");
    assert!(diff(&recorder, 2, &repo.join("other.txt")).contains("-two\n+three\n"));
    assert_eq!(refs(&moves), ["HEAD", "refs/heads/other"]);
    assert_eq!((moves[0].from.as_deref(), moves[0].to.as_deref()), (Some("refs/heads/main"), Some("refs/heads/other")));

    // A commit on a branch the job left again still counts.
    let (files, _) = whole_job(&mut recorder, 3, || {
        put(&repo.join("more.txt"), "even more\n");
        commit(&repo, "one more");
        git(&repo, &["switch", "-q", "main"]);
    });
    assert_eq!(names(&repo, &files), ["M more.txt"]);

    let (files, moves) = whole_job(&mut recorder, 4, || {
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
    let (files, moves) = whole_job(&mut recorder, 1, || {
        git(&repo, &["merge", "-q", "--ff-only", "other"]);
        put(&repo.join("more.txt"), "crew\n");
    });
    assert_eq!((names(&repo, &files), refs(&moves)), (vec!["M more.txt".into()], vec!["refs/heads/main"]));
    let (files, _) = whole_job(&mut recorder, 2, || { git(&repo, &["checkout", "-q", "b.txt"]); });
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
    let (files, moves) = whole_job(&mut recorder, 1, || {
        put(&fresh.join("new.txt"), "new\n");
        commit(&fresh, "first");
        put(&fresh.join("old.txt"), "changed\n");
    });
    assert_eq!((names(&fresh, &files), refs(&moves)), (vec!["A new.txt".into(), "M old.txt".into()], vec!["refs/heads/main"]));

    let repo = f.repo();
    let tree = f.home.join("Work/tree");
    git(&repo, &["worktree", "add", "-q", "-b", "side", tree.to_str().unwrap()]);
    let mut recorder = Recorder::open(&tree, &f.paths(), "s2").unwrap();
    let (files, moves) = whole_job(&mut recorder, 1, || {
        put(&tree.join("a.txt"), "side\n");
        commit(&tree, "side");
        put(&repo.join("b.txt"), "elsewhere\n");
        commit(&repo, "somebody else in the main folder");
    });
    assert_eq!(names(&tree, &files), ["M a.txt"]);
    assert_eq!(refs(&moves), ["refs/heads/main", "refs/heads/side"]);
}

#[test]
fn submodules_show_only_their_commit() {
    let f = fixture();
    let (repo, library) = (f.repo(), f.home.join("library"));
    put(&library.join("lib.c"), "int a;\n");
    git(&library, &["init", "-q", "-b", "main"]);
    commit(&library, "library");
    git(&repo, &["submodule", "--quiet", "add", library.to_str().unwrap(), "lib"]);
    commit(&repo, "with a library");
    let mut recorder = f.open(&repo);
    let file = repo.join("lib/lib.c");
    let (files, _) = whole_job(&mut recorder, 1, || put(&file, "int b;\n"));
    assert_eq!(names(&repo, &files), ["M lib"], "the project's git says no more");
    let (files, _) = whole_job(&mut recorder, 2, || { git(&repo.join("lib"), &["commit", "-qam", "b"]); });
    assert_eq!(names(&repo, &files), ["M lib"]);
    assert!(diff(&recorder, 2, &repo.join("lib")).contains("+Subproject commit"));
    git(&repo.join("lib"), &["config", "status.showUntrackedFiles", "no"]);
    let (files, _) = whole_job(&mut recorder, 3, || put(&repo.join("lib/new.c"), "int c;\n"));
    assert_eq!(names(&repo, &files), ["M lib"], "a new file inside is at least told");
    assert!(recorder.holds(&repo.join("lib")) && !recorder.holds(&file), "/changes lists what the job has");
}

#[test]
fn diff_pages_and_spans_jobs() {
    let f = fixture();
    let repo = f.repo();
    let mut recorder = f.open(&repo);
    whole_job(&mut recorder, 1, || put(&repo.join("a.txt"), "\u{e1}\n"));
    put(&repo.join("b.txt"), "the user's\n");
    whole_job(&mut recorder, 2, || put(&repo.join("a.txt"), "last\n"));
    let all = recorder.diff(None, None, 0, usize::MAX).unwrap();
    assert!(all.contains("-a\n+last\n") && !all.contains("b.txt"), "the net change of the files the jobs changed: {all}");
    whole_job(&mut recorder, 3, || put(&repo.join("b.txt"), "crew\n"));
    recorder.diff(None, Some(&repo.join("a.txt")), 0, 100).unwrap();
    let kept = recorder.store().unwrap().diff(&recorder.reference("all"), None).unwrap();
    assert!(kept.contains("b.txt"), "a diff of one file leaves the shared snapshot whole");
    let whole = recorder.diff(Some(1), None, 0, usize::MAX).unwrap();
    let (mut pages, mut offset) = (String::new(), 0);
    loop {
        let page = recorder.diff(Some(1), None, offset, 7).unwrap();
        if page.is_empty() { break; }
        offset += page.len();
        pages.push_str(&page);
    }
    assert!(pages == whole && whole.contains("+\u{e1}\n"), "{pages}");
    assert!(recorder.diff(Some(1), Some(Path::new("b.txt")), 0, 100).unwrap().is_empty());
    assert!(recorder.diff(Some(7), None, 0, 100).is_err());
}

/// Every object in frag's repositories, reachable or not.
fn stored(f: &Fixture) -> String {
    let mut out = String::new();
    for dir in fs::read_dir(f.data.join("snapshots")).unwrap().flatten().map(|entry| entry.path().join("project.git")).filter(|dir| dir.is_dir()) {
        // The objects of the user's repository do not count.
        let (alternates, aside) = (dir.join("objects/info/alternates"), dir.join("aside"));
        fs::rename(&alternates, &aside).unwrap();
        let objects = Command::new("git").arg("--git-dir").arg(&dir).args(["cat-file", "--batch-all-objects", "--batch"]).output().unwrap();
        out.push_str(&String::from_utf8_lossy(&objects.stdout));
        fs::rename(&aside, &alternates).unwrap();
    }
    out
}

#[test]
fn nothing_outside_git_is_recorded() {
    let f = fixture();
    let (notes, repo) = (f.home.join("Work/notes"), f.repo());
    put(&notes.join("a.txt"), "old words\n");
    let mut recorder = f.open(&notes);
    assert!(!recorder.in_git() && !recorder.holds(&notes.join("a.txt")) && recorder.project() == notes);
    let (files, moves) = whole_job(&mut recorder, 1, || put(&notes.join("a.txt"), "new words\n"));
    assert!(files.is_empty() && moves.is_empty() && recorder.diff(None, None, 0, 100).unwrap().is_empty());
    assert_eq!(fs::read_dir(f.data.join("snapshots")).unwrap().count(), 0);

    let mut recorder = Recorder::open(&repo, &f.paths(), "s2").unwrap();
    let (files, _) = whole_job(&mut recorder, 1, || {
        put(&notes.join("a.txt"), "newer words\n");
        put(&f.home.join(".config/app.conf"), "words\n");
        put(&repo.join("a.txt"), "crew\n");
    });
    assert_eq!(names(&repo, &files), ["M a.txt"]);
    assert!(!stored(&f).contains("words") && recorder.holds(&repo.join("new.txt")) && !recorder.holds(&notes.join("a.txt")));

    // Dotfiles that hold the whole home are no project.
    git(&f.home, &["init", "-q", "-b", "main"]);
    assert!(!Recorder::open(&f.home.join(".config"), &f.paths(), "s3").unwrap().in_git());
}

/// What a version that recorded everywhere has saved.
#[test]
fn an_older_record_loads_without_what_was_outside_git() {
    let f = fixture();
    let repo = f.repo();
    let mut recorder = f.open(&repo);
    whole_job(&mut recorder, 1, || put(&repo.join("a.txt"), "crew\n"));
    recorder.begin(2).unwrap();
    let mut old = serde_json::to_value(&recorder).unwrap();
    let outside = f.home.join(".config/app.conf");
    let jobs = old["jobs"].as_object_mut().unwrap();
    for (path, change) in jobs["1"]["changes"].as_object_mut().unwrap() { assert!(path.ends_with("a.txt")); change["in_git"] = true.into(); change["undo"] = "Yes".into(); }
    jobs["1"]["changes"][outside.to_str().unwrap()] = serde_json::json!({"before": null, "after": {"hidden": "Unseen"}, "in_git": false, "undo": {"Ask": "why"}});
    jobs["2"]["named"] = serde_json::json!([outside]);
    old["places"] = serde_json::json!([f.home]);
    old["max_files"] = 5000.into();
    let mut recorder: Recorder = serde_json::from_value(old).unwrap();
    let all = recorder.diff(None, None, 0, usize::MAX).unwrap();
    assert!(all.contains("-a\n+crew\n") && !all.contains("app.conf"), "{all}");
    assert!(diff(&recorder, 1, &outside).is_empty());
    put(&repo.join("b.txt"), "crew\n");
    assert_eq!(names(&repo, &recorder.end(2).unwrap().0), ["M b.txt"], "a turn that ran meanwhile ends");

    let files = serde_json::json!([{"path": "a", "status": "M", "added": 1, "removed": 0, "named": true, "undo": "Yes"},
        {"path": "b", "status": "M", "added": 1, "removed": 0, "named": false, "undo": {"No": "why"}}]);
    assert_eq!(listed(&files).unwrap(), [ChangedFile { path: "a".into(), status: 'M', added: 1, removed: 0 }]);
}

#[test]
fn recorder_replaced_directory_is_a_deletion() {
    let f = fixture();
    let repo = f.repo();
    let mut recorder = f.open(&repo);
    put(&f.home.join("lib.rs"), "unrelated words");
    let (files, _) = whole_job(&mut recorder, 1, || {
        fs::rename(repo.join("src"), repo.join("old")).unwrap();
        std::os::unix::fs::symlink(&f.home, repo.join("src")).unwrap();
    });
    assert!(names(&repo, &files).contains(&"D src/lib.rs".to_string()));
    assert!(!stored(&f).contains("unrelated words"));
    assert!(diff(&recorder, 1, &repo.join("src")).contains(f.home.to_str().unwrap()));
}

#[test]
fn a_secret_link_to_the_root_leaves_project_files_visible() {
    let f = fixture();
    let repo = f.repo();
    let mut recorder = f.open(&repo);
    std::os::unix::fs::symlink("..", repo.join("src/.env")).unwrap();
    whole_job(&mut recorder, 1, || put(&repo.join("a.txt"), "public"));
    assert!(!recorder.private.contains(&repo));
    assert!(diff(&recorder, 1, &repo.join("a.txt")).contains("+public"));
}

#[test]
fn a_hidden_file_needs_no_diff_base() {
    let f = fixture();
    let repo = f.repo();
    let mut recorder = f.open(&repo);
    whole_job(&mut recorder, 1, || {
        put(&repo.join("a.txt"), "once public");
        put(&repo.join("b.txt"), "still public");
    });
    std::os::unix::fs::symlink("a.txt", repo.join(".env")).unwrap();
    let hidden = diff(&recorder, 1, &repo.join("a.txt"));
    assert!(hidden.contains("secret") && !hidden.contains("once public"));
    let store = recorder.store().unwrap();
    assert!(git(&store.dir, &["for-each-ref", "refs/frag/s1/filtered-1"]).is_empty());
}

#[test]
fn recorder_secret_alias_hides_both_sides() {
    let f = fixture();
    let repo = f.repo();
    let mut recorder = f.open(&repo);
    std::os::unix::fs::symlink("../a.txt", repo.join("src/.env.log")).unwrap();
    whole_job(&mut recorder, 1, || put(&repo.join("a.txt"), "private words"));
    assert!(!stored(&f).contains("private words"));
    assert!(diff(&recorder, 1, &repo.join("a.txt")).contains("secret"));
    whole_job(&mut recorder, 2, || {
        put(&repo.join("a.txt"), "more private words");
        commit(&repo, "update");
    });
    assert!(diff(&recorder, 2, &repo.join("a.txt")).contains("secret"));
}

#[test]
fn recorder_alias_added_later_hides_old_and_deleted_targets() {
    let f = fixture();
    let repo = f.repo();
    let mut recorder = f.open(&repo);
    whole_job(&mut recorder, 1, || {
        put(&repo.join("a.txt"), "once public");
        put(&repo.join("b.txt"), "still public");
        commit(&repo, "update");
    });
    let target = repo.join("a.txt");
    whole_job(&mut recorder, 2, || {
        fs::remove_file(&target).unwrap();
        std::os::unix::fs::symlink("../a.txt", repo.join("src/.env")).unwrap();
    });
    assert!(diff(&recorder, 2, &target).contains("secret"));
    let old = recorder.diff(Some(1), None, 0, usize::MAX).unwrap();
    assert!(old.contains("still public") && !old.contains("once public"));
}

#[test]
fn secret_files_have_no_content() {
    let f = fixture();
    let repo = f.repo();
    put(&repo.join(".env"), "HUNTER=committed\n");
    put(&repo.join("config.txt"), "API_KEY=hunter2-committed-1\n");
    put(&repo.join("later.txt"), "harmless\n");
    commit(&repo, "with secrets");
    let paths = [".env", "config.txt", "later.txt", "new.pem"].map(|name| repo.join(name));
    let mut recorder = f.open(&repo);
    let (files, _) = whole_job(&mut recorder, 1, || {
        for path in &paths { put(path, "API_KEY=hunter2-abcdefgh-2\nHUNTER\n"); }
        put(&repo.join("config.txt"), "clean\n");
    });
    assert_eq!(names(&repo, &files), ["M .env", "M config.txt", "M later.txt", "A new.pem"]);
    assert!(files.iter().all(|file| file.added + file.removed == 0), "{files:?}");
    let text = recorder.diff(Some(1), None, 0, usize::MAX).unwrap() + &recorder.diff(None, None, 0, usize::MAX).unwrap();
    assert!(text.contains(".env: it may hold a secret") && !text.contains("hunter2") && !text.contains("HUNTER"), "{text}");
    assert!(!serde_json::to_string(&recorder).unwrap().contains("hunter2"));
    let stored = stored(&f);
    assert!(stored.contains("clean") && !stored.contains("hunter2") && !stored.contains("HUNTER"));
}

#[test]
fn snapshots_are_deleted_after_30_days() {
    let f = fixture();
    let repo = f.repo();
    let file = repo.join("a.txt");
    let mut recorder = f.open(&repo);
    whole_job(&mut recorder, 1, || put(&file, "second words\n"));
    let dir = f.data.join("snapshots/s1/project.git");
    for name in ["refs/frag/s1/1/before", "refs/frag/s1/1/after"] {
        let tree = git(&repo, &["--git-dir", dir.to_str().unwrap(), "rev-parse", &format!("{name}^{{tree}}")]);
        let mut cmd = Command::new("git");
        cmd.arg("--git-dir").arg(&dir).args(["-c", "user.name=t", "-c", "user.email=t@t", "commit-tree", &tree, "-m", "old"]);
        let old = cmd.env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z").output().unwrap().stdout;
        git(&repo, &["--git-dir", dir.to_str().unwrap(), "update-ref", name, String::from_utf8(old).unwrap().trim()]);
    }
    let (old, foreign) = (f.data.join("snapshots/s0"), f.data.join("snapshots/places.git"));
    for folder in [&old, &foreign] {
        put(&folder.join("seen.json"), "{}");
        let long_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(31 * 24 * 3600);
        fs::File::open(folder).unwrap().set_modified(long_ago).unwrap();
    }
    Recorder::open(&repo, &f.paths(), "s2").unwrap();
    assert!(!old.exists() && foreign.exists() && dir.exists(), "only folders of sessions go");
    git(&repo, &["checkout", "-q", "a.txt"]);
    assert!(stored(&f).contains("second words"));
    recorder.begin(2).unwrap();
    assert!(!stored(&f).contains("second words"));
    assert!(format!("{:#}", recorder.diff(Some(1), None, 0, 100).unwrap_err()).contains("30 days"));
    put(&file, "third words\n");
    assert_eq!(names(&repo, &recorder.end(2).unwrap().0), ["M a.txt"], "the crew goes on with a new snapshot");
    assert!(diff(&recorder, 2, &file).contains("-a\n+third words\n"));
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
    assert_eq!(names(&repo, &whole_job(&mut recorder, 2, || put(&repo.join("b.txt"), "crew\n")).0), ["M b.txt"]);
}

#[test]
fn commits_that_equal_the_first_branch_and_odd_names() {
    use std::os::unix::ffi::OsStrExt;
    let f = fixture();
    let repo = f.repo();
    let mut recorder = f.open(&repo);
    let (files, _) = whole_job(&mut recorder, 1, || {
        git(&repo, &["switch", "-q", "other"]);
        put(&repo.join("other.txt"), "one\n");
        // The file system of macOS takes only names that are text.
        if cfg!(target_os = "linux") { fs::write(repo.join(std::ffi::OsStr::from_bytes(b"\xff.txt")), "odd\n").unwrap(); }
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
    whole_job(&mut recorder, 1, || {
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
    let mut recorder = f.open(&repo);
    let (files, _) = whole_job(&mut recorder, 1, || put(&repo.join("a.txt"), "crew\n"));
    assert_eq!(files.len(), 1);
    assert!(diff(&recorder, 1, &repo.join("a.txt")).contains("-a\n+crew\n"));
}

#[test]
fn commits_on_a_new_branch_or_a_detached_head_are_listed() {
    for switch in [&["switch", "-qc", "fix-other", "other"][..], &["checkout", "-q", "--detach", "other"]] {
        let f = fixture();
        let repo = f.repo();
        let mut recorder = f.open(&repo);
        let (files, _) = whole_job(&mut recorder, 1, || {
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
    let (files, _) = whole_job(&mut recorder, 1, || {
        git(&repo, &["switch", "-qc", "rewrite"]);
        put(&repo.join("a.txt"), "amended\n");
        git(&repo, &["commit", "-qa", "--amend", "--no-edit"]);
    });
    assert_eq!(names(&repo, &files), ["M a.txt"]);
}
