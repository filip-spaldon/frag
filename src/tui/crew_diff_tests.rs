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
    let dir = tempfile::tempdir()?;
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

fn moved(diff: &mut Diff, tracker: &Tracker, code: KeyCode) -> Result<()> {
    diff.key(tracker, KeyEvent::new(code, KeyModifiers::NONE), true, false)?;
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
    diff.refresh(&tracker)?;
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
    diff.refresh(&tracker)?;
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
        "nothing is pushed",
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
    diff.refresh(&tracker)?;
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
    diff.refresh(&tracker)?;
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
    diff.refresh(&tracker)?;
    let out = text(&terminal(&diff, 108, 30));
    for part in ["✓ 41  ", "✓ 43  ", "task 41", "t41-before → t41-after"] { assert!(out.contains(part), "{part}\n{out}"); }
    Ok(())
}
