use super::*;
use super::super::tests::facts;
use crate::{crew::def::{Access, RoleDef, RunRule}, model::AgentKind};

const ROOT: &str = "11111111-1111-4111-8111-111111111111";
const CHILD: &str = "22222222-2222-4222-8222-222222222222";

const STUB: &str = r#"
import json, os, sys

config = {"mode":"auto","model":"gemini-old","thought_level":"high"}

def send(obj):
    print(json.dumps({"jsonrpc":"2.0", **obj}), flush=True)

for line in sys.stdin:
    frame = json.loads(line)
    method, params = frame.get("method"), frame.get("params", {})
    if method == "initialize":
        result = dict(protocolVersion=1, agentCapabilities=dict(loadSession=True))
    elif method in ("session/new", "session/load"):
        server, = params["mcpServers"]
        env = {item["name"]: item["value"] for item in server.pop("env")}
        assert server == dict(name="frag-crew", command="/fixture/frag", args=["mcp", "--crew"])
        assert env["FRAG_CREW_DRIVER"] == "driver" and env["FRAG_ROLE"] == "checker"
        assert env["FRAG_CWD"] == "/fixture" and env["FRAG_AGENT"] == "agy"
        assert env["FRAG_SESSION_ID"] == env["FRAG_CREW"]
        assert params["cwd"] == "/fixture"
        if method == "session/load":
            assert params["sessionId"] == sys.argv[1]
            send(dict(method="session/update", params=dict(sessionId=sys.argv[1], update=dict(
                sessionUpdate="agent_message_chunk", content=dict(text="history")))))
        result = dict(sessionId=sys.argv[1], configOptions=[
            dict(id=key, currentValue=value) for key,value in config.items()])
    elif method == "session/set_config_option":
        assert params["configId"] in ("mode", "model", "thought_level")
        assert params["value"] in {"mode":("default","auto"),"model":("gemini-4-hydrogen",),
                                   "thought_level":("low",)}[params["configId"]]
        if params["configId"] == "mode" and len(sys.argv) > 2:
            with open(sys.argv[2], "a") as log:
                log.write(params["value"] + "\n")
            if params["value"] == "auto" and sys.argv[3] == "old" or os.path.exists(sys.argv[2] + ".stuck"):
                send(dict(id=frame["id"], error=dict(code=-32602, message="Invalid value for mode")))
                continue
        config[params["configId"]] = params["value"]
        result = dict(configOptions=[dict(id=key, currentValue=value) for key,value in config.items()])
    elif method == "session/prompt":
        send(dict(method="fixture/prompt", params=dict(text=params["prompt"][0]["text"], images=params["prompt"][1:])))
        if params["prompt"][0]["text"].endswith("run it bypassed"):
            # Two updates and the request in one chunk.
            with open(sys.argv[4]) as records:
                sys.stdout.write("".join(records.readlines()[:3]))
            sys.stdout.flush()
        continue
    elif method == "session/cancel" or method == "session/close":
        continue
    elif method is None:
        send(dict(method="fixture/reply", params=dict(reply=frame)))
        continue
    else:
        raise ValueError(method)
    send(dict(id=frame["id"], result=result))
"#;

fn role_def() -> RoleDef {
    RoleDef { agent: AgentKind::Agy, model: "gemini-4-hydrogen-low".into(), effort: String::new(),
        job: String::new(), access: Access::Read, run: RunRule::OnRequest, subagents: true, lean: Some(true) }
}

fn start_role<'a>(def: &'a RoleDef, resume: Option<&'static str>) -> RoleStart<'a> {
    RoleStart { solo: false, role: "checker", def, mode: Mode::Ask, cwd: Path::new("/fixture"),
        resume, prompt: "Role brief.", driver_id: "driver", session: "session" }
}

fn stub(resume: Option<&'static str>) -> Result<AgyDriver> {
    let mut command = Command::new("python3");
    command.args(["-u", "-c", STUB, ROOT]);
    let def = role_def();
    AgyDriver::launch(command, &start_role(&def, resume), RoleServers { program: "/fixture/frag".into() }, &Paths::with_home(Path::new("/fixture")))
}

fn knows(driver: &mut AgyDriver, names: &[&str]) {
    let list: Vec<_> = names.iter().map(|name| json!({"name":name,"description":""})).collect();
    driver.update(&json!({"sessionUpdate":"available_commands_update","availableCommands":list}));
}

fn frames(name: &str) -> Vec<Value> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/crew").join(name);
    std::fs::read_to_string(path).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

fn prompt(driver: &mut AgyDriver) -> Result<()> {
    driver.send("first turn".into())?;
    let text = echo(driver)["text"].as_str().unwrap().to_owned();
    assert!(text.contains("Role brief."));
    assert_eq!(crate::noise::user_text(&text), "first turn");
    Ok(())
}

/// What the stub got: the text of a prompt or the reply to a request.
fn echo(driver: &mut AgyDriver) -> Value {
    match driver.rpc.child.read_until(Instant::now() + CONTROL_TIMEOUT) {
        Some(Item::Json(frame)) => frame["params"].clone(),
        _ => panic!("the stub got nothing"),
    }
}

fn ask(driver: &mut AgyDriver, id: &str, tool: &str) -> Result<RequestId> {
    let mut frame = frames("task23-agy-permissions.jsonl")[1].clone();
    frame["id"] = json!(id);
    frame["params"]["toolCall"]["toolCallId"] = json!(tool);
    driver.frame(frame)?;
    match driver.events.back() {
        Some(DriverEvent::Request { id, .. }) => Ok(id.clone()),
        other => panic!("no request: {other:?}"),
    }
}

