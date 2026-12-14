use crate::crew::driver::test_support::{fixture, next, turn};

const ACP: &str = r#"
import json, sys
def read(method):
    msg = json.loads(input())
    assert msg.get('method') == method and msg['jsonrpc'] == '2.0', msg
    return msg
def send(msg): print(json.dumps(dict(jsonrpc='2.0', **msg)), flush=True)
def reply(msg, result): send(dict(id=msg['id'], result=result))
with open(sys.argv[1]) as recorded:
    init = json.loads(recorded.readline())['receive']['result']
reply(read('initialize'), init)
new = read('session/new')
assert new['params']['mcpServers'][0]['name'] == 'frag'
options = {'model':'gemini-4-neon', 'thought_level':'high', 'mode':'default'}
def config():
    return [dict(id=key, currentValue=value) for key,value in options.items()]
reply(new, {'sessionId':'<session>', 'configOptions':config()})
if sys.argv[3] == 'parser': sys.exit()
for key, value in [('model','gemini-4-hydrogen'), ('thought_level','low'), ('mode','plan')]:
    req=read('session/set_config_option')
    assert req['params'] == dict(sessionId='<session>', configId=key, value=value)
    options[key] = value
    reply(req, {'configOptions':config()})
prompt = read('session/prompt')
assert prompt['params']['prompt'][0]['text'] == 'role instructions\n\nseed and prompt'
if sys.argv[3] == 'mcp':
    options = [dict(optionId='allow-1',kind='allow_once'),dict(optionId='deny-1',kind='reject_once')]
    for server, tool in [('frag', 'crew_done'), ('external', 'crew_done'), ('frag', 'crew_run')]:
        call = dict(toolCallId=server+'/'+tool, title='MCP Tool '+tool, kind='execute',
                    rawInput=dict(ServerName=server, ToolName=tool, Arguments={}))
        send(dict(method='session/update',params=dict(sessionId='<session>',update=dict(sessionUpdate='tool_call', **call))))
        send(dict(id=tool,method='session/request_permission',params=dict(sessionId='<session>',
                  toolCall=dict(toolCallId=call['toolCallId']),options=options)))
        expected = 'allow-1' if (server,tool) == ('frag','crew_done') else 'deny-1'
        assert read(None)['result'] == {'outcome':{'outcome':'selected','optionId':expected}}
    reply(prompt, dict(stopReason='end_turn'))
    sys.exit()
send(dict(id='perm',method='session/request_permission',params=dict(sessionId='<session>',
          toolCall=dict(toolCallId='t', title='Read file'),
          options=[dict(optionId='allow-1',kind='allow_once'),dict(optionId='deny-1',kind='reject_once')])))
if sys.argv[3] == 'cancel':
    send(dict(id=23,method='session/request_permission',params=dict(sessionId='<session>',toolCall={})))
    replies = [read(None), read(None)]
    assert {msg['id'] for msg in replies} == {'perm',23}
    assert all(msg['result'] == {'outcome':{'outcome':'cancelled'}} for msg in replies)
else:
    assert read(None)['result'] == {'outcome':{'outcome':'selected','optionId':'deny-1'}}
assert read('session/cancel')['params']['sessionId'] == '<session>'
def replay(prompt):
    with open(sys.argv[2]) as recorded:
        for line in recorded:
            frame=json.loads(line)
            if 'id' in frame: frame['id']=prompt['id']
            print(json.dumps(frame), flush=True)
replay(prompt)
req=read('session/set_config_option')
assert req['params']['configId']=='model' and req['params']['value']=='gemini-4-carbon'
options['model']='gemini-4-carbon'
reply(req, {'configOptions':config()})
prompt = read('session/prompt')
assert prompt['params']['prompt'][0]['text'] == 'another turn'
replay(prompt)
"#;

