use super::*;
use super::super::tests::facts;
use crate::{crew::def::{Access, RoleDef, RunRule}, model::AgentKind};

/// The role's own folder differs from the `/project` the fixtures name. The child repeats what it is sent.
fn replay() -> Result<CodexDriver> { replay_role(Mode::Auto) }

fn replay_role(mode: Mode) -> Result<CodexDriver> {
    let rpc = Rpc::spawn(&mut Command::new("cat"), false)?;
    let def = RoleDef { subagents: true, ..role_def(Access::Write) };
    let role = RoleStart { solo: false, role: "tester", def: &def, mode, cwd: Path::new("/role"), resume: None,
        prompt: "", driver_id: "driver", session: "session" };
    Ok(CodexDriver::new(rpc, "role-thread".into(), "/role".into(), &role))
}

/// The same in its turn "turn".
fn working() -> Result<CodexDriver> {
    working_mode(Mode::Auto)
}

fn working_mode(mode: Mode) -> Result<CodexDriver> {
    let mut driver = replay_role(mode)?;
    driver.frame(json!({"method":"turn/started","params":{"threadId":"role-thread","turn":{"id":"turn"}}}))?;
    driver.events.clear();
    Ok(driver)
}

fn sent(driver: &mut CodexDriver) -> Value {
    match driver.rpc.child.read_until(Instant::now() + CONTROL_TIMEOUT) {
        Some(Item::Json(frame)) => frame,
        _ => panic!("nothing was sent"),
    }
}

fn requests(driver: &CodexDriver) -> Vec<(OwnedKind, &Path)> {
    driver.events.iter().filter_map(|event| match event {
        DriverEvent::Request { request, .. } => Some((request.kind.clone(), request.cwd.as_path())),
        _ => None,
    }).collect()
}

fn cancelled(driver: &CodexDriver) -> Vec<&str> {
    driver.events.iter().filter_map(|event| match event {
        DriverEvent::PermissionCancelled { id } => Some(id.as_str()),
        _ => None,
    }).collect()
}

/// The answer to a refused request, after the reason that goes to its turn.
fn declined(driver: &mut CodexDriver) -> Value {
    assert_eq!(sent(driver)["method"], "turn/steer");
    sent(driver)
}

fn command_request(id: u64, thread: &str) -> Value {
    json!({"id":id,"method":"item/commandExecution/requestApproval","params":{"threadId":thread,
        "command":"git status","cwd":"/project"}})
}

#[test]
fn unknown_request_method_becomes_a_request_of_kind_unknown() -> Result<()> {
    let mut driver = working()?;
    driver.frame(json!({"id":8,"method":"item/newApproval","params":{"threadId":"role-thread","cwd":"/project/nested"}}))?;
    let Some(DriverEvent::Request { id, request, .. }) = driver.poll()? else { panic!("missing approval") };
    assert_eq!(request.kind, OwnedKind::Unknown);
    assert_eq!(request.cwd, Path::new("/project/nested"));
    driver.decide(&id, Decision::Deny { reason: "unrecognized operation".into() })?;
    assert!(matches!(driver.poll()?, Some(DriverEvent::Refused { reason, .. }) if reason == "unrecognized operation"));
    Ok(())
}

#[test]
fn an_unknown_request_is_never_accepted() -> Result<()> {
    let mut driver = working()?;
    driver.frame(json!({"id":8,"method":"item/newApproval","params":{"threadId":"role-thread"}}))?;
    driver.events.clear();
    assert_eq!(driver.decide(&"8".into(), Decision::Allow)?, Decided::Refused);
    let reply = sent(&mut driver);
    assert_eq!((&reply["id"], &reply["error"]["code"]), (&json!(8), &json!(-32601)));
    assert!(reply.get("result").is_none());
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::ProtocolError(_))));
    Ok(())
}

/// Codex asks a second time, with an id of its own, when its sandbox has stopped a command: for a write beside the project.
#[test]
fn a_second_try_outside_the_sandbox_is_the_command_and_leaves_it() -> Result<()> {
    let mut driver = working()?;
    let mut retry = command_request(4, "role-thread");
    retry["params"]["approvalId"] = json!("sandbox-retry:1");
    let mut told = retry.clone();
    told["id"] = json!(5);
    told["params"]["reason"] = json!("command failed; retry without sandbox?");
    let mut more = retry.clone();
    more["id"] = json!(6);
    more["params"]["additionalPermissions"] = json!({"network":{"enabled":true}});
    for (frame, known) in [(retry, true), (told, true), (more, false)] {
        driver.events.clear();
        driver.frame(frame)?;
        let Some(DriverEvent::Request { request, escalated, .. }) = driver.events.pop_back() else { panic!("no request") };
        assert_eq!((request.kind, escalated), if known { (OwnedKind::Command("git status".into()), true) } else { (OwnedKind::Unknown, false) });
    }
    Ok(())
}

#[test]
fn a_request_without_a_thread_is_unknown() -> Result<()> {
    let mut driver = working()?;
    for (id, thread) in [None, Some(Value::Null), Some(json!(7)), Some(json!(""))].into_iter().enumerate() {
        let mut frame = command_request(id as u64, "role-thread");
        match thread {
            Some(thread) => frame["params"]["threadId"] = thread,
            None => { frame["params"].as_object_mut().unwrap().remove("threadId"); }
        }
        driver.frame(frame)?;
        let Some(DriverEvent::Request { request, .. }) = driver.events.pop_front() else { panic!("no request {id}") };
        assert_eq!(request.kind, OwnedKind::Unknown);
        assert!(request.agent_note.unwrap().contains("git status"));
    }
    driver.frame(command_request(9, "role-thread"))?;
    assert_eq!(requests(&driver), [(OwnedKind::Command("git status".into()), Path::new("/project"))]);
    Ok(())
}

#[test]
fn an_interrupt_answers_open_requests() -> Result<()> {
    let mut driver = replay()?;
    driver.children.insert("child-thread".into(), "helper".into());
    driver.frame(json!({"method":"turn/started","params":{"threadId":"role-thread","turn":{"id":"turn"}}}))?;
    driver.frame(command_request(8, "role-thread"))?;
    driver.frame(command_request(9, "child-thread"))?;
    driver.interrupt()?;
    // This one was on its way when the user stopped the turn.
    driver.frame(command_request(10, "role-thread"))?;
    assert_eq!(cancelled(&driver), ["8", "9"]);
    assert_eq!(requests(&driver).len(), 2);
    for id in [8, 9] { assert_eq!(sent(&mut driver), json!({"id":id,"result":{"decision":"decline"}})); }
    assert_eq!(sent(&mut driver)["method"], "turn/interrupt");
    assert_eq!(sent(&mut driver), json!({"id":10,"result":{"decision":"decline"}}));
    assert!(driver.decide(&"8".into(), Decision::Allow).is_err());
    driver.frame(json!({"method":"turn/completed","params":{"threadId":"role-thread","turn":{"id":"turn","status":"interrupted"}}}))?;
    assert!(driver.events.iter().any(|event| matches!(event, DriverEvent::TurnDone { cut: true, .. })));
    Ok(())
}

#[test]
fn decline_is_not_terminal() -> Result<()> {
    for thread in ["role-thread", "child"] {
        let mut driver = working()?;
        driver.children.insert("child".into(), "helper".into());
        driver.frame(command_request(1, thread))?;
        driver.decide(&"1".into(), Decision::Deny { reason: "no".into() })?;
        driver.frame(json!({"method":"turn/completed","params":{"threadId":"role-thread","turn":{"id":"turn","status":"completed"}}}))?;
        assert!(driver.events.iter().any(|e| matches!(e, DriverEvent::Refused { .. })));
        assert!(driver.events.iter().any(|e| matches!(e, DriverEvent::TurnDone { refused: false, cut: false, .. })));
    }
    Ok(())
}

#[test]
fn the_reason_of_a_decline_goes_to_its_own_turn_only() -> Result<()> {
    let mut driver = working()?;
    driver.frame(command_request(1, "role-thread"))?;
    driver.decide(&"1".into(), Decision::Deny { reason: "use the staging host".into() })?;
    let told = sent(&mut driver);
    assert_eq!((&told["method"], &told["params"]["threadId"], &told["params"]["expectedTurnId"]), (&json!("turn/steer"), &json!("role-thread"), &json!("turn")));
    let text = told["params"]["input"][0]["text"].as_str().unwrap();
    assert!(crate::noise::only_crew_notes(text) && text.contains("git status") && text.contains("use the staging host"), "{text}");
    assert_eq!(sent(&mut driver)["result"]["decision"], "decline");
    // A turn that takes no words goes on without them.
    driver.events.clear();
    driver.frame(json!({"id":told["id"],"error":{"code":-32600,"message":"no active turn to steer"}}))?;
    assert!(driver.events.is_empty());
    driver.frame(json!({"method":"turn/completed","params":{"threadId":"role-thread","turn":{"id":"turn","status":"completed"}}}))?;
    driver.input(Vec::new(), "another job".into())?;
    assert_eq!(sent(&mut driver)["params"]["input"][0]["text"], "another job");
    Ok(())
}

#[test]
fn more_for_a_turn_steers_it() -> Result<()> {
    let mut idle = replay()?;
    assert!(!idle.add(&"no turn".into())?);
    let mut driver = working()?;
    for (reply, has) in [(json!({"result":{"turnId":"turn"}}), true), (json!({"error":{"code":-32600,"message":"no active turn to steer"}}), false)] {
        assert!(driver.add(&"in green".into())?);
        let told = sent(&mut driver);
        assert_eq!((&told["method"], &told["params"]["expectedTurnId"], &told["params"]["input"][0]["text"]), (&json!("turn/steer"), &json!("turn"), &json!("in green")));
        let mut reply = reply;
        reply["id"] = told["id"].clone();
        driver.frame(reply)?;
        assert!(matches!(driver.events.pop_back(), Some(DriverEvent::Added(taken)) if taken == has));
        assert!(driver.events.is_empty());
    }
    driver.interrupt()?;
    assert!(!driver.add(&"too late".into())?);
    Ok(())
}

#[test]
fn child_end_withdraws_only_its_cards() -> Result<()> {
    let mut driver = working()?;
    driver.children.insert("child".into(), "helper".into());
    for (id, turn) in [(1, "old"), (2, "new")] {
        let mut request = command_request(id, "child");
        request["params"]["turnId"] = json!(turn);
        driver.frame(request)?;
    }
    driver.frame(command_request(3, "role-thread"))?;
    driver.frame(json!({"method":"turn/completed","params":{"threadId":"child","turn":{"id":"old","status":"interrupted"}}}))?;
    assert_eq!(cancelled(&driver), ["1"]);
    assert!(driver.pending.contains_key("2") && driver.pending.contains_key("3"));
    assert!(driver.decide(&"1".into(), Decision::Allow).is_err());
    assert!(!driver.events.iter().any(|e| matches!(e, DriverEvent::ProtocolError(_))));
    Ok(())
}

#[test]
fn a_request_outside_the_open_turn_is_refused_at_once() -> Result<()> {
    let mut driver = working()?;
    driver.children.insert("child-thread".into(), "helper".into());
    let of_turn = |id: u64, thread: &str, turn: &str| {
        let mut frame = command_request(id, thread);
        frame["params"]["turnId"] = json!(turn);
        frame
    };
    let refused = |driver: &mut CodexDriver, frame: Value| -> Result<()> {
        let id = frame["id"].clone();
        driver.events.clear();
        driver.frame(frame)?;
        assert!(requests(driver).is_empty() && driver.pending.is_empty(), "{id}");
        assert_eq!(sent(driver), json!({"id":id,"result":{"decision":"decline"}}));
        assert!(matches!(driver.events[0], DriverEvent::Refused { .. }), "{id}");
        Ok(())
    };
    let end = |thread: &str, turn: &str| json!({"method":"turn/completed","params":{"threadId":thread,"turn":{"id":turn,"status":"completed"}}});
    refused(&mut driver, of_turn(1, "role-thread", "earlier"))?;
    driver.frame(end("child-thread", "child-turn"))?;
    refused(&mut driver, of_turn(2, "child-thread", "child-turn"))?;
    for (id, thread, turn) in [(3, "role-thread", "turn"), (4, "child-thread", "next-child-turn")] {
        driver.events.clear();
        driver.frame(of_turn(id, thread, turn))?;
        assert_eq!(requests(&driver).len(), 1, "{thread}");
    }
    // Only its own thread can withdraw a request.
    driver.frame(json!({"method":"serverRequest/resolved","params":{"threadId":"child-thread","requestId":3}}))?;
    assert!(driver.pending.contains_key("3"));
    driver.frame(end("role-thread", "turn"))?;
    assert!(driver.events.iter().any(|event| matches!(event, DriverEvent::TurnDone { cut: false, .. })));
    assert_eq!(sent(&mut driver)["id"], 4);
    refused(&mut driver, of_turn(5, "role-thread", "turn"))?;
    refused(&mut driver, command_request(6, "child-thread"))?;
    Ok(())
}

