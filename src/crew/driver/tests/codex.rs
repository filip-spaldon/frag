use crate::crew::driver::test_support::{fixture, next, turn};

#[test]
fn codex_context_uses_last_input_with_cache_and_reported_window() -> Result<()> {
    let mut driver = CodexDriver::test_driver()?;
    driver.active = true;
    for (line, (id, input, new_input)) in fixture("codex-context-live.jsonl").lines()
        .zip([("turn-1", 13703, 3975), ("turn-2", 13719, 3991)])
    {
        driver.turn = Some(id.into());
        driver.frame(serde_json::from_str(line)?)?;
        assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Usage { input: Some(used), cache_read: Some(9728), output: Some(5) }) if used == new_input));
        assert!(matches!(driver.events.pop_front(), Some(DriverEvent::ContextUsage(Some(usage)))
            if usage.input == input && usage.window.get() == 258400));
    }
    let mut frame: Value = serde_json::from_str(fixture("codex-context-live.jsonl").lines().last().unwrap())?;
    frame["params"]["turnId"] = json!("turn-1");
    driver.frame(frame.clone())?;
    assert!(driver.events.is_empty());
    frame["params"]["turnId"] = json!("turn-2");
    frame["params"]["tokenUsage"]["modelContextWindow"] = Value::Null;
    driver.frame(frame)?;
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::ContextUsage(None))));
    Ok(())
}

#[test]
fn codex_usage_counts_only_new_input_over_many_cached_calls() -> Result<()> {
    let mut driver = CodexDriver::test_driver()?;
    driver.active = true;
    driver.turn = Some("turn-1".into());
    let mut counted = (0, 0);
    let mut update = |total: Value| -> Result<(u64, u64)> {
        driver.frame(json!({"method":"thread/tokenUsage/updated","params":{"turnId":"turn-1",
            "tokenUsage":{"total":total,"last":{"inputTokens":50_000},"modelContextWindow":258_400}}}))?;
        while let Some(event) = driver.events.pop_front() {
            match event {
                DriverEvent::Usage { input: Some(input), output: Some(output), .. } => counted = (counted.0 + input, counted.1 + output),
                DriverEvent::ContextUsage(usage) => assert_eq!(usage.unwrap().input, 50_000),
                other => panic!("{other:?}"),
            }
        }
        Ok(counted)
    };
    // Every call sends a prompt of 50k again and all but 1k of it comes from the cache.
    for call in 1..=20 {
        let seen = update(json!({"inputTokens":call * 50_000,"cachedInputTokens":(call - 1) * 49_000,"outputTokens":call * 10}))?;
        assert_eq!(seen, (50_000 + (call - 1) * 1_000, call * 10));
    }
    // Without the field all new input counts, and totals that fall count nothing.
    assert_eq!(update(json!({"inputTokens":1_000_500,"outputTokens":200}))?, (69_500, 200));
    assert_eq!(update(json!({"inputTokens":10,"cachedInputTokens":5,"outputTokens":1}))?, (69_500, 200));
    Ok(())
}

#[test]
fn parses_recorded_codex_text_and_file_patch() -> Result<()> {
    let mut driver = CodexDriver::test_driver()?;
    driver.active = true;
    driver.structured = true;
    for line in fixture("codex-live-turn.jsonl").lines() {
        driver.frame(serde_json::from_str(line)?)?;
    }
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Message(text)) if text.contains("READY")));
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::TurnDone { structured: Some(value), .. }) if value["answer"] == "READY"));
    let mut driver = CodexDriver::test_driver()?;
    driver.active = true;
    driver.frame(serde_json::from_str(&fixture("codex-filechange-synthetic.jsonl"))?)?;
    assert!(driver.events.iter().any(|e| matches!(e, DriverEvent::FileChange { path, added: 1, removed: 1, .. } if path == "untracked/codex.txt")));
    Ok(())
}

#[test]
fn codex_protocol_bookkeeping_does_not_create_tool_events() -> Result<()> {
    let mut driver = CodexDriver::test_driver()?;
    driver.active = true;
    for item in [
        json!({"type":"reasoning","id":"rs_1","content":[],"summary":[]}),
        json!({"type":"functionCallOutput","id":"out_1","name":"read","output":"ok"}),
        json!({"type":"subAgentActivity","id":"sub_1","agentThreadId":"child","kind":"started"}),
    ] {
        for method in ["item/started", "item/completed"] {
            driver.frame(json!({"method":method,"params":{"item":item}}))?;
        }
    }
    assert!(driver.events.is_empty());
    Ok(())
}