fn test_driver(mode: &str) -> Result<AgyDriver> {
    let mut cmd = Command::new("python3");
    cmd.args(["-u", "-c", ACP]).args(["agy-acp-init.jsonl", "agy-acp-live-turn.jsonl"]
        .map(|name| Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/crew").join(name)));
    cmd.arg(mode);
    let options = if mode == "parser" { vec![] } else { vec![
        ("model", "gemini-4-hydrogen".into()), ("thought_level", "low".into()), ("mode", "plan".into())
    ] };
    AgyDriver::spawn(&mut cmd, AcpSetup { cwd: "/fixture".into(), mcp_servers: json!([{"name":"frag"}]),
        options, preamble: "role instructions".into() }, "low".into())
}

#[test]
fn parses_recorded_acp_reply_and_usage() -> Result<()> {
    let mut driver = test_driver("parser")?;
    driver.active = Some((90, Role::Executor));
    for line in fixture("agy-acp-live-turn.jsonl").lines() { driver.frame(serde_json::from_str(line)?)?; }
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Ready { .. })));
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::TextDelta(text)) if text == "READY"));
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Usage { input: Some(9287), cache_read: Some(0), output: Some(27) })));
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::ContextUsage(None))));
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::TurnDone { text, .. }) if text == "READY"));
    Ok(())
}

#[test]
fn agy_context_combines_acp_window_and_prompt_input() -> Result<()> {
    let mut driver = test_driver("parser")?;
    driver.events.clear();
    let recorded = fixture("agy-context-live.jsonl");
    let mut lines = recorded.lines();
    driver.frame(serde_json::from_str(lines.next().unwrap())?)?;
    assert!(driver.events.is_empty());
    assert_eq!(driver.context_window, Some(1_048_576));
    driver.active = Some((90, Role::Executor));
    for line in lines { driver.frame(serde_json::from_str(line)?)?; }
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Usage { input: Some(10102), cache_read: _, output: Some(2) })));
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::ContextUsage(Some(usage)))
        if usage.input == 10104 && usage.window.get() == 1_048_576));
    Ok(())
}

#[test]
fn agy_multi_tool_turn_uses_last_usage_update_for_context_and_keeps_usage_separate() -> Result<()> {
    let mut driver = test_driver("parser")?;
    driver.events.clear();
    let recorded = fixture("agy-multi-tool-usage.jsonl");
    let mut lines = recorded.lines();
    // Initial usage_update before turn sets the window only.
    driver.frame(serde_json::from_str(lines.next().unwrap())?)?;
    assert_eq!(driver.context_window, Some(1_048_576));
    driver.active = Some((90, Role::Reviewer));
    for line in lines { driver.frame(serde_json::from_str(line)?)?; }
    let usage = driver.events.iter().find_map(|event| match event {
        DriverEvent::Usage { input: Some(input), output: Some(output), .. } => Some((*input, *output)),
        _ => None,
    });
    let context = driver.events.iter().find_map(|event| match event {
        DriverEvent::ContextUsage(usage) => Some(*usage),
        _ => None,
    }).expect("context event");
    // Consumption subtracts cache reads across the multi-tool turn; context comes from the last usage_update.used.
    assert_eq!(usage, Some((154_000, 6_000)));
    assert_eq!(context.map(|c| (c.input, c.window.get())), Some((148_000, 1_048_576)));

    // Without a usage_update in the next turn, context is unknown (None), never derived from cumulative inputTokens.
    driver.events.clear();
    driver.active = Some((91, Role::Reviewer));
    driver.frame(json!({"jsonrpc":"2.0","id":91,"result":{"stopReason":"end_turn",
        "usage":{"inputTokens":1_500_000,"outputTokens":100,"cachedReadTokens":1_400_000,"totalTokens":1_500_100}}}))?;
    assert!(driver.events.iter().any(|event| matches!(event, DriverEvent::Usage { input: Some(100_000), cache_read: _, output: Some(100) })));
    assert!(driver.events.iter().any(|event| matches!(event, DriverEvent::ContextUsage(None))));
    Ok(())
}

#[test]
fn agy_cache_reads_do_not_count_as_new_input_and_missing_usage_update_keeps_context_unknown() -> Result<()> {
    let recorded = fixture("agy-context-live.jsonl");
    let reply: Value = serde_json::from_str(recorded.lines().last().unwrap())?;
    // Cache reads are subtracted from new input when total == input + output, and left alone otherwise.
    for (total, new_input) in [(10_104, 1_102), (19_104, 10_102), (5, 10_102)] {
        let mut driver = test_driver("parser")?;
        driver.events.clear();
        driver.context_window = Some(1_048_576);
        driver.active = Some((90, Role::Executor));
        let mut reply = reply.clone();
        reply["result"]["usage"]["cachedReadTokens"] = json!(9_000);
        reply["result"]["usage"]["totalTokens"] = json!(total);
        driver.frame(reply)?;
        assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Usage { input: Some(input), cache_read: Some(9000), output: Some(2) }) if input == new_input));
        assert!(matches!(driver.events.pop_front(), Some(DriverEvent::ContextUsage(None))));
    }
    Ok(())
}

