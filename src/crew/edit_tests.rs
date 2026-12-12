use super::*;
use anyhow::Result;
use serde_json::Value;
use std::io::Cursor;

#[test]
fn claude_hook_reads_recorded_edit_and_ignores_shell() -> Result<()> {
    let fixture = include_bytes!("../../tests/fixtures/crew/claude-pretooluse-synthetic.json");
    assert_eq!(hook::edit_path(Cursor::new(fixture))?.as_deref(),
        Some("/home/user/project/untracked/claude.txt"));
    assert_eq!(hook::edit_path(br#"{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"file_path":"x"}}"#.as_slice())?, None);
    Ok(())
}

#[test]
fn codex_reverse_fixture_preserves_live_file_and_undo_restores_bytes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("repo");
    let store = dir.path().join("state");
    let outside = dir.path().join("outside");
    std::fs::create_dir(&root)?;
    std::fs::create_dir(&store)?;
    std::fs::create_dir(&outside)?;
    let path = outside.join("codex.txt");
    let after = b"parser = 'new'\n";
    std::fs::write(&path, after)?;
    let frame: Value = serde_json::from_str(include_str!("../../tests/fixtures/crew/codex-filechange-synthetic.jsonl"))?;
    let diff = frame["params"]["item"]["changes"][0]["diff"].as_str().unwrap();
    let mut tracker = changes::Tracker::new(model::Changes::Snapshots, &root, &store, "codex-fixture", &[], (20, 1))?;
    tracker.begin_task(1, "Edit")?;
    tracker.record_patch(1, &path, &driver::PatchKind::Update, diff)?;
    assert_eq!(std::fs::read(&path)?, after);
    assert_eq!(tracker.end_task(1, true)?.files, vec![path.clone()]);
    assert!(tracker.diff(1, Some(&path))?.contains("-parser = 'old'"));
    tracker.undo(1, Some(&path), "undo")?;
    assert_eq!(std::fs::read(&path)?, b"parser = 'old'\n");
    Ok(())
}

#[test]
fn unavailable_preimage_has_no_undo() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("repo");
    let store = dir.path().join("state");
    std::fs::create_dir(&root)?;
    std::fs::create_dir(&store)?;
    let mut tracker = changes::Tracker::new(model::Changes::Snapshots, &root, &store, "untracked-fixture", &[], (20, 1))?;
    tracker.begin_task(1, "Edit")?;
    let path = dir.path().join("agy.txt");
    std::fs::write(&path, b"changed")?;
    tracker.observe_edit(1, &path)?;
    assert_eq!(tracker.end_task(1, true)?.files, vec![path.clone()]);
    assert!(tracker.diff(1, Some(&path))?.contains("untracked"));
    assert!(tracker.undo(1, Some(&path), "undo").is_err());
    assert_eq!(std::fs::read(&path)?, b"changed");
    Ok(())
}

#[test]
fn codex_synthetic_add_reverses_without_touching_live_file() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("repo");
    let store = dir.path().join("state");
    std::fs::create_dir(&root)?;
    std::fs::create_dir(&store)?;
    let created = dir.path().join("created");
    let mut tracker = changes::Tracker::new(model::Changes::Snapshots, &root, &store, "codex-add", &[], (20, 1))?;
    tracker.begin_task(1, "Edit")?;
    std::fs::write(&created, b"created\n")?;
    tracker.record_patch(1, &created, &driver::PatchKind::Add, "@@ -0,0 +1 @@\n+created\n")?;
    assert_eq!(std::fs::read(&created)?, b"created\n");
    tracker.end_task(1, true)?;
    tracker.undo(1, None, "undo")?;
    assert!(!created.exists());
    Ok(())
}

#[test]
fn codex_offset_patch_with_different_roundtrip_is_untracked() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("repo");
    let store = dir.path().join("state");
    std::fs::create_dir(&root)?;
    std::fs::create_dir(&store)?;
    let outside = dir.path().join("outside");
    let mut tracker = changes::Tracker::new(model::Changes::Snapshots, &root, &store, "codex-offset", &[], (20, 1))?;
    tracker.begin_task(1, "Edit")?;
    let postimage = b"new\nold\n";
    std::fs::write(&outside, postimage)?;
    // Reverse finds "new" on line 1. Forward finds "old" on the requested line 2.
    let err = tracker.record_patch(1, &outside, &driver::PatchKind::Update, "@@ -2 +2 @@\n-old\n+new\n").unwrap_err();
    assert!(err.to_string().contains("does not reproduce the current bytes"), "{err}");
    assert_eq!(tracker.end_task(1, true)?.files, std::slice::from_ref(&outside));
    assert!(tracker.diff(1, Some(&outside))?.contains("untracked"));
    assert!(tracker.undo(1, Some(&outside), "undo").is_err());
    assert_eq!(std::fs::read(outside)?, postimage);
    Ok(())
}

#[test]
fn codex_deletion_preserves_executable_mode_or_refuses_undo() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir()?;
    let root = dir.path().join("repo");
    let store = dir.path().join("state");
    std::fs::create_dir(&root)?;
    std::fs::create_dir(&store)?;
    let tracked = root.join("tracked");
    let outside = dir.path().join("outside");
    for path in [&tracked, &outside] {
        std::fs::write(path, b"executable\n")?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    }
    let mut tracker = changes::Tracker::new(model::Changes::Snapshots, &root, &store, "codex-delete", &[], (20, 1))?;
    tracker.begin_task(1, "Delete")?;
    let patch = "@@ -1 +0,0 @@\n-executable\n";
    for path in [&tracked, &outside] { std::fs::remove_file(path)?; }
    tracker.record_patch(1, &tracked, &driver::PatchKind::Delete, patch)?;
    let err = tracker.record_patch(1, &outside, &driver::PatchKind::Delete, patch).unwrap_err();
    assert!(err.to_string().contains("no recorded snapshot mode"), "{err}");
    tracker.end_task(1, true)?;
    assert!(tracker.undo(1, Some(&outside), "undo").is_err());
    assert!(!outside.exists());
    tracker.undo(1, Some(&tracked), "undo")?;
    assert_eq!(std::fs::read(&tracked)?, b"executable\n");
    assert_eq!(std::fs::metadata(tracked)?.permissions().mode() & 0o777, 0o700);
    Ok(())
}
