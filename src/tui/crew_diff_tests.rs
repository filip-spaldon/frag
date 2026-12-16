use crate::crew::changes::clear_git_env;
use std::process;
use super::*;
use crossterm::event::KeyModifiers;
use ratatui::{Terminal, backend::TestBackend};

fn git(dir: &Path, args: &[&str]) -> Result<()> {
    let mut git = process::Command::new("git");
    clear_git_env(&mut git);
    let output = git.current_dir(dir).args(args).output()?;
    ensure!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    Ok(())
}

fn fixture(mode: Changes) -> Result<(tempfile::TempDir, Tracker, PathBuf)> {
    // No ".tmp" prefix: the 108-column layouts must fit the path on macOS (/private/tmp) too.
    let dir = tempfile::Builder::new().prefix("").tempdir()?;
    let cwd = dir.path().join("work");
    let outside = dir.path().join("aliases.zsh");
    fs::create_dir_all(cwd.join("src/crew"))?;
    fs::write(cwd.join("src/cli.rs"), "old\n")?;
    fs::write(&outside, "alias fl='frag ls'\n")?;
    if mode == Changes::Git {
        git(&cwd, &["init", "-b", "feat/crew"])?;
        git(&cwd, &["config", "user.name", "Fixture"])?;
        git(&cwd, &["config", "user.email", "fixture@example.test"])?;
        git(&cwd, &["config", "commit.gpgsign", "false"])?;
        git(&cwd, &["add", "."])?;
        git(&cwd, &["commit", "-m", "Base"])?;
    }
    let extra = if mode == Changes::Snapshots { std::slice::from_ref(&outside) } else { &[] };
    let mut tracker = Tracker::new(mode, &cwd, &dir.path().join("data"), "x", extra, (100, 1))?;
    tracker.begin_task(1, "Crew ls in cli.rs")?;
    fs::write(cwd.join("src/cli.rs"), "new\nmore\n")?;
    fs::write(cwd.join("src/crew/mod.rs"), "mod list;\n")?;
    tracker.end_task(1, true)?;
    tracker.begin_task(2, "Tests for crew ls")?;
    fs::write(cwd.join("src/cli.rs"), "new\nhelp\n")?;
    fs::write(cwd.join("src/crew/tests.rs"), "#[test]\nfn lists_crews() {}\n")?;
    tracker.end_task(2, true)?;
    tracker.begin_task(3, "Alias fcl")?;
    tracker.before_edit(3, &outside)?;
    fs::write(&outside, "alias fl='frag ls'\nalias fcl='frag crew ls'\n")?;
    tracker.end_task(3, true)?;
    Ok((dir, tracker, outside))
}

fn terminal(diff: &Diff, width: u16, height: u16) -> Terminal<TestBackend> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| diff.draw(frame, frame.area())).unwrap();
    terminal
}

fn text(terminal: &Terminal<TestBackend>) -> String {
    let buffer = terminal.backend().buffer();
    (0..buffer.area.height).map(|y| (0..buffer.area.width).map(|x| buffer[(x, y)].symbol())
        .collect::<String>()).collect::<Vec<_>>().join("\n")
}