#[test]
fn parses_recorded_acp_edit_location() -> Result<()> {
    let mut driver = test_driver("parser")?;
    driver.active = Some((90, Role::Executor));
    driver.frame(serde_json::from_str(&fixture("agy-acp-edit-live.jsonl"))?)?;
    assert!(driver.events.iter().any(|event| matches!(event,
        DriverEvent::FileChange { path, patch: None, kind: None, .. } if path == "/fixture/README.md")));
    Ok(())
}

#[test]
fn agy_quota_preserves_reported_reset_time() -> Result<()> {
    let mut driver = test_driver("parser")?;
    driver.events.clear();
    driver.active = Some((90, Role::Executor));
    let fixture = fixture("agy-quota-synthetic.jsonl");
    let mut lines = fixture.lines();
    let before = chrono::Utc::now().timestamp();
    for line in lines.by_ref().take(2) { driver.frame(serde_json::from_str(line)?)?; }
    let after = chrono::Utc::now().timestamp();
    let delay = 4 * 3600 + 33 * 60;
    assert!(matches!(driver.events[1], DriverEvent::RateLimited { resets_at: Some(at) }
        if (before + delay..=after + delay).contains(&at)));

    driver.events.clear();
    driver.active = Some((91, Role::Executor));
    driver.frame(serde_json::from_str(lines.next().unwrap())?)?;
    assert!(matches!(driver.events[0], DriverEvent::RateLimited { resets_at: None }));
    assert_eq!(quota_reset("Individual quota reached. Resets in 8m28s.", 1_000), Some(1_000 + 8 * 60 + 28));
    assert_eq!(quota_reset("Resets in 1h5m28s.", 1_000), Some(1_000 + 3600 + 5 * 60 + 28));
    assert_eq!(quota_reset("Resets in 2d 3hrs, 10 mins and 5 secs.", 1_000), Some(1_000 + 2 * 86400 + 3 * 3600 + 10 * 60 + 5));
    assert_eq!(quota_reset("Resets in 5 months.", 1_000), None);
    assert_eq!(quota_reset("Resets in 10ms.", 1_000), None);
    Ok(())
}

#[test]
fn agy_child_checks_setup_controls_and_fresh_seed() -> Result<()> {
    let mut driver = test_driver("driver")?;
    driver.send(turn("seed and prompt"))?;
    assert!(!driver.steer("wait")?);
    assert!(matches!(next(&mut driver)?, DriverEvent::Ready { .. }));
    assert!(matches!(next(&mut driver)?, DriverEvent::Permission { id, .. } if id == "perm"));
    driver.answer("perm".into(), Answer::Permission(false))?;
    driver.interrupt()?;
    assert!(matches!(next(&mut driver)?, DriverEvent::TextDelta(_)));
    assert!(matches!(next(&mut driver)?, DriverEvent::Usage { .. }));
    assert!(matches!(next(&mut driver)?, DriverEvent::ContextUsage(None)));
    assert!(matches!(next(&mut driver)?, DriverEvent::TurnDone { .. }));
    assert_eq!(driver.set_model("gemini-4-carbon-low", Some("low"))?, Applied::Now);
    driver.send(turn("another turn"))?;
    assert!(matches!(next(&mut driver)?, DriverEvent::TextDelta(_)));
    assert!(matches!(next(&mut driver)?, DriverEvent::Usage { .. }));
    assert!(matches!(next(&mut driver)?, DriverEvent::ContextUsage(None)));
    assert!(matches!(next(&mut driver)?, DriverEvent::TurnDone { .. }));
    assert!(matches!(next(&mut driver)?, DriverEvent::Exited { code: Some(0), .. }));
    Box::new(driver).shutdown()
}

#[test]
fn agy_interrupt_cancels_pending_permissions_before_cancelling_the_turn() -> Result<()> {
    let mut driver = test_driver("cancel")?;
    driver.send(turn("seed and prompt"))?;
    assert!(matches!(next(&mut driver)?, DriverEvent::Ready { .. }));
    assert!(matches!(next(&mut driver)?, DriverEvent::Permission { id, .. } if id == "perm"));
    assert!(matches!(next(&mut driver)?, DriverEvent::Permission { id, .. } if id == "23"));
    driver.interrupt()?;
    assert!(driver.permissions.is_empty());
    assert!(matches!(next(&mut driver)?, DriverEvent::TextDelta(_)));
    assert!(matches!(next(&mut driver)?, DriverEvent::Usage { .. }));
    assert!(matches!(next(&mut driver)?, DriverEvent::ContextUsage(None)));
    assert!(matches!(next(&mut driver)?, DriverEvent::TurnDone { .. }));
    Box::new(driver).shutdown()
}