#[test]
fn codex_rate_limit_uses_telemetry_only_on_terminal_error() -> Result<()> {
    let mut driver = CodexDriver::test_driver()?;
    let fixture = fixture("codex-rate-limits-synthetic.jsonl");
    let mut lines = fixture.lines();
    driver.frame(serde_json::from_str(lines.next().unwrap())?)?;
    assert!(driver.events.is_empty());
    driver.active = true;
    driver.frame(serde_json::from_str(lines.next().unwrap())?)?;
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::RateLimited { resets_at: Some(4070908800) })));
    Ok(())
}

#[test]
fn codex_reads_rate_limits_when_no_notification_is_available() -> Result<()> {
    let script = r#"
import json, sys
def read(method):
    msg = json.loads(input())
    assert msg['method'] == method, msg
    return msg
def reply(msg, result): print(json.dumps(dict(id=msg['id'], result=result)), flush=True)
reply(read('initialize'), {})
read('initialized')
reply(read('thread/start'), {'thread': {'id': '<thread>'}})
request = read('account/rateLimits/read')
assert request['params'] == {}
reply(request, json.loads(sys.argv[1]))
"#;
    let fixture = fixture("codex-rate-limits-synthetic.jsonl");
    let mut command = Command::new("python3");
    command.args(["-u", "-c", script, fixture.lines().nth(2).unwrap()]);
    let mut driver = CodexDriver::spawn(&mut command, test_start())?;
    driver.events.clear();
    driver.active = true;
    driver.frame(serde_json::from_str(fixture.lines().nth(1).unwrap())?)?;
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::RateLimited { resets_at: Some(4071000000) })));
    Ok(())
}