fn settle_captured(diff: &mut Diff, tracker: &Tracker) {
    let end = Instant::now() + Duration::from_secs(20);
    while diff.reading() {
        assert!(Instant::now() < end, "the captured read did not end");
        diff.poll_captured(tracker);
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn refresh(diff: &mut Diff, tracker: &Tracker) {
    diff.refresh("x", tracker);
    settle_captured(diff, tracker);
}

fn moved(diff: &mut Diff, tracker: &Tracker, code: KeyCode) -> Result<()> {
    diff.key(tracker, KeyEvent::new(code, KeyModifiers::NONE), true, false)?;
    settle_captured(diff, tracker);
    Ok(())
}

fn wide(left: &[&str], right: &[&str]) -> String {
    (0..30).map(|i| {
        if i < left.len().max(right.len()) {
            format!("{:<46} │ {:<59}", left.get(i).unwrap_or(&""), right.get(i).unwrap_or(&""))
        } else {
            " ".repeat(108)
        }
    }).collect::<Vec<_>>().join("\n")
}

fn column(label: &str, changes: &str) -> String {
    format!("{label}{changes:>rest$}", rest = 46 - label.width())
}

fn check_wide(actual: &str, expected: &str) {
    println!("{}", actual.trim_end().lines().map(str::trim_end).collect::<Vec<_>>().join("\n"));
    assert_eq!(actual, expected);
}

#[test]
fn snapshots_at_108_columns_show_outside_patch_and_store() -> Result<()> {
    let (dir, tracker, outside) = fixture(Changes::Snapshots)?;
    let mut diff = Diff::default();
    refresh(&mut diff, &tracker);
    for _ in 0..7 { moved(&mut diff, &tracker, KeyCode::Down)?; }
    let outside = outside.display().to_string();
    let store = dir.path().join("data/snapshots/x.git").display().to_string();
    let terminal = terminal(&diff, 108, 30);
    let actual = text(&terminal);
    check_wide(&actual, &wide(&[
        &column("Task / file", "Changes"),
        &"─".repeat(46),
        &column(" ✓ 1  Crew ls in cli.rs", "+3 −1"),
        &column("     src/cli.rs", "+2 −1"),
        &column("     src/crew/mod.rs", "+1 −0"),
        &column(" ✓ 2  Tests for crew ls", "+3 −1"),
        &column("     src/cli.rs", "+1 −1"),
        &column("     src/crew/tests.rs", "+2 −0"),
        &column(" ✓ 3  Alias fcl", "+1 −0"),
        &column(&format!("▌    {outside}"), "+1 −0"),
        "",
        "6 snapshots · store 0.0 MB",
        &store,
    ], &[
        &format!("{outside}  task 3 · outside the repo"),
        "t3-before → t3-after · private store, folder untouched",
        "",
        "@@ -1 +1,2 @@",
        " alias fl='frag ls'",
        "+alias fcl='frag crew ls'",
        "",
        "u undo file · type undo to confirm",
    ]));
    assert_eq!(home_path(Path::new(&outside), Some(dir.path())), "~/aliases.zsh");
    if theme::colored() {
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 9)].fg, theme::accent().fg.unwrap());
        assert_eq!(buffer[(33, 9)].bg, theme::selected().bg.unwrap());
        assert_eq!(buffer[(49, 3)].fg, theme::accent().fg.unwrap());
        assert_eq!(buffer[(49, 5)].fg, theme::ok().fg.unwrap());
    }
    Ok(())
}

#[test]
fn git_at_108_columns_shows_commit_and_untracked_file() -> Result<()> {
    let (_dir, tracker, outside) = fixture(Changes::Git)?;
    let mut diff = Diff::default();
    refresh(&mut diff, &tracker);
    for _ in 0..3 { moved(&mut diff, &tracker, KeyCode::Down)?; }
    let first = &tracker.tasks[&1].after.as_deref().unwrap()[..7];
    let second = &tracker.tasks[&2].after.as_deref().unwrap()[..7];
    let outside = outside.display().to_string();
    check_wide(&text(&terminal(&diff, 108, 30)), &wide(&[
        &column("Task / file", "Changes"),
        &"─".repeat(46),
        &column(&format!(" ✓ 1  {first}  Crew ls in cli.rs"), "+3 −1"),
        &column("     src/cli.rs", "+2 −1"),
        &column("     src/crew/mod.rs", "+1 −0"),
        &column(&format!("▌✓ 2  {second}  Tests for crew ls"), "+3 −1"),
        &column("     src/cli.rs", "+1 −1"),
        &column("     src/crew/tests.rs", "+2 −0"),
        " ✓ 3  no commit  Alias fcl",
        &column(&format!("     {outside}"), "untracked"),
        "",
        "branch frag/x · 2 commits on feat/crew",
        "no remotes configured",
    ], &[
        &format!("{second}  Tests for crew ls · task 2"),
        "2 files · +3 −1 · on frag/x",
        "",
        "src/cli.rs",
        "@@ -1,2 +1,2 @@",
        " new",
        "-more",
        "+help",
        "src/crew/tests.rs",
        "@@ -0,0 +1,2 @@",
        "+#[test]",
        "+fn lists_crews() {}",
        "",
        "u revert task · type undo to confirm",
    ]));
    Ok(())
}