#[test]
fn a_start_that_codex_does_not_confirm_fails_the_turn() -> Result<()> {
    let mut driver = replay()?;
    driver.rpc = Rpc::spawn(Command::new("sh").args(["-c", "cat >/dev/null"]), false)?;
    driver.send("go".into())?;
    assert!(matches!(driver.poll()?, Some(DriverEvent::TurnStarted)));
    let (_, limit) = driver.turn.as_mut().unwrap().start.as_mut().unwrap();
    let left = limit.duration_since(Instant::now()).as_secs();
    assert!((58..=60).contains(&left), "{left}");
    assert!(driver.poll()?.is_none());
    driver.turn.as_mut().unwrap().start.as_mut().unwrap().1 = Instant::now();
    let end = Instant::now() + Duration::from_secs(2);
    let mut events = Vec::new();
    while !matches!(events.last(), Some(DriverEvent::Exited { .. })) {
        assert!(Instant::now() < end, "{events:?}");
        events.extend(driver.poll()?);
    }
    assert!(matches!(&events[..], [DriverEvent::ProtocolError(why), DriverEvent::Exited { .. }] if why.contains("60 seconds")), "{events:?}");

    // A confirmed turn may take as long as it wants.
    let mut driver = replay()?;
    driver.rpc = Rpc::spawn(Command::new("sh").args(["-c", "cat >/dev/null"]), false)?;
    driver.send("go".into())?;
    driver.frame(json!({"id":1,"result":{"turn":{"id":"turn"}}}))?;
    assert!(driver.turn.as_ref().unwrap().start.is_none());
    Ok(())
}

#[test]
fn the_end_of_a_turn_withdraws_the_requests_of_its_subagents() -> Result<()> {
    let mut driver = replay()?;
    driver.children.insert("child-thread".into(), "helper".into());
    driver.frame(json!({"method":"turn/started","params":{"threadId":"role-thread","turn":{"id":"turn"}}}))?;
    driver.frame(command_request(9, "child-thread"))?;
    driver.frame(json!({"method":"turn/completed","params":{"threadId":"role-thread","turn":{"id":"turn"}}}))?;
    assert_eq!(cancelled(&driver), ["9"]);
    assert_eq!(sent(&mut driver), json!({"id":9,"result":{"decision":"decline"}}));
    Ok(())
}

#[test]
fn a_turn_may_end_before_its_start_is_confirmed() -> Result<()> {
    let mut driver = replay()?;
    driver.rpc = Rpc::spawn(Command::new("sh").args(["-c", "cat >/dev/null"]), false)?;
    driver.send("quick".into())?;
    let end = json!({"method":"turn/completed","params":{"threadId":"role-thread","turn":{"id":"turn"}}});
    driver.frame(end.clone())?;
    assert!(driver.send("next".into()).is_err(), "nobody knows yet which turn has ended");
    driver.frame(json!({"id":1,"result":{"turn":{"id":"turn"}}}))?;
    driver.send("next".into())?;
    // A repeated end of the first turn does not end the second one.
    driver.frame(end)?;
    let mut turns = Vec::new();
    while let Some(event) = driver.poll()? {
        match event {
            DriverEvent::TurnStarted => turns.push("start"),
            DriverEvent::TurnDone { .. } => turns.push("done"),
            DriverEvent::BackgroundChanged => {}
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(turns, ["start", "done", "start"]);
    // Nor does the end of a turn that is not the one Codex then confirms.
    driver.frame(json!({"method":"turn/completed","params":{"threadId":"role-thread","turn":{"id":"other"}}}))?;
    driver.frame(json!({"id":2,"result":{"turn":{"id":"second"}}}))?;
    assert!(driver.poll()?.is_none() && driver.turn.is_some());
    Ok(())
}

/// Codex sums up what it thought, if the model does that. A subagent's is not the role's.
#[test]
fn a_summary_of_the_reasoning_is_thinking() -> Result<()> {
    let mut driver = working()?;
    driver.children.insert("child-thread".into(), "helper".into());
    for (thread, id, summary) in [("role-thread", "r1", json!(["**Look**\n\nFirst.", "Then."])), ("role-thread", "r2", json!([])), ("child-thread", "r3", json!(["Its."]))] {
        driver.frame(json!({"method":"item/completed","params":{"threadId":thread,"item":{"type":"reasoning","id":id,"summary":summary,"content":[]}}}))?;
    }
    let thoughts: Vec<&str> = driver.events.iter().filter_map(|event| if let DriverEvent::Thinking(text) = event { Some(text.as_str()) } else { None }).collect();
    assert_eq!(thoughts, ["**Look**\n\nFirst.\n\nThen."]);
    // The user's own choice counts.
    let def = role_def(Access::Write);
    let role = RoleStart { solo: false, role: "tester", def: &def, mode: Mode::Auto, cwd: Path::new("/role"), resume: None, prompt: "", driver_id: "driver", session: "session" };
    let servers = RoleServers { program: "/usr/bin/true".into() };
    for (own, set) in [(json!({}), json!("auto")), (json!({"model_reasoning_summary": "none"}), Value::Null)] {
        assert_eq!(thread_start(&role, Path::new("/role"), &servers, &own)?.1["config"]["model_reasoning_summary"], set);
    }
    Ok(())
}

#[test]
fn completed_items_do_not_evict_completed_turns() -> Result<()> {
    let mut driver = working()?;
    driver.children.insert("child-thread".into(), "helper".into());
    driver.frame(json!({"method":"turn/completed","params":{"threadId":"child-thread","turn":{"id":"child-turn","status":"completed"}}}))?;
    for n in 0..RECENT + 10 {
        driver.frame(json!({"method":"item/completed","params":{"threadId":"role-thread",
            "item":{"type":"agentMessage","id":format!("item-{n}"),"text":""}}}))?;
    }
    driver.events.clear();
    let mut late = command_request(77, "child-thread");
    late["params"]["turnId"] = json!("child-turn");
    driver.frame(late)?;
    assert!(requests(&driver).is_empty() && driver.pending.is_empty());
    assert_eq!(sent(&mut driver), json!({"id":77,"result":{"decision":"decline"}}));
    assert!(matches!(driver.events.front(), Some(DriverEvent::Refused { .. })));
    Ok(())
}

#[test]
fn early_turn_completions_are_keyed_by_id_and_close_the_turn() -> Result<()> {
    let mut driver = replay()?;
    driver.send("first".into())?;
    driver.events.clear();
    // (a) A stray turn/completed for another id must not overwrite the real one.
    driver.frame(json!({"method":"turn/completed","params":{"threadId":"role-thread","turn":{"id":"t1","status":"completed"}}}))?;
    driver.frame(json!({"method":"turn/completed","params":{"threadId":"role-thread","turn":{"id":"stray","status":"completed"}}}))?;
    // (b) A late request for t1 before turn/start confirms t1 is refused at once.
    let mut late = command_request(11, "role-thread");
    late["params"]["turnId"] = json!("t1");
    driver.frame(late)?;
    assert!(requests(&driver).is_empty() && driver.pending.is_empty());
    assert_eq!(sent(&mut driver)["method"], "turn/start");
    assert_eq!(sent(&mut driver), json!({"id":11,"result":{"decision":"decline"}}));
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Refused { .. })));
    // Now turn/start confirms t1 and completes the turn cleanly.
    driver.frame(json!({"id":1,"result":{"turn":{"id":"t1"}}}))?;
    assert!(driver.turn.is_none());
    assert!(driver.events.iter().any(|event| matches!(event, DriverEvent::TurnDone { cut: false, .. })));

    // Once turn.id is known via turn/started, a stray turn/completed is ignored.
    driver.send("second".into())?;
    let _ = sent(&mut driver);
    driver.events.clear();
    driver.frame(json!({"method":"turn/started","params":{"threadId":"role-thread","turn":{"id":"t2"}}}))?;
    driver.frame(json!({"method":"turn/completed","params":{"threadId":"role-thread","turn":{"id":"other","status":"completed"}}}))?;
    driver.frame(json!({"id":2,"result":{"turn":{"id":"t2"}}}))?;
    assert!(driver.turn.is_some() && driver.events.is_empty());
    Ok(())
}

#[test]
fn a_subagent_cannot_call_the_crews_tools() -> Result<()> {
    let mut driver = working()?;
    driver.children.insert("child-thread".into(), "helper".into());
    let mcp = |id: u64, thread: &str, server: &str, tool: &str| json!({
        "id": id, "method": "mcpServer/elicitation/request",
        "params": {"threadId": thread, "turnId": "turn", "serverName": server, "mode": "form",
            "_meta": {"codex_approval_kind": "mcp_tool_call", "tool_name": tool}}
    });
    // Subagent calling frag-crew is refused by the driver.
    driver.frame(mcp(21, "child-thread", "frag-crew", "crew_report"))?;
    assert!(requests(&driver).is_empty() && driver.pending.is_empty());
    assert_eq!(sent(&mut driver), json!({"id":21,"result":{"action":"decline"}}));
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Refused { reason, .. })
        if reason == "a subagent may not call this tool, only the agent that started it"));

    // Subagent calling ordinary frag reading tool reaches policy.
    driver.frame(mcp(22, "child-thread", "frag", "history_search"))?;
    assert_eq!(requests(&driver), [(OwnedKind::Tool { server: "frag".into(), name: "history_search".into() }, Path::new("/role"))]);
    driver.events.clear();

    // Parent role calling frag-crew reaches policy.
    driver.frame(mcp(23, "role-thread", "frag-crew", "crew_report"))?;
    assert_eq!(requests(&driver), [(OwnedKind::Tool { server: "frag-crew".into(), name: "crew_report".into() }, Path::new("/role"))]);
    Ok(())
}

#[test]
fn command_end_has_the_exit_code() -> Result<()> {
    let mut driver = replay()?;
    let mut frame: Value = serde_json::from_str(include_str!("../../../../tests/fixtures/crew/task23-codex-background.jsonl"))?;
    driver.frame(frame.clone())?;
    frame["params"]["item"]["id"] = json!("failed-command");
    frame["params"]["item"]["exitCode"] = json!(17);
    driver.frame(frame.clone())?;
    driver.frame(frame)?;
    let outcomes: Vec<_> = driver.events.iter().filter_map(|event| match event {
        DriverEvent::CommandEnd { line, exit, tail } => Some((line.as_str(), *exit, tail.as_str())),
        _ => None,
    }).collect();
    assert_eq!(outcomes, [("/usr/bin/bash -lc 'sleep 20; echo BG-ONE'", 0, "BG-ONE\n"),
        ("/usr/bin/bash -lc 'sleep 20; echo BG-ONE'", 17, "BG-ONE\n")]);
    Ok(())
}

/// Codex goes on with the totals of a subagent when the session is resumed.
#[test]
fn a_resumed_session_counts_the_tokens_of_a_subagent_once() -> Result<()> {
    let mut driver = replay()?;
    driver.resume_usage = true;
    let thread = driver.thread.clone();
    let usage = |total: u64, last: u64| json!({"tokenUsage":{"total":{"inputTokens":0,"cachedInputTokens":0,"outputTokens":total,"reasoningOutputTokens":0,"totalTokens":total},
        "last":{"inputTokens":0,"cachedInputTokens":0,"outputTokens":last,"reasoningOutputTokens":0,"totalTokens":last}}});
    let activity = |id: &str, kind: &str| json!({"type":"subAgentActivity","id":id,"kind":kind,"agentThreadId":"child","agentPath":"/root/child"});
    let out = |driver: &mut CodexDriver| driver.events.drain(..).filter_map(|e| match e { DriverEvent::SubagentUsage { tokens, .. } => Some(("used", tokens.out)),
        DriverEvent::SubagentEnded { tokens, .. } => Some(("ended", tokens.unwrap().out)), _ => None }).collect::<Vec<_>>();
    out(&mut driver);
    // Told again: it was counted before the restart.
    driver.usage("child", &usage(5, 5));
    assert_eq!(out(&mut driver), []);
    driver.item(&thread, &activity("1", "started"), false)?;
    driver.usage("child", &usage(8, 3));
    driver.item(&thread, &activity("2", "completed"), true)?;
    assert_eq!(out(&mut driver), [("used", 3), ("ended", 3)]);
    Ok(())
}