#[test]
fn agy_allows_only_the_current_roles_own_frag_mcp_tools() -> Result<()> {
    let mut driver = test_driver("mcp")?;
    let mut input = turn("seed and prompt");
    input.role = Role::Executor;
    driver.send(input)?;
    assert!(matches!(next(&mut driver)?, DriverEvent::Ready { .. }));
    for (tool, needs_host) in [("crew_done", false), ("crew_done", true), ("crew_run", true)] {
        assert!(matches!(next(&mut driver)?, DriverEvent::ToolStart { name, .. } if name == format!("MCP Tool {tool}")));
        if needs_host {
            assert!(matches!(next(&mut driver)?, DriverEvent::Permission { id, .. } if id == tool));
            driver.answer(tool.into(), Answer::Permission(false))?;
        }
    }
    assert!(matches!(next(&mut driver)?, DriverEvent::ContextUsage(None)));
    assert!(matches!(next(&mut driver)?, DriverEvent::TurnDone { .. }));
    assert!(matches!(next(&mut driver)?, DriverEvent::Exited { code: Some(0), .. }));
    Box::new(driver).shutdown()
}

#[test]
fn agy_loads_the_native_session_without_replaying_messages() -> Result<()> {
    let script = r#"
import json
def read(): return json.loads(input())
def reply(req, result): print(json.dumps(dict(jsonrpc='2.0', id=req['id'], result=result)))
init = read()
reply(init, dict(protocolVersion=1, agentCapabilities=dict(loadSession=True)))
load = read()
assert load['method'] == 'session/load'
assert load['params'] == dict(cwd='/fixture', mcpServers=[dict(name='frag')], sessionId='saved')
print(json.dumps(dict(jsonrpc='2.0', method='session/update', params=dict(sessionId='saved',
    update=dict(sessionUpdate='agent_message_chunk', content=dict(type='text', text='replayed'))))))
reply(load, {})
prompt = read()
assert prompt['params'] == dict(sessionId='saved', prompt=[dict(type='text', text='seed and prompt')])
reply(prompt, dict(stopReason='end_turn'))
"#;
    let mut command = Command::new("python3");
    command.args(["-u", "-c", script]);
    let mut driver = AgyDriver::open(&mut command, AcpSetup { cwd: "/fixture".into(), mcp_servers: json!([{"name":"frag"}]),
        options: Vec::new(), preamble: "already in the session".into() }, "low".into(), Some("saved"))?;
    assert_eq!(driver.native_id(), Some("saved"));
    driver.send(turn("seed and prompt"))?;
    assert!(matches!(next(&mut driver)?, DriverEvent::Ready { .. }));
    assert!(matches!(next(&mut driver)?, DriverEvent::ContextUsage(None)));
    assert!(matches!(next(&mut driver)?, DriverEvent::TurnDone { text, .. } if text.is_empty()));
    Ok(())
}

#[test]
fn agy_approval_shows_the_command_once_and_keeps_scope() -> Result<()> {
    let mut driver = test_driver("parser")?;
    driver.events.clear();
    driver.frame(json!({"method":"session/request_permission","id":"p","params":{
        "sessionId":"<session>", "toolCall":{"title":"Run du -sh","kind":"execute",
            "rawInput":{"CommandLine":"du -sh","Cwd":"/fixture","AdditionalScope":"read results"}}
    }}))?;
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Permission { description, .. })
        if description == "Run du -sh\nin /fixture\nAdditionalScope: read results"));
    let mut unknown = "An external tool".to_owned();
    describe_input(&mut unknown, &json!("other"), &json!({"command":"du -sh","cwd":"/fixture"}));
    assert_eq!(unknown, "An external tool\n{\"command\":\"du -sh\",\"cwd\":\"/fixture\"}");
    Ok(())
}

