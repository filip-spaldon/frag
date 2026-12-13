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
        assert!(matches!(driver.events[0], DriverEvent::Usage { input, .. } if input == new_input));
        assert!(matches!(driver.events[1], DriverEvent::ContextUsage(Some(usage))
            if usage.input == input && usage.window.get() == 1_000_000));
    }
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
fn claude_edit_approval_preserves_old_and_new_strings() -> Result<()> {
    let mut cmd = Command::new("python3");
    cmd.args(["-u", "-c", r#"import json; f=json.loads(input()); print(json.dumps(dict(type='control_response', response=dict(subtype='success', request_id=f['request_id']))))"#]);
    let mut driver = ClaudeDriver::spawn(&mut cmd, "haiku", "low", None)?;
    driver.frame(&json!({"type":"control_request","request_id":"edit","request":{
        "subtype":"can_use_tool","tool_name":"Edit",
        "input":{"file_path":"sample","old_string":"-- old text","new_string":"++ new text","replace_all":true}
    }}));
    let Some(DriverEvent::Permission { edit: Some(edit), .. }) = driver.events.pop_back()
        else { panic!("expected a structured edit"); };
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