#[test]
fn subagent_requests_and_tokens_belong_to_the_role() -> Result<()> {
    let mut driver = replay()?;
    let raw = include_str!("../../../../tests/fixtures/crew/task23-codex-subagent.jsonl");
    for line in raw.lines() { driver.frame(serde_json::from_str(line)?)?; }
    for line in raw.lines() {
        let frame: Value = serde_json::from_str(line)?;
        if frame["method"] == "thread/tokenUsage/updated" {
            driver.frame(frame)?;
        }
    }
    assert_eq!(requests(&driver), [
        (OwnedKind::Command("/usr/bin/bash -lc 'touch new.txt'".into()), Path::new("/project")),
        // The second try, outside the sandbox.
        (OwnedKind::Command("/usr/bin/bash -lc 'touch new.txt'".into()), Path::new("/project")),
        (OwnedKind::Edit(vec!["/project/p.txt".into()]), Path::new("/role")),
        (OwnedKind::Command("/usr/bin/bash -lc 'cat a.txt'".into()), Path::new("/project")),
    ]);
    let by: Vec<_> = driver.events.iter().filter_map(|e| match e { DriverEvent::ToolStart { agent, .. } => Some(agent.as_deref()), _ => None }).collect();
    assert!(!by.is_empty() && by.iter().all(|agent| *agent == Some("child-thread")), "{by:?}");
    let ended: Vec<_> = driver.events.iter().filter_map(|e| match e { DriverEvent::SubagentEnded { native_id, ok, tokens } => Some((native_id.as_str(), *ok, tokens.is_some())), _ => None }).collect();
    assert_eq!(ended, [("child-thread", Some(true), true)]);
    // It goes on later: it works again, and its end counts only what it used since.
    let known = driver.events.len();
    let thread = driver.thread.clone();
    let activity = |id: &str, kind: &str| json!({"type":"subAgentActivity","id":id,"kind":kind,"agentThreadId":"child-thread","agentPath":"/root/requested_exact"});
    driver.item(&thread, &activity("again", "started"), false)?;
    let before = driver.totals["child-thread"];
    driver.totals.insert("child-thread".into(), Tokens { out: before.out + 7, ..before });
    driver.item(&thread, &activity("again-end", "completed"), true)?;
    let again: Vec<_> = driver.events.drain(known..).collect();
    assert!(matches!(&again[..], [DriverEvent::SubagentStarted { name, .. }, DriverEvent::SubagentEnded { tokens: Some(Tokens { new: 0, cached: 0, out: 7 }), .. }] if name == "requested_exact"), "{again:?}");
    let mut saw_child = false;
    let mut notes = Vec::new();
    let mut total = Tokens::default();
    let mut child = Tokens::default();
    while let Some(event) = driver.events.pop_front() {
        match event {
            DriverEvent::SubagentStarted { native_id, name } => {
                assert_eq!((native_id.as_str(), name.as_str()), ("child-thread", "requested_exact"));
                assert!(!saw_child);
                saw_child = true;
            }
            DriverEvent::Request { request, .. } => {
                notes.push(request.agent_note.unwrap_or_default());
            }
            DriverEvent::Usage { new, cached, out } => {
                total += Tokens { new, cached, out };
            }
            DriverEvent::SubagentUsage { native_id, tokens } => {
                assert_eq!(native_id, "child-thread");
                child += tokens;
            }
            _ => {}
        }
    }
    assert!(saw_child);
    assert!(notes.iter().all(|note| note.contains("requested_exact")), "{notes:?}");
    assert!(notes[1].contains("retry without sandbox"), "{notes:?}");
    assert_eq!(total, Tokens { new: 5107, cached: 38637, out: 152 });
    assert_eq!(child, Tokens { new: 5205, cached: 52177, out: 158 });
    assert_eq!(driver.native_id(), Some("role-thread"));

    driver.frame(json!({"id":27,"method":"item/newApproval","params":{"threadId":"unrelated"}}))?;
    assert!(matches!(driver.poll()?, Some(DriverEvent::Refused { reason, .. }) if reason.contains("Unexpected Codex thread")));
    Ok(())
}

fn role_def(access: Access) -> RoleDef {
    RoleDef { agent: AgentKind::Codex, access, lean: None, subagents: false, run: RunRule::OnRequest,
        job: String::new(), model: "test-model".into(), effort: "low".into() }
}

#[test]
fn a_role_without_subagents_gets_none() -> Result<()> {
    let mut def = role_def(Access::Write);
    for (subagents, expected) in [(true, &["app-server"][..]), (false, &["app-server", "-c", "agents.enabled=false"])] {
        def.subagents = subagents;
        let role = RoleStart { solo: false, role: "tester", def: &def, mode: Mode::Ask, cwd: Path::new("/project"), resume: None,
            prompt: "", driver_id: "driver", session: "session" };
        let mut command = Command::new("codex");
        let servers = RoleServers { program: "/stub/frag".into() };
        crate::adapters::codex::role_command(&mut command, &role)?;
        assert_eq!(command.get_args().collect::<Vec<_>>(), expected);
        let (_, params) = thread_start(&role, role.cwd, &servers, &json!({}))?;
        assert_eq!(params["config"].get("agents.enabled"), (!subagents).then_some(&json!(false)));
    }
    let mut driver = replay()?;
    driver.subagents = false;
    let started = include_str!("../../../../tests/fixtures/crew/task23-codex-subagent.jsonl").lines().nth(1).unwrap();
    driver.frame(serde_json::from_str(started)?)?;
    assert!(matches!(driver.poll()?, Some(DriverEvent::SubagentStarted { .. })));
    assert!(matches!(driver.poll()?, Some(DriverEvent::ProtocolError(error)) if error.contains("agents.enabled=false")));
    assert!(matches!(driver.poll()?, Some(DriverEvent::Exited { .. })));
    Ok(())
}

