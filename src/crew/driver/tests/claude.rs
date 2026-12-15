use crate::crew::driver::test_support::{fixture, next, turn};

#[test]
fn claude_context_uses_latest_main_prompt_and_its_model_window() -> Result<()> {
    let mut cmd = Command::new("python3");
    cmd.args(["-u", "-c", r#"import json; f=json.loads(input()); print(json.dumps(dict(type='control_response', response=dict(subtype='success', request_id=f['request_id']))))"#]);
    let mut driver = ClaudeDriver::spawn(&mut cmd, "claude-haiku-5-5", "low", None)?;
    let recorded = fixture("claude-context-live.jsonl");
    let mut lines = recorded.lines();
    for (input, new_input, preceding_input) in [(7950, 7301, 100), (7989, 418, 200)] {
        driver.events.clear();
        driver.frame(&json!({"type":"assistant","message":{"model":"claude-haiku-5-5","usage":{"input_tokens":preceding_input}}}));
        driver.frame(&serde_json::from_str(lines.next().unwrap())?);
        driver.frame(&json!({"type":"assistant","parent_tool_use_id":"child","message":{
            "model":"claude-haiku-5-5","usage":{"input_tokens":300}
        }}));
        driver.frame(&serde_json::from_str(lines.next().unwrap())?);
        // New input and cache writes count; cache reads (649, 7571) only fill the context.
        assert!(matches!(driver.events[0], DriverEvent::Usage { input: Some(n), cache_read: Some(cache), output: Some(_) }
            if n == new_input && cache == input - new_input));
        assert!(matches!(driver.events[1], DriverEvent::ContextUsage(Some(usage))
            if usage.input == input && usage.window.get() == 1_000_000));
    }
    driver.events.clear();
    driver.frame(&json!({"type":"result","subtype":"success","usage":{}}));
    assert!(matches!(driver.events[0], DriverEvent::Usage { input: None, cache_read: None, output: None }));
    driver.events.clear();
    driver.frame(&json!({"type":"result","subtype":"success"}));
    assert!(matches!(driver.events[0], DriverEvent::ContextUsage(None)));
    Ok(())
}

#[test]
fn parses_recorded_controls_and_result() -> Result<()> {
    let mut cmd = Command::new("python3");
    cmd.args(["-u", "-c", r#"import json; f=json.loads(input()); print(json.dumps(dict(type='control_response', response=dict(subtype='success', request_id=f['request_id']))))"#]);
    let mut driver = ClaudeDriver::spawn(&mut cmd, "haiku", "low", None)?;
    for line in fixture("claude-controls.jsonl").lines() {
        let frame: Value = serde_json::from_str(line)?;
        if let Some(frame) = frame.get("receive") {
            driver.frame(frame);
        }
    }
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Ready { .. })));
    driver.frame(&serde_json::from_str(&fixture("claude-plan-mcp-live.jsonl"))?);
    assert!(driver.events.iter().any(|event| matches!(event,
        DriverEvent::ToolEnd { ok: false, summary, .. } if summary.contains("while in plan mode"))));
    assert!(driver.events.iter().any(|e| matches!(e, DriverEvent::Exited { error: Some(error), .. } if error.contains("Not logged in"))));
    Ok(())
}

#[test]
fn claude_child_checks_input_and_replays_turn() -> Result<()> {
    let script = r#"
import json, sys
def read(): return json.loads(sys.stdin.readline())
def write(value): print(json.dumps(value), flush=True)
def check(kind): 
    frame = read()
    assert frame['request']['subtype'] == kind, frame
    return frame
def ack(frame, subtype='success'):
    write(dict(type='control_response', response=dict(subtype=subtype, request_id=frame['request_id'])))
ack(check('initialize'))
frame = read()
assert frame['session_id'] == '' and frame['message']['content'] == 'seed and prompt'
write(dict(type='control_request', request_id='p', request=dict(subtype='can_use_tool', tool_name='Bash', input={'command':'pwd'})))
assert read()['response']['response']['behavior'] == 'deny'
write(dict(type='control_request', request_id='cancelled', request=dict(subtype='can_use_tool', tool_name='Bash', input={'command':'pwd'})))
write(dict(type='control_cancel_request', request_id='cancelled'))
ack(check('interrupt'))
with open(sys.argv[1]) as recorded:
    for line in recorded:
        frame = json.loads(line).get('receive', {})
        if frame.get('type') in ['system', 'result']:
            write(frame)
            if frame['type'] == 'result': break
mode = check('set_permission_mode')
assert mode['request']['mode'] == 'bypassPermissions'
ack(mode)
ack(check('set_model'), 'error')
"#;
    let mut cmd = Command::new("python3");
    cmd.args(["-u", "-c", script]).arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/crew/claude-controls.jsonl"));
    let mut driver = ClaudeDriver::spawn(&mut cmd, "haiku", "low", None)?;
    driver.send(turn("seed and prompt"))?;
    assert!(!driver.steer("wait")?);
    assert!(matches!(next(&mut driver)?, DriverEvent::Permission { path: None, .. }));
    driver.answer("p".into(), Answer::Permission(false))?;
    assert!(matches!(next(&mut driver)?, DriverEvent::Permission { id, .. } if id == "cancelled"));
    assert!(matches!(next(&mut driver)?, DriverEvent::PermissionCancelled { id } if id == "cancelled"));
    driver.interrupt()?;
    assert!(matches!(next(&mut driver)?, DriverEvent::Ready { .. }));
    assert!(matches!(next(&mut driver)?, DriverEvent::Cost { .. }));
    assert!(matches!(next(&mut driver)?, DriverEvent::TurnDone { .. }));
    driver.approvals = Some(Approvals::Auto);
    driver.set_approvals(Approvals::Bypass)?;
    let error = driver.set_model("sonnet", Some("low")).unwrap_err();
    assert!(error.to_string().contains("rejected"));
    assert!(matches!(next(&mut driver)?, DriverEvent::Exited { code: Some(0), .. }));
    Box::new(driver).shutdown()
}

#[test]
fn claude_control_stops_waiting_for_an_unresponsive_child() -> Result<()> {
    let script = r#"
import json, sys
f = json.loads(input())
print(json.dumps(dict(type='control_response', response=dict(subtype='success', request_id=f['request_id']))), flush=True)
for _ in sys.stdin:
    pass
"#;
    let mut cmd = Command::new("python3");
    cmd.args(["-u", "-c", script]);
    let mut driver = ClaudeDriver::spawn(&mut cmd, "haiku", "low", None)?;
    let started = Instant::now();
    let error = driver.set_model("sonnet", Some("low")).unwrap_err();
    assert!(error.to_string().contains("timed out"));
    assert!(started.elapsed() < Duration::from_secs(2));
    Box::new(driver).shutdown()
}

#[test]
fn claude_reports_each_successful_file_tool_once() -> Result<()> {
    let mut cmd = Command::new("python3");
    cmd.args(["-u", "-c", r#"import json; f=json.loads(input()); print(json.dumps(dict(type='control_response', response=dict(subtype='success', request_id=f['request_id']))))"#]);
    let mut driver = ClaudeDriver::spawn(&mut cmd, "haiku", "low", None)?;
    for (id, name) in [("a", "Edit"), ("b", "Write"), ("c", "Edit"), ("d", "Read")] {
        driver.frame(&json!({"type":"assistant","message":{"content":[
            {"type":"tool_use","id":id,"name":name,"input":{"file_path":id}}
        ]}}));
    }
    for id in ["c", "b", "d", "b", "a"] {
        driver.frame(&json!({"type":"user","message":{"content":[
            {"type":"tool_result","tool_use_id":id,"is_error":id == "c","content":"result"}
        ]}}));
    }
    let changes = driver.events.iter().filter_map(|event| match event {
        DriverEvent::FileChange { path, .. } => Some(path.as_str()),
        _ => None,
    }).collect::<Vec<_>>();
    assert_eq!(changes, ["b", "a"]);
    Ok(())
}

#[test]
fn claude_edit_approval_preserves_old_and_new_strings() -> Result<()> {
    let mut cmd = Command::new("python3");
    cmd.args(["-u", "-c", r#"import json; f=json.loads(input()); print(json.dumps(dict(type='control_response', response=dict(subtype='success', request_id=f['request_id']))))"#]);
    let mut driver = ClaudeDriver::spawn(&mut cmd, "haiku", "low", None)?;
    driver.frame(&json!({"type":"control_request","request_id":"edit","request":{
        "subtype":"can_use_tool","tool_name":"Edit","tool_use_id":"op",
        "input":{"file_path":"sample","old_string":"-- old text","new_string":"++ new text","replace_all":true}
    }}));
    let Some(DriverEvent::Permission { edit: Some(edit), .. }) = driver.events.pop_back()
        else { panic!("expected a structured edit"); };
    assert_eq!(driver.edit_tool_id("edit"), Some("op"));
    let text = edit.text_edit.expect("expected separate old and new strings");
    assert_eq!((text.old.as_str(), text.new.as_str()), ("-- old text", "++ new text"));
    assert_eq!(edit.tool, "Edit (all matches)");
    Ok(())
}

#[test]
fn claude_cost_is_the_difference_and_resume_checks_the_native_id() -> Result<()> {
    let mut cmd = Command::new("python3");
    cmd.args(["-u", "-c", r#"import json; f=json.loads(input()); print(json.dumps(dict(type='control_response', response=dict(subtype='success', request_id=f['request_id']))))"#]);
    let mut driver = ClaudeDriver::spawn(&mut cmd, "haiku", "low", None)?;
    for (total, delta) in [(0.01, 0.01), (0.03, 0.02), (0.03, 0.0), (0.07, 0.04), (0.06, 0.0), (0.08, 0.01)] {
        driver.events.clear();
        driver.frame(&json!({"type":"result","subtype":"success","total_cost_usd":total}));
        assert!(driver.events.iter().any(|event| matches!(event, DriverEvent::Cost { usd } if (usd - delta).abs() < 1e-10)));
    }
    for (id, accepted) in [("requested", true), ("different", false)] {
        driver.events.clear();
        driver.native_id = None;
        driver.expected_resume = Some("requested".into());
        driver.frame(&json!({"type":"system","subtype":"init","session_id":id}));
        if accepted {
            assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Ready { native_id, .. }) if native_id == id));
        } else {
            assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Exited { .. })));
        }
        assert_eq!(driver.native_id(), accepted.then_some(id));
    }
    Ok(())
}

#[test]
fn claude_sends_a_base64_image_block() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let image = dir.path().join("pixel.gif");
    std::fs::write(&image, b"GIF89a\x01\0\x01\0")?;
    let script = r#"
import json
init = json.loads(input())
print(json.dumps(dict(type='control_response', response=dict(subtype='success', request_id=init['request_id']))))
frame = json.loads(input())
assert frame['message']['content'] == [
    dict(type='text', text='Describe it'),
    dict(type='image', source=dict(type='base64', media_type='image/gif', data='R0lGODlhAQABAA=='))]
print(json.dumps(dict(type='result', subtype='success')))
"#;
    let mut command = Command::new("python3");
    command.args(["-u", "-c", script]);
    let mut driver = ClaudeDriver::spawn(&mut command, "haiku", "low", None)?;
    let mut input = turn("Describe it");
    input.images.push(image);
    driver.send(input)?;
    assert!(matches!(next(&mut driver)?, DriverEvent::ContextUsage(None)));
    assert!(matches!(next(&mut driver)?, DriverEvent::TurnDone { .. }));
    Box::new(driver).shutdown()
}

