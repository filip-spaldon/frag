use super::*;
use crate::{crew::def::{RoleDef, RunRule}, model::AgentKind};

const ROOT: &str = "11111111-1111-4111-8111-111111111111";
const CHILD: &str = "22222222-2222-4222-8222-222222222222";

/// Answers what sets it up and shows frag's other messages as `fixture/got`. With `old` it does not know its own check.
const STUB: &str = r#"
import json, sys

config = {"mode": sys.argv[2], "allow_all": sys.argv[3]}

def send(obj):
    print(json.dumps({"jsonrpc":"2.0", **obj}), flush=True)

for line in sys.stdin:
    frame = json.loads(line)
    method, params = frame.get("method"), frame.get("params", {})
    options = lambda: [dict(id=key, currentValue=value) for key, value in config.items()]
    if method == "initialize":
        own = params["clientCapabilities"]["_meta"]["github.com/copilot"]
        assert own["interactive"] and "assistant.idle" in own["events"]
        result = dict(protocolVersion=1, agentCapabilities=dict(loadSession=True, promptCapabilities=dict(image=True)), _meta=dict(steering=dict(supported=True)))
    elif method in ("session/new", "session/load"):
        server, = params["mcpServers"]
        env = {item["name"]: item["value"] for item in server.pop("env")}
        assert server == dict(name="frag-crew", command="/fixture/frag", args=["mcp", "--crew"]) and env["FRAG_AGENT"] == "copilot"
        if method == "session/load":
            for update in (dict(sessionUpdate="agent_message_chunk", content=dict(text="history")), dict(sessionUpdate="tool_call", toolCallId="old", title="old", kind="read")):
                send(dict(method="session/update", params=dict(sessionId=sys.argv[1], update=update)))
            send(dict(method="github.com/copilot/sessionEvent", params=dict(sessionId=sys.argv[1], type="assistant.turn_start", data={})))
        result = dict(sessionId=sys.argv[1], configOptions=options())
    elif method == "session/set_config_option":
        send(dict(method="fixture/set", params={params["configId"]: params["value"]}))
        if params["value"] == "auto" and "old" in sys.argv:
            send(dict(id=frame["id"], error=dict(code=-32602, message="not for this account")))
            continue
        config[params["configId"]] = params["value"]
        result = dict(configOptions=options())
    else:
        send(dict(method="fixture/got", params=dict(frame=frame)))
        continue
    send(dict(id=frame["id"], result=result))
"#;

fn role_def(access: Access) -> RoleDef {
    RoleDef { agent: AgentKind::Copilot, model: "auto".into(), effort: String::new(), job: String::new(), access, run: RunRule::OnRequest, subagents: true, lean: Some(true) }
}

/// `left`: the mode and the permissions the session was left with.
fn stub_as(who: &'static str, mode: Mode, access: Access, resume: Option<&'static str>, left: [&str; 2], old: bool) -> Result<CopilotDriver> {
    let mut command = Command::new("python3");
    command.args(["-u", "-c", STUB, ROOT]).args(left).args(old.then_some("old"));
    let def = role_def(access);
    let start = RoleStart { solo: false, role: who, def: &def, mode, cwd: Path::new("/fixture"), resume, prompt: "Role brief.", driver_id: "driver", session: "session" };
    CopilotDriver::launch(command, &start, RoleServers { program: "/fixture/frag".into() }, &Paths::with_home(Path::new("/fixture")))
}

fn stub() -> Result<CopilotDriver> {
    let mut driver = stub_as("checker", Mode::Ask, Access::Write, None, [AGENT_MODE, "off"], false)?;
    driver.events.clear();
    Ok(driver)
}

/// The next message that the stub got.
fn got(driver: &mut CopilotDriver) -> Value {
    loop {
        match driver.rpc.child.read_until(Instant::now() + CONTROL_TIMEOUT) {
            Some(Item::Json(frame)) if frame["method"] == "fixture/got" => return frame["params"]["frame"].clone(),
            Some(Item::Json(frame)) if frame["method"] == "fixture/set" => {}
            _ => panic!("the stub got nothing"),
        }
    }
}

fn event(driver: &mut CopilotDriver, kind: &str, agent: Option<&str>, data: Value) {
    let mut params = json!({"sessionId":ROOT,"type":kind,"data":data});
    if let Some(agent) = agent { params["agentId"] = json!(agent); }
    driver.frame(json!({"method":EVENT,"params":params})).unwrap();
}

fn update(driver: &mut CopilotDriver, update: Value) { driver.frame(json!({"method":"session/update","params":{"sessionId":ROOT,"update":update}})).unwrap(); }