#[test]
fn agy_multiline_command_approval_puts_summary_and_scope_first_and_skips_timing_noise() -> Result<()> {
    let mut driver = test_driver("parser")?;
    driver.events.clear();
    let script = "echo \"=== TOOLS ===\"\nfor cmd in a b; do\n  echo \"$cmd\"\ndone";
    driver.frame(json!({"method":"session/request_permission","id":"p2","params":{
        "sessionId":"<session>", "toolCall":{"title":script,"kind":"execute",
            "rawInput":{"CommandLine":script,"Cwd":"/home/user/work","WaitMsBeforeAsync":10000,
                "NotificationTimeoutSeconds":30,"BypassSandbox":false,"IsDaemon":false,
                "toolSummary":"Read-only tool check"}}
    }}))?;
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Permission { description, kind: Some(crate::crew::driver::PermissionKind::Command), .. })
        if description == format!("Read-only tool check\nin /home/user/work\n\n{script}")));
    driver.frame(json!({"method":"session/request_permission","id":"p3","params":{
        "sessionId":"<session>", "toolCall":{"title":"echo \"=== TOOLS ===\"...","kind":"execute",
            "rawInput":{"CommandLine":script,"BypassSandbox":true,"toolSummary":"Unsandboxed check"}}
    }}))?;
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Permission { description, kind: None, .. })
        if description == format!("Unsandboxed check\nBypassSandbox: true\n\n{script}")));
    driver.frame(json!({"method":"session/request_permission","id":"p4","params":{
        "sessionId":"<session>", "toolCall":{"title":"File ../other/a.txt","kind":"read",
            "rawInput":{"Path":"/home/user/other/a.txt"}}
    }}))?;
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Permission { path: Some(path), kind: Some(crate::crew::driver::PermissionKind::Read), .. })
        if path == "/home/user/other/a.txt"));
    Ok(())
}

#[test]
fn agy_edit_delete_and_move_permissions_build_structured_edits_with_previews() -> Result<()> {
    use crate::crew::driver::PatchKind;
    let mut driver = test_driver("parser")?;
    driver.events.clear();
    driver.frame(json!({"method":"session/request_permission","id":"e1","params":{
        "sessionId":"<session>", "toolCall":{"name":"edit_file","title":"File BarWidget.qml","kind":"edit",
            "locations":[{"path":"/ext/plugin/BarWidget.qml"}],
            "rawInput":{"Path":"/ext/plugin/BarWidget.qml","Edits":[{"Target":"old line","Replacement":"new line"}]}}
    }}))?;
    let Some(DriverEvent::Permission { path: Some(p), edit: Some(edit), scope_unknown: false, kind: None, .. }) = driver.events.pop_front()
        else { panic!("expected structured edit permission"); };
    assert_eq!(p, "/ext/plugin/BarWidget.qml");
    assert_eq!(edit.tool, "edit_file");
    assert!(matches!(edit.kind, Some(PatchKind::Update)));
    let te = edit.text_edit.expect("text_edit preview");
    assert_eq!((te.old.as_str(), te.new.as_str()), ("old line", "new line"));

    driver.frame(json!({"method":"session/request_permission","id":"e2","params":{
        "sessionId":"<session>", "toolCall":{"name":"write_file","title":"File manifest.json","kind":"edit",
            "rawInput":{"Path":"/ext/newdir/manifest.json","Content":"{\n  \"id\": \"p\"\n}"}}
    }}))?;
    let Some(DriverEvent::Permission { path: Some(p), edit: Some(edit), scope_unknown: false, .. }) = driver.events.pop_front()
        else { panic!("expected structured write_file permission"); };
    assert_eq!(p, "/ext/newdir/manifest.json");
    assert!(matches!(edit.kind, Some(PatchKind::Add)));
    assert!(edit.patch.as_deref().is_some_and(|patch| patch.contains("+\"id\": \"p\"") || patch.contains("+  \"id\": \"p\"")));

    driver.frame(json!({"method":"session/request_permission","id":"d1","params":{
        "sessionId":"<session>", "toolCall":{"name":"delete_file","title":"Delete old.txt","kind":"delete",
            "locations":[{"path":"/ext/old.txt"}]}
    }}))?;
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Permission {
        path: Some(p), edit: Some(edit), scope_unknown: false, ..
    }) if p == "/ext/old.txt" && matches!(edit.kind, Some(PatchKind::Delete))));

    driver.frame(json!({"method":"session/request_permission","id":"m1","params":{
        "sessionId":"<session>", "toolCall":{"name":"move_file","title":"Move a to b","kind":"move",
            "locations":[{"path":"/ext/a.txt"}], "rawInput":{"Path":"/ext/a.txt","Destination":"/ext/b.txt"}}
    }}))?;
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Permission {
        path: Some(p), edit: Some(edit), scope_unknown: false, ..
    }) if p == "/ext/a.txt" && matches!(edit.kind, Some(PatchKind::Move { ref destination }) if destination == "/ext/b.txt")));
    Ok(())
}