#[test]
fn role_files_keep_skills_and_capture_without_interactive_plugins() -> Result<()> {
    use crate::{config::Config, crew::driver::{BuildContext, RoleConfig, role_request}, env, model::AgentKind};
    use std::{fs, os::unix::fs::PermissionsExt};

    let dir = tempfile::tempdir()?;
    let paths = Paths::with_home(dir.path());
    let home = paths.claude_root();
    fs::create_dir_all(paths.config_dir.join("claude"))?;
    fs::create_dir_all(paths.skills_dir().join("shared"))?;
    fs::write(paths.skills_dir().join("shared/SKILL.md"), "Shared skill")?;
    let plugins = home.join("plugins");
    for name in ["tools", "security-guidance", "off"] {
        let root = plugins.join(name);
        fs::create_dir_all(root.join("skills/check"))?;
        fs::write(root.join("skills/check/SKILL.md"), name)?;
        fs::create_dir_all(root.join("hooks"))?;
        let event = if name == "security-guidance" { "PreToolUse" } else { "SessionStart" };
        fs::write(root.join("hooks/hooks.json"), json!({"hooks":{(event):[{"hooks":[{"type":"command","command":"example"}]}]}}).to_string())?;
    }
    fs::write(plugins.join("installed_plugins.json"), json!({"plugins":{
        "tools@test":[{"installPath":plugins.join("tools")}],
        "security-guidance@test":[{"installPath":plugins.join("security-guidance")}],
        "security-guidance@missing":[{"installPath":plugins.join("missing")}],
        "security-guidance@disabled":[{"installPath":plugins.join("off")}],
        "off@test":[{"installPath":plugins.join("off")}]
    }}).to_string())?;
    let full = json!({
        "hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"user"}]}]},
        "theme":"dark", "statusLine":{"type":"command","command":"status"}, "disableAllHooks":false,
        "env":{"API_TOKEN":"fixture-secret"}, "permissions":{"deny":["Read(.env)"]},
        "enabledPlugins":{"tools@test":true, "security-guidance@test":true,
            "security-guidance@missing":true, "security-guidance@disabled":false, "off@test":false}
    });
    fs::write(env::claude_settings(&paths), full.to_string())?;
    let cfg = Config::load(&paths)?;
    let spec = RoleConfig { agent: AgentKind::Claude, model: String::new(), effort: String::new(), subagents: vec![] };
    let context = BuildContext { paths: &paths, cwd: dir.path(), crew: "crew", frag_session: "session",
        driver_id: "driver", instructions: "role", resume: None };
    for role in Role::ALL {
        let mut req = role_request(role, &spec, Approvals::Ask, &context, &cfg)?;
        let files = LaunchFiles::prepare(&mut req, &paths)?;
        let cmd = ClaudeAdapter::new(home.clone()).headless_command(&req, cfg.agent(spec.agent))?;
        let args = cmd.get_args().collect::<Vec<_>>();
        assert!(!args.iter().any(|arg| arg.to_string_lossy().contains("fixture-secret")));
        let file = req.injection.settings_file.as_ref().unwrap();
        assert!(args.windows(2).any(|pair| pair[0] == "--settings" && pair[1] == file));
        assert_eq!(fs::metadata(file)?.permissions().mode() & 0o777, 0o600);
        let settings: Value = serde_json::from_slice(&fs::read(file)?)?;
        let synced: Value = serde_json::from_slice(&fs::read(home.join("settings.json"))?)?;
        println!("{role} Claude settings (compact JSON) {} -> {} bytes", synced.to_string().len(), settings.to_string().len());
        for key in ["hooks", "theme", "statusLine", "disableAllHooks"] {
            assert!(settings.get(key).is_none());
        }
        assert_eq!(settings["permissions"], full["permissions"]);
        assert_eq!(settings["env"], full["env"]);
        assert_eq!(settings["autoMemoryDirectory"], json!(paths.memory_dir()));
        let enabled = if role == Role::Reviewer { json!({"security-guidance@test":true}) } else { json!({}) };
        assert_eq!(settings["enabledPlugins"], enabled);
        let dirs: Vec<_> = args.windows(2).filter(|pair| pair[0] == "--plugin-dir")
            .map(|pair| std::path::Path::new(pair[1])).collect();
        if role == Role::Coordinator {
            assert!(dirs.is_empty() && files._plugin.is_none());
        } else {
            assert_eq!(dirs.len(), 2);
            let hooks: Value = serde_json::from_slice(&fs::read(dirs[0].join("hooks/hooks.json"))?)?;
            assert!(hooks["hooks"]["PreToolUse"][0]["hooks"][0]["command"].as_str().unwrap().contains("crew hook pre-tool"));
            assert!(hooks["hooks"].get("SessionStart").is_none());
            assert_eq!(fs::read_to_string(dirs[0].join("skills/shared/SKILL.md"))?, "Shared skill");
            assert_eq!(fs::read_to_string(dirs[1].join("skills/check/SKILL.md"))?, "tools");
            assert!(!dirs[1].join("hooks").exists());
            assert_eq!(fs::read_to_string(dirs[1].join(".claude-plugin/plugin.json"))?, r#"{"name":"tools"}"#);
        }
        drop(files);
        assert!(!file.exists() && dirs.iter().all(|d| !d.exists()));
        let unchanged: Value = serde_json::from_slice(&fs::read(home.join("settings.json"))?)?;
        assert_eq!(synced, unchanged);
        for (key, value) in full.as_object().unwrap() { assert_eq!(synced[key], *value); }
    }
    Ok(())
}