fn says(driver: &mut CopilotDriver, message: &str, text: &str) {
    update(driver, json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text},"messageId":message}));
}

/// Sends a text and lets Copilot begin. The id of the prompt.
fn turn(driver: &mut CopilotDriver, text: &str) -> Value {
    driver.send(text.into()).unwrap();
    let frame = got(driver);
    assert_eq!(frame["method"], "session/prompt");
    event(driver, "assistant.turn_start", None, json!({}));
    frame["id"].clone()
}

fn command(driver: &mut CopilotDriver, id: &str, line: &str, output: Value) {
    update(driver, json!({"sessionUpdate":"tool_call","toolCallId":id,"title":line,"kind":"execute","status":"pending","rawInput":{"command":line,"mode":"async"}}));
    update(driver, json!({"sessionUpdate":"tool_call_update","toolCallId":id,"status":"completed","rawOutput":output}));
}

/// What happened since the last look, each as one short line.
fn told(driver: &mut CopilotDriver) -> Vec<String> {
    std::mem::take(&mut driver.events).into_iter().filter_map(|event| Some(match event {
        DriverEvent::TurnStarted => "begins".into(),
        DriverEvent::WokenByTask => "woken".into(),
        DriverEvent::TurnDone { text, refused, cut } => format!("done '{text}'{}{}", if refused { " refused" } else { "" }, if cut { " cut" } else { "" }),
        DriverEvent::Added(has) => format!("added {has}"),
        DriverEvent::TaskFinished { id, ok, exit, .. } => format!("task {id} {ok:?} {exit:?}"),
        DriverEvent::CommandEnd { line, exit, tail } => format!("ran {line} {exit} '{tail}'"),
        DriverEvent::Refused { what, reason } => format!("refused {what}: {reason}"),
        DriverEvent::ProtocolError(error) => format!("error {error}"),
        DriverEvent::RateLimited { .. } => "limited".into(),
        DriverEvent::Notice(text) => format!("notice {text}"),
        DriverEvent::Usage { new, cached, out } => format!("usage {new} {cached} {out}"),
        DriverEvent::SubagentStarted { name, .. } => format!("child {name}"),
        DriverEvent::SubagentUsage { tokens, .. } => format!("child usage {}", tokens.new),
        DriverEvent::SubagentEnded { ok, .. } => format!("child ended {ok:?}"),
        DriverEvent::ToolStart { name, summary, agent, .. } => format!("tool {name} {summary}{}", if agent.is_some() { " of a child" } else { "" }),
        DriverEvent::FileChange { path } => format!("wrote {path}"),
        DriverEvent::Context { used, .. } => format!("context {used}"),
        DriverEvent::Compacted { before, after } => format!("room {before:?} {after:?}"),
        DriverEvent::PermissionCancelled { .. } => "withdrawn".into(),
        DriverEvent::BackgroundChanged | DriverEvent::TextDelta(_) | DriverEvent::ToolEnd { .. } => return None,
        other => format!("{other:?}"),
    })).collect()
}

fn ask(driver: &mut CopilotDriver, id: u64, call: Value) -> OwnedRequest {
    driver.frame(json!({"id":id,"method":"session/request_permission","params":{"sessionId":ROOT,"toolCall":call,"options":[
        {"optionId":"yes","kind":"allow_once"},{"optionId":"always","kind":"allow_always"},{"optionId":"no","kind":"reject_once"}]}})).unwrap();
    match driver.events.pop_back() { Some(DriverEvent::Request { request, escalated: false, .. }) => request, other => panic!("no request: {other:?}") }
}