fn end_turn(driver: &mut AgyDriver) -> Result<bool> {
    driver.frame(json!({"id":driver.active,"result":{"stopReason":"end_turn"}}))?;
    match driver.events.pop_back() {
        Some(DriverEvent::TurnDone { refused, .. }) => Ok(refused),
        other => panic!("the turn did not end: {other:?}"),
    }
}

fn deny(reason: &str) -> Decision { Decision::Deny { reason: reason.into() } }

#[test]
fn more_for_a_turn_goes_on_with_it() -> Result<()> {
    let mut driver = stub(None)?;
    assert!(!driver.add(&"no turn".into())?);
    prompt(&mut driver)?;
    driver.events.clear();
    // Agy ends the first prompt as soon as it goes on with the second.
    let first = driver.active;
    assert!(driver.add(&"in green".into())?);
    assert_eq!(echo(&mut driver)["text"], "in green");
    assert!(driver.active != first && !driver.add(&"one at a time".into())?);
    driver.frame(json!({"id":first,"result":{"stopReason":"end_turn","usage":{"inputTokens":5,"outputTokens":2}}}))?;
    assert!(matches!(driver.events.pop_back(), Some(DriverEvent::Added(true))));
    assert!(!driver.events.iter().any(|event| matches!(event, DriverEvent::TurnDone { .. })) && !driver.events.is_empty());
    // It refuses one while the turn goes on as it was.
    let now = driver.active;
    driver.add(&"in red".into())?;
    driver.frame(json!({"id":driver.active,"error":{"code":-32603,"message":"answer it first"}}))?;
    assert!(matches!(driver.events.pop_back(), Some(DriverEvent::Added(false))));
    assert_eq!(driver.active, now);
    ask(&mut driver, "p", "t")?;
    assert!(!driver.add(&"a permission is open".into())?);
    driver.permissions.clear();
    end_turn(&mut driver)?;
    Ok(())
}

#[test]
fn unknown_request_method_becomes_a_request_of_kind_unknown() -> Result<()> {
    let mut driver = stub(None)?;
    prompt(&mut driver)?;
    driver.frame(json!({"jsonrpc":"2.0","method":"session/future_tool","id":43,"params":{"sessionId":ROOT}}))?;
    assert!(driver.events.iter().any(|e| matches!(e, DriverEvent::Request { request, .. }
        if request.kind == OwnedKind::Unknown && request.cwd == Path::new("/fixture")
        && request.agent_note.as_deref() == Some("session/future_tool"))));
    assert_eq!(driver.decide(&"43".into(), Decision::Allow)?, Decided::Refused);
    let reply = &echo(&mut driver)["reply"];
    assert_eq!((&reply["id"], &reply["error"]["code"]), (&json!(43), &json!(-32601)));
    assert!(reply.get("result").is_none(), "an unknown method is never accepted");
    Ok(())
}

#[test]
fn a_request_of_another_session_is_refused_and_reported() -> Result<()> {
    let mut driver = stub(None)?;
    prompt(&mut driver)?;
    let mut frame = frames("task23-agy-permissions.jsonl")[1].clone();
    frame["params"]["sessionId"] = json!(CHILD);
    driver.events.clear();
    driver.frame(frame.clone())?;
    let reply = &echo(&mut driver)["reply"];
    assert_eq!((&reply["id"], &reply["error"]["code"]), (&json!("42"), &json!(-32602)));
    assert!(matches!(driver.events.make_contiguous(), [DriverEvent::Refused { what, .. }] if what == "session/request_permission"));
    assert!(driver.permissions.is_empty());
    // Without any session it is a card, and never a command frag knows.
    frame["params"].as_object_mut().unwrap().remove("sessionId");
    frame["id"] = json!("43");
    driver.frame(frame)?;
    assert!(matches!(driver.events.back(), Some(DriverEvent::Request { request, .. }) if request.kind == OwnedKind::Unknown));
    Ok(())
}

#[test]
fn a_command_runs_where_its_request_says() -> Result<()> {
    let mut driver = stub(None)?;
    prompt(&mut driver)?;
    for (at, folder) in [("sub", "/fixture/sub"), ("/elsewhere", "/elsewhere")] {
        let mut frame = frames("task23-agy-permissions.jsonl")[1].clone();
        frame["id"] = json!(at);
        frame["params"]["toolCall"]["rawInput"]["Cwd"] = json!(at);
        driver.frame(frame)?;
        assert!(matches!(driver.events.back(), Some(DriverEvent::Request { request, .. }) if request.cwd == Path::new(folder)));
    }
    Ok(())
}

#[test]
fn stopping_a_task_cancels_the_turn() -> Result<()> {
    let mut driver = stub(None)?;
    prompt(&mut driver)?;
    let records = frames("task23-agy-background.jsonl");
    driver.frame(records[0].clone())?;
    assert!(driver.background()?.iter().any(|task| task.running && task.title == "sleep 613"));
    assert!(driver.active.is_some());
    driver.stop_background("call_1", CONTROL_TIMEOUT)?;
    assert!(driver.cancelling);
    for frame in &records[1..] { driver.frame(frame.clone())?; }
    driver.frame(json!({"id":driver.active,"result":{"stopReason":"cancelled"}}))?;
    assert!(driver.events.iter().any(|e| matches!(e, DriverEvent::TaskFinished { line, ok: None, exit: None, tail, .. }
        if line == "sleep 613" && tail.contains("canceled"))));
    assert!(matches!(driver.events.back(), Some(DriverEvent::TurnDone { cut: true, .. })));
    assert_eq!(driver.events.iter().filter(|e| matches!(e, DriverEvent::ToolEnd { .. })).count(), 1);
    driver.events.clear();
    assert!(driver.background()?.is_empty());
    Ok(())
}

