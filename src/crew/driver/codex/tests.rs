use super::*;
use crate::{crew::def::{Access, RoleDef, RunRule}, model::AgentKind};

/// The role's own folder differs from the `/project` the fixtures name. The child repeats what it is sent.
fn replay() -> Result<CodexDriver> { replay_role(Mode::Auto) }

fn replay_role(mode: Mode) -> Result<CodexDriver> {
    let rpc = Rpc::spawn(&mut Command::new("cat"), false)?;
    let def = RoleDef { subagents: true, ..role_def(Access::Write) };
    let role = RoleStart { role: "tester", def: &def, mode, cwd: Path::new("/role"), resume: None,
        prompt: "", driver_id: "driver", session: "session" };
    Ok(CodexDriver::new(rpc, "role-thread".into(), "/role".into(), &role))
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

fn command_request(id: u64, thread: &str) -> Value {
    json!({"id":id,"method":"item/commandExecution/requestApproval","params":{"threadId":thread,
        "command":"git status","cwd":"/project"}})
}

#[test]
fn unknown_request_method_becomes_a_request_of_kind_unknown() -> Result<()> {
    let mut driver = replay()?;
    driver.frame(json!({"id":8,"method":"item/newApproval","params":{"threadId":"role-thread","cwd":"/project/nested"}}))?;
    let Some(DriverEvent::Request { id, request }) = driver.poll()? else { panic!("missing approval") };
    assert_eq!(request.kind, OwnedKind::Unknown);
    assert_eq!(request.cwd, Path::new("/project/nested"));
    driver.decide(&id, Decision::Deny { reason: "unrecognized operation".into() })?;
    assert!(matches!(driver.poll()?, Some(DriverEvent::Refused { reason, .. }) if reason == "unrecognized operation"));
    Ok(())
}

#[test]
fn an_unknown_request_is_never_accepted() -> Result<()> {
    let mut driver = replay()?;
    driver.frame(json!({"id":8,"method":"item/newApproval","params":{"threadId":"role-thread"}}))?;
    driver.events.clear();
    driver.decide(&"8".into(), Decision::Allow)?;
    let reply = sent(&mut driver);
    assert_eq!((&reply["id"], &reply["error"]["code"]), (&json!(8), &json!(-32601)));
    assert!(reply.get("result").is_none());
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::ProtocolError(_))));
    Ok(())
}