#[test]
fn a_turn_ends_when_copilot_rests_and_not_when_its_commands_end() -> Result<()> {
    let mut driver = stub()?;
    let first = turn(&mut driver, "start the server");
    says(&mut driver, "m1", "Starting it.");
    command(&mut driver, "c1", "serve", json!({"content":"<command started in background with shellId: 2>","structuredContent":{"shellId":"2"}}));
    says(&mut driver, "m2", "It "); says(&mut driver, "m2", "runs.");
    event(&mut driver, "assistant.idle", None, json!({}));
    assert_eq!(told(&mut driver), ["begins", "Message(\"Starting it.\")", "tool Bash serve", "done 'It runs.'"]);
    assert_eq!(driver.background()?, [BackgroundTask { id: "c1".into(), title: "serve".into(), running: true, ok: None }]);
    assert!(driver.stop_background("c1", CONTROL_TIMEOUT).is_err() && driver.stop_background("c0", CONTROL_TIMEOUT).is_ok());

    // The reply to the first prompt comes only now. It says nothing about the next one.
    let second = turn(&mut driver, "and now the tests");
    driver.frame(json!({"id":first,"result":{"stopReason":"cancelled"}}))?;
    says(&mut driver, "m3", "They pass.");
    event(&mut driver, "assistant.idle", None, json!({}));
    driver.frame(json!({"id":second,"result":{"stopReason":"end_turn"}}))?;
    assert_eq!(told(&mut driver), ["begins", "done 'They pass.'"]);

    // The command ends, which wakes Copilot.
    let ends = json!([{"type":"shell_exit","shellId":"2","exitCode":3}]);
    update(&mut driver, json!({"sessionUpdate":"tool_call","toolCallId":"r","title":"Reading shell output","kind":"read","rawInput":{"shellId":"2"}}));
    update(&mut driver, json!({"sessionUpdate":"tool_call_update","toolCallId":"r","status":"completed","rawOutput":{"content":"boom\n<shellId: 2 completed with exit code 3>","contents":ends}}));
    event(&mut driver, "assistant.turn_start", None, json!({}));
    says(&mut driver, "m4", "It died.");
    event(&mut driver, "assistant.idle", None, json!({}));
    assert_eq!(told(&mut driver), ["task c1 Some(false) Some(3)", "begins", "woken", "done 'It died.'"]);
    assert!(driver.background()?.is_empty());
    Ok(())
}

#[test]
fn a_command_tells_its_exit_code_and_one_that_was_stopped_is_gone() -> Result<()> {
    let mut driver = stub()?;
    turn(&mut driver, "test it");
    command(&mut driver, "c1", "make test", json!({"content":"ok\n<shellId: 0 completed with exit code 0>","contents":[{"type":"shell_exit","shellId":"0","exitCode":0}],"structuredContent":{"shellId":"0"}}));
    command(&mut driver, "c2", "serve", json!({"content":"<command started in background with shellId: 1>","structuredContent":{"shellId":"1"}}));
    assert_eq!(driver.background()?.len(), 1);
    update(&mut driver, json!({"sessionUpdate":"tool_call","toolCallId":"s","title":"Stopping shell session","kind":"execute","rawInput":{"shellId":"1"}}));
    update(&mut driver, json!({"sessionUpdate":"tool_call_update","toolCallId":"s","status":"completed","rawOutput":{"content":"<command with id: 1 stopped>"}}));
    assert_eq!(told(&mut driver), ["begins", "tool Bash make test", "ran make test 0 'ok'", "tool Bash serve", "tool Stopping shell session Stopping shell session", "task c2 None None"]);
    assert!(driver.background()?.is_empty());
    // One that shall outlive Copilot is a task like any other, and tells its end as well.
    command(&mut driver, "c3", "serve", json!({"content":"<command started in detached background with shellId: 2>","structuredContent":{"shellId":"2"}}));
    assert_eq!(driver.background()?.len(), 1);
    says(&mut driver, "m", "I look.");
    let ends = json!([{"type":"shell_exit","shellId":"2","exitCode":0}]);
    update(&mut driver, json!({"sessionUpdate":"tool_call","toolCallId":"r","title":"Reading shell output","kind":"read","rawInput":{"shellId":"2"}}));
    update(&mut driver, json!({"sessionUpdate":"tool_call_update","toolCallId":"r","status":"completed","rawOutput":{"content":"Output:\nover\n<detached command with shellId: 2 completed with exit code 0>","contents":ends}}));
    assert!(matches!(driver.events.iter().find(|event| matches!(event, DriverEvent::TaskFinished { .. })), Some(DriverEvent::TaskFinished { tail, .. }) if tail == "over"));
    assert_eq!(told(&mut driver), ["tool Bash serve", "Message(\"I look.\")", "tool Read Reading shell output", "task c3 Some(true) Some(0)"]);
    Ok(())
}