#[test]
fn acp_keeps_thoughts_and_pre_tool_messages_out_of_the_final_reply() -> Result<()> {
    let mut driver = test_driver("parser")?;
    driver.events.clear();
    driver.active = Some((90, Role::Executor));
    for (update, text) in [("agent_thought_chunk", "A thought"), ("agent_message_chunk", "A progress note\n\n")] {
        driver.update(&json!({"sessionUpdate":update,"content":{"type":"text","text":text}}));
    }
    driver.update(&json!({"sessionUpdate":"tool_call","toolCallId":"read","title":"Read","status":"pending"}));
    driver.update(&json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"The answer."}}));
    driver.frame(json!({"jsonrpc":"2.0","id":90,"result":{"stopReason":"end_turn"}}))?;
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Thinking(text)) if text == "A thought"));
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::TextDelta(text)) if text == "A progress note\n\n"));
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::ToolStart { id, .. }) if id == "read"));
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::TextDelta(text)) if text == "The answer."));
    assert!(matches!(driver.events.pop_back(), Some(DriverEvent::TurnDone { text, .. }) if text == "The answer."));

    driver.active = Some((91, Role::Executor));
    driver.update(&json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"The only reply."}}));
    driver.update(&json!({"sessionUpdate":"tool_call","toolCallId":"late","title":"Read","status":"completed"}));
    driver.frame(json!({"jsonrpc":"2.0","id":91,"result":{"stopReason":"end_turn"}}))?;
    assert!(matches!(driver.events.pop_back(), Some(DriverEvent::TurnDone { text, .. }) if text == "The only reply."));
    Ok(())
}

#[test]
fn agy_sends_an_acp_image_block() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let image = dir.path().join("pixel.gif");
    std::fs::write(&image, b"GIF89a\x01\0\x01\0")?;
    let script = r#"
import json
def read(): return json.loads(input())
def reply(req, result): print(json.dumps(dict(jsonrpc='2.0', id=req['id'], result=result)))
reply(read(), dict(protocolVersion=1, agentCapabilities=dict(promptCapabilities=dict(image=True))))
reply(read(), dict(sessionId='new'))
prompt = read()
assert prompt['method'] == 'session/prompt'
assert prompt['params']['prompt'] == [
    dict(type='text', text='Describe it'),
    dict(type='image', mimeType='image/gif', data='R0lGODlhAQABAA==')]
reply(prompt, dict(stopReason='end_turn'))
"#;
    let mut command = Command::new("python3");
    command.args(["-u", "-c", script]);
    let mut driver = AgyDriver::open(&mut command, AcpSetup { cwd: "/fixture".into(), mcp_servers: json!([]),
        options: Vec::new(), preamble: String::new() }, "low".into(), None)?;
    let mut input = turn("Describe it");
    input.images.push(image);
    driver.send(input)?;
    assert!(matches!(next(&mut driver)?, DriverEvent::Ready { .. }));
    assert!(matches!(next(&mut driver)?, DriverEvent::ContextUsage(None)));
    assert!(matches!(next(&mut driver)?, DriverEvent::TurnDone { .. }));
    Box::new(driver).shutdown()
}

#[test]
fn agy_preserves_preamble_when_sending_an_invalid_image() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let bad = dir.path().join("missing.png");
    let script = r#"
import json
def read(): return json.loads(input())
def reply(req, result): print(json.dumps(dict(jsonrpc='2.0', id=req['id'], result=result)))
reply(read(), dict(protocolVersion=1, agentCapabilities=dict(promptCapabilities=dict(image=True))))
reply(read(), dict(sessionId='new'))
prompt = read()
assert prompt['method'] == 'session/prompt'
assert prompt['params']['prompt'] == [dict(type='text', text='role instructions\n\nRecovered turn')]
reply(prompt, dict(stopReason='end_turn'))
"#;
    let mut command = Command::new("python3");
    command.args(["-u", "-c", script]);
    let mut driver = AgyDriver::open(&mut command, AcpSetup { cwd: "/fixture".into(), mcp_servers: json!([]),
        options: Vec::new(), preamble: "role instructions".into() }, "low".into(), None)?;
    let mut input = turn("Failed turn");
    input.images.push(bad);
    assert!(driver.send(input).is_err());
    assert_eq!(driver.preamble.as_deref(), Some("role instructions"));
    driver.send(turn("Recovered turn"))?;
    assert_eq!(driver.preamble, None);
    assert!(matches!(next(&mut driver)?, DriverEvent::Ready { .. }));
    assert!(matches!(next(&mut driver)?, DriverEvent::ContextUsage(None)));
    assert!(matches!(next(&mut driver)?, DriverEvent::TurnDone { .. }));
    Box::new(driver).shutdown()
}