#[test]
fn codex_child_checks_requests_and_replays_turn() -> Result<()> {
    let script = r#"
import json, sys
def read(method):
    msg = json.loads(input())
    assert msg.get('method') == method, msg
    return msg
def send(msg): print(json.dumps(msg), flush=True)
def reply(msg, result): send(dict(id=msg['id'], result=result))
def turn_event(method, turn, status='inProgress'):
    send(dict(method='turn/'+method, params=dict(threadId='<thread>', turn=dict(id=turn, status=status))))
reply(read('initialize'), {})
read('initialized')
msg = read('thread/start')
assert msg['params']['sandbox'] == 'workspace-write' and 'threadId' not in msg['params']
reply(msg, {'thread': {'id': '<thread>'}})
msg = read('turn/start')
assert msg['params']['input'][0]['text'] == 'seed and prompt'
assert msg['params']['model'] == 'updated' and msg['params']['effort'] == 'high'
assert msg['params']['outputSchema']['type'] == 'object'
reply(msg, {'turn': {'id': '<turn>'}})
turn_event('started', '<turn>')
with open(sys.argv[1]) as recorded:
    question, answer = [json.loads(line) for line in recorded]
send(question['receive'])
assert read(None) == answer['send']
send(dict(id='approval', method='item/commandExecution/requestApproval', params=dict(threadId='<thread>', command='cargo test', reason='Run test')))
assert read(None) == dict(id='approval', result=dict(decision='accept'))
for request_id, decision in [(51, {'action':'accept', 'content':{}}), (52, {'action':'decline'})]:
    send(dict(id=request_id, method='mcpServer/elicitation/request', params={
        'threadId':'<thread>', 'turnId':'<turn>', 'serverName':'phase10', 'mode':'form',
        '_meta':{'codex_approval_kind':'mcp_tool_call', 'persist':['session','always'], 'tool_name':'marker'},
        'message':'Allow phase10 to run marker?', 'requestedSchema':{'type':'object','properties':{}},
    }))
    assert read(None) == dict(id=request_id, result=decision)
send(dict(id=53, method='mcpServer/elicitation/request', params={
    'threadId':'<thread>', 'mode':'form', 'message':'Enter a value',
}))
unsupported = read(None)
assert unsupported['id'] == 53 and unsupported['error']['code'] == -32601
send(dict(method='item/started', params=dict(threadId='<thread>', item=dict(
    id='edit', type='fileChange', changes=[dict(path='sample.rs', diff='@@ -1 +1 @@\n-old\n+new', kind=dict(type='update'))]))))
send(dict(id='edit-approval', method='item/fileChange/requestApproval',
    params=dict(threadId='<thread>', itemId='edit', grantRoot='/tmp', reason='Edit one file')))
assert read(None) == dict(id='edit-approval', result=dict(decision='decline'))
send(dict(id='cancelled', method='item/fileChange/requestApproval', params=dict(threadId='<thread>')))
send(dict(method='serverRequest/resolved',params=dict(threadId='<thread>',requestId='cancelled')))
msg = read('turn/steer')
assert msg['params']['expectedTurnId'] == '<turn>'
assert msg['params']['input'][0]['text'] == 'steer'
reply(msg, {'turnId': '<turn>'})
msg = read('turn/interrupt')
assert msg['params']['turnId'] == '<turn>'
reply(msg, {})
with open(sys.argv[2]) as recorded:
    for line in recorded: send(json.loads(line))
"#;
    let mut cmd = Command::new("python3");
    cmd.args(["-u", "-c", script]).args(["codex-question-synthetic.jsonl", "codex-live-turn.jsonl"]
        .map(|name| Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/crew").join(name)));
    let mut driver = CodexDriver::spawn(&mut cmd, test_start())?;
    assert_eq!(driver.set_model("updated", Some("high"))?, Applied::NextTurn);
    let mut input = turn("seed and prompt");
    input.output_schema = Some(json!({"type":"object"}));
    driver.send(input)?;
    assert!(!driver.steer("too early")?);
    assert!(matches!(next(&mut driver)?, DriverEvent::Ready { .. }));
    assert!(matches!(next(&mut driver)?, DriverEvent::Question { id, .. } if id == "41"));
    driver.answer("41".into(), Answer::Text("Spaces".into()))?;
    assert!(matches!(next(&mut driver)?, DriverEvent::Permission { path: None, .. }));
    driver.answer("approval".into(), Answer::Permission(true))?;
    for (request_id, granted) in [("51", true), ("52", false)] {
        assert!(matches!(next(&mut driver)?, DriverEvent::Permission { id, description, path: None, edit: None, .. }
            if id == request_id && description == "Allow phase10 to run marker?"));
        driver.answer(request_id.into(), Answer::Permission(granted))?;
    }
    assert!(matches!(next(&mut driver)?, DriverEvent::ToolStart { id, .. } if id == "edit"));
    assert!(matches!(next(&mut driver)?, DriverEvent::Permission { id, path: Some(path), edit: Some(edit), .. }
        if id == "edit-approval" && path == "sample.rs" && edit.patch.as_deref().is_some_and(|patch| patch.contains("+new"))));
    driver.answer("edit-approval".into(), Answer::Permission(false))?;
    assert!(matches!(next(&mut driver)?, DriverEvent::Permission { id, .. } if id == "cancelled"));
    assert!(matches!(next(&mut driver)?, DriverEvent::PermissionCancelled { id } if id == "cancelled"));
    assert!(driver.steer("steer")?);
    driver.interrupt()?;
    assert!(matches!(next(&mut driver)?, DriverEvent::Message(_)));
    assert!(matches!(next(&mut driver)?, DriverEvent::TurnDone { structured: Some(_), .. }));
    assert!(matches!(next(&mut driver)?, DriverEvent::Exited { code: Some(0), .. }));
    Box::new(driver).shutdown()
}

#[test]
fn codex_approval_reports_all_files_and_permission_fields_and_blocks_unknown_scope() -> Result<()> {
    let mut driver = CodexDriver::test_driver()?;
    driver.active = true;
    driver.item(&json!({"id":"batch","type":"fileChange","changes":[
        {"path":"new.rs","kind":{"type":"add"}},
        {"path":"old.rs","kind":{"type":"delete"}},
        {"path":"before.rs","kind":{"type":"update","movePath":"after.rs"}},
        {"path":"edit.rs","kind":{"type":"update"}}
    ]}), false);
    driver.server_request("item/fileChange/requestApproval", &json!("files"),
        &json!({"itemId":"batch","reason":"Update sources"}))?;
    let Some(DriverEvent::Permission { description, edit: None, scope_unknown: false, .. }) = driver.events.pop_back()
        else { panic!("expected scoped file batch"); };
    for line in ["Add new.rs", "Delete old.rs", "Rename before.rs to after.rs", "Edit edit.rs"] {
        assert!(description.lines().any(|row| row == line), "{description}");
    }
    let permissions = json!({"fileSystem":{"read":["/a","/b"],"write":["/c"]},"network":{"enabled":true}});
    driver.server_request("item/permissions/requestApproval", &json!("permissions"),
        &json!({"reason":"Read and write","permissions":permissions}))?;
    let Some(DriverEvent::Permission { description, scope_unknown: false, .. }) = driver.events.pop_back()
        else { panic!("expected scoped permission request"); };
    for (name, value) in permissions.as_object().unwrap() {
        assert!(description.lines().any(|row| row == format!("{name}: {value}")), "{description}");
    }
    for (method, params) in [
        ("item/fileChange/requestApproval", json!({"reason":"Update sources","grantRoot":"/work"})),
        ("item/fileChange/requestApproval", json!({"changes":[{"path":"file","kind":{"type":"update","movePath":true}}]})),
        ("item/permissions/requestApproval", json!({"reason":"Need access"})),
        ("item/commandExecution/requestApproval", json!({"reason":"Run a check","cwd":"/work"})),
    ] {
        driver.server_request(method, &json!("unknown"), &params)?;
        assert!(matches!(driver.events.pop_back(), Some(DriverEvent::Permission { scope_unknown: true, .. })));
        assert!(driver.answer("unknown".into(), Answer::Permission(true)).unwrap_err()
            .to_string().contains("did not say"));
    }
    Ok(())
}

#[test]
fn codex_command_approvals_show_extra_scope_and_validate_network_only_requests() -> Result<()> {
    let mut driver = CodexDriver::test_driver()?;
    let command = "item/commandExecution/requestApproval";
    let permissions = "item/permissions/requestApproval";
    let network = json!({"host":"example.test:443","protocol":"https"});
    let additional = json!({"fileSystem":{"read":["/a"],"write":["/b"]},"network":{"enabled":true}});
    for (method, params, shown) in [
        (command, json!({"command":"check","additionalPermissions":additional}), vec!["/a", "/b", "network"]),
        (command, json!({"networkApprovalContext":network}), vec!["example.test:443", "https"]),
        (permissions, json!({"permissions":additional}), vec!["for the rest of this turn"]),
    ] {
        driver.server_request(method, &json!("request"), &params)?;
        let Some(DriverEvent::Permission { description, scope_unknown: false, .. }) = driver.events.pop_back()
            else { panic!("expected scoped approval"); };
        for field in shown { assert!(description.contains(field), "{description}"); }
    }
    for (method, params) in [
        (command, json!({"command":"check","additionalPermissions":{"network":{"enabled":true,"extra":null}}})),
        (command, json!({"command":"check","unknownScope":null})),
        (command, json!({"command":"check","networkApprovalContext":{"host":"example.test","protocol":"other"}})),
        (command, json!({"networkApprovalContext":{"host":"example.test","protocol":"https","extra":true}})),
        (command, json!({"networkApprovalContext":{"protocol":"https"}})),
        (permissions, json!({"permissions":{"fileSystem":{"read":["/a"],"other":["/b"]}}})),
        ("item/fileChange/requestApproval", json!({"changes":[{"path":"file","kind":{"type":"update","extra":true}}]})),
    ] {
        driver.server_request(method, &json!("unknown"), &params)?;
        assert!(matches!(driver.events.pop_back(), Some(DriverEvent::Permission { scope_unknown: true, .. })));
        assert!(driver.answer("unknown".into(), Answer::Permission(true)).unwrap_err().to_string().contains("did not say"));
    }
    Ok(())
}

#[test]
fn codex_resumes_with_current_access_and_does_not_count_historical_tokens() -> Result<()> {
    let script = r#"
import json
def read(): return json.loads(input())
def reply(req, result): print(json.dumps(dict(id=req['id'], result=result)))
reply(read(), {})
assert read()['method'] == 'initialized'
resume = read()
assert resume['method'] == 'thread/resume'
assert resume['params'] == dict(threadId='saved', excludeTurns=True, cwd='/fixture',
    developerInstructions='role', sandbox='workspace-write', approvalPolicy='never', config={}, model='model')
reply(resume, {'thread':{'id':'saved'}, 'model':'model'})
turn = read()
assert turn['method'] == 'turn/start' and turn['params']['threadId'] == 'saved'
reply(turn, {'turn':{'id':'new'}})
print(json.dumps(dict(method='turn/started', params={'threadId':'saved','turn':{'id':'new'}})))
print(json.dumps(dict(method='thread/tokenUsage/updated', params=dict(threadId='saved', turnId='new',
    tokenUsage=dict(total=dict(inputTokens=1020, cachedInputTokens=815, outputTokens=103),
        last=dict(inputTokens=20, cachedInputTokens=15, outputTokens=3))))))
print(json.dumps(dict(method='turn/completed', params={'turn':{'id':'new','status':'completed','items':[]}})))
"#;
    let mut command = Command::new("python3");
    command.args(["-u", "-c", script]);
    let mut driver = CodexDriver::open(&mut command, test_start(), Some("saved"))?;
    assert_eq!(driver.native_id(), Some("saved"));
    driver.send(turn("seed and prompt"))?;
    assert!(matches!(next(&mut driver)?, DriverEvent::Ready { .. }));
    assert!(matches!(next(&mut driver)?, DriverEvent::Usage { input: Some(5), cache_read: _, output: Some(3) }));
    assert!(matches!(next(&mut driver)?, DriverEvent::ContextUsage(_)));
    assert!(matches!(next(&mut driver)?, DriverEvent::TurnDone { .. }));
    Ok(())
}

#[test]
fn codex_sends_a_local_image_item() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let image = dir.path().join("pixel.gif");
    std::fs::write(&image, b"GIF89a\x01\0\x01\0")?;
    let script = r#"
import json, sys
def read(): return json.loads(input())
def reply(req, result): print(json.dumps(dict(id=req['id'], result=result)))
reply(read(), {})
assert read()['method'] == 'initialized'
thread = read()
assert thread['method'] == 'thread/start'
reply(thread, {'thread':{'id':'thread'}})
turn = read()
assert turn['method'] == 'turn/start'
assert turn['params']['input'] == [
    dict(type='text', text='Describe it', text_elements=[]),
    dict(type='localImage', path=sys.argv[1])]
assert open(sys.argv[1], 'rb').read().startswith(b'GIF89a')
reply(turn, {'turn':{'id':'turn'}})
print(json.dumps(dict(method='turn/completed', params={'turn':{'id':'turn','status':'completed','items':[]}})))
"#;
    let mut command = Command::new("python3");
    command.args(["-u", "-c", script]).arg(&image);
    let mut driver = CodexDriver::open(&mut command, test_start(), None)?;
    let mut input = turn("Describe it");
    input.images.push(image);
    driver.send(input)?;
    assert!(matches!(next(&mut driver)?, DriverEvent::Ready { .. }));
    assert!(matches!(next(&mut driver)?, DriverEvent::TurnDone { .. }));
    Box::new(driver).shutdown()
}

#[test]
fn codex_rejects_an_invalid_local_image_without_starting_a_turn() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let image = dir.path().join("bad.gif");
    std::fs::write(&image, b"not a gif")?;
    let script = r#"
import json, sys
def read(): return json.loads(input())
def reply(req, result): print(json.dumps(dict(id=req['id'], result=result)), flush=True)
reply(read(), {})
assert read()['method'] == 'initialized'
thread = read()
assert thread['method'] == 'thread/start'
reply(thread, {'thread':{'id':'thread'}})
assert sys.stdin.read() == ''
"#;
    let mut command = Command::new("python3");
    command.args(["-u", "-c", script]);
    let mut driver = CodexDriver::open(&mut command, test_start(), None)?;
    let mut input = turn("Describe it");
    input.images.push(image);
    assert!(driver.send(input).is_err());
    assert!(!driver.active);
    driver.rpc.child.close_stdin();
    assert!(matches!(next(&mut driver)?, DriverEvent::Ready { .. }));
    assert!(matches!(next(&mut driver)?, DriverEvent::Exited { code: Some(0), .. }));
    Box::new(driver).shutdown()
}