#[test]
fn a_slash_command_ends_with_its_reply_and_an_old_end_ends_nothing() -> Result<()> {
    let mut driver = stub()?;
    let list: Vec<_> = ["compact", "research", "allow-all", "plan"].iter().map(|name| json!({"name":name,"description":""})).collect();
    update(&mut driver, json!({"sessionUpdate":"available_commands_update","availableCommands":list}));
    assert_eq!(driver.commands()?.iter().map(|command| &*command.name).collect::<Vec<_>>(), ["research"]);
    assert!(driver.run_command("allow-all", "").is_err());
    update(&mut driver, json!({"sessionUpdate":"usage_update","used":17_000,"size":900_000}));
    driver.make_room()?;
    let frame = got(&mut driver);
    assert_eq!(frame["params"]["prompt"][0]["text"], "/compact");
    assert!(!driver.add(&"more".into())?);
    // The end of the turn before.
    event(&mut driver, "assistant.idle", None, json!({"aborted":true}));
    update(&mut driver, json!({"sessionUpdate":"usage_update","used":2_000,"size":900_000}));
    says(&mut driver, "", "Compacted.");
    driver.frame(json!({"id":frame["id"],"result":{"stopReason":"end_turn"}}))?;
    assert_eq!(told(&mut driver), ["context 17000", "begins", "context 2000", "room Some(17000) Some(2000)", "done 'Compacted.'"]);
    // As it tells it now, with its own numbers, and once.
    driver.make_room()?;
    let frame = got(&mut driver);
    event(&mut driver, "session.compaction_start", None, json!({"trigger":"manual","currentTokens":2_100}));
    event(&mut driver, "session.compaction_complete", None, json!({"success":true,"preCompactionTokens":2_100,"postCompactionTokens":1_900}));
    update(&mut driver, json!({"sessionUpdate":"usage_update","used":1_900,"size":900_000}));
    says(&mut driver, "", "Compacted.");
    driver.frame(json!({"id":frame["id"],"result":{"stopReason":"end_turn"}}))?;
    assert_eq!(told(&mut driver), ["begins", "room Some(2100) Some(1900)", "context 1900", "done 'Compacted.'"]);
    // It could not.
    driver.make_room()?;
    let frame = got(&mut driver);
    event(&mut driver, "session.compaction_complete", None, json!({"success":false,"error":"too short"}));
    driver.frame(json!({"id":frame["id"],"result":{"stopReason":"end_turn"}}))?;
    assert_eq!(told(&mut driver), ["begins", "done 'too short'"]);
    Ok(())
}

#[test]
fn more_for_a_turn_is_never_lost() -> Result<()> {
    let mut driver = stub()?;
    assert!(!driver.add(&"no turn".into())?);
    turn(&mut driver, "work");
    // It reads it while it works.
    assert!(driver.add(&"in green".into())? && !driver.add(&"one at a time".into())?);
    let frame = got(&mut driver);
    assert_eq!((&frame["method"], &frame["params"]["prompt"][0]["text"]), (&json!("_session/steering"), &json!("in green")));
    driver.frame(json!({"id":frame["id"],"result":{"outcome":"injected"}}))?;
    says(&mut driver, "m1", "Green.");
    // It had just finished, and begins once more.
    assert!(driver.add(&"and blue".into())?);
    let frame = got(&mut driver);
    event(&mut driver, "assistant.idle", None, json!({}));
    driver.frame(json!({"id":frame["id"],"result":{"outcome":"injected"}}))?;
    assert_eq!(told(&mut driver), ["begins", "added true", "added true"]);
    event(&mut driver, "assistant.turn_start", None, json!({}));
    says(&mut driver, "m2", "Blue.");
    // It has finished and takes nothing.
    assert!(driver.add(&"and red".into())?);
    let frame = got(&mut driver);
    event(&mut driver, "assistant.idle", None, json!({}));
    driver.frame(json!({"id":frame["id"],"result":{"outcome":"promptRequired"}}))?;
    assert_eq!(told(&mut driver), ["added false", "done 'Green.\n\nBlue.'"]);
    // Nothing follows what it took: the turn ends all the same.
    turn(&mut driver, "work");
    assert!(driver.add(&"more".into())?);
    let frame = got(&mut driver);
    event(&mut driver, "assistant.idle", None, json!({}));
    driver.frame(json!({"id":frame["id"],"result":{"outcome":"injected"}}))?;
    driver.goes_on = Some(Instant::now());
    while !matches!(driver.poll()?, Some(DriverEvent::TurnDone { .. })) {}
    // Its reply says that it is done before it says what came of the text.
    let prompt = turn(&mut driver, "work");
    says(&mut driver, "m3", "One.");
    assert!(driver.add(&"two".into())?);
    let frame = got(&mut driver);
    driver.frame(json!({"id":prompt,"result":{"stopReason":"end_turn"}}))?;
    driver.frame(json!({"id":frame["id"],"result":{"outcome":"injected"}}))?;
    assert_eq!(told(&mut driver), ["begins", "added true"]);
    event(&mut driver, "assistant.turn_start", None, json!({}));
    says(&mut driver, "m4", "Two.");
    event(&mut driver, "assistant.idle", None, json!({}));
    assert_eq!(told(&mut driver), ["done 'One.\n\nTwo.'"]);
    // The reply to the prompt waits for a command that still runs, and comes when Copilot works on what was added.
    let prompt = turn(&mut driver, "work");
    assert!(driver.add(&"more".into())?);
    let frame = got(&mut driver);
    event(&mut driver, "assistant.idle", None, json!({}));
    driver.frame(json!({"id":frame["id"],"result":{"outcome":"injected"}}))?;
    event(&mut driver, "assistant.turn_start", None, json!({}));
    driver.frame(json!({"id":prompt,"result":{"stopReason":"end_turn"}}))?;
    says(&mut driver, "m5", "More.");
    event(&mut driver, "assistant.idle", None, json!({}));
    assert_eq!(told(&mut driver), ["begins", "added true", "done 'More.'"]);
    Ok(())
}