#[test]
fn request_fixtures_keep_commands_folders_files_and_mcp_names() -> Result<()> {
    let mut driver = stub(None)?;
    prompt(&mut driver)?;
    for frame in frames("task23-agy-permissions.jsonl") { driver.frame(frame)?; }
    let requests: Vec<_> = driver.events.iter().filter_map(|event| match event {
        DriverEvent::Request { request, .. } => Some((&request.kind, request.cwd.as_path())),
        _ => None,
    }).collect();
    assert_eq!(requests, [
        (&OwnedKind::Edit(vec!["/fixture/edit2.txt".into()]), Path::new("/fixture")),
        (&OwnedKind::Command("touch ../outside/o2".into()), Path::new("/fixture")),
        (&OwnedKind::Tool { server: "frag-crew".into(), name: "crewstub_write".into() }, Path::new("/fixture")),
        (&OwnedKind::Read("/etc/fixture-file".into()), Path::new("/fixture")),
    ]);
    assert!(driver.events.iter().any(|e| matches!(e, DriverEvent::CommandEnd { line, exit: 0, .. } if line == "git tag t7")));
    Ok(())
}

/// The runner knows a call of the crew's tools by this name.
#[test]
fn a_tool_of_the_crew_is_named_with_its_server() -> Result<()> {
    let mut driver = stub(None)?;
    prompt(&mut driver)?;
    driver.events.clear();
    let call = &frames("task23-agy-permissions.jsonl")[2]["params"]["toolCall"];
    driver.frame(json!({"method":"session/update","params":{"sessionId":ROOT,"update":call}}))?;
    assert!(matches!(&driver.events[0], DriverEvent::ToolStart { name, .. } if name == "mcp__frag-crew__crewstub_write"));
    Ok(())
}

#[test]
fn refusal_ends_turn_and_keeps_reason_for_the_next_prompt() -> Result<()> {
    let mut driver = stub(None)?;
    prompt(&mut driver)?;
    let records = frames("task23-agy-refusal.jsonl");
    driver.frame(records[0].clone())?;
    let request_id = driver.events.iter().find_map(|e| match e {
        DriverEvent::Request { id, .. } => Some(id.clone()), _ => None,
    }).unwrap();
    driver.decide(&request_id, Decision::Deny { reason: "outside edits are forbidden.".into() })?;
    let mut end = records[1].clone();
    end["id"] = json!(driver.active);
    driver.frame(end)?;
    assert!(driver.events.iter().any(|e| matches!(e, DriverEvent::TurnDone { refused: true, .. })));
    assert_eq!(echo(&mut driver)["reply"]["result"]["outcome"], json!({"outcome":"selected","optionId":"deny"}));
    // A command of Agy starts with its slash, so the reason waits for the next message.
    knows(&mut driver, &["checks"]);
    driver.run_command("checks", "all")?;
    assert_eq!(echo(&mut driver)["text"], "/checks all");
    assert!(!end_turn(&mut driver)?);
    driver.send("second turn".into())?;
    assert_eq!(echo(&mut driver)["text"], "<frag-note>\nPrevious permission refused: outside edits are forbidden.\n</frag-note>\n\nsecond turn");
    Ok(())
}

#[test]
fn only_the_user_answers_what_frag_cannot_judge() -> Result<()> {
    let mut driver = stub(None)?;
    prompt(&mut driver)?;
    let id = ask(&mut driver, "41", "command-1")?;
    for decision in [Decision::Agent, Decision::Ask] { assert_eq!(driver.decide(&id, decision)?, Decided::Card); }
    assert_eq!(driver.decide(&id, Decision::Allow)?, Decided::Answered);
    assert_eq!(echo(&mut driver)["reply"]["result"]["outcome"]["outcome"], "selected");
    Ok(())
}

#[test]
fn mode_change_applies_to_the_running_role() -> Result<()> {
    // Agy asks before every action in each mode. The mode is frag's alone.
    let mut driver = stub(None)?;
    for mode in Mode::ALL { assert_eq!(driver.set_mode(mode)?, Applied::Now); }
    Ok(())
}

#[test]
fn a_refused_subagent_does_not_refuse_the_turn() -> Result<()> {
    let mut driver = stub(None)?;
    prompt(&mut driver)?;
    let id = ask(&mut driver, "51", &format!("{CHILD}:call_1"))?;
    driver.decide(&id, deny("not outside"))?;
    assert!(matches!(driver.events.back(), Some(DriverEvent::Refused { reason, .. }) if reason == "not outside"));
    echo(&mut driver);
    assert!(!end_turn(&mut driver)?);
    driver.send("next".into())?;
    assert_eq!(echo(&mut driver)["text"], "next");
    Ok(())
}

#[test]
fn an_interrupt_answers_the_open_request_and_forgets_the_refusal() -> Result<()> {
    let mut driver = stub(None)?;
    prompt(&mut driver)?;
    let id = ask(&mut driver, "51", "call_1")?;
    driver.decide(&id, deny("old reason"))?;
    echo(&mut driver);
    let open = ask(&mut driver, "52", "call_2")?;
    driver.interrupt()?;
    assert_eq!(echo(&mut driver)["reply"], json!({"jsonrpc":"2.0","id":"52","result":{"outcome":{"outcome":"cancelled"}}}));
    assert!(matches!(driver.events.back(), Some(DriverEvent::PermissionCancelled { id }) if *id == open));
    assert!(!end_turn(&mut driver)?);
    driver.send("next".into())?;
    assert_eq!(echo(&mut driver)["text"], "next");
    Ok(())
}