#[test]
fn codex_trusts_a_folder_as_the_user_did() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    std::fs::create_dir_all(path("repo/.git/worktrees/tree")).unwrap();
    std::fs::write(path("repo/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(path("repo/.git/config"), "").unwrap();
    std::fs::write(path("repo/.git/worktrees/tree/commondir"), "../..\n").unwrap();
    for folder in ["repo/src", "tree", "plain"] { std::fs::create_dir(path(folder)).unwrap(); }
    std::fs::write(path("tree/.git"), format!("gitdir: {}\n", path("repo/.git/worktrees/tree").display())).unwrap();
    let trust = |known: &str, level: &str, folder: &str| {
        project_trust(&json!({"projects":{(path(known).to_str().unwrap()):{"trust_level":level}}}), &path(folder)).to_owned()
    };
    for folder in ["repo", "repo/src", "tree"] { assert_eq!(trust("repo", "trusted", folder), "trusted", "{folder}"); }
    assert_eq!(trust("plain", "trusted", "plain"), "trusted");
    assert_eq!(trust("plain", "untrusted", "plain"), "untrusted");
    // A folder nobody decided about, also inside a trusted one.
    assert_eq!(trust("repo", "trusted", "plain"), "untrusted");
    assert_eq!(trust("", "trusted", "repo"), "untrusted");
    assert_eq!(project_trust(&json!({}), &path("repo")), "untrusted");
}

#[test]
fn lean_role_starts_without_foreign_servers_and_plugins() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let transcript = directory.path().join("requests");
    let def = role_def(Access::Tests);
    for resume in [None, Some("role-thread")] {
        let role = RoleStart { solo: false, role: "tester", def: &def, mode: Mode::Ask, cwd: Path::new("/project"), resume,
            prompt: "Check the changes", driver_id: "driver", session: "session" };
        let mut stub = Command::new("sh");
        stub.env("STUB_LOG", &transcript).args(["-c", r#"
            IFS= read -r line && printf '%s\n' "$line" > "$STUB_LOG"
            printf '%s\n' '{"id":1,"result":{}}'
            IFS= read -r line && printf '%s\n' "$line" >> "$STUB_LOG"
            IFS= read -r line && printf '%s\n' "$line" >> "$STUB_LOG"
            printf '%s\n' '{"id":2,"result":{"config":{"mcp_servers":{"frag":{},"now-added":{},"foreign.server":{},"":{}},"projects":{"/project":{"trust_level":"trusted"}},"developer_instructions":"Native instructions"}}}'
            IFS= read -r line && printf '%s\n' "$line" >> "$STUB_LOG"
            printf '%s\n' '{"id":3,"result":{"thread":{"id":"role-thread"}}}'
            IFS= read -r line && printf '%s\n' "$line" >> "$STUB_LOG"
            printf '%s\n' '{"id":4,"result":{}}'
            IFS= read -r line && printf '%s\n' "$line" >> "$STUB_LOG"
            cat >/dev/null
        "#]);
        let servers = RoleServers { program: "/stub/frag".into() };
        let mut driver = CodexDriver::launch(stub, &role, servers, directory.path())?;
        driver.send("First turn".into())?;
        Box::new(driver).shutdown()?;
        let contents = std::fs::read_to_string(&transcript)?;
        let calls: Vec<Value> = contents.lines().map(serde_json::from_str).collect::<std::result::Result<_, _>>()?;
        assert_eq!(calls[2]["method"], "config/read");
        assert_eq!(calls[2]["params"]["cwd"], "/project");
        assert_eq!(calls[3]["method"], if resume.is_some() { "thread/resume" } else { "thread/start" });
        let params = &calls[3]["params"];
        assert_eq!(params["approvalPolicy"], "untrusted");
        assert_eq!(params["sandbox"], "workspace-write");
        assert_eq!(params["approvalsReviewer"], "user");
        assert_eq!(params["config"]["projects.\"/project\".trust_level"], "trusted");
        assert_eq!(params["config"]["mcp_servers.now-added.enabled"], false);
        assert_eq!(params["config"]["mcp_servers.\"foreign.server\".enabled"], false);
        assert_eq!(params["config"]["features.plugins"], false);
        assert_eq!(params["config"]["features.apps"], false);
        assert_eq!(params["config"]["features.hooks"], false);
        assert_eq!(params["config"]["agents.enabled"], false);
        assert_eq!(params["config"].as_object().unwrap().keys().filter(|key| key.ends_with(".enabled")).count(), 3);
        assert!(params["config"].get("mcp_servers.frag.enabled").is_none());
        assert_eq!(params["config"]["mcp_servers.frag-crew"]["command"], "/stub/frag");
        assert_eq!(params["config"]["mcp_servers.frag-crew"]["env"]["FRAG_CREW_DRIVER"], "driver");
        for name in ["XDG_DATA_HOME", "XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR"] {
            let set = std::env::var(name).ok().filter(|value| !value.is_empty());
            assert_eq!(params["config"]["mcp_servers.frag-crew"]["env"][name].as_str(), set.as_deref(), "{name}: the server opens the crew's own database");
        }
        // The thread to resume can be the user's, with a name of its own.
        assert_eq!(calls.iter().any(|call| call["method"] == "thread/name/set"), resume.is_none());
        let sent = &calls.last().unwrap()["params"]["input"][0]["text"];
        if resume.is_some() {
            assert_eq!(sent, "<frag-note>\nCheck the changes\n</frag-note>\n\nFirst turn");
            assert_eq!(params["threadId"], "role-thread");
            assert!(params.get("developerInstructions").is_none());
        } else {
            assert_eq!(sent, "First turn");
            assert_eq!(params["developerInstructions"], "Native instructions\n\nCheck the changes");
        }
    }
    Ok(())
}

#[test]
fn the_sandbox_holds_what_frag_cannot_judge() -> Result<()> {
    let mut driver = working_mode(Mode::Ask)?;
    driver.frame(command_request(1, "role-thread"))?;
    assert_eq!(driver.decide(&"1".into(), Decision::Agent)?, Decided::Answered);
    assert_eq!(sent(&mut driver), json!({"id":1,"result":{"decision":"accept"}}));

    // With a reason the command is to leave the sandbox. Then, and for all but a command, the user answers.
    let mut escalated = command_request(2, "role-thread");
    escalated["params"]["reason"] = json!("Retry the failed push with escalated permissions, as requested.");
    let unknown = json!({"id":3,"method":"item/permissions/requestApproval","params":{"threadId":"role-thread","permissions":{}}});
    for (id, frame) in [("2", escalated), ("3", unknown)] {
        driver.events.clear();
        driver.frame(frame)?;
        // The runner has to know it before its policy reads the command.
        let leaves = matches!(driver.events[0], DriverEvent::Request { escalated, .. } if escalated);
        assert_eq!(leaves, id == "2");
        assert_eq!(driver.decide(&id.into(), Decision::Agent)?, Decided::Card);
        assert_eq!(driver.decide(&id.into(), Decision::Ask)?, Decided::Card);
        assert_eq!(driver.decide(&id.into(), Decision::Deny { reason: "no".into() })?, Decided::Answered);
        assert_eq!(declined(&mut driver)["id"].to_string(), id);
    }
    Ok(())
}

/// A yes to it holds for the rest of the turn, so the card says all of it. What frag cannot say is no question.
#[test]
fn more_rights_for_a_turn_are_named_or_refused() -> Result<()> {
    let mut driver = working()?;
    let ask = |id: u64, permissions: &Value| json!({"id":id,"method":"item/permissions/requestApproval","params":{"threadId":"role-thread","permissions":permissions,"reason":"to fetch"}});
    let known = json!({"network":{"enabled":true},"fileSystem":{"read":["/srv/data"],"write":["/etc/app"],"globScanMaxDepth":null,"entries":[
        {"path":{"type":"path","path":"/etc/app"},"access":"write"},{"path":{"type":"path","path":"/var/x"},"access":"write"}]}});
    driver.events.clear();
    driver.frame(ask(1, &known))?;
    let DriverEvent::Request { request, escalated: false, .. } = driver.events[0].clone() else { panic!("{:?}", driver.events) };
    assert_eq!(request.kind, OwnedKind::Unknown);
    let note = request.agent_note.unwrap();
    for part in ["network", "/srv/data", "/etc/app", "/var/x", "rest of this turn", "to fetch"] { assert!(note.contains(part), "{part}: {note}"); }
    assert_eq!(note.matches("/etc/app").count(), 1, "{note}");
    assert_eq!(driver.decide(&"1".into(), Decision::Allow)?, Decided::Answered);
    assert_eq!(sent(&mut driver)["result"], json!({"permissions":known,"scope":"turn"}));
    for (n, unknown) in [json!({"network":{"enabled":true,"domains":["x"]}}), json!({"network":true}), json!({"macos":{"automation":true}}), json!({"fileSystem":{"write":["relative"]}}), json!({"fileSystem":{"write":"/"}}),
        json!({"fileSystem":{"entries":[{"path":{"type":"special","value":{"kind":"root"}},"access":"write"}]}}),
        json!({"fileSystem":{"entries":[{"path":{"type":"glob_pattern","pattern":"/home/**"},"access":"read"}]}}), json!({"fileSystem":{"entries":[{"path":{"type":"path","path":"/srv"},"access":"none"}]}}), json!("all"), Value::Null].iter().enumerate() {
        driver.events.clear();
        driver.frame(ask(10 + n as u64, unknown))?;
        assert!(matches!(&driver.events.make_contiguous()[..], [DriverEvent::Refused { .. }]), "{unknown}: {:?}", driver.events);
        assert_eq!(declined(&mut driver)["result"], json!({"permissions":{},"scope":"turn"}), "{unknown}");
    }
    Ok(())
}

#[test]
fn mode_change_applies_to_the_running_role() -> Result<()> {
    let mut driver = replay()?;
    let turn = |driver: &mut CodexDriver| -> Result<Value> {
        driver.turn = None;
        driver.send("go".into())?;
        let mut params = sent(driver)["params"].take();
        let params = params.as_object_mut().unwrap();
        assert!(params.remove("input").is_some() && params.remove("threadId").is_some());
        Ok(json!(params))
    };
    let auto = json!({"sandboxPolicy":{"type":"workspaceWrite","networkAccess":false},"approvalPolicy":"on-request","approvalsReviewer":"auto_review"});
    assert_eq!(turn(&mut driver)?, auto);
    assert_eq!(driver.set_mode(Mode::Ask)?, Applied::NextTurn);
    assert_eq!(turn(&mut driver)?, json!({"sandboxPolicy":auto["sandboxPolicy"],"approvalPolicy":"untrusted","approvalsReviewer":"user"}));
    assert_eq!(driver.set_mode(Mode::Edits)?, Applied::Now);
    assert_eq!(driver.set_mode(Mode::Auto)?, Applied::NextTurn);
    assert_eq!(turn(&mut driver)?, auto);
    driver.turn = None;
    assert_eq!(driver.set_mode(Mode::Ask)?, Applied::Now);
    assert_eq!(turn(&mut driver)?["approvalsReviewer"], "user");
    driver.turn = None;
    assert_eq!(driver.set_mode(Mode::Auto)?, Applied::Now);
    assert_eq!(turn(&mut driver)?, auto);
    // The sandbox of a running turn stays.
    assert_eq!(driver.set_mode(Mode::Plan)?, Applied::NextTurn);
    assert_eq!(driver.set_mode(Mode::Auto)?, Applied::Now);
    assert_eq!(driver.set_mode(Mode::Plan)?, Applied::NextTurn);
    let limits = |sandbox: Value| json!({"sandboxPolicy":sandbox,"approvalPolicy":"untrusted","approvalsReviewer":"user"});
    assert_eq!(turn(&mut driver)?, limits(json!({"type":"readOnly","networkAccess":false})));
    assert_eq!(turn(&mut driver)?, json!({}));
    driver.turn = None;
    assert_eq!(driver.set_mode(Mode::Bypass)?, Applied::Now);
    assert_eq!(turn(&mut driver)?, limits(json!({"type":"dangerFullAccess"})));
    assert_eq!(driver.set_mode(Mode::Edits)?, Applied::Restart);
    Ok(())
}

#[test]
fn the_sandbox_gets_more_folders_with_a_turn_and_loses_them_again() -> Result<()> {
    let mut driver = replay_role(Mode::Auto)?;
    let policy = |roots: &[&str]| if roots.is_empty() { json!({"type":"workspaceWrite","networkAccess":false}) } else { json!({"type":"workspaceWrite","networkAccess":false,"writableRoots":roots}) };
    for writable in [&[][..], &["/work/wt"], &["/work/wt"], &[]] {
        driver.turn = None;
        driver.send(TurnInput { writable: writable.iter().map(PathBuf::from).collect(), .."go".into() })?;
        assert_eq!(sent(&mut driver)["params"]["sandboxPolicy"], policy(writable));
    }
    assert!(turn_mode(Mode::Plan, Access::Write, &["/work/wt".into()])["sandboxPolicy"].get("writableRoots").is_none());
    Ok(())
}

/// The approval of its MCP tools stays with a thread, so a foreign tool would go on running without a request.
#[test]
fn a_thread_never_leaves_bypass() -> Result<()> {
    let mut driver = replay_role(Mode::Bypass)?;
    for mode in [Mode::Ask, Mode::Edits, Mode::Auto, Mode::Plan] {
        assert_eq!(driver.set_mode(mode)?, Applied::Restart, "{mode:?}");
        assert!(driver.send("go".into()).is_err(), "{mode:?}");
    }
    assert_eq!(driver.set_mode(Mode::Bypass)?, Applied::Now);
    driver.send("go".into())?;

    // The new process has other settings, and the tool asks.
    let def = role_def(Access::Write);
    let role = RoleStart { solo: false, role: "tester", def: &def, mode: Mode::Ask, cwd: Path::new("/project"), resume: Some("role-thread"),
        prompt: "", driver_id: "driver", session: "session" };
    let (method, params) = thread_start(&role, role.cwd, &RoleServers { program: "/stub/frag".into() }, &json!({"mcp_servers":{"thr":{}}}))?;
    assert_eq!((method, &params["approvalPolicy"]), ("thread/resume", &json!("untrusted")));
    assert!(!params.to_string().contains("default_tools_approval_mode"));
    assert!(!params.to_string().contains("memory_write"));
    // Beside a crew an agent only reads, whatever the user allowed their own sessions.
    let role = RoleStart { driver_id: "", ..role };
    let (_, params) = thread_start(&role, role.cwd, &RoleServers { program: "/stub/frag".into() }, &json!({"mcp_servers":{"frag":{}}}))?;
    assert_eq!(params["config"]["mcp_servers.frag.tools.memory_write.approval_mode"], "prompt");
    let mut driver = working()?;
    driver.frame(serde_json::from_str(include_str!("../../../../tests/fixtures/crew/task23-codex-requests.jsonl").lines().last().unwrap())?)?;
    assert_eq!(requests(&driver)[0].0, OwnedKind::Tool { server: "thr".into(), name: "read_thing".into() });
    Ok(())
}

#[test]
fn a_role_says_what_codex_runs_unasked_in_its_folder() -> Result<()> {
    let home = tempfile::tempdir()?;
    let (root, project) = (home.path().join(".codex"), home.path().join("project"));
    for (folder, rule) in [(&root, "git tag"), (&project.join(".codex"), "npm publish")] {
        std::fs::create_dir_all(folder.join("rules"))?;
        std::fs::write(folder.join("rules/default.rules"), format!("prefix_rule(pattern={:?})", rule.split(' ').collect::<Vec<_>>()))?;
    }
    let unasked = |mode, lean, trust: &str| -> Result<Vec<String>> {
        let def = RoleDef { lean: Some(lean), ..role_def(Access::Write) };
        let role = RoleStart { solo: false, role: "tester", def: &def, mode, cwd: &project, resume: Some("role-thread"),
            prompt: "", driver_id: "driver", session: "session" };
        let config = json!({"id":2,"result":{"config":{"projects":{(project.canonicalize()?.to_str().unwrap()):{"trust_level":trust}},
            "mcp_servers":{"notes":{"default_tools_approval_mode":"approve"},"frag":{"tools":{"memory_write":{"approval_mode":"approve"}}}}}}});
        let mut stub = Command::new("sh");
        stub.env("CONFIG", config.to_string()).args(["-c", r#"
            IFS= read -r line; printf '%s\n' '{"id":1,"result":{}}'
            IFS= read -r line; IFS= read -r line; printf '%s\n' "$CONFIG"
            IFS= read -r line; printf '%s\n' '{"id":3,"result":{"thread":{"id":"role-thread"}}}'
            cat >/dev/null
        "#]);
        let driver = CodexDriver::launch(stub, &role, RoleServers { program: "/stub/frag".into() }, &root)?;
        Ok(driver.events.iter().find_map(|event| if let DriverEvent::Unasked(rules) = event { Some(rules.clone()) } else { None }).unwrap_or_default())
    };
    assert_eq!(unasked(Mode::Auto, false, "trusted")?, ["command(git tag)", "command(npm publish)", "mcp(frag/memory_write)", "mcp(notes/*)"]);
    // Codex does not read the rules of a folder without trust, and a lean role has no foreign servers.
    assert_eq!(unasked(Mode::Auto, true, "untrusted")?, ["command(git tag)", "mcp(frag/memory_write)"]);
    assert!(unasked(Mode::Bypass, false, "trusted")?.is_empty(), "there nothing asks");
    Ok(())
}

#[test]
fn bypass_approves_the_tools_codex_would_refuse() -> Result<()> {
    let effective = json!({"mcp_servers":{"frag":{},"notes":{},"foreign.server":{}}});
    let servers = RoleServers { program: "/stub/frag".into() };
    let approvals = |mode, lean| -> Result<Vec<String>> {
        let def = RoleDef { lean: Some(lean), ..role_def(Access::Write) };
        let role = RoleStart { solo: false, role: "tester", def: &def, mode, cwd: Path::new("/project"), resume: None,
            prompt: "", driver_id: "driver", session: "session" };
        let (_, params) = thread_start(&role, role.cwd, &servers, &effective)?;
        let mut names: Vec<_> = params["config"].as_object().unwrap().iter()
            .filter(|(key, value)| key.ends_with(".default_tools_approval_mode") && **value == "approve"
                || value["default_tools_approval_mode"] == "approve").map(|(key, _)| key.replace(".default_tools_approval_mode", "")).collect();
        names.sort();
        Ok(names)
    };
    assert_eq!(approvals(Mode::Bypass, false)?, ["mcp_servers.\"foreign.server\"", "mcp_servers.frag", "mcp_servers.frag-crew", "mcp_servers.notes"]);
    assert_eq!(approvals(Mode::Bypass, true)?, ["mcp_servers.frag", "mcp_servers.frag-crew"]);
    assert!(approvals(Mode::Auto, false)?.is_empty());
    Ok(())
}

#[test]
fn resumed_usage_excludes_the_saved_history() -> Result<()> {
    let mut driver = replay()?;
    driver.resume_usage = true;
    driver.send("First after resume".into())?;
    driver.frame(json!({"method":"thread/tokenUsage/updated","params":{"threadId":"role-thread",
        "turnId":"new-turn","tokenUsage":{"total":{"inputTokens":10000,"cachedInputTokens":9500,"outputTokens":400},
        "last":{"inputTokens":92,"cachedInputTokens":75,"outputTokens":9}}}}))?;
    assert!(matches!(driver.events.pop_back(), Some(DriverEvent::Usage { new: 17, cached: 75, out: 9 })));
    // A counter Codex leaves out is zero.
    assert_eq!(tokens(&json!({"inputTokens":92})), Some(Tokens { new: 92, cached: 0, out: 0 }));
    Ok(())
}

#[test]
fn recorded_command_and_mcp_requests_report_their_scope() -> Result<()> {
    let mut driver = working()?;
    for line in include_str!("../../../../tests/fixtures/crew/task23-codex-requests.jsonl").lines() {
        driver.frame(serde_json::from_str(line)?)?;
    }
    assert_eq!(requests(&driver), [
        (OwnedKind::Command("/usr/bin/bash -lc 'sleep 20; echo BG-ONE'".into()), Path::new("/project")),
        (OwnedKind::Command("/usr/bin/bash -lc 'sleep 300'".into()), Path::new("/project")),
        (OwnedKind::Tool { server: "frag".into(), name: "write_thing".into() }, Path::new("/role")),
        (OwnedKind::Tool { server: "thr".into(), name: "read_thing".into() }, Path::new("/role")),
    ]);
    Ok(())
}

/// The runner knows a call of the crew's tools by this name.
#[test]
fn a_tool_of_the_crew_is_named_with_its_server() -> Result<()> {
    let mut driver = working()?;
    driver.frame(json!({"method":"item/started","params":{"threadId":"role-thread","turnId":"turn","item":{"type":"mcpToolCall",
        "id":"call","server":"frag-crew","tool":"crew_report","status":"inProgress","arguments":{}}}}))?;
    assert!(matches!(&driver.events[0], DriverEvent::ToolStart { name, .. } if name == "mcp__frag-crew__crew_report"));
    Ok(())
}

#[test]
fn a_turn_takes_the_images_of_the_user() -> Result<()> {
    let home = tempfile::tempdir()?;
    let (image, text) = (home.path().join("shot.gif"), home.path().join("text.gif"));
    std::fs::write(&image, b"GIF89a\x01\0\x01\0")?;
    std::fs::write(&text, "no image")?;
    let mut driver = replay()?;
    assert!(driver.send(TurnInput { images: vec![text], .."What is this?".into() }).is_err());
    driver.send(TurnInput { images: vec![image.clone()], .."What is this?".into() })?;
    assert_eq!(sent(&mut driver)["params"]["input"], json!([{"type":"localImage","path":image},
        {"type":"text","text":"What is this?","text_elements":[]}]));
    Ok(())
}

#[test]
fn a_used_up_quota_is_no_failure_of_the_turn() -> Result<()> {
    let end = |error: Value| json!({"method":"turn/completed","params":{"threadId":"role-thread",
        "turn":{"id":"turn","status":"failed","error":error}}});
    for error in [json!({"message":"Try later","codexErrorInfo":"usageLimitExceeded"}), json!({"message":"You've hit your usage limit"})] {
        let mut driver = replay()?;
        let reset = chrono::Utc::now().timestamp() + 3_600;
        driver.frame(json!({"method":"account/rateLimits/updated","params":{"rateLimits":{
            "primary":{"usedPercent":100,"resetsAt":reset},"secondary":{"usedPercent":20,"resetsAt":reset + 9}}}}))?;
        driver.frame(json!({"method":"turn/started","params":{"threadId":"role-thread","turn":{"id":"turn"}}}))?;
        driver.frame(json!({"method":"error","params":{"threadId":"role-thread","error":error,"willRetry":false}}))?;
        driver.frame(end(error))?;
        let events: Vec<_> = driver.events.iter().filter(|event| !matches!(event, DriverEvent::TurnStarted | DriverEvent::BackgroundChanged)).collect();
        assert!(matches!(events[..], [DriverEvent::RateLimited { resets_at: Some(at) }, DriverEvent::TurnDone { .. }] if *at == reset), "{events:?}");
    }
    Ok(())
}

#[test]
fn an_edit_tells_its_files() -> Result<()> {
    let mut driver = replay()?;
    let item = json!({"type":"fileChange","status":"completed","changes":[{"path":"/project/new","kind":{"type":"add"},"diff":"hi\n"},
        {"path":"/project/old","kind":{"type":"update","move_path":null},"diff":"@@ -1 +1 @@\n-a\n+b\n"}]});
    driver.completed_item(&item, "role-thread", "1", String::new());
    let changes: Vec<_> = driver.events.iter().filter_map(|event|
        if let DriverEvent::FileChange { path } = event { Some(path.as_str()) } else { None }).collect();
    assert_eq!(changes, ["/project/new", "/project/old"]);
    Ok(())
}

#[test]
fn task_line_lives_and_ends() -> Result<()> {
    let mut driver = replay()?;
    // S6 list, with the same sanitized identifiers as the completion fixture.
    let mut stub = Command::new("python3");
    stub.args(["-u", "-c", r#"
import json, sys
tasks = [
    dict(itemId="exec-fixture-id-9", processId="31770", command="sleep 20; echo BG-ONE"),
    dict(itemId="exec-fixture-id-10", processId="34017", command="sleep 300"),
]
for raw in sys.stdin:
    call = json.loads(raw)
    assert call["params"]["threadId"] == "role-thread"
    if call["method"] == "thread/backgroundTerminals/list":
        result = dict(data=tasks, nextCursor=None)
    else:
        assert call["method"] == "thread/backgroundTerminals/terminate"
        assert call["params"]["processId"] == "34017"
        tasks = [task for task in tasks if task["processId"] != "34017"]
        result = dict(terminated=True)
    print(json.dumps(dict(id=call["id"], result=result)), flush=True)
"#]);
    driver.rpc = Rpc::spawn(&mut stub, false)?;
    let running = driver.background()?;
    assert_eq!(running.len(), 2);
    assert!(running.iter().all(|task| task.running));
    driver.stop_background("role-thread/34017", CONTROL_TIMEOUT)?;
    let running = driver.background()?;
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].title, "sleep 20; echo BG-ONE");

    let done = include_str!("../../../../tests/fixtures/crew/task23-codex-background.jsonl");
    driver.frame(serde_json::from_str(done)?)?;
    assert!(driver.events.iter().any(|event| matches!(event, DriverEvent::TaskFinished { id, ok: Some(true), tail, .. }
        if id == "role-thread/31770" && tail == "BG-ONE\n")));
    Ok(())
}

/// The result can still come after the first list without the terminal.
#[test]
fn a_missing_terminal_is_given_up_with_the_second_list() -> Result<()> {
    let mut driver = replay()?;
    let mut stub = Command::new("python3");
    stub.args(["-u", "-c", r#"
import json, sys
tasks = [dict(itemId="item", processId="7", command="sleep 300")]
for raw in sys.stdin:
    print(json.dumps(dict(id=json.loads(raw)["id"], result=dict(data=tasks))), flush=True)
    tasks = []
"#]);
    driver.rpc = Rpc::spawn(&mut stub, false)?;
    let titles = |driver: &mut CodexDriver| driver.background().map(|tasks| tasks.into_iter().map(|task| task.title).collect::<Vec<_>>());
    assert_eq!([titles(&mut driver)?, titles(&mut driver)?, titles(&mut driver)?], [["sleep 300"]; 3], "two lists at once are one");
    driver.stop_background("role-thread/7", CONTROL_TIMEOUT)?;
    driver.terminals.get_mut("role-thread/7").unwrap().missing = Instant::now().checked_sub(MISSING);
    assert!(titles(&mut driver)?.is_empty());
    Ok(())
}

/// Codex asks again for the same call, now without the sandbox. Only one of the two runs.
#[test]
fn a_second_try_uses_up_the_first_yes() -> Result<()> {
    let mut driver = working_mode(Mode::Ask)?;
    let ask = |id: u64| {
        let mut request = command_request(id, "role-thread");
        request["params"]["itemId"] = json!("item-1");
        request
    };
    driver.frame(ask(1))?;
    assert_eq!(driver.decide(&"1".into(), Decision::Agent)?, Decided::Answered);
    driver.events.clear();
    let mut again = ask(2);
    again["params"]["reason"] = json!("Retry without the sandbox.");
    driver.frame(again)?;
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::PermissionCancelled { id }) if id == "1"));
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Request { id, .. }) if id == "2"));
    Ok(())
}