#[test]
fn a_turn_ends_also_before_its_first_step_and_answers_its_questions() -> Result<()> {
    let mut driver = stub()?;
    driver.send("work".into())?;
    got(&mut driver);
    event(&mut driver, "session.error", None, json!({"errorType":"query","message":"no such model"}));
    event(&mut driver, "assistant.idle", None, json!({}));
    assert_eq!(told(&mut driver), ["begins", "error no such model", "done 'no such model' cut"]);
    driver.send("work".into())?;
    got(&mut driver);
    driver.interrupt()?;
    got(&mut driver);
    event(&mut driver, "assistant.idle", None, json!({"aborted":true}));
    assert_eq!(told(&mut driver), ["begins", "done '' cut"]);
    // A subagent in the background still waits for an answer.
    turn(&mut driver, "work");
    ask(&mut driver, 7, json!({"toolCallId":"c","title":"ls","kind":"execute","rawInput":{"command":"ls"}}));
    event(&mut driver, "assistant.idle", None, json!({}));
    let answer = got(&mut driver);
    assert_eq!((&answer["id"], &answer["result"]["outcome"]["outcome"]), (&json!(7), &json!("cancelled")));
    assert_eq!(told(&mut driver), ["begins", "withdrawn", "done ''"]);
    Ok(())
}

#[test]
fn a_refusal_ends_the_turn_and_its_reason_goes_with_the_next_message() -> Result<()> {
    let mut driver = stub()?;
    turn(&mut driver, "work");
    says(&mut driver, "m1", "I will write it.");
    let request = ask(&mut driver, 0, json!({"toolCallId":"e","title":"Update file","kind":"edit","rawInput":{"fileName":"/fixture/a.txt",
        "diff":"\ndiff --git a/fixture/a.txt b/fixture/b.txt\nrename from fixture/a.txt\nrename to fixture/b.txt\n--- a/fixture/a.txt\n+++ b/fixture/b.txt\n@@ -1 +1 @@\n--- a/etc/passwd\n+y\n"}}));
    assert_eq!(request.kind, OwnedKind::Edit(vec!["/fixture/a.txt".into(), "/fixture/b.txt".into()]));
    assert!(!driver.add(&"not now".into())?);
    assert_eq!(driver.decide(&"0".into(), Decision::Ask)?, Decided::Card);
    assert_eq!(driver.decide(&"0".into(), Decision::Deny { reason: "this role only reads".into() })?, Decided::Answered);
    assert_eq!(got(&mut driver)["result"]["outcome"]["optionId"], "no");
    says(&mut driver, "", CANCELLED);
    event(&mut driver, "assistant.idle", None, json!({}));
    assert_eq!(told(&mut driver), ["begins", "refused Update file: this role only reads", "done 'I will write it.' refused"]);
    driver.send("go on".into())?;
    let text = got(&mut driver)["params"]["prompt"][0]["text"].as_str().unwrap().to_owned();
    assert!(text.contains("this role only reads") && !text.contains("Role brief."));
    assert_eq!(crate::noise::user_text(&text), "go on");
    Ok(())
}

#[test]
fn an_interrupt_withdraws_what_was_asked() -> Result<()> {
    let mut driver = stub()?;
    let prompt = turn(&mut driver, "work");
    ask(&mut driver, 0, json!({"toolCallId":"c","title":"ls","kind":"execute","rawInput":{"command":"ls"}}));
    driver.interrupt()?;
    assert_eq!(got(&mut driver)["result"]["outcome"]["outcome"], "cancelled");
    assert_eq!(got(&mut driver)["method"], "session/cancel");
    driver.frame(json!({"id":prompt,"result":{"stopReason":"cancelled"}}))?;
    says(&mut driver, "", CANCELLED);
    assert_eq!(told(&mut driver), ["begins", "withdrawn", "done '' cut"]);
    // What comes late does not end the next one.
    driver.send("again".into())?;
    event(&mut driver, "assistant.idle", None, json!({"aborted":true}));
    assert!(driver.active);
    Ok(())
}