#[test]
fn narrow_list_and_patch_stay_reachable() -> Result<()> {
    let (_dir, tracker, _) = fixture(Changes::Snapshots)?;
    let mut diff = Diff::default();
    refresh(&mut diff, &tracker);
    for _ in 0..7 { moved(&mut diff, &tracker, KeyCode::Down)?; }
    for (width, height) in [(60, 16), (50, 30)] {
        let actual = text(&terminal(&diff, width, height));
        let (row, patch) = actual.split_once("@@").unwrap();
        assert!(row.contains("▌    ") && row.contains("aliases.zsh"), "{actual}");
        assert!(row.contains("task 3 · outside the repo"), "{actual}");
        assert!(patch.contains("+alias fcl='frag crew ls'"), "{actual}");
    }
    moved(&mut diff, &tracker, KeyCode::Up)?;
    assert!(text(&terminal(&diff, 60, 16)).contains("▌✓ 3  Alias fcl"));
    Ok(())
}

#[test]
fn patch_paging_reaches_every_line_at_small_heights() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let tracker = Tracker::new(Changes::Off, dir.path(), dir.path(), "x", &[], (0, 0))?;
    let mut diff = Diff::default();
    let patch = (0..100).map(|i| format!("+line-{i:03} 界{}", "界".repeat(200))).collect::<Vec<_>>().join("\n");
    diff.refresh_snapshot(&tracker, &[(1, "Imported".into(), patch)]);
    let mut seen = Vec::new();
    for _ in 0..30 {
        let actual = text(&terminal(&diff, 50, 16));
        for line in actual.lines().filter(|line| line.starts_with("+line-")) {
            let number: usize = line[6..9].parse()?;
            if !seen.contains(&number) { seen.push(number); }
            assert_eq!(line.matches('界').count(), 20, "{line}");
        }
        moved(&mut diff, &tracker, KeyCode::PageDown)?;
    }
    assert_eq!(seen, (0..100).collect::<Vec<_>>());
    moved(&mut diff, &tracker, KeyCode::PageUp)?;
    assert!(!text(&terminal(&diff, 50, 16)).contains("+line-099"));
    Ok(())
}

#[test]
fn empty_state_is_one_dim_line() {
    let terminal = terminal(&Diff::default(), 50, 30);
    assert_eq!(text(&terminal).trim_end(), "No changes recorded.");
    assert!(terminal.backend().buffer()[(0, 0)].modifier.contains(ratatui::style::Modifier::DIM));
}

#[test]
fn diff_fits_every_requested_terminal_size() -> Result<()> {
    let (_dir, tracker, _) = fixture(Changes::Snapshots)?;
    let mut diff = Diff::default();
    refresh(&mut diff, &tracker);
    for _ in 0..7 { moved(&mut diff, &tracker, KeyCode::Down)?; }
    for width in 10..=200 {
        for height in 1..=60 { terminal(&diff, width, height); }
    }
    Ok(())
}

#[test]
fn tasks_have_the_number_of_their_crew() -> Result<()> {
    let (_dir, tracker, _) = fixture(Changes::Snapshots)?;
    let mut diff = Diff { numbers: [(1, 41), (2, 42), (3, 43)].into(), ..Diff::default() };
    refresh(&mut diff, &tracker);
    let out = text(&terminal(&diff, 108, 30));
    for part in ["✓ 41  ", "✓ 43  ", "task 41", "t41-before → t41-after"] { assert!(out.contains(part), "{part}\n{out}"); }
    Ok(())
}

fn live_fixture(mode: Changes) -> Result<(tempfile::TempDir, Tracker, Diff)> {
    let (dir, mut tracker, _) = fixture(mode)?;
    let cwd = tracker.cwd.clone();
    if mode == Changes::Git { fs::write(cwd.join(".git/info/exclude"), "*.log\n")?; }
    tracker.begin_task(4, "Live task")?;
    fs::write(cwd.join("src/cli.rs"), (0..80).map(|n| format!("line {n}\n")).collect::<String>())?;
    fs::write(cwd.join("src/new.rs"), "fresh\n")?;
    fs::remove_file(cwd.join("src/crew/mod.rs"))?;
    let mut diff = Diff::default();
    diff.set_running([4].into(), true);
    refresh(&mut diff, &tracker);
    Ok((dir, tracker, diff))
}

/// Polls at `now` until the read that runs or is due has ended.
fn read_live(diff: &mut Diff, tracker: &Tracker, now: Instant) {
    diff.poll(tracker, Path::new("/nonexistent-frag-data"), now);
    let end = Instant::now() + Duration::from_secs(20);
    while diff.live.job.is_some() {
        assert!(Instant::now() < end, "the live read did not end");
        std::thread::sleep(Duration::from_millis(1));
        diff.poll(tracker, Path::new("/nonexistent-frag-data"), now);
    }
}