#[test]
fn a_plan_and_the_context_are_those_of_the_role() -> Result<()> {
    let mut driver = working()?;
    driver.children.insert("child-thread".into(), "helper".into());
    for thread in ["role-thread", "child-thread"] {
        driver.frame(json!({"method":"turn/plan/updated","params":{"threadId":thread,"turnId":"turn","explanation":null,
            "plan":[{"step":"server","status":"completed"},{"step":"page","status":"inProgress"},{"step":"phone","status":"pending"}]}}))?;
        for used in [58_000, 58_000, 61_000] {
            driver.frame(json!({"method":"thread/tokenUsage/updated","params":{"threadId":thread,"turnId":"turn","tokenUsage":{
                "total":{"totalTokens":900_000},"last":{"totalTokens":used},"modelContextWindow":258_000}}}))?;
        }
    }
    assert_eq!(facts(&mut driver.events), ["server:Done page:Doing phone:Todo", "58000 of Some(258000)", "61000 of Some(258000)"]);
    Ok(())
}

/// Seen with codex-cli 0.180.0: the reviewer has a turn of its own inside the review, on the same thread.
#[test]
fn a_review_is_a_turn_with_another_one_inside() -> Result<()> {
    let mut driver = replay()?;
    driver.run_command("review", "")?;
    let asked = sent(&mut driver);
    assert_eq!((&asked["method"], &asked["params"]), (&json!("review/start"), &json!({"threadId":"role-thread","target":{"type":"uncommittedChanges"}})));
    driver.frame(json!({"id":asked["id"],"result":{"turn":{"id":"review","status":"inProgress"},"reviewThreadId":"role-thread"}}))?;
    driver.frame(json!({"method":"turn/started","params":{"threadId":"role-thread","turn":{"id":"inner","rootTurnId":"review"}}}))?;
    // A question of the reviewer can name either turn.
    for (id, turn) in [(7, "inner"), (8, "review")] {
        let mut request = command_request(id, "role-thread");
        request["params"]["turnId"] = json!(turn);
        driver.frame(request)?;
    }
    assert_eq!(requests(&driver).len(), 2);
    driver.frame(json!({"method":"item/completed","params":{"threadId":"role-thread","turnId":"review","item":{"type":"exitedReviewMode","id":"e","review":"No findings."}}}))?;
    driver.frame(json!({"method":"turn/completed","params":{"threadId":"role-thread","turn":{"id":"inner","status":"completed"}}}))?;
    assert!(driver.turn.is_some());
    assert_eq!(cancelled(&driver), ["7"]);
    assert!(driver.pending.contains_key("8"));
    driver.frame(json!({"method":"turn/completed","params":{"threadId":"role-thread","turn":{"id":"review","rootTurnId":"review","status":"completed"}}}))?;
    let ends: Vec<_> = driver.events.iter().filter_map(|event| if let DriverEvent::TurnDone { text, cut, .. } = event { Some((text.as_str(), *cut)) } else { None }).collect();
    assert_eq!(ends, [("No findings.", false)]);

    driver.run_command("review", "only lib.rs")?;
    let asked = std::iter::from_fn(|| Some(sent(&mut driver))).find(|frame| frame["method"] == "review/start").unwrap();
    assert_eq!(asked["params"]["target"], json!({"type":"custom","instructions":"only lib.rs"}));
    Ok(())
}