#[test]
fn agy_allows_frag_memory_and_history_mcp_tools_by_role() -> Result<()> {
    let script = r#"
import json
def read(): return json.loads(input())
def send(msg): print(json.dumps(dict(jsonrpc='2.0', **msg)), flush=True)
def reply(req, result): send(dict(id=req['id'], result=result))
reply(read(), dict(protocolVersion=1))
reply(read(), dict(sessionId='s1'))
opts = [dict(optionId='allow-1',kind='allow_once'), dict(optionId='deny-1',kind='reject_once')]
for role_checks in [
    [('memory_query', 'allow-1'), ('memory_read', 'allow-1'), ('history_search', 'allow-1'), ('memory_write', 'deny-1')],
    [('memory_write', 'allow-1'), ('memory_feedback', 'allow-1')],
]:
    prompt = read()
    for tool, expected in role_checks:
        call = dict(toolCallId='t/'+tool, title='MCP Tool '+tool, kind='execute',
                    rawInput=dict(ServerName='frag', ToolName=tool, Arguments={}))
        send(dict(method='session/update',params=dict(sessionId='s1',update=dict(sessionUpdate='tool_call', **call))))
        send(dict(id=tool,method='session/request_permission',params=dict(sessionId='s1',
                  toolCall=dict(toolCallId=call['toolCallId']),options=opts)))
        assert read()['result'] == {'outcome':{'outcome':'selected','optionId':expected}}, (tool, expected)
    reply(prompt, dict(stopReason='end_turn'))
"#;
    let mut command = Command::new("python3");
    command.args(["-u", "-c", script]);
    let mut driver = AgyDriver::open(&mut command, AcpSetup { cwd: "/fixture".into(), mcp_servers: json!([{"name":"frag"}]),
        options: Vec::new(), preamble: String::new() }, "low".into(), None)?;
    assert!(matches!(next(&mut driver)?, DriverEvent::Ready { .. }));

    let mut planner = turn("Plan");
    planner.role = Role::Planner;
    driver.send(planner)?;
    for tool in ["memory_query", "memory_read", "history_search"] {
        assert!(matches!(next(&mut driver)?, DriverEvent::ToolStart { name, .. } if name == format!("MCP Tool {tool}")));
    }
    assert!(matches!(next(&mut driver)?, DriverEvent::ToolStart { name, .. } if name == "MCP Tool memory_write"));
    assert!(matches!(next(&mut driver)?, DriverEvent::Permission { id, .. } if id == "memory_write"));
    driver.answer("memory_write".into(), Answer::Permission(false))?;
    assert!(matches!(next(&mut driver)?, DriverEvent::ContextUsage(None)));
    assert!(matches!(next(&mut driver)?, DriverEvent::TurnDone { .. }));

    let mut executor = turn("Execute");
    executor.role = Role::Executor;
    driver.send(executor)?;
    for tool in ["memory_write", "memory_feedback"] {
        assert!(matches!(next(&mut driver)?, DriverEvent::ToolStart { name, .. } if name == format!("MCP Tool {tool}")));
    }
    assert!(matches!(next(&mut driver)?, DriverEvent::ContextUsage(None)));
    assert!(matches!(next(&mut driver)?, DriverEvent::TurnDone { .. }));
    Box::new(driver).shutdown()
}

#[test]
fn usage_preserves_omitted_fields() -> Result<()> {
    let mut driver = test_driver("parser")?;
    driver.events.clear();
    driver.active = Some((90, Role::Executor));
    driver.frame(json!({"jsonrpc":"2.0","id":90,"result":{"stopReason":"end_turn","usage":{}}}))?;
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Usage { input: None, cache_read: None, output: None })));
    Ok(())
}