#[test]
fn a_running_task_shows_its_changes_live_and_keeps_selection_and_scroll() -> Result<()> {
    for mode in [Changes::Git, Changes::Snapshots] {
        let (_dir, mut tracker, mut diff) = live_fixture(mode)?;
        let cwd = tracker.cwd.clone();
        while diff.rows[diff.selected].task != 4 { moved(&mut diff, &tracker, KeyCode::Down)?; }
        assert!(text(&terminal(&diff, 108, 30)).contains("Reading the changes…"));
        let now = Instant::now();
        read_live(&mut diff, &tracker, now);
        let out = text(&terminal(&diff, 108, 30));
        for part in ["running · live", "Live task", "+81 −3", "src/new.rs", "+1 −0", "src/crew/mod.rs", "+0 −1", "+line 3"] {
            assert!(out.contains(part), "{mode:?} {part}\n{out}");
        }
        assert!(!out.contains("type undo") && !out.contains("after capture"), "{out}");
        assert_eq!(diff.live_stat(4), Some((81, 3)));
        let key = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE);
        assert!(diff.key(&tracker, key, true, false).is_err());
        // The selected file and its scroll survive a newer read with another file before it.
        while diff.rows[diff.selected].label != "src/cli.rs" { moved(&mut diff, &tracker, KeyCode::Down)?; }
        moved(&mut diff, &tracker, KeyCode::PageDown)?;
        let offset = diff.offset;
        assert!(offset > 0);
        fs::write(cwd.join("a-first.rs"), "first\n")?;
        diff.poll(&tracker, Path::new("/nonexistent-frag-data"), now + Duration::from_secs(1));
        assert!(diff.live.job.is_none(), "the next read waits for the pause");
        read_live(&mut diff, &tracker, now + LIVE_PAUSE);
        assert!(diff.rows.iter().any(|row| row.label == "a-first.rs"));
        assert_eq!((diff.rows[diff.selected].label.as_str(), diff.rows[diff.selected].task, diff.offset), ("src/cli.rs", 4, offset));
        // A failed read keeps the last value and says so.
        let before = tracker.tasks[&4].before.clone();
        tracker.tasks.get_mut(&4).unwrap().before = Some("0".repeat(40));
        read_live(&mut diff, &tracker, now + 2 * LIVE_PAUSE);
        let out = text(&terminal(&diff, 108, 30));
        assert!(out.contains("running · live · not updated:") && diff.live_stat(4) == Some((82, 3)), "{out}");
        tracker.tasks.get_mut(&4).unwrap().before = before;
        // The capture takes over.
        tracker.end_task(4, true)?;
        refresh(&mut diff, &tracker);
        let out = text(&terminal(&diff, 108, 30));
        assert!(!out.contains("running · live") && diff.rows[diff.selected].label == "src/cli.rs", "{out}");
        diff.poll(&tracker, Path::new("/nonexistent-frag-data"), now + 9 * LIVE_PAUSE);
        assert!(diff.live.job.is_none());
    }
    Ok(())
}

#[test]
fn a_task_that_does_not_run_is_not_read() -> Result<()> {
    let (_dir, tracker, mut diff) = live_fixture(Changes::Git)?;
    assert!(diff.set_running(BTreeSet::new(), false));
    refresh(&mut diff, &tracker);
    diff.poll(&tracker, Path::new("/nonexistent-frag-data"), Instant::now());
    assert!(diff.live.job.is_none() && diff.live_stat(4).is_none());
    while diff.rows[diff.selected].task != 4 { moved(&mut diff, &tracker, KeyCode::Down)?; }
    assert!(text(&terminal(&diff, 108, 30)).contains("Patch available after capture"));
    Ok(())
}