#[test]
fn a_request_without_a_turn_id_survives_the_inner_review() -> Result<()> {
    let mut driver = replay()?;
    driver.run_command("review", "")?;
    let asked = sent(&mut driver);
    driver.frame(json!({"id":asked["id"],"result":{"turn":{"id":"review"}}}))?;
    driver.frame(json!({"method":"turn/started","params":{"threadId":"role-thread","turn":{"id":"inner","rootTurnId":"review"}}}))?;
    driver.frame(command_request(9, "role-thread"))?;
    driver.frame(json!({"method":"turn/completed","params":{"threadId":"role-thread","turn":{"id":"inner","status":"completed"}}}))?;
    assert!(cancelled(&driver).is_empty());
    driver.decide(&"9".into(), Decision::Allow)?;
    assert_eq!(sent(&mut driver), json!({"id":9,"result":{"decision":"accept"}}));
    Ok(())
}

#[test]
fn a_review_does_not_run_with_the_limits_of_another_mode() -> Result<()> {
    let mut driver = replay()?;
    for (mode, why) in [(Mode::Plan, "the mode has changed"), (Mode::Ask, "without asking"), (Mode::Edits, "without asking")] {
        driver.set_mode(mode)?;
        // Before anything of a turn begins.
        assert!(driver.check_command("review").unwrap_err().to_string().contains(why));
    }
    driver.set_mode(Mode::Auto)?;
    driver.check_command("review")
}

/// Codex refuses to interrupt the review itself: "expected active turn id review but found inner".
#[test]
fn a_stop_ends_the_reviewer() -> Result<()> {
    for early in [false, true] {
        let mut driver = replay()?;
        driver.run_command("review", "")?;
        let asked = sent(&mut driver);
        driver.frame(json!({"id":asked["id"],"result":{"turn":{"id":"review"}}}))?;
        if early {
            driver.interrupt()?;
            let first = sent(&mut driver);
            assert_eq!(first["params"]["turnId"], "review");
            driver.frame(json!({"id":first["id"],"error":{"code":-32600,"message":"no active turn"}}))?;
        }
        driver.frame(json!({"method":"turn/started","params":{"threadId":"role-thread","turn":{"id":"inner","rootTurnId":"review"}}}))?;
        if !early { driver.interrupt()?; }
        let stop = sent(&mut driver);
        assert_eq!((&stop["method"], &stop["params"]["turnId"]), (&json!("turn/interrupt"), &json!("inner")), "{early}");
        driver.frame(json!({"id":stop["id"],"result":{}}))?;
        driver.frame(json!({"method":"turn/completed","params":{"threadId":"role-thread","turn":{"id":"review","status":"interrupted"}}}))?;
        assert!(driver.events.iter().any(|event| matches!(event, DriverEvent::TurnDone { cut: true, .. })));
        assert!(!driver.events.iter().any(|event| matches!(event, DriverEvent::ProtocolError(_) | DriverEvent::Exited { .. })));
    }
    Ok(())
}

#[test]
fn codex_makes_room_in_a_turn_of_its_own() -> Result<()> {
    let mut driver = replay()?;
    let usage = |used: u64| json!({"method":"thread/tokenUsage/updated","params":{"threadId":"role-thread","turnId":"turn",
        "tokenUsage":{"total":{},"last":{"totalTokens":used},"modelContextWindow":258_000}}});
    driver.frame(usage(231_000))?;
    driver.make_room()?;
    let asked = sent(&mut driver);
    assert_eq!((&asked["method"], &asked["params"]), (&json!("thread/compact/start"), &json!({"threadId":"role-thread"})));
    // The reply is empty: only the events name the turn.
    driver.frame(json!({"id":asked["id"],"result":{}}))?;
    driver.frame(json!({"method":"turn/started","params":{"threadId":"role-thread","turn":{"id":"turn"}}}))?;
    let item = |method: &str| json!({"method":method,"params":{"threadId":"role-thread","turnId":"turn","item":{"type":"contextCompaction","id":"c"}}});
    driver.frame(item("item/started"))?;
    driver.frame(usage(40_000))?;
    driver.frame(item("item/completed"))?;
    driver.frame(json!({"method":"turn/completed","params":{"threadId":"role-thread","turn":{"id":"turn","status":"completed"}}}))?;
    assert_eq!(driver.events.iter().filter(|event| matches!(event, DriverEvent::TurnDone { cut: false, .. })).count(), 1);
    assert_eq!(facts(&mut driver.events), ["231000 of Some(258000)", "40000 of Some(258000)", "Some(231000) to Some(40000)"]);
    // One that Codex refuses ends as well, and its process stays.
    driver.make_room()?;
    let asked = sent(&mut driver);
    driver.frame(json!({"id":asked["id"],"error":{"code":-32600,"message":"nothing to compact"}}))?;
    assert!(driver.events.iter().any(|event| matches!(event, DriverEvent::TurnDone { text, cut: false, .. } if text == "nothing to compact")));
    assert!(driver.turn.is_none());
    Ok(())
}

#[test]
fn reviewer_limits_at_start_resume_and_each_turn() -> Result<()> {
    for mode in [Mode::Ask, Mode::Edits, Mode::Auto, Mode::Plan, Mode::Bypass] {
        for access in [Access::Read, Access::Write, Access::Tests] {
            let def = role_def(access);
            let auto = mode == Mode::Auto && access != Access::Read;
            let policy = if auto { "on-request" } else { "untrusted" };
            let reviewer = if auto { "auto_review" } else { "user" };
            let (sandbox, kind) = match (mode, access) {
                (Mode::Plan, _) | (_, Access::Read) => ("read-only", "readOnly"),
                (Mode::Bypass, _) => ("danger-full-access", "dangerFullAccess"),
                _ => ("workspace-write", "workspaceWrite"),
            };
            for resume in [None, Some("role-thread")] {
                let role = RoleStart { solo: false, role: "tester", def: &def, mode, cwd: Path::new("/w/project"), resume,
                    prompt: "", driver_id: "driver", session: "session" };
                let (method, params) = thread_start(&role, role.cwd, &RoleServers { program: "/stub/frag".into() }, &json!({}))?;
                assert_eq!(method, if resume.is_some() { "thread/resume" } else { "thread/start" });
                assert_eq!(params["approvalPolicy"], if mode == Mode::Bypass && access == Access::Write { "never" } else { policy });
                assert_eq!(params["approvalsReviewer"], reviewer);
                assert_eq!(params["sandbox"], sandbox);
                if kind != "dangerFullAccess" { assert_eq!(params["config"]["sandbox_workspace_write.network_access"], false); }
            }
            let turn = turn_mode(mode, access, &["/w/tree".into()]);
            assert_eq!(turn["approvalPolicy"], policy);
            assert_eq!(turn["approvalsReviewer"], reviewer);
            assert_eq!(turn["sandboxPolicy"]["type"], kind);
            if kind != "dangerFullAccess" { assert_eq!(turn["sandboxPolicy"]["networkAccess"], false); }
            if kind == "workspaceWrite" { assert_eq!(turn["sandboxPolicy"]["writableRoots"], json!(["/w/tree"])); }
        }
    }
    Ok(())
}

fn guardian(id: &str, line: &str) -> Value {
    json!({"method":"item/autoApprovalReview/completed","params":{"threadId":"role-thread","turnId":"turn",
        "startedAtMs":10,"completedAtMs":20,"reviewId":id,"targetItemId":"item","decisionSource":"agent",
        "review":{"status":"denied","riskLevel":"high","userAuthorization":"low","rationale":"Outside project"},
        "action":{"type":"command","source":"unifiedExec","command":line,"cwd":"/w/project"}}})
}

fn review_start(thread: &str, turn: &str, line: &str) -> Value {
    let mut start = guardian("review", line);
    start["method"] = json!("item/autoApprovalReview/started");
    start["params"]["threadId"] = json!(thread);
    start["params"]["turnId"] = json!(turn);
    start["params"]["review"] = json!({"status":"inProgress"});
    start
}

#[test]
fn child_crew_tool_is_interrupted_before_the_reviewer_can_approve_it() -> Result<()> {
    let mut driver = working()?;
    driver.children.insert("child".into(), "test".into());
    let mut frame = review_start("child", "c1", "");
    frame["params"]["action"] = json!({"type":"mcpToolCall","server":"frag-crew","toolName":"crew_report"});
    driver.frame(frame.clone())?;
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Refused { reason, .. }) if reason == SUBAGENT_CREW_TOOL));
    let stop = sent(&mut driver);
    assert_eq!(stop["method"], "turn/interrupt");
    assert_eq!(stop["params"], json!({"threadId":"child","turnId":"c1"}));
    driver.frame(json!({"id":stop["id"],"result":{}}))?;
    frame["method"] = json!("item/autoApprovalReview/completed");
    frame["params"]["review"]["status"] = json!("approved");
    driver.frame(frame)?;
    assert!(driver.events.is_empty());
    assert!(!driver.turn.as_ref().unwrap().interrupt);
    Ok(())
}

#[test]
fn root_reviews_stop_their_own_turn_even_while_the_role_is_stopping_or_idle() -> Result<()> {
    let mut driver = working()?;
    driver.children.insert("child".into(), "test".into());
    driver.interrupt()?;
    assert_eq!(sent(&mut driver)["params"]["turnId"], "turn");
    for (thread, turn) in [("child", "c1"), ("child", "c2"), ("role-thread", "other")] {
        driver.events.clear();
        driver.frame(review_start(thread, turn, "sudo id"))?;
        assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Refused { .. })));
        let stop = sent(&mut driver);
        assert_eq!(stop["method"], "turn/interrupt");
        assert_eq!(stop["params"], json!({"threadId":thread,"turnId":turn}));
        driver.frame(json!({"id":stop["id"],"result":{}}))?;
        if turn == "c1" { finish(&mut driver, "turn", "interrupted")?; }
        assert!(driver.turn.is_none());
    }
    Ok(())
}

#[test]
fn early_root_interrupt_error_waits_for_completion() -> Result<()> {
    let mut driver = working()?;
    driver.frame(review_start("role-thread", "turn", "sudo id"))?;
    let stop = sent(&mut driver);
    driver.frame(json!({"id":stop["id"],"error":{"message":"turn already ended"}}))?;
    while let Some(event) = driver.poll()? {
        assert!(!matches!(event, DriverEvent::ProtocolError(_) | DriverEvent::Exited { .. }));
    }
    finish(&mut driver, "turn", "completed")?;
    assert_eq!(sent(&mut driver)["method"], "turn/start");
    Ok(())
}

fn card(driver: &mut CodexDriver) -> RequestId {
    let Some(DriverEvent::Request { id, request, escalated: true }) = driver.events.pop_front() else { panic!("no card") };
    assert_eq!(request.cwd, Path::new("/w/project"));
    assert!(request.agent_note.unwrap().contains("Outside project"));
    id
}

fn finish(driver: &mut CodexDriver, turn: &str, status: &str) -> Result<()> {
    driver.frame(json!({"method":"turn/completed","params":{"threadId":"role-thread","turn":{"id":turn,"status":status}}}))
}

#[test]
fn denial_is_a_card_and_a_live_yes_goes_only_to_codex() -> Result<()> {
    let mut driver = working()?;
    driver.frame(guardian("r1", "touch ../a"))?;
    assert_eq!(requests(&driver), [(OwnedKind::Command("touch ../a".into()), Path::new("/w/project"))]);
    let id = card(&mut driver);
    for decision in [Decision::Ask, Decision::Agent] { assert_eq!(driver.decide(&id, decision)?, Decided::Card); }
    assert_eq!(driver.decide(&id, Decision::Allow)?, Decided::Later);
    let approve = sent(&mut driver);
    assert_eq!(approve["method"], "thread/approveGuardianDeniedAction");
    assert_eq!(approve["params"], json!({"threadId":"role-thread","event":{
        "id":"r1","target_item_id":"item","turn_id":"turn","started_at_ms":10,"completed_at_ms":20,
        "status":"denied","risk_level":"high","user_authorization":"low","rationale":"Outside project","decision_source":"agent",
        "action":{"type":"command","source":"unified_exec","command":"touch ../a","cwd":"/w/project"}}}));
    driver.frame(json!({"id":approve["id"],"result":{}}))?;
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Answered { id: got }) if got == id));
    finish(&mut driver, "turn", "completed")?;
    assert!(matches!(driver.events.front(), Some(DriverEvent::TurnDone { cut:false, refused:false, .. })));
    Ok(())
}