#[test]
fn a_request_outside_the_open_turn_is_refused_at_once() -> Result<()> {
    let mut driver = stub(None)?;
    let refused = |driver: &mut AgyDriver, id: &str| -> Result<()> {
        let mut frame = frames("task23-agy-permissions.jsonl")[1].clone();
        frame["id"] = json!(id);
        driver.frame(frame)?;
        assert!(driver.permissions.is_empty() && !driver.events.iter().any(|event| matches!(event, DriverEvent::Request { .. })), "{id}");
        assert_eq!(echo(driver)["reply"], json!({"jsonrpc":"2.0","id":id,"result":{"outcome":{"outcome":"cancelled"}}}));
        Ok(())
    };
    refused(&mut driver, "60")?;
    prompt(&mut driver)?;
    driver.interrupt()?;
    // It was on its way when the user stopped the turn.
    refused(&mut driver, "61")?;
    driver.frame(json!({"id":driver.active,"result":{"stopReason":"cancelled"}}))?;
    assert!(matches!(driver.events.back(), Some(DriverEvent::TurnDone { cut: true, .. })));
    refused(&mut driver, "62")?;
    driver.send("next".into())?;
    echo(&mut driver);
    ask(&mut driver, "63", "call_2")?;
    end_turn(&mut driver)?;
    Ok(())
}

#[test]
fn a_long_answer_keeps_its_end() -> Result<()> {
    let answer = |parts: &[&str]| -> Result<String> {
        let mut driver = stub(None)?;
        prompt(&mut driver)?;
        for part in parts {
            driver.frame(json!({"method":"session/update","params":{"sessionId":ROOT,
                "update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":part}}}}))?;
        }
        driver.frame(json!({"id":driver.active,"result":{"stopReason":"end_turn"}}))?;
        match driver.events.pop_back() {
            Some(DriverEvent::TurnDone { text, .. }) => Ok(text),
            other => panic!("the turn did not end: {other:?}"),
        }
    };
    assert_eq!(answer(&["All ", "done."])?, "All done.");
    let text = answer(&["The start. ", &"č".repeat(50_000), " Blocked: no network."])?;
    assert!(text.ends_with("č Blocked: no network.") && !text.contains("The start."));
    let (note, kept) = text.split_once('\n').unwrap();
    let cut = "The start. ".len() + 100_000 + " Blocked: no network.".len() - kept.len();
    assert!(note.contains(&format!("{cut} bytes")) && kept.len() <= MAX_TEXT, "{note}");
    Ok(())
}

#[test]
fn the_role_text_and_a_refusal_go_out_together() -> Result<()> {
    let mut driver = stub(None)?;
    knows(&mut driver, &["checks"]);
    driver.run_command("checks", "")?;
    assert_eq!(echo(&mut driver)["text"], "/checks");
    let id = ask(&mut driver, "51", "call_1")?;
    driver.decide(&id, deny("not outside"))?;
    echo(&mut driver);
    assert!(end_turn(&mut driver)?);
    driver.send("go on".into())?;
    assert_eq!(echo(&mut driver)["text"], "<frag-note>\nRole brief.\n\nPrevious permission refused: not outside\n</frag-note>\n\ngo on");
    Ok(())
}

/// Agy lists its own commands and the skills of some folders. frag adds the other skills, and no skill is a command.
#[test]
fn commands_and_skills_are_told_apart() -> Result<()> {
    let home = tempfile::tempdir()?;
    let cwd = home.path().join("app");
    let write = |file: PathBuf, name: &str| {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, format!("---\nname: {name}\ndescription: About {name}\n---\n")).unwrap();
    };
    write(cwd.join(".agents/skills/notes/SKILL.md"), "notes");
    write(home.path().join(".agents/skills/draw/SKILL.md"), "draw");
    write(home.path().join(".agents/skills/plan/SKILL.md"), "plan");
    let mut driver = stub(None)?;
    (driver.paths, driver.cwd) = (Paths::with_home(home.path()), cwd);
    let names = |driver: &mut AgyDriver| driver.commands().unwrap().into_iter().map(|known| format!("{}{}", if known.skill { "@" } else { "/" }, known.name)).collect::<Vec<_>>();
    assert!(names(&mut driver).is_empty(), "the window reads the folders until Agy has told its commands");
    driver.update(&json!({"sessionUpdate":"available_commands_update","availableCommands":[
        {"name":"/plan","description":"Agy's own"}, {"name":"draw","description":"About draw"}, {"name":"goal","description":"Until it is done"},
        {"name":"schedule","description":"Later"}, {"name":"/","description":"none"}]}));
    // Of two with one name each stays what it is. A goal and a timer do not work in a crew.
    assert_eq!(names(&mut driver), ["/plan", "@draw", "@notes", "@plan"]);
    assert_eq!(driver.commands()?[0].about, "Agy's own");

    for (name, why) in [("notes", "is a skill: name it with @notes"), ("draw", "is a skill"), ("goal", "unknown command '/goal'"), ("other", "unknown command"), ("/plan", "unknown command")] {
        assert!(driver.run_command(name, "all of it").unwrap_err().to_string().contains(why), "{name}");
    }
    driver.run_command("plan", "it")?;
    assert_eq!(echo(&mut driver)["text"], "/plan it");
    end_turn(&mut driver)?;
    Ok(())
}