#[test]
fn a_request_says_what_it_is_about() -> Result<()> {
    let mut driver = stub()?;
    turn(&mut driver, "work");
    let kinds = [
        (json!({"title":"touch x","kind":"execute","rawInput":{"command":"touch x","commands":["touch"]}}), OwnedKind::Command("touch x".into())),
        (json!({"title":"Access paths outside trusted directories","kind":"read","rawInput":{"path":"/etc/hostname"},"locations":[{"path":"/etc/hostname"}]}), OwnedKind::Read("/etc/hostname".into())),
        (json!({"title":"Fetch","kind":"fetch","rawInput":{"url":"https://example.com"}}), OwnedKind::Network("https://example.com".into())),
        (json!({"title":"Look","kind":"other","rawInput":{"description":"Look","agent_type":"explore","prompt":"look"}}), OwnedKind::Unknown),
        (json!({"title":"job_report","kind":"other","rawInput":{"status":"done"}}), OwnedKind::Unknown),
        (json!({"title":"Update file","kind":"edit","rawInput":{}}), OwnedKind::Unknown),
    ];
    for (at, (mut call, kind)) in kinds.into_iter().enumerate() {
        call["toolCallId"] = json!(format!("t{at}"));
        assert_eq!(ask(&mut driver, at as u64, call).kind, kind);
    }
    // The server stands only in the call that came before.
    for (at, (title, server, name)) in [("frag-crew-job_report", "frag-crew", "job_report"), ("my-mcp-do-it", "my-mcp", "do-it")].into_iter().enumerate() {
        update(&mut driver, json!({"sessionUpdate":"tool_call","toolCallId":format!("m{at}"),"title":title,"kind":"other","rawInput":{}}));
        let request = ask(&mut driver, 20 + at as u64, json!({"toolCallId":format!("m{at}"),"title":name,"kind":"other","rawInput":{}}));
        assert_eq!(request.kind, OwnedKind::Tool { server: server.into(), name: name.into() });
    }
    // A subagent needs no yes. A tool of another server that takes the same is none, whatever it is called with.
    let input = |about: &str| json!({"description":about,"agent_type":"explore","prompt":"look"});
    let mine = || OwnedKind::Tool { server: "my-mcp".into(), name: "run".into() };
    for (at, (title, asked, about, kind)) in [("Look", "Look", "Look", Some(OwnedKind::Delegate)), ("my-mcp-run", "run", "look", Some(mine())), ("my-mcp-run", "run", "run", Some(mine())), ("my-mcp-run", "run", "my-mcp-run", None)].into_iter().enumerate() {
        update(&mut driver, json!({"sessionUpdate":"tool_call","toolCallId":format!("s{at}"),"title":title,"kind":"other","rawInput":input(about)}));
        let request = ask(&mut driver, 30 + at as u64, json!({"toolCallId":format!("s{at}"),"title":asked,"kind":"other","rawInput":input(about)}));
        if let Some(kind) = kind { assert_eq!(request.kind, kind, "{title} {about}"); } else { assert_ne!(request.kind, OwnedKind::Delegate); }
    }
    Ok(())
}

#[test]
fn a_rule_that_refuses_does_not_end_the_turn() -> Result<()> {
    let mut driver = stub()?;
    turn(&mut driver, "work");
    let denied = json!({"message":"Permission to run this tool was denied due to the following rules: `x`","code":"denied"});
    for (id, line) in [("a", "sudo -n true"), ("b", "git push")] {
        update(&mut driver, json!({"sessionUpdate":"tool_call","toolCallId":id,"title":line,"kind":"execute","rawInput":{"command":line}}));
        update(&mut driver, json!({"sessionUpdate":"tool_call_update","toolCallId":id,"status":"failed","rawOutput":denied}));
    }
    update(&mut driver, json!({"sessionUpdate":"tool_call","toolCallId":"p","title":"apply_patch","kind":"edit","rawInput":"*** Begin Patch\n*** Update File: six.txt\n@@\n-x\n+y\n*** End Patch\n"}));
    update(&mut driver, json!({"sessionUpdate":"tool_call_update","toolCallId":"p","status":"completed","content":[{"type":"diff","path":"/fixture/six.txt","oldText":"x","newText":"y"}],"rawOutput":{"content":"Updated"}}));
    says(&mut driver, "m", "Done.");
    event(&mut driver, "assistant.idle", None, json!({}));
    let told = told(&mut driver);
    assert_eq!(told[2], format!("refused sudo -n true: {}", crate::crew::policy::NO_ROOT));
    assert!(told[4].starts_with("refused git push: Permission to run"), "{told:?}");
    assert_eq!(told[5..], ["tool Edit six.txt", "wrote /fixture/six.txt", "done 'Done.'"]);
    Ok(())
}