#[test]
fn root_review_interrupts_then_continues_as_one_turn() -> Result<()> {
    let mut driver = working()?;
    let line = "/usr/bin/bash -lc 'echo ok && env A=b timeout 5 sudo whoami'";
    let mut start = guardian("r1", line);
    start["method"] = json!("item/autoApprovalReview/started");
    start["params"]["review"] = json!({"status":"inProgress"});
    driver.frame(start)?;
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Refused { what, .. }) if what == line));
    let stop = sent(&mut driver);
    assert_eq!(stop["method"], "turn/interrupt");
    assert_eq!(stop["params"], json!({"threadId":"role-thread","turnId":"turn"}));
    driver.frame(guardian("r1", line))?;
    finish(&mut driver, "turn", "interrupted")?;
    driver.frame(json!({"id":stop["id"],"result":{}}))?;
    let again = sent(&mut driver);
    assert_eq!(again["method"], "turn/start");
    let note = again["params"]["input"][0]["text"].as_str().unwrap();
    assert!(note.contains(line) && note.contains("root"));
    assert!(!driver.events.iter().any(|e| matches!(e, DriverEvent::Request{..} | DriverEvent::TurnDone{..} | DriverEvent::ProtocolError(_))));
    driver.frame(json!({"id":again["id"],"result":{"turn":{"id":"next"}}}))?;
    finish(&mut driver, "next", "completed")?;
    assert!(driver.events.iter().any(|e| matches!(e, DriverEvent::TurnDone { cut:false, refused:false, .. })));
    Ok(())
}

fn done(driver: &CodexDriver) -> Vec<(&str, bool, bool)> {
    driver.events.iter().filter_map(|event| match event {
        DriverEvent::TurnDone { text, cut, refused } => Some((text.as_str(), *cut, *refused)),
        _ => None,
    }).collect()
}

#[test]
fn two_denials_wait_for_one_answer_each_then_retry_only_the_yes() -> Result<()> {
    let mut driver = working()?;
    driver.writable.push("/w/tree".into());
    driver.frame(guardian("r1", "touch ../a"))?;
    let yes = card(&mut driver);
    driver.frame(guardian("r2", "touch ../a"))?;
    let mut patch = guardian("r3", "");
    patch["params"]["action"] = json!({"type":"applyPatch","files":["../b","../c"],"cwd":"/w/project"});
    driver.frame(patch)?;
    assert_eq!(requests(&driver), [(OwnedKind::Edit(vec!["../b".into(), "../c".into()]), Path::new("/w/project"))]);
    let no = card(&mut driver);
    driver.turn.as_mut().unwrap().text = "first answer".into();
    finish(&mut driver, "turn", "completed")?;
    assert!(done(&driver).is_empty() && driver.send("other".into()).is_err());
    assert_eq!(driver.decide(&yes, Decision::Allow)?, Decided::Later);
    let approve = sent(&mut driver);
    assert_eq!(approve["params"]["event"]["id"], "r2");
    driver.frame(json!({"id":approve["id"],"result":{}}))?;
    assert!(driver.turn.is_none() && done(&driver).is_empty());
    assert_eq!(driver.decide(&no, Decision::Deny { reason:String::new() })?, Decided::Answered);
    let again = sent(&mut driver);
    assert_eq!(again["method"], "turn/start");
    assert_eq!(again["params"]["sandboxPolicy"]["writableRoots"], json!(["/w/tree"]));
    assert_eq!(again["params"]["approvalsReviewer"], "auto_review");
    let note = again["params"]["input"][0]["text"].as_str().unwrap();
    assert!(note.contains("touch ../a") && !note.contains("../b") && note.contains("finish"));
    driver.frame(json!({"id":again["id"],"result":{"turn":{"id":"again"}}}))?;
    driver.turn.as_mut().unwrap().text = "finished".into();
    finish(&mut driver, "again", "completed")?;
    assert_eq!(done(&driver), [("finished", false, false)]);
    Ok(())
}

#[test]
fn stricter_modes_drop_queued_retries_and_unconfirmed_approvals() -> Result<()> {
    for mode in [Mode::Plan, Mode::Ask, Mode::Edits] {
        let mut driver = working()?;
        driver.frame(guardian("r1", "touch ../a"))?;
        let first = card(&mut driver);
        driver.frame(guardian("r2", "touch ../b"))?;
        let second = card(&mut driver);
        driver.frame(guardian("r3", "touch ../c"))?;
        let last = card(&mut driver);
        finish(&mut driver, "turn", "completed")?;
        driver.decide(&first, Decision::Allow)?;
        let call = sent(&mut driver);
        driver.frame(json!({"id":call["id"],"result":{}}))?;
        driver.decide(&second, Decision::Allow)?;
        let pending = sent(&mut driver);
        driver.set_mode(mode)?;
        driver.decide(&last, Decision::Deny { reason:String::new() })?;
        driver.frame(json!({"id":pending["id"],"result":{}}))?;
        assert!(driver.turn.is_none(), "{mode:?} retried a previous yes");
        assert_eq!(done(&driver), [("", false, false)]);
        assert_eq!(cancelled(&driver), [second.as_str()]);
        assert!(!driver.events.iter().any(|e| matches!(e, DriverEvent::Answered { id } if *id == second)));
    }
    Ok(())
}

#[test]
fn approval_in_flight_has_only_one_card() -> Result<()> {
    let mut driver = working()?;
    driver.frame(guardian("r1", "touch ../a"))?;
    let first = card(&mut driver);
    driver.decide(&first, Decision::Allow)?;
    let call = sent(&mut driver);
    driver.frame(guardian("r2", "touch ../a"))?;
    assert!(requests(&driver).is_empty());
    driver.frame(json!({"id":call["id"],"result":{}}))?;
    finish(&mut driver, "turn", "completed")?;
    assert_eq!(done(&driver), [("", false, false)]);
    Ok(())
}

#[test]
fn approved_child_step_can_be_retried_but_a_second_refusal_is_final() -> Result<()> {
    let mut driver = working()?;
    driver.children.insert("child".into(), "test".into());
    let mut frame = guardian("first", "touch ../a");
    frame["params"]["threadId"] = json!("child");
    frame["params"]["turnId"] = json!("c1");
    driver.frame(frame)?;
    let id = card(&mut driver);
    driver.frame(json!({"method":"turn/completed","params":{"threadId":"child","turn":{"id":"c1"}}}))?;
    driver.decide(&id, Decision::Allow)?;
    let call = sent(&mut driver);
    assert_eq!(call["params"]["threadId"], "child");
    driver.frame(json!({"id":call["id"],"result":{}}))?;
    finish(&mut driver, "turn", "completed")?;
    let again = sent(&mut driver);
    assert_eq!(again["params"]["threadId"], "role-thread");
    let note = again["params"]["input"][0]["text"].as_str().unwrap();
    assert!(note.contains("yourself") && note.contains("subagent") && note.contains("touch ../a"));
    driver.frame(json!({"id":again["id"],"result":{"turn":{"id":"again"}}}))?;
    for (thread, turn) in [("role-thread", "again"), ("child", "c2")] {
        let mut denied = guardian("repeat", "touch ../a");
        denied["params"]["threadId"] = json!(thread);
        denied["params"]["turnId"] = json!(turn);
        driver.frame(denied)?;
        assert!(matches!(driver.events.back(), Some(DriverEvent::Refused { .. })));
        assert!(requests(&driver).is_empty());
    }
    finish(&mut driver, "again", "completed")?;
    driver.events.clear();
    driver.frame(json!({"method":"turn/started","params":{"threadId":"role-thread","turn":{"id":"next"}}}))?;
    let mut next = guardian("fresh", "touch ../a");
    next["params"]["turnId"] = json!("next");
    driver.frame(next)?;
    assert_eq!(requests(&driver).len(), 1);
    Ok(())
}

#[test]
fn no_preserves_the_original_end_and_usage_while_waiting() -> Result<()> {
    let mut driver = working()?;
    driver.resume_usage = true;
    driver.frame(guardian("r", "touch ../a"))?;
    let id = card(&mut driver);
    driver.turn.as_mut().unwrap().text = "original".into();
    finish(&mut driver, "turn", "interrupted")?;
    assert!(done(&driver).is_empty());
    assert!(matches!(driver.events.front(), Some(DriverEvent::BackgroundChanged)));
    driver.frame(json!({"method":"thread/tokenUsage/updated","params":{"threadId":"role-thread","turnId":"turn",
        "tokenUsage":{"total":{"inputTokens":100},"last":{"inputTokens":11}}}}))?;
    assert!(matches!(driver.events.back(), Some(DriverEvent::Usage { new:11, .. })));
    assert_eq!(driver.decide(&id, Decision::Deny { reason:"Keep it local".into() })?, Decided::Answered);
    let steer = sent(&mut driver);
    assert_eq!(steer["method"], "turn/steer");
    assert_eq!(steer["params"]["expectedTurnId"], "turn");
    assert!(steer["params"]["input"][0]["text"].as_str().unwrap().contains("Keep it local"));
    driver.frame(json!({"id":steer["id"],"error":{"message":"turn over"}}))?;
    assert_eq!(done(&driver), [("original", true, false)]);
    Ok(())
}

#[test]
fn a_child_of_before_the_restart_is_counted_from_where_it_was() -> Result<()> {
    let mut driver = working()?;
    driver.resume_usage = true;
    driver.events.clear();
    let used = |driver: &mut CodexDriver, total: u64| driver.frame(json!({"method":"thread/tokenUsage/updated","params":{"threadId":"old-child","turnId":"c",
        "tokenUsage":{"total":{"inputTokens":total},"last":{"inputTokens":5}}}}));
    used(&mut driver, 5)?;
    driver.frame(json!({"method":"item/completed","params":{"threadId":"role-thread","turnId":"turn",
        "item":{"id":"s","type":"subAgentActivity","kind":"started","agentThreadId":"old-child","agentPath":"/a/look"}}}))?;
    used(&mut driver, 5)?;
    used(&mut driver, 8)?;
    let counted: Vec<u64> = driver.events.iter().filter_map(|event| if let DriverEvent::SubagentUsage { tokens, .. } = event { Some(tokens.new) } else { None }).collect();
    assert_eq!(counted, [3]);
    Ok(())
}

#[test]
fn interrupt_cancels_both_open_and_unconfirmed_reviews() -> Result<()> {
    for ended in [true, false] {
        let mut driver = working()?;
        driver.frame(guardian("r1", "touch ../a"))?;
        let first = card(&mut driver);
        driver.frame(guardian("r2", "touch ../b"))?;
        let second = card(&mut driver);
        driver.decide(&second, Decision::Allow)?;
        let approve = sent(&mut driver);
        if ended { finish(&mut driver, "turn", "completed")?; }
        driver.interrupt()?;
        assert_eq!(cancelled(&driver), [first, second]);
        if !ended {
            assert_eq!(sent(&mut driver)["method"], "turn/interrupt");
            finish(&mut driver, "turn", "interrupted")?;
        }
        driver.frame(json!({"id":approve["id"],"result":{}}))?;
        assert_eq!(done(&driver), [("", !ended, false)]);
        assert!(driver.turn.is_none());
    }
    Ok(())
}

#[test]
fn child_denial_survives_child_end_and_an_error_releases_the_parent() -> Result<()> {
    let mut driver = working()?;
    driver.frame(json!({"method":"item/started","params":{"threadId":"role-thread","item":{
        "id":"spawn","type":"subAgentActivity","kind":"started","agentThreadId":"child","agentPath":"/test"}}}))?;
    driver.events.clear();
    let mut frame = guardian("r", "touch ../a");
    frame["params"]["threadId"] = json!("child");
    frame["params"]["turnId"] = json!("child-turn");
    driver.frame(frame)?;
    assert!(matches!(driver.events.front(), Some(DriverEvent::Request { request, .. })
        if request.agent_note.as_deref().unwrap().contains("Subagent test")));
    let id = card(&mut driver);
    driver.frame(json!({"method":"turn/completed","params":{"threadId":"child","turn":{"id":"child-turn"}}}))?;
    driver.decide(&id, Decision::Allow)?;
    let approve = sent(&mut driver);
    assert_eq!(approve["params"]["threadId"], "child");
    assert_eq!(approve["params"]["event"]["turn_id"], "child-turn");
    finish(&mut driver, "turn", "completed")?;
    assert!(done(&driver).is_empty());
    driver.frame(json!({"id":approve["id"],"error":{"message":"approval expired"}}))?;
    assert!(driver.events.iter().any(|e| matches!(e, DriverEvent::ProtocolError(message) if message == "approval expired")));
    assert_eq!(cancelled(&driver), [id]);
    assert_eq!(done(&driver), [("", false, false)]);
    Ok(())
}