#[test]
fn codex_set_model_rejects_clearing_model_or_effort() -> Result<()> {
    let mut driver = CodexDriver::test_driver()?;
    assert!(driver.set_model("", Some("low")).is_err());
    assert!(driver.set_model("model", Some("")).is_err());
    assert_eq!(driver.set_model("other", Some("high"))?, Applied::NextTurn);
    Ok(())
}

#[test]
fn codex_keeps_only_final_answer_and_falls_back_to_commentary_when_alone() -> Result<()> {
    let mut driver = CodexDriver::test_driver()?;
    driver.active = true;
    driver.turn = Some("t1".into());
    driver.frame(json!({"method":"item/started","params":{"threadId":"<thread>","item":{"type":"agentMessage","id":"c1","phase":"commentary"}}}))?;
    driver.frame(json!({"method":"item/agentMessage/delta","params":{"threadId":"<thread>","itemId":"c1","delta":"English commentary"}}))?;
    driver.frame(json!({"method":"item/completed","params":{"threadId":"<thread>","item":{"type":"agentMessage","id":"c1","phase":"commentary","text":"English commentary"}}}))?;
    driver.frame(json!({"method":"item/started","params":{"threadId":"<thread>","item":{"type":"agentMessage","id":"f1","phase":"final_answer"}}}))?;
    driver.frame(json!({"method":"item/agentMessage/delta","params":{"threadId":"<thread>","itemId":"f1","delta":"Finalna odpoved"}}))?;
    driver.frame(json!({"method":"item/completed","params":{"threadId":"<thread>","item":{"type":"agentMessage","id":"f1","phase":"final_answer","text":"Finalna odpoved"}}}))?;
    driver.frame(json!({"method":"turn/completed","params":{"threadId":"<thread>","turn":{"id":"t1","status":"completed","items":[]}}}))?;
    assert!(driver.events.iter().all(|event| !matches!(event, DriverEvent::TextDelta(t) | DriverEvent::Message(t) if t.contains("English commentary"))));
    assert!(driver.events.iter().any(|event| matches!(event, DriverEvent::Message(t) if t == "Finalna odpoved")));
    assert!(driver.events.iter().any(|event| matches!(event, DriverEvent::TurnDone { text, .. } if text == "Finalna odpoved")));

    // When a turn ends with commentary only and no final_answer, keep it so no reply is lost.
    driver.events.clear();
    driver.active = true;
    driver.turn = Some("t2".into());
    driver.frame(json!({"method":"item/completed","params":{"threadId":"<thread>","item":{"type":"agentMessage","id":"c2","phase":"commentary","text":"Only commentary"}}}))?;
    driver.frame(json!({"method":"turn/completed","params":{"threadId":"<thread>","turn":{"id":"t2","status":"completed","items":[]}}}))?;
    assert!(driver.events.iter().any(|event| matches!(event, DriverEvent::Message(t) if t == "Only commentary")));
    assert!(driver.events.iter().any(|event| matches!(event, DriverEvent::TurnDone { text, .. } if text == "Only commentary")));
    Ok(())
}

#[test]
fn usage_preserves_missing_fields_and_skips_repeated_totals() -> Result<()> {
    let mut driver = CodexDriver::test_driver()?;
    driver.active = true;
    for (total, expected) in [
        (json!({"inputTokens":0}), Some((Some(0), None, None))),
        (json!({"inputTokens":0}), None),
        (json!({"cachedInputTokens":9}), Some((None, Some(9), None))),
        (json!({"outputTokens":2}), Some((None, None, Some(2)))),
        (json!({"inputTokens":20,"cachedInputTokens":14,"outputTokens":2}), Some((Some(15), Some(5), Some(0)))),
    ] {
        driver.frame(json!({"method":"thread/tokenUsage/updated","params":{"tokenUsage":{"total":total}}}))?;
        let usage = driver.events.drain(..).find_map(|event| match event {
            DriverEvent::Usage { input, cache_read, output } => Some((input, cache_read, output)),
            _ => None,
        });
        assert_eq!(usage, expected);
    }
    Ok(())
}