#[test]
fn a_command_that_waits_stays_one_task_and_one_that_was_left_is_not_running() -> Result<()> {
    let mut driver = stub(None)?;
    prompt(&mut driver)?;
    let mut update = frames("task23-agy-background.jsonl")[0].clone();
    for (status, running) in [("pending", 0), ("in_progress", 1), ("pending", 1), ("in_progress", 1)] {
        update["params"]["update"]["status"] = json!(status);
        driver.frame(update.clone())?;
        assert_eq!(driver.background()?.len(), running, "{status}");
    }
    end_turn(&mut driver)?;
    assert!(driver.background()?.is_empty());
    assert!(!driver.events.iter().any(|event| matches!(event, DriverEvent::TaskFinished { .. })), "nobody said how it ended");

    // A no to it: it did not run, so nothing failed.
    let mut driver = stub(None)?;
    prompt(&mut driver)?;
    for (status, running) in [("in_progress", 1), ("pending", 1), ("failed", 0)] {
        update["params"]["update"]["status"] = json!(status);
        driver.frame(update.clone())?;
        assert_eq!(driver.background()?.len(), running, "{status}");
    }
    assert!(!driver.events.iter().any(|event| matches!(event, DriverEvent::TaskFinished { .. })));
    Ok(())
}

#[test]
fn agy_refuses_to_start_a_role_without_subagents() {
    let def = RoleDef { subagents: false, ..role_def() };
    let started = AgyDriver::launch(Command::new("/fixture/must-not-run"), &start_role(&def, None),
        RoleServers { program: "/fixture/frag".into() }, &Paths::with_home(Path::new("/fixture")));
    assert!(started.is_err_and(|error| error.to_string().contains("cannot switch its subagents off")));
}

#[test]
fn subagent_requests_and_tokens_belong_to_the_role() -> Result<()> {
    let mut driver = stub(None)?;
    prompt(&mut driver)?;
    for frame in frames("task23-agy-subagent.jsonl") { driver.frame(frame)?; }
    // The capture was cancelled while waiting on a background process and only has turnUsage.
    // Reuse the latest sample at completion. Test it is reported once, never once per update.
    driver.frame(json!({"id":driver.active,"result":{"stopReason":"cancelled"}}))?;
    assert_eq!(driver.native_id(), Some(ROOT));
    assert!(driver.events.iter().any(|e| matches!(e, DriverEvent::SubagentStarted { native_id, name }
        if native_id == CHILD && name == "Command Runner")));
    assert!(driver.events.iter().any(|e| matches!(e, DriverEvent::Request { request, .. }
        if request.kind == OwnedKind::Command("git tag sub2".into())
        && request.agent_note.as_deref().is_some_and(|note| note.contains("Command Runner")))));
    // Agy never says that it ended, so the end of the turn stands for it.
    let events: Vec<_> = driver.events.iter().collect();
    assert!(matches!(&events[events.len() - 2..], [DriverEvent::SubagentEnded { native_id, ok: None, tokens: None }, DriverEvent::TurnDone { .. }] if native_id == CHILD));
    assert!(events.iter().any(|e| matches!(e, DriverEvent::ToolStart { agent: Some(agent), .. } if agent == CHILD)));
    assert!(events.iter().any(|e| matches!(e, DriverEvent::ToolStart { agent: None, .. })));
    let usage: Vec<_> = driver.events.iter().filter(|e| matches!(e, DriverEvent::Usage { .. })).collect();
    assert!(matches!(&usage[..], [DriverEvent::Usage { new: 29390, cached: 58480, out: 990 }]));

    // One that goes on in the next turn works again, under the name it had.
    let known = driver.events.len();
    driver.preamble.clear();
    driver.send("go on".into())?;
    let mut goes_on = frames("task23-agy-subagent.jsonl")[0].clone();
    goes_on["params"]["update"]["toolCallId"] = json!(format!("{CHILD}:call_99"));
    // How its last tool ended is no work.
    let mut again = goes_on.clone();
    again["params"]["update"]["status"] = json!("completed");
    driver.frame(again)?;
    assert!(!driver.events.iter().skip(known).any(|e| matches!(e, DriverEvent::SubagentStarted { .. })));
    goes_on["params"]["update"]["status"] = json!("in_progress");
    driver.frame(goes_on)?;
    assert!(driver.events.iter().skip(known).any(|e| matches!(e, DriverEvent::SubagentStarted { native_id, name } if native_id == CHILD && name == "Command Runner")));
    driver.frame(json!({"id":driver.active,"result":{"stopReason":"cancelled"}}))?;

    // Two subagents one after the other: each has its own name.
    driver.preamble.clear();
    driver.send("again".into())?;
    for (number, name) in [("3", "Searcher"), ("4", "Checker")] {
        let mut started = frames("task23-agy-subagent.jsonl")[0].clone();
        started["params"]["update"]["toolCallId"] = json!(format!("call_{number}"));
        started["params"]["update"]["rawInput"]["Role"] = json!(name);
        driver.frame(started)?;
        let child = CHILD.replace('2', number);
        ask(&mut driver, &format!("6{number}"), &format!("{child}:call_1"))?;
        assert!(matches!(driver.events.back(), Some(DriverEvent::Request { request, .. })
            if request.agent_note.as_deref().is_some_and(|note| note.contains(name))), "{name}");
    }
    Ok(())
}