#[test]
fn review_failures_never_ask_and_do_not_break_the_turn() -> Result<()> {
    let mut driver = working()?;
    for status in ["approved", "aborted", "timedOut", "newStatus"] {
        let mut frame = guardian(status, "touch ../a");
        frame["params"]["review"]["status"] = json!(status);
        driver.frame(frame)?;
        if matches!(status, "timedOut" | "newStatus") {
            assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Refused { what, reason })
                if what == "touch ../a" && reason.contains("Outside project")));
        }
        assert!(driver.events.is_empty());
    }
    for (i, (key, value)) in [("/action/source", json!("newSource")), ("/turnId", Value::Null), ("/action/command", Value::Null),
        ("/reviewId", Value::Null), ("/action/type", json!("future")), ("/review/status", Value::Null)].into_iter().enumerate() {
        let mut frame = guardian(&i.to_string(), "touch ../a");
        *frame["params"].pointer_mut(key).unwrap() = value;
        driver.frame(frame)?;
    }
    let mut frame = guardian("extra", "touch ../a");
    frame["params"]["action"]["moreRights"] = json!(true);
    driver.frame(frame)?;
    assert!(driver.events.iter().all(|e| matches!(e, DriverEvent::Refused { .. })));
    finish(&mut driver, "turn", "completed")?;
    assert_eq!(done(&driver), [("", false, false)]);
    Ok(())
}

#[test]
fn other_known_actions_stay_unknown_and_keep_their_values() -> Result<()> {
    let mut driver = working()?;
    let mut frame = guardian("r", "");
    frame["params"]["action"] = json!({"type":"writeStdin","cwd":"/w/project","approvalId":"A","processId":"P","stdin":"unifiedExec"});
    driver.frame(frame)?;
    assert_eq!(requests(&driver), [(OwnedKind::Unknown, Path::new("/w/project"))]);
    let id = card(&mut driver);
    driver.decide(&id, Decision::Allow)?;
    let approval = sent(&mut driver);
    assert_eq!(approval["params"]["event"]["action"], json!({"type":"write_stdin","cwd":"/w/project","approval_id":"A","process_id":"P","stdin":"unifiedExec"}));
    Ok(())
}

#[test]
fn root_behind_shell_or_wrapper_is_never_a_card() -> Result<()> {
    for line in ["sudo -n id", "/usr/bin/pkexec x", "env A=1 doas x", "timeout -k 2 3 su -", "bash -lc 'run0 x'",
        "cd /w && sudo x", "cat x | /bin/su", "bash -lc 'echo ok | sudo tee /a'", "env timeout 3 bash -lc 'sudo x'"] {
        assert!(starts_root(line), "{line}");
    }
    for line in ["echo sudo", "git show sudo", "bash -lc 'printf sudo'", "cat x | grep su", "sudoers"] {
        assert!(!starts_root(line), "{line}");
    }
    let mut driver = working()?;
    let mut frame = guardian("r", "");
    frame["params"]["action"] = json!({"type":"execve","source":"shell","program":"/bin/sudo","argv":["sudo","id"],"cwd":"/w/project"});
    driver.frame(frame)?;
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Refused { .. })));
    assert!(requests(&driver).is_empty());
    Ok(())
}

#[test]
fn no_preserves_the_original_end_across_a_background_wakeup() -> Result<()> {
    let mut driver = working()?;
    driver.frame(guardian("r", "touch ../a"))?;
    let id = card(&mut driver);
    driver.turn.as_mut().unwrap().text = "original".into();
    finish(&mut driver, "turn", "completed")?;
    driver.frame(json!({"method":"turn/started","params":{"threadId":"role-thread","turn":{"id":"wake"}}}))?;
    finish(&mut driver, "wake", "completed")?;
    assert!(done(&driver).is_empty());
    driver.decide(&id, Decision::Deny { reason:String::new() })?;
    assert_eq!(done(&driver), [("original", false, false)]);
    Ok(())
}

#[test]
fn late_root_interrupt_reply_does_not_break_the_continuation() -> Result<()> {
    let mut driver = working()?;
    let mut start = guardian("r", "sudo id");
    start["method"] = json!("item/autoApprovalReview/started");
    driver.frame(start)?;
    let stop = sent(&mut driver);
    finish(&mut driver, "turn", "interrupted")?;
    let again = sent(&mut driver);
    driver.frame(json!({"id":stop["id"],"error":{"message":"turn already ended"}}))?;
    driver.frame(json!({"id":again["id"],"result":{"turn":{"id":"again"}}}))?;
    finish(&mut driver, "again", "completed")?;
    while let Some(event) = driver.poll()? {
        assert!(!matches!(event, DriverEvent::ProtocolError(_) | DriverEvent::Exited { .. }));
    }
    Ok(())
}

#[test]
fn a_missing_approval_reply_cannot_hold_the_end_forever() -> Result<()> {
    let mut driver = working()?;
    driver.frame(guardian("r", "touch ../a"))?;
    let id = card(&mut driver);
    driver.decide(&id, Decision::Allow)?;
    let call = sent(&mut driver);
    finish(&mut driver, "turn", "completed")?;
    driver.reviews.approving.values_mut().next().unwrap().2 = Instant::now();
    assert!(matches!(driver.poll()?, Some(DriverEvent::BackgroundChanged)));
    assert!(matches!(driver.poll()?, Some(DriverEvent::PermissionCancelled { .. })));
    assert!(matches!(driver.poll()?, Some(DriverEvent::ProtocolError(_))));
    assert!(matches!(driver.poll()?, Some(DriverEvent::TurnDone { cut:false, refused:false, .. })));
    driver.frame(json!({"id":call["id"],"result":{}}))?;
    assert!(driver.turn.is_none());
    Ok(())
}

#[test]
fn native_requests_still_ask_in_auto() -> Result<()> {
    let mut driver = working()?;
    driver.frame(command_request(1, "role-thread"))?;
    driver.frame(json!({"id":2,"method":"mcpServer/elicitation/request","params":{"threadId":"role-thread","mode":"form",
        "serverName":"notes","_meta":{"codex_approval_kind":"mcp_tool_call","tool_name":"write"}}}))?;
    driver.frame(json!({"id":3,"method":"item/permissions/requestApproval","params":{"threadId":"role-thread","permissions":{"network":{"enabled":true}}}}))?;
    for id in ["1", "2", "3"] {
        assert_eq!(driver.decide(&id.into(), Decision::Ask)?, Decided::Card);
        assert_eq!(driver.decide(&id.into(), Decision::Agent)?, Decided::Card);
    }
    Ok(())
}

#[test]
fn interrupt_during_a_background_wakeup_releases_the_held_end_once() -> Result<()> {
    let mut driver = working()?;
    driver.frame(guardian("r", "touch ../a"))?;
    let id = card(&mut driver);
    finish(&mut driver, "turn", "completed")?;
    driver.frame(json!({"method":"turn/started","params":{"threadId":"role-thread","turn":{"id":"wake"}}}))?;
    driver.interrupt()?;
    assert_eq!(cancelled(&driver), [id]);
    assert!(done(&driver).is_empty());
    assert_eq!(sent(&mut driver)["params"]["turnId"], "wake");
    finish(&mut driver, "wake", "interrupted")?;
    assert_eq!(done(&driver), [("", false, false)]);
    driver.send("next".into())
}

#[test]
fn failed_turns_drop_cards_and_unconfirmed_approvals_even_at_quota() -> Result<()> {
    for code in ["rateLimitExceeded", "other"] {
        let mut driver = working()?;
        driver.frame(guardian("r1", "touch ../a"))?;
        let first = card(&mut driver);
        driver.frame(guardian("r2", "touch ../b"))?;
        let second = card(&mut driver);
        driver.decide(&second, Decision::Allow)?;
        let call = sent(&mut driver);
        driver.frame(json!({"method":"turn/completed","params":{"threadId":"role-thread",
            "turn":{"id":"turn","status":"failed","error":{"codexErrorInfo":code}}}}))?;
        assert_eq!(cancelled(&driver), [first, second]);
        assert_eq!(done(&driver), [("", true, false)]);
        assert!(driver.events.iter().any(|e| if code == "other" { matches!(e, DriverEvent::ProtocolError(_)) }
            else { matches!(e, DriverEvent::RateLimited { .. }) }));
        driver.frame(json!({"id":call["id"],"result":{}}))?;
        assert!(driver.turn.is_none());
    }
    Ok(())
}

#[test]
fn wakeup_cannot_replace_an_empty_answer_or_fail_the_held_turn() -> Result<()> {
    for code in ["rateLimitExceeded", "other"] {
        let mut driver = working()?;
        driver.frame(guardian("r", "touch ../a"))?;
        let id = card(&mut driver);
        finish(&mut driver, "turn", "completed")?;
        driver.frame(json!({"method":"turn/started","params":{"threadId":"role-thread","turn":{"id":"wake"}}}))?;
        driver.frame(json!({"method":"item/agentMessage/delta","params":{"threadId":"role-thread","turnId":"wake","delta":"part"}}))?;
        let error = json!({"codexErrorInfo":code,"message":"wake failed"});
        driver.frame(json!({"method":"error","params":{"threadId":"role-thread","turnId":"wake","willRetry":false,"error":error}}))?;
        driver.frame(json!({"method":"turn/completed","params":{"threadId":"role-thread",
            "turn":{"id":"wake","status":"failed","error":error,"items":[{"id":"m","type":"agentMessage","text":"wake answer"}]}}}))?;
        assert!(!driver.events.iter().any(|e| matches!(e, DriverEvent::Message(_) | DriverEvent::TextDelta(_)
            | DriverEvent::RateLimited { .. } | DriverEvent::ProtocolError(_))));
        assert!(done(&driver).is_empty());
        driver.decide(&id, Decision::Deny { reason:String::new() })?;
        assert_eq!(done(&driver), [("", false, false)]);
    }
    Ok(())
}

#[test]
fn failed_wakeup_drops_only_its_own_reviews() -> Result<()> {
    let mut driver = working()?;
    driver.frame(guardian("r", "touch ../a"))?;
    let original = card(&mut driver);
    finish(&mut driver, "turn", "completed")?;
    driver.frame(json!({"method":"turn/started","params":{"threadId":"role-thread","turn":{"id":"wake"}}}))?;
    driver.events.clear();
    let mut denied = guardian("wake-review", "touch ../b");
    denied["params"]["turnId"] = json!("wake");
    driver.frame(denied)?;
    let wake = card(&mut driver);
    finish(&mut driver, "wake", "failed")?;
    assert_eq!(cancelled(&driver), [wake]);
    driver.decide(&original, Decision::Deny { reason:String::new() })?;
    assert_eq!(done(&driver), [("", false, false)]);
    Ok(())
}

#[test]
fn root_in_a_background_wakeup_can_continue_while_a_card_waits() -> Result<()> {
    let mut driver = working()?;
    driver.frame(guardian("r", "touch ../a"))?;
    let id = card(&mut driver);
    finish(&mut driver, "turn", "completed")?;
    driver.frame(json!({"method":"turn/started","params":{"threadId":"role-thread","turn":{"id":"wake"}}}))?;
    let mut start = guardian("root", "sudo id");
    start["method"] = json!("item/autoApprovalReview/started");
    start["params"]["turnId"] = json!("wake");
    driver.frame(start)?;
    assert_eq!(sent(&mut driver)["method"], "turn/interrupt");
    finish(&mut driver, "wake", "interrupted")?;
    let again = sent(&mut driver);
    assert_eq!(again["method"], "turn/start");
    driver.frame(json!({"id":again["id"],"result":{"turn":{"id":"again"}}}))?;
    finish(&mut driver, "again", "completed")?;
    assert!(done(&driver).is_empty());
    driver.decide(&id, Decision::Deny { reason:String::new() })?;
    assert_eq!(done(&driver), [("", false, false)]);
    Ok(())
}