#[test]
fn closing_the_diff_or_changing_tasks_invalidates_pending_reads() -> Result<()> {
    let (_dir, mut tracker, mut diff) = live_fixture(Changes::Snapshots)?;
    let (tx, receiver) = mpsc::channel();
    let cancelled = Arc::new(AtomicBool::new(false));
    diff.live.job = Some(ReadJob { receiver, cancelled: cancelled.clone() });
    diff.close_live();
    assert!(cancelled.load(Ordering::Relaxed) && tx.send(Vec::new()).is_err());
    assert!(diff.live.found.is_empty() && diff.live.tasks.is_empty());

    diff.set_running([4].into(), true);
    refresh(&mut diff, &tracker);
    let (tx, receiver) = mpsc::channel();
    let cancelled = Arc::new(AtomicBool::new(false));
    diff.live.job = Some(ReadJob { receiver, cancelled: cancelled.clone() });
    assert!(diff.set_running([5].into(), false));
    assert!(cancelled.load(Ordering::Relaxed) && tx.send(Vec::new()).is_err());
    assert!(diff.live.found.is_empty());

    diff.set_running([4].into(), true);
    let (tx, receiver) = mpsc::channel();
    diff.live.job = Some(ReadJob { receiver, cancelled: Arc::new(AtomicBool::new(false)) });
    let old = tracker.tasks[&4].before.clone();
    tracker.tasks.get_mut(&4).unwrap().before = Some("new baseline".into());
    tx.send(vec![(4, old, Ok(Vec::new()))]).unwrap();
    diff.poll(&tracker, Path::new("/nonexistent-frag-data"), Instant::now());
    assert!(diff.live.found.is_empty());
    Ok(())
}

#[test]
fn live_and_captured_patch_previews_share_the_same_limit() -> Result<()> {
    let (_dir, mut tracker, mut diff) = live_fixture(Changes::Snapshots)?;
    let large = tracker.cwd.join("large.txt");
    let line = "long enough to fill the patch budget with complete lines\n";
    fs::write(&large, line.repeat(crate::crew::snapshot::DIFF_LIMIT / line.len() + 100))?;
    while diff.rows[diff.selected].task != 4 { moved(&mut diff, &tracker, KeyCode::Down)?; }
    read_live(&mut diff, &tracker, Instant::now());
    assert!(diff.patch.iter().any(|line| line.to_string() == "Patch truncated."));
    tracker.end_task(4, true)?;
    refresh(&mut diff, &tracker);
    assert!(diff.patch.iter().any(|line| line.to_string() == "Patch truncated."));
    Ok(())
}

#[test]
fn an_executor_retry_updates_an_earlier_capture_until_the_next_capture() -> Result<()> {
    let (_dir, mut tracker, mut diff) = live_fixture(Changes::Snapshots)?;
    tracker.end_task(4, false)?;
    fs::write(tracker.cwd.join("src/new.rs"), "fresh retry\n")?;
    while diff.rows[diff.selected].task != 4 { moved(&mut diff, &tracker, KeyCode::Down)?; }
    read_live(&mut diff, &tracker, Instant::now());
    assert!(diff.patch.iter().any(|line| line.to_string() == "+fresh retry"));
    diff.set_running(BTreeSet::new(), false);
    refresh(&mut diff, &tracker);
    assert!(!diff.patch.iter().any(|line| line.to_string() == "+fresh retry"));
    assert!(diff.patch.iter().any(|line| line.to_string() == "+fresh"));
    Ok(())
}

#[test]
fn a_running_diff_job_does_not_hold_up_the_next_read_and_closing_cancels_it() {
    let (started, running) = mpsc::channel();
    let mut diff = Diff::default();
    let (stopped, cancelled) = mpsc::channel();
    diff.rows_job = read_in_background(move |cancelled| {
        started.send(()).unwrap();
        let deadline = Instant::now() + DIFF_TIMEOUT;
        while !cancelled.load(Ordering::Relaxed) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        stopped.send(cancelled.load(Ordering::Relaxed)).unwrap();
        Ok((Vec::new(), Vec::new()))
    });
    running.recv_timeout(Duration::from_secs(5)).unwrap();
    let second = read_in_background(|_| true).unwrap();
    assert!(second.receiver.recv_timeout(Duration::from_secs(5)).unwrap());
    diff.close_live();
    assert!(cancelled.recv_timeout(Duration::from_secs(5)).unwrap());
}