#[test]
fn agy_starts_ordinary_roles_and_resumes_without_replaying_messages() -> Result<()> {
    let mut command = Command::new("/fixture/agy");
    crate::adapters::agy::role_command(&mut command);
    assert_eq!(command.get_args().collect::<Vec<_>>(), ["acp", "--disable-telemetry"]);
    let mut driver = stub(Some(ROOT))?;
    assert!(matches!(driver.poll()?, Some(DriverEvent::Ready { native_id }) if native_id == ROOT));
    assert!(driver.poll()?.is_none());
    Ok(())
}

#[test]
fn malformed_permission_and_repeated_reply_raise_events() -> Result<()> {
    let mut driver = stub(None)?;
    prompt(&mut driver)?;
    driver.frame(json!({"id":"missing-options","method":"session/request_permission","params":{"sessionId":ROOT}}))?;
    let request_id = driver.events.iter().find_map(|e| match e {
        DriverEvent::Request { id, request, .. } if request.kind == OwnedKind::Unknown => Some(id.clone()),
        _ => None,
    }).unwrap();
    assert_eq!(driver.decide(&request_id, Decision::Allow)?, Decided::Refused);
    assert!(!driver.permissions.contains_key(&request_id));
    assert!(driver.events.iter().any(|e| matches!(e, DriverEvent::ProtocolError(message)
        if message.contains("one-time approval"))));

    let completion = json!({"id":driver.active,"result":{"stopReason":"end_turn"}});
    driver.frame(completion.clone())?;
    driver.frame(completion)?;
    assert_eq!(driver.events.iter().filter(|e| matches!(e, DriverEvent::TurnDone { .. })).count(), 1);
    assert!(driver.events.iter().any(|e| matches!(e, DriverEvent::ProtocolError(message)
        if message.contains("repeated ACP reply"))));
    Ok(())
}

#[test]
fn a_turn_takes_the_images_of_the_user() -> Result<()> {
    let home = tempfile::tempdir()?;
    let image = home.path().join("shot.gif");
    std::fs::write(&image, b"GIF89a\x01\0\x01\0")?;
    let mut driver = stub(None)?;
    let turn = || TurnInput { images: vec![image.clone()], .."What is this?".into() };
    driver.images = false;
    assert!(driver.send(turn()).is_err_and(|error| error.to_string().contains("images")));
    driver.images = true;
    driver.send(turn())?;
    assert_eq!(echo(&mut driver)["images"], json!([{"type":"image","mimeType":"image/gif","data":"R0lGODlhAQABAA=="}]));
    Ok(())
}

#[test]
fn a_used_up_quota_is_no_failure_of_the_turn() -> Result<()> {
    let mut driver = stub(None)?;
    prompt(&mut driver)?;
    driver.events.clear();
    let id = driver.active.unwrap();
    let before = chrono::Utc::now().timestamp();
    driver.frame(json!({"id":id,"error":{"code":429,"message":"Individual quota reached. Resets in 4h33m."}}))?;
    let Some(DriverEvent::RateLimited { resets_at: Some(at) }) = driver.events.pop_front() else { panic!("no limit") };
    assert!((before + 16_380..before + 16_400).contains(&at));
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::TurnDone { .. })));
    Ok(())
}

#[test]
fn an_error_reply_without_a_message_still_cuts_the_turn() -> Result<()> {
    for err in [json!({"code":-32000}), json!({"code":-32000,"message":""})] {
        let mut driver = stub(None)?;
        prompt(&mut driver)?;
        driver.events.clear();
        let id = driver.active.unwrap();
        driver.frame(json!({"id":id,"error":err}))?;
        assert!(matches!(driver.events.pop_front(), Some(DriverEvent::ProtocolError(msg)) if !msg.is_empty()), "{err}");
        assert!(matches!(driver.events.pop_front(), Some(DriverEvent::TurnDone { cut: true, .. })), "{err}");
    }
    Ok(())
}

#[test]
fn a_subagent_cannot_call_the_crews_tools() -> Result<()> {
    let mut driver = stub(None)?;
    prompt(&mut driver)?;
    driver.events.clear();
    let mcp = |id: &str, tool_id: &str, server: &str, tool: &str| {
        let mut frame = frames("task23-agy-permissions.jsonl")[2].clone();
        frame["id"] = json!(id);
        frame["params"]["toolCall"]["toolCallId"] = json!(tool_id);
        frame["params"]["toolCall"]["args"]["ServerName"] = json!(server);
        frame["params"]["toolCall"]["args"]["ToolName"] = json!(tool);
        frame["params"]["toolCall"]["rawInput"]["ServerName"] = json!(server);
        frame["params"]["toolCall"]["rawInput"]["ToolName"] = json!(tool);
        frame
    };
    driver.frame(mcp("71", &format!("{CHILD}:call_1"), "frag-crew", "crew_report"))?;
    assert!(driver.permissions.is_empty());
    assert!(!driver.events.iter().any(|e| matches!(e, DriverEvent::Request { .. })));
    assert_eq!(echo(&mut driver)["reply"]["result"]["outcome"], json!({"outcome":"selected","optionId":"deny"}));
    assert!(matches!(driver.events.back(), Some(DriverEvent::Refused { reason, .. })
        if reason == "a subagent may not call this tool, only the agent that started it"));

    // Subagent reading tool of ordinary frag server stays allowed through normal request flow.
    driver.events.clear();
    driver.frame(mcp("72", &format!("{CHILD}:call_2"), "frag", "history_search"))?;
    assert!(matches!(driver.events.back(), Some(DriverEvent::Request { request, .. })
        if request.kind == OwnedKind::Tool { server: "frag".into(), name: "history_search".into() }));

    // Parent role calling frag-crew stays allowed through normal request flow.
    driver.events.clear();
    driver.frame(mcp("73", "call_3", "frag-crew", "crew_report"))?;
    assert!(matches!(driver.events.back(), Some(DriverEvent::Request { request, .. })
        if request.kind == OwnedKind::Tool { server: "frag-crew".into(), name: "crew_report".into() }));
    assert!(!end_turn(&mut driver)?);
    Ok(())
}