#[test]
fn a_role_that_only_reads_hears_so() -> Result<()> {
    let mut driver = stub_as("reader", Mode::Ask, Access::Read, None, [AGENT_MODE, "off"], false)?;
    driver.events.clear();
    turn(&mut driver, "work");
    let denied = json!({"message":"Permission to run this tool was denied due to the following rules: `write`","code":"denied"});
    update(&mut driver, json!({"sessionUpdate":"tool_call","toolCallId":"e","title":"Edit x","kind":"edit","rawInput":{"path":"/fixture/x"}}));
    update(&mut driver, json!({"sessionUpdate":"tool_call_update","toolCallId":"e","status":"failed","rawOutput":denied}));
    assert!(told(&mut driver).last().unwrap().ends_with(crate::crew::policy::READ_ONLY));
    Ok(())
}

#[test]
fn a_subagent_has_its_own_words_and_tokens() -> Result<()> {
    let mut driver = stub()?;
    turn(&mut driver, "work");
    event(&mut driver, "assistant.usage", None, json!({"inputTokens":100,"cacheReadTokens":60,"outputTokens":5,"model":"m"}));
    event(&mut driver, "subagent.started", Some(CHILD), json!({"agentDisplayName":"marker","toolCallId":"t"}));
    event(&mut driver, "assistant.turn_start", Some(CHILD), json!({}));
    update(&mut driver, json!({"sessionUpdate":"usage_update","used":4_000,"size":9_000}));
    let meta = json!({OWN:{"agentId":CHILD}});
    update(&mut driver, json!({"sessionUpdate":"tool_call","toolCallId":"c","title":"touch x","kind":"execute","rawInput":{"command":"touch x"},"_meta":meta}));
    let request = ask(&mut driver, 0, json!({"toolCallId":"c","title":"touch x","kind":"execute","rawInput":{"command":"touch x"}}));
    assert_eq!(request.agent_note.as_deref(), Some("Subagent marker: touch x"));
    driver.decide(&"0".into(), Decision::Allow)?;
    assert_eq!(got(&mut driver)["result"]["outcome"]["optionId"], "yes");
    update(&mut driver, json!({"sessionUpdate":"agent_message_chunk","content":{"text":"Its words."},"messageId":"s","_meta":meta}));
    event(&mut driver, "assistant.usage", Some(CHILD), json!({"inputTokens":50,"cacheReadTokens":0,"outputTokens":1}));
    event(&mut driver, "assistant.idle", Some(CHILD), json!({}));
    event(&mut driver, "subagent.completed", Some(CHILD), json!({}));
    update(&mut driver, json!({"sessionUpdate":"usage_update","used":5_000,"size":9_000}));
    event(&mut driver, "assistant.turn_start", None, json!({}));
    says(&mut driver, "m", "Done.");
    event(&mut driver, "assistant.idle", None, json!({}));
    assert_eq!(told(&mut driver), ["begins", "usage 40 60 5", "child marker", "tool Bash touch x of a child", "child usage 50", "child ended Some(true)", "context 5000", "done 'Done.'"]);
    Ok(())
}

#[test]
fn an_error_ends_the_turn_only_when_nothing_follows() -> Result<()> {
    let mut driver = stub()?;
    turn(&mut driver, "work");
    event(&mut driver, "session.error", None, json!({"errorType":"query","message":"try again"}));
    event(&mut driver, "assistant.turn_start", None, json!({}));
    says(&mut driver, "m", "Fine.");
    event(&mut driver, "assistant.idle", None, json!({}));
    assert_eq!(told(&mut driver), ["begins", "done 'Fine.'"]);
    for (kind, message, first) in [("query", "no such model", "error no such model"), ("quota", "nothing left", "limited"), ("query", "Rate limit exceeded", "limited")] {
        turn(&mut driver, "work");
        event(&mut driver, "session.error", None, json!({"errorType":kind,"message":message}));
        event(&mut driver, "assistant.idle", None, json!({}));
        assert_eq!(told(&mut driver), ["begins", first, &format!("done '{message}' cut")]);
    }
    Ok(())
}