#[test]
fn a_request_without_a_thread_is_unknown() -> Result<()> {
    let mut driver = replay()?;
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
    assert_eq!(cancelled(&driver), ["8", "9"]);
    for id in [8, 9] { assert_eq!(sent(&mut driver), json!({"id":id,"result":{"decision":"decline"}})); }
    assert_eq!(sent(&mut driver)["method"], "turn/interrupt");
    assert!(driver.decide(&"8".into(), Decision::Allow).is_err());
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
        // Leaving the sandbox is not the same command once more.
        (OwnedKind::Unknown, Path::new("/project")),
        (OwnedKind::Edit(vec!["/project/p.txt".into()]), Path::new("/role")),
        (OwnedKind::Command("/usr/bin/bash -lc 'cat a.txt'".into()), Path::new("/project")),
    ]);
    let mut saw_child = false;
    let mut notes = Vec::new();
    let mut total = Tokens::default();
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
                total.new += new;
                total.cached += cached;
                total.out += out;
            }
            _ => {}
        }
    }
    assert!(saw_child);
    assert!(notes.iter().all(|note| note.contains("requested_exact")), "{notes:?}");
    assert!(notes[1].contains("touch new.txt") && notes[1].contains("retry without sandbox"), "{notes:?}");
    assert_eq!(total, Tokens { new: 10312, cached: 90814, out: 310 });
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
        let role = RoleStart { role: "tester", def: &def, mode: Mode::Ask, cwd: Path::new("/project"), resume: None,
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
        let role = RoleStart { role: "tester", def: &def, mode: Mode::Ask, cwd: Path::new("/project"), resume,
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
        let mut driver = CodexDriver::launch(stub, &role, servers)?;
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
        // The thread to resume can be the user's, with a name of its own.
        assert_eq!(calls.iter().any(|call| call["method"] == "thread/name/set"), resume.is_none());
        let sent = &calls.last().unwrap()["params"]["input"][0]["text"];
        if resume.is_some() {
            assert_eq!(sent, "<frag-crew>\nCheck the changes\n</frag-crew>\n\nFirst turn");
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
    let mut driver = replay()?;
    driver.frame(command_request(1, "role-thread"))?;
    assert_eq!(driver.decide(&"1".into(), Decision::Agent)?, Decided::Answered);
    assert_eq!(sent(&mut driver), json!({"id":1,"result":{"decision":"accept"}}));

    // With a reason the command is to leave the sandbox. Then, and for all but a command, the user answers.
    let mut escalated = command_request(2, "role-thread");
    escalated["params"]["reason"] = json!("Retry the failed push with escalated permissions, as requested.");
    let unknown = json!({"id":3,"method":"item/permissions/requestApproval","params":{"threadId":"role-thread","permissions":{}}});
    for (id, frame) in [("2", escalated), ("3", unknown)] {
        driver.frame(frame)?;
        assert_eq!(driver.decide(&id.into(), Decision::Agent)?, Decided::Card);
        assert_eq!(driver.decide(&id.into(), Decision::Ask)?, Decided::Card);
        assert_eq!(driver.decide(&id.into(), Decision::Deny { reason: "no".into() })?, Decided::Answered);
        assert_eq!(sent(&mut driver)["id"].to_string(), id);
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
    assert_eq!(turn(&mut driver)?, json!({}));
    // The same limits in Codex, so frag's policy is all that changes.
    for mode in [Mode::Ask, Mode::Edits, Mode::Auto] { assert_eq!(driver.set_mode(mode)?, Applied::Now); }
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
    assert_eq!(driver.set_mode(Mode::Edits)?, Applied::NextTurn);
    assert_eq!(turn(&mut driver)?, limits(json!({"type":"workspaceWrite","networkAccess":false})));

    // A turn that never asks goes on so.
    let mut driver = replay_role(Mode::Bypass)?;
    turn(&mut driver)?;
    assert_eq!(driver.set_mode(Mode::Ask)?, Applied::NextTurn);
    assert_eq!(turn(&mut driver)?["approvalPolicy"], "untrusted");
    Ok(())
}

#[test]
fn bypass_approves_the_tools_codex_would_refuse() -> Result<()> {
    let effective = json!({"mcp_servers":{"frag":{},"notes":{},"foreign.server":{}}});
    let servers = RoleServers { program: "/stub/frag".into() };
    let approvals = |mode, lean| -> Result<Vec<String>> {
        let def = RoleDef { lean: Some(lean), ..role_def(Access::Write) };
        let role = RoleStart { role: "tester", def: &def, mode, cwd: Path::new("/project"), resume: None,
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
    let mut driver = replay()?;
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

#[test]
fn a_turn_takes_the_images_of_the_user() -> Result<()> {
    let home = tempfile::tempdir()?;
    let (image, text) = (home.path().join("shot.gif"), home.path().join("text.gif"));
    std::fs::write(&image, b"GIF89a\x01\0\x01\0")?;
    std::fs::write(&text, "no image")?;
    let mut driver = replay()?;
    assert!(driver.send(TurnInput { text: "What is this?".into(), images: vec![text] }).is_err());
    driver.send(TurnInput { text: "What is this?".into(), images: vec![image.clone()] })?;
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
fn a_new_file_comes_with_its_content() -> Result<()> {
    let mut driver = replay()?;
    let item = json!({"type":"fileChange","status":"completed","changes":[{"path":"/project/new","kind":{"type":"add"},"diff":"hi\n"},
        {"path":"/project/old","kind":{"type":"update","move_path":null},"diff":"@@ -1 +1 @@\n-a\n+b\n"}]});
    driver.completed_item(&item, "role-thread", "1", String::new());
    let changes: Vec<_> = driver.events.iter().filter_map(|event|
        if let DriverEvent::FileChange { path, content } = event { Some((path.as_str(), content.as_deref())) } else { None }).collect();
    assert_eq!(changes, [("/project/new", Some("hi\n")), ("/project/old", None)]);
    Ok(())
}
