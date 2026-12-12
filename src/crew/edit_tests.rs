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

fn subagent_fixture() -> Result<(tempfile::TempDir, crate::config::Paths, crate::config::Config)> {
    let temp = tempfile::tempdir()?;
    let paths = crate::config::Paths::with_home(temp.path());
    paths.ensure()?;
    std::fs::create_dir_all(paths.config_dir.join("agents"))?;
    for name in ["lint", "rev"] {
        std::fs::write(paths.config_dir.join(format!("agents/{name}.md")), format!("---\nname: {name}\ndescription: Does {name}\n---\nBody\n"))?;
    }
    Ok((temp, paths.clone(), crate::config::Config::load(&paths)?))
}

fn spec(subagents: &[&str]) -> super::config::RoleConfig {
    super::config::RoleConfig { agent: crate::model::AgentKind::Codex, model: "m".into(), effort: "low".into(),
        subagents: subagents.iter().map(|name| name.to_string()).collect() }
}

#[test]
fn role_subagent_list_toggles_between_all_some_and_none() {
    let all = ["lint".to_owned(), "rev".to_owned()];
    let mut role = spec(&[]);
    assert!(role.allows_subagent("lint") && role.allows_subagent("rev"));
    role.toggle_subagent("lint", &all);
    assert_eq!(role.subagents, ["rev"]);
    assert!(!role.allows_subagent("lint"));
    role.toggle_subagent("rev", &all);
    assert_eq!(role.subagents, ["-"]);
    assert!(!role.allows_subagent("rev"));
    role.toggle_subagent("lint", &all);
    assert_eq!(role.subagents, ["lint"]);
    role.toggle_subagent("rev", &all);
    assert!(role.subagents.is_empty(), "every subagent enabled again is the default");
}

#[test]
fn role_launch_gets_only_the_enabled_subagents() -> Result<()> {
    use super::{driver::role_subagents, model::Role};
    let (_temp, paths, mut cfg) = subagent_fixture()?;
    let names = |role, spec: &super::config::RoleConfig, cfg: &crate::config::Config| -> Vec<String> {
        role_subagents(&paths, cfg, role, spec).into_iter().map(|(name, _, _)| name).collect()
    };
    assert_eq!(names(Role::Executor, &spec(&[]), &cfg), ["lint", "rev"]);
    assert_eq!(names(Role::Executor, &spec(&["rev"]), &cfg), ["rev"]);
    assert!(names(Role::Executor, &spec(&["-"]), &cfg).is_empty());
    assert!(names(Role::Coordinator, &spec(&[]), &cfg).is_empty(), "the Coordinator uses none");
    // Disabled for the agent in the shared config: never offered, whatever the role says.
    cfg.subagents.insert("lint".into(), crate::config::SkillCfg { agents: Some(vec!["claude".into()]) });
    assert_eq!(names(Role::Executor, &spec(&[]), &cfg), ["rev"]);
    Ok(())
}

#[test]
fn claude_plugin_holds_only_the_role_subagents_and_codex_instructions_list_them() -> Result<()> {
    use std::path::PathBuf;
    let (_temp, paths, cfg) = subagent_fixture()?;
    let rev: PathBuf = paths.config_dir.join("agents/rev.md");
    let plugin = super::hook::plugin(&paths.generated, &[("rev".into(), rev)])?;
    assert!(plugin.path().join("agents/rev.md").is_file());
    assert!(!plugin.path().join("agents/lint.md").exists());
    assert!(plugin.path().join("hooks/hooks.json").is_file());
    let bare = super::hook::plugin(&paths.generated, &[])?;
    assert!(!bare.path().join("agents").exists());
    let text = crate::render::codex_instructions_for(&paths, &cfg, &|name| name == "rev");
    assert!(text.contains("- rev: Does rev") && !text.contains("lint"), "{text}");
    let none = crate::render::codex_instructions_for(&paths, &cfg, &|_| false);
    assert!(!none.contains("## Subagents"), "{none}");
    assert!(crate::render::codex_instructions(&paths, &cfg).contains("- lint:"));
    Ok(())
}

#[test]
fn claude_role_denies_every_subagent_it_may_not_use() -> Result<()> {
    use super::driver::denied_subagents;
    let (_temp, paths, _cfg) = subagent_fixture()?;
    let some = denied_subagents(&paths, &["rev".into()]);
    assert!(some.contains(&"lint".to_owned()) && some.contains(&"Explore".to_owned())
        && some.contains(&"general-purpose".to_owned()) && !some.contains(&"rev".to_owned()), "{some:?}");
    assert_eq!(denied_subagents(&paths, &[]), ["*"], "nothing allowed denies all");
    let rules = crate::adapters::claude::subagent_deny_rules(&some);
    assert!(rules.contains(&"Task(lint)".to_owned()) && rules.contains(&"Agent(Explore)".to_owned()));
    assert_eq!(crate::adapters::claude::subagent_deny_rules(&["*".into()]), ["Task", "Agent"]);
    Ok(())
}

#[test]
fn codex_and_agy_role_instructions_state_the_subagent_scope() {
    let some = crate::render::subagent_scope_note(&["rev".into(), "lint".into()]);
    assert!(some.contains("only these subagents: rev, lint") && some.contains("home instructions does not apply"), "{some}");
    let none = crate::render::subagent_scope_note(&[]);
    assert!(none.contains("uses no subagents") && none.contains("does not apply"), "{none}");
}

#[test]
fn a_subagent_named_like_the_none_marker_is_ignored() -> Result<()> {
    let (_temp, paths, _cfg) = subagent_fixture()?;
    std::fs::write(paths.config_dir.join("agents/-.md"), "---\nname: -\n---\nBody\n")?;
    let names: Vec<String> = crate::settings::subagents(&paths).into_iter().map(|(n, _)| n).collect();
    assert_eq!(names, ["lint", "rev"]);
    Ok(())
}