#[test]
fn a_plan_and_the_context_come_as_updates() -> Result<()> {
    let mut driver = stub(None)?;
    let update = |session: &str, update: Value| json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":session,"update":update}});
    // It says zero before the first turn, which is no measure.
    driver.frame(update(ROOT, json!({"sessionUpdate":"usage_update","used":0,"size":1_000_000})))?;
    prompt(&mut driver)?;
    let entries = json!([{"content":"server","status":"completed","priority":"high"},{"content":"page","status":"in_progress"},{"content":"phone","status":"pending"}]);
    driver.frame(update(ROOT, json!({"sessionUpdate":"plan","entries":entries})))?;
    driver.frame(update(ROOT, json!({"sessionUpdate":"usage_update","used":23_000,"size":1_000_000})))?;
    driver.frame(update(ROOT, json!({"sessionUpdate":"compaction_update","compactionId":"c","status":"in_progress"})))?;
    driver.frame(update(ROOT, json!({"sessionUpdate":"compaction_update","compactionId":"c","status":"completed"})))?;
    assert_eq!(facts(&mut driver.events), ["server:Done page:Doing phone:Todo", "23000 of Some(1000000)", "Some(23000) to None"]);
    Ok(())
}

/// Seen with Agy 1.6.4: `/compact` ends its turn without a text and without an update of its own.
#[test]
fn agy_makes_room_when_asked() -> Result<()> {
    let mut driver = stub(None)?;
    let usage = |used: u64| json!({"sessionUpdate":"usage_update","used":used,"size":1_000_000});
    driver.update(&usage(83_589));
    knows(&mut driver, &["compact"]);
    driver.make_room()?;
    assert_eq!(echo(&mut driver)["text"], "/compact");
    // What it read and wrote for the summary is no measure of what is left.
    driver.update(&usage(85_916));
    end_turn(&mut driver)?;
    assert_eq!(facts(&mut driver.events), ["83589 of Some(1000000)", "85916 of Some(1000000)", "Some(83589) to None"]);
    // The next turn is none of that kind, and one that was stopped made no room.
    prompt(&mut driver)?;
    end_turn(&mut driver)?;
    driver.make_room()?;
    driver.interrupt()?;
    end_turn(&mut driver)?;
    assert!(facts(&mut driver.events).is_empty());
    knows(&mut driver, &["plan"]);
    // One that cannot do it says so, and its process stays.
    driver.make_room()?;
    assert!(driver.active.is_none() && driver.events.iter().any(|event| matches!(event, DriverEvent::TurnDone { text, .. } if text.contains("only by itself"))));
    Ok(())
}

struct Modes { driver: AgyDriver, log: std::path::PathBuf, _dir: tempfile::TempDir }

impl Modes {
    /// What frag set as Agy's mode since the last look.
    fn sent(&self) -> Vec<String> {
        let sent = std::fs::read_to_string(&self.log).unwrap_or_default().lines().map(str::to_owned).collect();
        let _ = std::fs::remove_file(&self.log);
        sent
    }
}

/// A role in the crew's mode `mode`. `old`: an Agy without the mode `auto`.
fn in_mode(mode: Mode, access: Access, session: &str, old: bool) -> Result<Modes> {
    let dir = tempfile::tempdir()?;
    let log = dir.path().join("modes");
    let mut command = Command::new("python3");
    command.args(["-u", "-c", STUB, ROOT]).arg(&log).arg(if old { "old" } else { "" })
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/crew/agy-auto-bypass.jsonl"));
    let mut def = role_def();
    def.access = access;
    let role = RoleStart { mode, session, ..start_role(&def, None) };
    let driver = AgyDriver::launch(command, &role, RoleServers { program: "/fixture/frag".into() }, &Paths::with_home(Path::new("/fixture")))?;
    Ok(Modes { driver, log, _dir: dir })
}

#[test]
fn only_a_role_that_changes_something_in_an_auto_crew_runs_in_agys_auto() -> Result<()> {
    for mode in Mode::ALL {
        for access in Access::ALL {
            let role = in_mode(mode, access, "session", false)?;
            let auto = mode == Mode::Auto && access != Access::Read;
            let expected: &[&str] = if auto { &["default", "auto"] } else { &["default"] };
            assert_eq!(role.sent(), expected, "{mode:?} {access:?}");
            assert_eq!(role.driver.in_auto, auto);
        }
    }
    Ok(())
}

#[test]
fn a_new_mode_between_turns_is_set_at_once() -> Result<()> {
    let mut role = in_mode(Mode::Ask, Access::Write, "session", false)?;
    role.sent();
    assert_eq!(role.driver.set_mode(Mode::Auto)?, Applied::Now);
    assert_eq!(role.sent(), ["auto"]);
    assert_eq!(role.driver.set_mode(Mode::Auto)?, Applied::Now);
    assert!(role.sent().is_empty());
    assert_eq!(role.driver.set_mode(Mode::Edits)?, Applied::Now);
    assert_eq!(role.sent(), ["default"]);
    Ok(())
}