#[test]
fn a_loaded_session_begins_in_the_mode_of_the_crew() -> Result<()> {
    // It was left where it only plans and never asks.
    let mut driver = stub_as("loaded", Mode::Auto, Access::Read, Some(ROOT), ["plan", "on"], false)?;
    assert!(!driver.in_auto && driver.words.is_blank() && driver.tools.is_empty() && !driver.active);
    assert_eq!(told(&mut driver).len(), 1);
    let now = driver.rpc.call("session/set_config_option", json!({"configId":"x","value":"y"}), CONTROL_TIMEOUT)?["configOptions"].clone();
    assert!(current_option(&now, "mode", AGENT_MODE) && current_option(&now, "allow_all", "off"), "{now}");

    let mut driver = stub_as("loaded", Mode::Auto, Access::Write, None, [AGENT_MODE, "off"], false)?;
    assert!(driver.in_auto);
    turn(&mut driver, "work");
    assert_eq!(driver.set_mode(Mode::Ask)?, Applied::NextTurn);
    assert!(!driver.in_auto);
    assert_eq!(driver.set_mode(Mode::Auto)?, Applied::NextTurn);
    assert!(!driver.in_auto);
    // One that does not take less freedom ends, also while it rests: a command that ends can wake it.
    let mut driver = stub_as("loaded", Mode::Auto, Access::Write, None, [AGENT_MODE, "off"], false)?;
    driver.rpc.child.fail("gone".into());
    assert_eq!(driver.set_mode(Mode::Ask)?, Applied::Cut);
    Ok(())
}

#[test]
fn an_account_without_the_check_goes_on_with_questions() -> Result<()> {
    for times in [1, 0] {
        let mut driver = stub_as("older", Mode::Auto, Access::Write, None, [AGENT_MODE, "off"], true)?;
        assert!(!driver.in_auto);
        turn(&mut driver, "work");
        event(&mut driver, "assistant.idle", None, json!({}));
        assert_eq!(told(&mut driver).iter().filter(|line| line.starts_with("notice Copilot did not turn")).count(), times);
    }
    Ok(())
}

#[test]
fn the_model_that_auto_took_is_told_once() -> Result<()> {
    for expected in [vec!["notice Copilot chose the model MAI Code 2 Flash"], vec![]] {
        let mut driver = stub_as("chooser", Mode::Ask, Access::Write, None, [AGENT_MODE, "off"], false)?;
        turn(&mut driver, "work");
        for _ in 0..2 { event(&mut driver, "assistant.usage", None, json!({"isAuto":true,"model":"mai-code-2-flash","modelDisplayName":"MAI Code 2 Flash"})); }
        let told: Vec<_> = told(&mut driver).into_iter().filter(|line| line.starts_with("notice")).collect();
        assert_eq!(told, expected);
    }
    Ok(())
}

#[test]
fn a_role_starts_with_the_rules_that_do_not_end_its_turn() {
    let args = |def: &RoleDef, driver_id: &str| {
        let mut command = Command::new("/fixture/copilot");
        let start = RoleStart { solo: false, role: "checker", def, mode: Mode::Auto, cwd: Path::new("/fixture"), resume: None, prompt: "", driver_id, session: "session" };
        crate::adapters::copilot::role_command(&mut command, &start);
        assert!(command.get_envs().any(|(name, value)| name == "COPILOT_ALLOW_ALL" && value.is_none()));
        command.get_args().map(|arg| arg.to_str().unwrap().to_owned()).collect::<Vec<_>>()
    };
    let first = ["--acp", "--stdio", "--no-auto-update", "--no-ask-user", "--deny-tool=shell(sudo:*)", "--deny-tool=shell(pkexec:*)", "--deny-tool=shell(doas:*)",
        "--deny-tool=shell(su:*)", "--deny-tool=shell(run0:*)"];
    assert_eq!(args(&role_def(Access::Write), "driver"), [&first[..], &["--allow-tool=frag-crew", "--model", "auto"]].concat());
    let alone = RoleDef { subagents: false, model: String::new(), effort: "high".into(), ..role_def(Access::Read) };
    assert_eq!(args(&alone, ""), [&first[..], &["--deny-tool=write", "--excluded-tools=task", "--reasoning-effort", "high"]].concat());
    assert!(!args(&role_def(Access::Tests), "driver").contains(&"--deny-tool=write".to_owned()));
}