#[test]
fn pending_captured_reads_are_invalidated_by_source_or_selection() -> Result<()> {
    let (_dir, tracker, _) = fixture(Changes::Snapshots)?;
    let mut diff = Diff::default();
    diff.refresh("first", &tracker);
    assert!(text(&terminal(&diff, 60, 16)).contains("reading…"));
    let (tx, receiver) = mpsc::channel();
    diff.rows_job = Some(ReadJob { receiver, cancelled: Arc::new(AtomicBool::new(false)) });
    let mut other = tracker.clone();
    other.cwd = other.cwd.join("moved");
    diff.refresh("second", &other);
    assert!(tx.send(Ok((Vec::new(), vec!["old folder".into()]))).is_err());
    refresh(&mut diff, &tracker);
    let (tx, receiver) = mpsc::channel();
    diff.patch_job = Some(ReadJob { receiver, cancelled: Arc::new(AtomicBool::new(false)) });
    moved(&mut diff, &tracker, KeyCode::Down)?;
    assert!(tx.send(vec![Line::raw("old selection")]).is_err());
    assert!(text(&terminal(&diff, 108, 30)).contains("+more"));
    Ok(())
}

#[test]
fn diff_keeps_the_selected_basename_and_scrolls_to_the_end_of_long_lines() -> Result<()> {
    let (_dir, mut tracker, _) = fixture(Changes::Snapshots)?;
    tracker.begin_task(4, "Long line")?;
    let path = tracker.cwd.join("a-very-long-directory-name/another-long-directory/keep-this-basename.txt");
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(&path, format!("{} END_OF_PATCH\n", "x".repeat(220)))?;
    tracker.end_task(4, true)?;
    let mut diff = Diff::default();
    refresh(&mut diff, &tracker);
    while diff.rows[diff.selected].file.as_ref() != Some(&path) {
        assert!(diff.selected + 1 < diff.rows.len());
        moved(&mut diff, &tracker, KeyCode::Down)?;
    }
    let out = text(&terminal(&diff, 108, 30));
    assert!(out.lines().find(|line| line.starts_with('▌')).unwrap().contains("keep-this-basename.txt"), "{out}");
    assert!(!out.contains("END_OF_PATCH"), "{out}");
    for _ in 0..24 { moved(&mut diff, &tracker, KeyCode::Right)?; }
    assert!(text(&terminal(&diff, 108, 30)).contains("END_OF_PATCH"));
    Ok(())
}

#[test]
fn git_diff_names_new_protected_files_without_reading_them_as_patches() -> Result<()> {
    let (_dir, mut tracker, _) = fixture(Changes::Git)?;
    let cwd = tracker.cwd.clone();
    // Simulate a remote that existed when the branch was published.
    git(&cwd, &["remote", "add", "old", "."])?;
    git(&cwd, &["remote", "remove", "old"])?;
    fs::write(cwd.join(".git/info/exclude"), ".ssh/\n")?;
    tracker.begin_task(4, "Protected files")?;
    fs::write(cwd.join(".env"), "SECRET_FIXTURE")?;
    fs::create_dir(cwd.join(".ssh"))?;
    fs::write(cwd.join(".ssh/ignored"), "IGNORED_FIXTURE")?;
    tracker.end_task(4, true)?;
    assert_eq!(tracker.tasks[&4].protected, [PathBuf::from(".env")].into());
    tracker.begin_task(5, "Later task")?;
    tracker.end_task(5, true)?;
    assert!(tracker.tasks[&5].protected.is_empty());
    let tracker = serde_json::from_str(&serde_json::to_string(&tracker)?)?;
    let mut diff = Diff::default();
    refresh(&mut diff, &tracker);
    while diff.rows[diff.selected].task != 4 { moved(&mut diff, &tracker, KeyCode::Down)?; }
    let out = text(&terminal(&diff, 108, 30));
    assert!(out.contains("not committed: .env (protected)") && out.contains("no remotes configured"), "{out}");
    for hidden in ["SECRET_FIXTURE", "IGNORED_FIXTURE", ".ssh", "nothing is pushed"] {
        assert!(!out.contains(hidden), "{out}");
    }
    Ok(())
}

#[test]
fn discard_requires_the_typed_second_step() -> Result<()> {
    let (_dir, tracker, _) = fixture(Changes::Git)?;
    let mut diff = Diff::default();
    let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
    assert!(diff.key(&tracker, key(KeyCode::Char('d')), true, true)?.is_none());
    assert!(diff.key(&tracker, key(KeyCode::Enter), true, true).is_err());
    assert!(diff.confirming());
    for c in "discard".chars() {
        assert!(diff.key(&tracker, key(KeyCode::Char(c)), true, true)?.is_none());
    }
    assert!(matches!(diff.key(&tracker, key(KeyCode::Enter), true, true)?,
        Some(Command::Finish(EndAction::Discard, Some(text))) if text == "discard"));
    Ok(())
}