#[test]
fn in_a_turn_more_freedom_waits_for_the_next_one_and_less_does_not() -> Result<()> {
    let mut role = in_mode(Mode::Ask, Access::Write, "session", false)?;
    prompt(&mut role.driver)?;
    role.sent();
    assert_eq!(role.driver.set_mode(Mode::Auto)?, Applied::NextTurn);
    assert!(role.sent().is_empty());
    end_turn(&mut role.driver)?;
    role.driver.send("go on".into())?;
    assert_eq!(role.sent(), ["auto"]);
    assert_eq!(role.driver.set_mode(Mode::Ask)?, Applied::NextTurn);
    assert_eq!(role.sent(), ["default"]);
    assert!(!role.driver.in_auto);
    Ok(())
}

#[test]
fn a_turn_that_does_not_leave_auto_has_to_end() -> Result<()> {
    let mut role = in_mode(Mode::Auto, Access::Write, "session", false)?;
    std::fs::write(role.log.with_file_name("modes.stuck"), "")?;
    prompt(&mut role.driver)?;
    assert_eq!(role.driver.set_mode(Mode::Plan)?, Applied::Cut);
    // Without a turn nothing runs that would have to end: the next one gets a new process.
    end_turn(&mut role.driver)?;
    assert!(role.driver.set_mode(Mode::Plan).is_err());
    Ok(())
}

#[test]
fn an_agy_without_auto_stays_in_default_and_says_so_once() -> Result<()> {
    let told = |driver: &AgyDriver| driver.events.iter().filter(|event| matches!(event,
        DriverEvent::Notice(text) if text.contains("mode auto"))).count();
    for (start, expected) in [(0, 1), (1, 0)] {
        let mut role = in_mode(Mode::Auto, Access::Write, "session-of-an-old-agy", true)?;
        assert_eq!(role.sent(), ["default", "auto", "default"], "start {start}");
        assert!(!role.driver.in_auto);
        // The turn that runs is not the place for it.
        prompt(&mut role.driver)?;
        assert_eq!(told(&role.driver), 0);
        assert!(role.sent().is_empty(), "it is not tried again");
        role.driver.frame(json!({"id":role.driver.active,"result":{"stopReason":"end_turn"}}))?;
        assert_eq!(told(&role.driver), expected, "start {start}");
        if expected == 1 {
            let events = role.driver.events.make_contiguous();
            assert!(matches!(events, [.., DriverEvent::TurnDone { .. }, DriverEvent::Notice(_)]));
        }
    }
    Ok(())
}

/// Runs the prompt after which the stub sends a command that leaves the sandbox, and returns its request.
fn bypass(driver: &mut AgyDriver) -> Result<(RequestId, OwnedRequest, bool)> {
    driver.send("run it bypassed".into())?;
    loop {
        match driver.poll()? {
            Some(DriverEvent::Request { id, request, escalated }) => return Ok((id, request, escalated)),
            Some(_) => {}
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

#[test]
fn in_auto_a_command_outside_the_sandbox_is_an_escalated_command() -> Result<()> {
    let mut role = in_mode(Mode::Auto, Access::Write, "session", false)?;
    let (id, request, escalated) = bypass(&mut role.driver)?;
    assert_eq!(request.kind, OwnedKind::Command("rm ../outside/keep.txt".into()));
    assert!(escalated);
    assert!(request.agent_note.unwrap().contains("outside its sandbox"));
    // Agy asks a person: frag's "let the agent decide" leaves the card open.
    assert_eq!(role.driver.decide(&id, Decision::Agent)?, Decided::Card);
    assert_eq!(role.driver.decide(&id, Decision::Allow)?, Decided::Answered);
    role.driver.events.clear();
    for frame in &frames("agy-auto-bypass.jsonl")[3..5] { role.driver.frame(frame.clone())?; }
    assert!(role.driver.events.iter().any(|event| matches!(event,
        DriverEvent::TaskFinished { line, ok: Some(true), exit: Some(0), .. } if line == "rm ../outside/keep.txt")));
    Ok(())
}

#[test]
fn a_refused_command_has_not_run() -> Result<()> {
    let mut role = in_mode(Mode::Auto, Access::Write, "session", false)?;
    let (id, ..) = bypass(&mut role.driver)?;
    role.driver.decide(&id, deny("no"))?;
    role.driver.events.clear();
    let records = frames("agy-auto-bypass.jsonl");
    // Agy says `in_progress` once more before it says that it failed.
    role.driver.frame(records[3].clone())?;
    assert!(role.driver.background()?.is_empty());
    role.driver.frame(records[5].clone())?;
    assert!(end_turn(&mut role.driver)?);
    assert!(!role.driver.events.iter().any(|event| matches!(event, DriverEvent::TaskFinished { .. } | DriverEvent::CommandEnd { .. })));
    Ok(())
}

#[test]
fn in_the_other_modes_a_command_outside_the_sandbox_stays_a_card() -> Result<()> {
    for (mode, access) in [(Mode::Ask, Access::Write), (Mode::Edits, Access::Write), (Mode::Plan, Access::Write),
        (Mode::Bypass, Access::Write), (Mode::Auto, Access::Read)]
    {
        let mut role = in_mode(mode, access, "session", false)?;
        let (_, request, escalated) = bypass(&mut role.driver)?;
        assert_eq!((request.kind, escalated), (OwnedKind::Unknown, false), "{mode:?} {access:?}");
        assert!(request.agent_note.unwrap().contains("rm ../outside/keep.txt"));
    }
    Ok(())
}
