use super::*;
use super::super::tests::facts;
use crate::adapters::claude::{role_command, role_files};
use crate::crew::def::{Access, RunRule};
use crate::crew::policy::decide_request;

const NATIVE: &str = "00000000-0000-4000-8000-000000000001";
const BG: &str = include_str!("../../../../tests/fixtures/crew/task23-claude-background.jsonl");
const SUBAGENT: &str = include_str!("../../../../tests/fixtures/crew/task23-claude-subagent.jsonl");
const REQUESTS: &str = include_str!("../../../../tests/fixtures/crew/task23-claude-requests.jsonl");
/// The recorded form of the hook's input, one call per line.
const HOOKS: &str = include_str!("../../../../tests/fixtures/crew/task24-claude-hooks.jsonl");

fn def() -> RoleDef {
    RoleDef { agent: AgentKind::Claude, model: String::new(), effort: String::new(),
        job: String::new(), access: Access::Read, run: RunRule::OnRequest, subagents: true, lean: None }
}

fn role<'a>(def: &'a RoleDef, resume: Option<&'static str>) -> RoleStart<'a> {
    RoleStart { solo: false, role: "tester", def, mode: Mode::Ask, cwd: Path::new("/project"),
        resume, prompt: "Check tests", driver_id: "driver", session: "crew" }
}

/// The role's own folder differs from the `/project` the fixtures name.
fn parser() -> ClaudeDriver {
    let mut driver = ClaudeDriver::new(JsonChild::spawn(Command::new("sh").args(["-c", "cat >/dev/null"])).unwrap(),
        &role(&def(), None), NATIVE.into());
    driver.cwd = "/role".into();
    driver
}

fn frames(src: &str) -> impl Iterator<Item = Value> + '_ {
    src.lines().map(|line| serde_json::from_str(line).unwrap())
}

/// A driver whose process repeats what it is sent.
fn echo() -> ClaudeDriver {
    ClaudeDriver { child: JsonChild::spawn(&mut Command::new("cat")).unwrap(), ..parser() }
}

fn sent(driver: &mut ClaudeDriver) -> Value {
    match driver.child.read_until(Instant::now() + CONTROL_TIMEOUT) {
        Some(Item::Json(frame)) => frame["response"].clone(),
        _ => panic!("nothing was sent"),
    }
}

/// The hook's answer to the request `id`; "" when Claude decides.
fn hook_answer(driver: &mut ClaudeDriver, id: &str) -> String {
    let reply = sent(driver);
    assert_eq!((&reply["request_id"], &reply["subtype"]), (&json!(id), &json!("success")));
    let output = &reply["response"]["hookSpecificOutput"];
    assert!(output.is_null() || output["hookEventName"] == "PreToolUse");
    output["permissionDecision"].as_str().unwrap_or_default().into()
}

fn requested(driver: &mut ClaudeDriver) -> Vec<(RequestId, OwnedRequest)> {
    std::mem::take(&mut driver.events).into_iter().filter_map(|event|
        if let DriverEvent::Request { id, request, .. } = event { Some((id, request)) } else { None }).collect()
}

/// Answers the only open request as the runner does.
fn decide(driver: &mut ClaudeDriver, mode: Mode) -> Decided {
    let (id, request) = requested(driver).pop().expect("a request");
    let verdict = decide_request(mode, Access::Write, true, &request.as_request(Path::new("/project"), &[]));
    driver.decide(&id, verdict.into()).unwrap()
}

/// The permission request that follows an "ask" of the hook, or Claude's own check.
fn permission_request(id: &str, hook: &Value) -> Value {
    let input = &hook["request"]["input"];
    json!({"type":"control_request","request_id":id,"request":{"subtype":"can_use_tool","tool_name":input["tool_name"],
        "input":input["tool_input"],"tool_use_id":input["tool_use_id"]}})
}

/// What it searches says which files it shows.
#[test]
fn a_search_for_the_names_of_logins_reads_them() {
    let kind = |input: Value| tool_kind("Grep", &input, Path::new("/project"));
    for (input, path) in [(json!({"pattern":"x","glob":".env*"}), "/project/.env*"), (json!({"pattern":"x","glob":"*.pem","path":"/project/a"}), "/project/a/*.pem"), (json!({"pattern":"x","glob":".e*"}), "/project/.e*"), (json!({"pattern":"x","glob":"**/[.]en?"}), "/project/**/[.]en?"), (json!({"pattern":"x","glob":"!.env"}), "/project"), (json!({"pattern":"x","glob":"*.json"}), "/project"), (json!({"pattern":"x","glob":"*.rs"}), "/project"), (json!({"pattern":"token"}), "/project")] {
        assert_eq!(kind(input), OwnedKind::Read(path.into()));
    }
}

#[test]
fn unknown_request_method_becomes_a_request_of_kind_unknown() {
    let mut driver = parser();
    driver.frame(&json!({"type":"control_request","request_id":"new","request":{"subtype":"future"}})).unwrap();
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Request { id, request, .. })
        if id == "new" && request.kind == OwnedKind::Unknown));
    driver.frame(&json!({"type":"control_request","request_id":"new","request":{"subtype":"future"}})).unwrap();
    assert!(matches!(driver.poll().unwrap(), Some(DriverEvent::ProtocolError(_))));
}

#[test]
fn an_unknown_request_is_never_accepted() {
    let mut driver = parser();
    driver.child = JsonChild::spawn(&mut Command::new("cat")).unwrap();
    driver.frame(&json!({"type":"control_request","request_id":"new","request":{"subtype":"future"}})).unwrap();
    assert_eq!(driver.decide(&"new".into(), Decision::Allow).unwrap(), Decided::Refused);
    let Some(Item::Json(reply)) = driver.child.read_until(Instant::now() + CONTROL_TIMEOUT) else { panic!("no reply") };
    assert_eq!((&reply["response"]["request_id"], &reply["response"]["subtype"]), (&json!("new"), &json!("error")));
    assert!(matches!(driver.events.back(), Some(DriverEvent::Refused { .. })));
}

#[test]
fn requests_preserve_command_folder_files_and_mcp_identity() {
    let mut driver = parser();
    for (at, frame) in frames(REQUESTS).enumerate() {
        driver.frame(&frame).unwrap();
        if at == 0 { driver.decide(&"id-1".into(), Decision::Ask).unwrap(); }
    }
    let requests: Vec<_> = driver.events.iter().filter_map(|event|
        if let DriverEvent::Request { request, .. } = event { Some(request) } else { None }).collect();
    // The hook and the permission request that follows it are one.
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].kind, OwnedKind::Command("git tag cb-ask".into()));
    // The hook names the folder. A request without a hook gets the role's.
    assert_eq!(requests.iter().map(|request| request.cwd.to_str().unwrap()).collect::<Vec<_>>(), ["/project", "/role", "/role"]);
    assert_eq!(requests[1].kind, OwnedKind::Edit(vec!["/project/inside.txt".into()]));
    assert_eq!(requests[2].kind, OwnedKind::Tool { server: "frag".into(), name: "memory_write".into() });
}

#[test]
fn command_end_has_the_exit_code() {
    let mut driver = parser();
    for frame in frames(BG) { driver.frame(&frame).unwrap(); }
    let commands: Vec<_> = driver.events.iter().filter_map(|event|
        if let DriverEvent::TaskFinished { line, exit: Some(exit), .. } = event { Some((line.as_str(), *exit)) } else { None }).collect();
    assert_eq!(commands, vec![("sleep 6; echo BG_DONE", 0)]);
    let id = "tool";
    driver.frame(&json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":id,"name":"Bash","input":{"command":"run checks"}}]}})).unwrap();
    driver.frame(&json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":id,"is_error":true,"content":"Exit code 23\ncheck failed"}]}})).unwrap();
    assert!(driver.events.iter().any(|e| matches!(e, DriverEvent::CommandEnd { line, exit: 23, tail }
        if line == "run checks" && tail.ends_with("check failed"))));
}

#[test]
fn claude_turn_started_by_itself() {
    let mut driver = parser();
    driver.send("start tasks".into()).unwrap();
    for frame in frames(BG) { driver.frame(&frame).unwrap(); }
    let turns: Vec<_> = driver.events.iter().filter_map(|e| match e {
        DriverEvent::TurnStarted => Some("start"), DriverEvent::TurnDone { .. } => Some("done"), _ => None,
    }).collect();
    assert_eq!(turns, vec!["start", "done", "start", "done"]);
    let counts: Vec<_> = driver.events.iter().filter_map(|e| match e {
        DriverEvent::Usage { new, cached, out } => Some((*new, *cached, *out)), _ => None,
    }).collect();
    assert_eq!(counts, vec![(22059, 43141, 275), (435, 35379, 68)]);
    assert!(driver.events.iter().any(|event| matches!(event, DriverEvent::WokenByTask)));
    driver.events.clear();
    assert!(driver.background().unwrap().iter().any(|task| !task.running && task.ok == Some(true)));
}

#[test]
fn subagent_requests_and_tokens_belong_to_the_role() {
    let mut driver = parser();
    for frame in frames(SUBAGENT) { driver.frame(&frame).unwrap(); }
    let events = &driver.events;
    assert_eq!(driver.native_id(), Some(NATIVE));
    assert!(events.iter().any(|e| matches!(e, DriverEvent::SubagentStarted { native_id, name }
        if native_id == "id-1" && name == "Run spike git tags and touch")));
    let requests: Vec<_> = events.iter().filter_map(|e| match e {
        DriverEvent::Request { request, .. } => {
            assert!(request.agent_note.as_deref().unwrap().contains("Run spike git tags and touch"));
            Some(&request.kind)
        }
        _ => None,
    }).collect();
    assert_eq!(requests, ["git tag HASK-sub", "touch ../sub-outside"].map(|line| OwnedKind::Command(line.into())).iter().collect::<Vec<_>>());
    let usage: Vec<_> = events.iter().filter_map(|e| match e {
        DriverEvent::Usage { new, cached, out } => Some((*new, *cached, *out)), _ => None,
    }).collect();
    let recorded = frames(SUBAGENT).last().unwrap();
    let total = &recorded["modelUsage"]["claude-haiku-5-5"];
    let new = total["inputTokens"].as_u64().unwrap() + total["cacheCreationInputTokens"].as_u64().unwrap();
    assert_ne!(recorded["usage"]["cache_creation_input_tokens"], total["cacheCreationInputTokens"]);
    assert_eq!(usage, vec![(new, total["cacheReadInputTokens"].as_u64().unwrap(), total["outputTokens"].as_u64().unwrap())]);
}

#[test]
fn a_subagent_says_what_it_runs_when_it_ends_and_what_it_used() {
    let mut driver = parser();
    let system = |subtype: &str, more: Value| {
        let mut frame = json!({"type":"system","subtype":subtype,"session_id":NATIVE,"task_id":"sub"});
        frame.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        frame
    };
    let step = |message: &str, call: &str, own: bool| json!({"type":"assistant","parent_tool_use_id":(!own).then_some("call"),"agent_id":(!own).then_some("sub"),
        "message":{"id":message,"content":[{"type":"tool_use","id":call,"name":"Bash","input":{"command":"ls"}}],
            "usage":{"input_tokens":2,"cache_creation_input_tokens":100,"cache_read_input_tokens":50,"output_tokens":8}}});
    for frame in [system("task_started", json!({"task_type":"local_agent","description":"Look around"})), step("own", "t0", true),
        // One message comes as a frame for each of its parts.
        step("m1", "t1", false), step("m1", "t2", false), step("m2", "t3", false),
        system("task_progress", json!({"description":"Running ls"})), system("task_updated", json!({"patch":{"status":"completed"}})),
        system("task_notification", json!({"status":"completed","summary":"done"}))] { driver.frame(&frame).unwrap(); }
    let by: Vec<_> = driver.events.iter().filter_map(|e| match e { DriverEvent::ToolStart { id, agent, .. } => Some((id.as_str(), agent.as_deref())), _ => None }).collect();
    assert_eq!(by, [("t0", None), ("t1", Some("sub")), ("t2", Some("sub")), ("t3", Some("sub"))]);
    let ended: Vec<_> = driver.events.iter().filter_map(|e| match e { DriverEvent::SubagentEnded { native_id, ok, tokens } => Some((native_id.as_str(), *ok, *tokens)), _ => None }).collect();
    assert_eq!(ended, [("sub", Some(true), Some(Tokens { new: 204, cached: 100, out: 16 }))], "once, though Claude says it twice");
    // It is told to go on, and the user stops it.
    driver.frame(&system("task_started", json!({"task_type":"local_agent","description":"Look around"}))).unwrap();
    assert!(matches!(driver.events.back(), Some(DriverEvent::SubagentStarted { native_id, name }) if native_id == "sub" && name == "Look around"));
    driver.frame(&system("task_notification", json!({"status":"killed"}))).unwrap();
    assert!(matches!(driver.events.back(), Some(DriverEvent::SubagentEnded { ok: None, tokens: None, .. })));
}

/// Claude goes on with its totals when a session is resumed. What came before is not used again.
#[test]
fn a_resumed_session_counts_only_what_is_new() {
    let result = |total: u64, usage: Value| json!({"type":"result","subtype":"success","is_error":false,"result":"ok","session_id":NATIVE,"usage":usage,
        "modelUsage":{"claude-opus-5-6":{"inputTokens":0,"cacheCreationInputTokens":total,"cacheReadInputTokens":10 * total,"outputTokens":total}}});
    let turn = |new: u64| json!({"input_tokens":1,"cache_creation_input_tokens":new - 1,"cache_read_input_tokens":10 * new,"output_tokens":new});
    let helper = |output: u64| json!({"type":"assistant","parent_tool_use_id":"call","message":{"id":"m1","content":[],
        "usage":{"input_tokens":7,"cache_read_input_tokens":70,"output_tokens":output}}});
    for (resume, first) in [(None, (1_000, 10_000, 1_000)), (Some(NATIVE), (207, 2_070, 205))] {
        let mut driver = ClaudeDriver::new(JsonChild::spawn(Command::new("sh").args(["-c", "cat >/dev/null"])).unwrap(), &role(&def(), resume), NATIVE.into());
        // One message comes as a frame for each of its parts.
        for frame in [helper(1), helper(5), result(1_000, turn(200)), result(1_300, turn(300))] {
            driver.active = true;
            driver.frame(&frame).unwrap();
        }
        let usage: Vec<_> = driver.events.iter().filter_map(|e| match e {
            DriverEvent::Usage { new, cached, out } => Some((*new, *cached, *out)), _ => None,
        }).collect();
        assert_eq!(usage, [first, (300, 3_000, 300)], "{resume:?}");
    }
}

#[test]
fn a_result_ends_a_turn_once() {
    let mut driver = parser();
    let result = json!({"type":"result","subtype":"success","result":"done"});
    driver.send("go".into()).unwrap();
    driver.frame(&result).unwrap();
    driver.frame(&result).unwrap();
    assert!(matches!(driver.events.make_contiguous(),
        [DriverEvent::TurnStarted, DriverEvent::TurnDone { .. }, DriverEvent::ProtocolError(_)]));
}

/// The driver's own words for what `add` gave, as Claude repeats them.
fn replayed(driver: &mut ClaudeDriver) -> Value {
    match driver.child.read_until(Instant::now() + CONTROL_TIMEOUT) {
        Some(Item::Json(mut frame)) => { frame["isReplay"] = json!(true); frame }
        _ => panic!("nothing was sent"),
    }
}

#[test]
fn more_for_a_turn_is_read_in_it_or_in_one_right_after() {
    let result = |text: &str| json!({"type":"result","subtype":"success","result":text});
    let ends = |driver: &ClaudeDriver| driver.events.iter().filter_map(|event| match event {
        DriverEvent::TurnDone { text, .. } => Some(format!("done {text}")),
        DriverEvent::Added(has) => Some(format!("added {has}")),
        _ => None,
    }).collect::<Vec<_>>();
    let mut driver = echo();
    assert!(!driver.add(&"no turn".into()).unwrap());
    driver.send("go".into()).unwrap();
    replayed(&mut driver);
    assert!(driver.add(&"in green".into()).unwrap());
    let more = replayed(&mut driver);
    assert_eq!((&more["type"], &more["message"]["content"]), (&json!("user"), &json!("in green")));
    driver.frame(&more).unwrap();
    driver.frame(&result("Green.")).unwrap();
    assert_eq!(ends(&driver), ["added true", "done Green."]);
    // Too late for the turn: Claude ends it and begins one for what it got.
    driver.events.clear();
    driver.send("go".into()).unwrap();
    replayed(&mut driver);
    driver.add(&"in red".into()).unwrap();
    let more = replayed(&mut driver);
    driver.frame(&result("Green.")).unwrap();
    assert!(ends(&driver).is_empty() && !driver.add(&"again".into()).unwrap());
    driver.frame(&more).unwrap();
    driver.frame(&json!({"type":"assistant","message":{"content":[{"type":"text","text":"Red."}]}})).unwrap();
    driver.frame(&result("Red.")).unwrap();
    assert_eq!(ends(&driver), ["added true", "done Green.\n\nRed."]);
    // A turn that breaks takes it along.
    driver.events.clear();
    driver.send("go".into()).unwrap();
    driver.add(&"in blue".into()).unwrap();
    driver.frame(&json!({"type":"result","subtype":"error_during_execution","is_error":true,"result":"broken"})).unwrap();
    assert_eq!(ends(&driver)[0], "added false");
    assert!(!driver.active);
}

#[test]
fn claude_repeats_the_answers_of_frag() {
    let mut driver = echo();
    let hook = frames(REQUESTS).find(|frame| frame["request"]["subtype"] == "hook_callback").unwrap();
    driver.frame(&hook).unwrap();
    let id = requested(&mut driver).pop().unwrap().0;
    driver.decide(&id, Decision::Allow).unwrap();
    let Some(Item::Json(answer)) = driver.child.read_until(Instant::now() + CONTROL_TIMEOUT) else { panic!("no answer") };
    let broken = |driver: &mut ClaudeDriver| matches!(driver.poll().unwrap(), Some(DriverEvent::Exited { .. } | DriverEvent::ProtocolError(_)));
    driver.frame(&answer).unwrap();
    assert!(!broken(&mut driver));
    driver.frame(&json!({"type":"control_response","response":{"request_id":"nobody's","subtype":"success"}})).unwrap();
    assert!(broken(&mut driver));
}

#[test]
fn a_role_never_follows_another_session() {
    let mut driver = parser();
    driver.frame(&json!({"type":"system","subtype":"init","session_id":"00000000-0000-4000-8000-000000000002"})).unwrap();
    assert!(matches!(driver.poll().unwrap(), Some(DriverEvent::ProtocolError(_))));
    assert_eq!(driver.native_id(), Some(NATIVE));
}

#[test]
fn lean_role_starts_without_foreign_servers_and_plugins() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::with_home(home.path());
    let project = home.path().join("private project");
    for (file, settings) in [
        (home.path().join(".claude/settings.json"),
            r#"{"enabledPlugins":{"mine@market":true,"off@market":false},"permissions":{"deny":["Bash(rm:*)"]}}"#),
        (project.join(".claude/settings.json"), r#"{"enabledPlugins":{"shared@market":true}}"#),
        (project.join(".claude/settings.local.json"), "no json"),
    ] {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, settings).unwrap();
    }
    let def = RoleDef { subagents: false, ..def() };
    let servers = RoleServers { program: "/tool/frag".into() };
    for resume in [None, Some(NATIVE)] {
        let role = RoleStart { cwd: &project, ..role(&def, resume) };
        let mut command = Command::new("stub");
        role_command(&mut command, &role).unwrap();
        let files = role_files(&mut command, &role, &servers, &paths).unwrap();
        let args: Vec<_> = command.get_args().map(|s| s.to_str().unwrap()).collect();
        let mut expected = vec!["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose",
            "--permission-prompts", "host", "--permission-prompt-tool", "stdio", "--replay-user-messages", "--thinking-display", "summarized", "--permission-mode", "manual"];
        expected.extend(resume.iter().flat_map(|id| ["--resume", id]));
        expected.extend(["--strict-mcp-config", "--disallowedTools", "Edit,Write,MultiEdit,NotebookEdit,Task,Agent"]);
        // Other users can read arguments: what is private stands in files only.
        let mut flags = vec!["--mcp-config", "--settings"];
        if resume.is_none() { flags.push("--append-system-prompt-file"); }
        let paths: Vec<_> = files.iter().map(|file| file.path.clone()).collect();
        expected.extend(flags.iter().zip(&paths).flat_map(|(flag, path)| [*flag, path.to_str().unwrap()]));
        assert_eq!(args, expected);
        let texts: Vec<_> = paths.iter().map(|path| std::fs::read_to_string(path).unwrap()).collect();
        for path in &paths { assert_eq!(std::fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600); }
        let mcp: Value = serde_json::from_str(&texts[0]).unwrap();
        let configured = mcp["mcpServers"].as_object().unwrap();
        assert_eq!(configured.keys().map(String::as_str).collect::<Vec<_>>(), ["frag", "frag-crew"]);
        assert_eq!(configured["frag"]["args"], json!(["mcp"]));
        assert_eq!(configured["frag-crew"]["env"]["FRAG_CREW_DRIVER"], "driver");
        assert_eq!(configured["frag-crew"]["env"]["FRAG_CWD"], project.to_str().unwrap());
        // Only plugins and hooks go. Settings merge, so each plugin is switched off by its name.
        assert_eq!(serde_json::from_str::<Value>(&texts[1]).unwrap(), json!({"disableAllHooks":true,
            "enabledPlugins":{"mine@market":false,"off@market":false,"shared@market":false}}));
        assert_eq!(texts.get(2).map(String::as_str), resume.is_none().then_some("Check tests"));
        drop(files);
        assert!(paths.iter().all(|path| !path.exists()));
    }
}

/// Answers `initialize`, writes its arguments and all it gets to files, and ends a turn on an interrupt.
const STUB: &str = r#"
    printf '%s\n' "$@" > args
    success() {
        id=$(printf '%s\n' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
        printf '{"type":"control_response","response":{"request_id":"%s","subtype":"success","response":{}}}\n' "$id"
    }
    IFS= read -r line; success
    while IFS= read -r line; do
        printf '%s\n' "$line" >> writes
        case $line in *'"type":"control_request"'*) success; esac
        case $line in *'"subtype":"interrupt"'*)
            printf '%s\n' '{"type":"result","subtype":"error_during_execution","is_error":true}'
        esac
    done
"#;

fn launch_stub(home: &Path, resume: Option<&'static str>) -> ClaudeDriver { launch_role(home, &role(&def(), resume)) }

fn launch_role(home: &Path, role: &RoleStart<'_>) -> ClaudeDriver {
    let mut command = Command::new("sh");
    command.current_dir(home).args(["-c", STUB, "stub"]);
    let servers = RoleServers { program: "/tool/frag".into() };
    ClaudeDriver::launch(command, role, servers, &Paths::with_home(home)).unwrap()
}

#[test]
fn a_session_has_its_id_before_the_first_turn() {
    for resume in [None, Some(NATIVE)] {
        let home = tempfile::tempdir().unwrap();
        let mut driver = launch_stub(home.path(), resume);
        let id = driver.native_id().unwrap().to_owned();
        assert!(matches!(driver.poll().unwrap(), Some(DriverEvent::Ready { native_id }) if native_id == id));
        assert!(driver.poll().unwrap().is_none());
        let args = std::fs::read_to_string(home.path().join("args")).unwrap();
        match resume {
            None => assert!(args.contains(&format!("--session-id\n{}\n", uuid::Uuid::parse_str(&id).unwrap()))),
            Some(resume) => assert!(id == resume && !args.contains("--session-id")),
        }
    }
}

#[test]
fn an_interrupt_answers_open_requests() {
    let home = tempfile::tempdir().unwrap();
    let mut driver = launch_stub(home.path(), None);
    driver.send("tag it".into()).unwrap();
    driver.frame(&frames(REQUESTS).nth(2).unwrap()).unwrap();
    driver.events.clear();
    driver.interrupt().unwrap();
    let end = Instant::now() + Duration::from_secs(2);
    let mut events = Vec::new();
    while !matches!(events.last(), Some(DriverEvent::TurnDone { .. })) {
        assert!(Instant::now() < end, "{events:?}");
        events.extend(driver.poll().unwrap());
    }
    assert!(matches!(&events[..], [DriverEvent::PermissionCancelled { id }, DriverEvent::TurnDone { cut: true, .. }] if id == "id-4"), "{events:?}");
    let writes = std::fs::read_to_string(home.path().join("writes")).unwrap();
    let sent: Vec<Value> = frames(&writes).collect();
    assert_eq!((&sent[1]["response"]["request_id"], &sent[1]["response"]["response"]["behavior"]), (&json!("id-4"), &json!("deny")));
    assert_eq!(sent[2]["request"]["subtype"], "interrupt");
}

#[test]
fn hook_decides_before_every_tool() {
    let mut driver = echo();
    let mut answers = Vec::new();
    for frame in frames(HOOKS) {
        driver.frame(&frame).unwrap();
        let decided = decide(&mut driver, Mode::Auto);
        let answer = hook_answer(&mut driver, strings(&frame["request_id"]));
        assert_eq!(decided == Decided::Card, answer == "ask");
        answers.push((strings(&frame["request"]["input"]["tool_name"]).to_owned(), answer));
    }
    // In `auto` nothing is said, so Claude's own check decides.
    let expected = [("Bash", ""), ("Edit", ""), ("WebFetch", ""), ("mcp__notes__write_thing", ""), ("Bash", ""), ("ToolSearch", "allow")];
    assert_eq!(answers, expected.map(|(tool, answer)| (tool.to_owned(), answer.to_owned())));
    // "ask" stands above the user's allow rules, so `Bash(git:*)` does not let the push through (spike S2).
    let mut driver = echo();
    driver.frame(&frames(HOOKS).next().unwrap()).unwrap();
    assert_eq!(decide(&mut driver, Mode::Edits), Decided::Card);
    assert_eq!(hook_answer(&mut driver, "hook-1"), "ask");

    // The card of the push is answered in the request that follows, and is not a second one.
    let push = frames(HOOKS).next().unwrap();
    driver.frame(&permission_request("permission-1", &push)).unwrap();
    assert!(requested(&mut driver).is_empty());
    driver.decide(&"hook-1".into(), Decision::Deny { reason: "not today".into() }).unwrap();
    let reply = sent(&mut driver);
    assert_eq!((&reply["request_id"], &reply["response"]), (&json!("permission-1"), &json!({"behavior":"deny","message":"not today"})));
    assert!(matches!(driver.events.pop_back(), Some(DriverEvent::Refused { what, .. }) if what.starts_with("git push")));
}

#[test]
fn claude_may_stop_its_own_task() {
    let kind = |input: Value| tool_kind("TaskStop", &input, Path::new("/project"));
    assert_eq!(kind(json!({"task_id":"b1"})), OwnedKind::Tool { server: String::new(), name: "TaskStop".into() });
    assert_eq!(kind(json!({"task_id":"b1","new":true})), OwnedKind::Unknown);
}

#[test]
fn only_a_known_input_starts_a_subagent() {
    let kind = |name: &str, input: Value| tool_kind(name, &input, Path::new("/project"));
    // As Claude sends it (spike S2).
    let mut input = json!({"description":"Run two","prompt":"Do it","subagent_type":"general-purpose","run_in_background":false});
    assert_eq!((kind("Agent", input.clone()), kind("Task", input.clone())), (OwnedKind::Delegate, OwnedKind::Delegate));
    input["model"] = json!("haiku");
    assert_eq!(kind("Agent", input.clone()), OwnedKind::Delegate);
    for (field, value) in [("isolation", json!("worktree")), ("isolation", json!("remote")), ("mode", json!("bypassPermissions")), ("new", Value::Null)] {
        let mut input = input.clone();
        input[field] = value;
        assert_eq!(kind("Agent", input), OwnedKind::Unknown, "{field}");
    }
}

#[test]
fn a_glob_reads_where_its_pattern_begins() {
    let kind = |input: Value| tool_kind("Glob", &input, Path::new("/project"));
    let read = |path: &str| OwnedKind::Read(path.into());
    assert_eq!(kind(json!({"pattern":"**/*.rs"})), read("/project"));
    assert_eq!(kind(json!({"pattern":"src/**/*.{rs,md}","path":"/project/a"})), read("/project/a/src"));
    assert_eq!(kind(json!({"pattern":"/home/u/.ssh/**"})), read("/home/u/.ssh"));
    assert_eq!(kind(json!({"pattern":"../other/*"})), read("/project/../other"));
    assert_eq!(kind(json!({"pattern":"~/.ssh/*"})), read("~/.ssh"));
    for pattern in ["src/*/../../../x", "{../a,b}/*", "{/etc,src}/*", "{src,/etc}/*"] {
        assert_eq!(kind(json!({"pattern": pattern})), OwnedKind::Unknown, "{pattern}");
    }
}

#[test]
fn a_refusal_goes_out_in_the_hook_with_its_reason() {
    let mut driver = echo();
    driver.frame(&frames(HOOKS).nth(1).unwrap()).unwrap();
    assert_eq!(decide(&mut driver, Mode::Plan), Decided::Answered);
    let output = sent(&mut driver)["response"]["hookSpecificOutput"].clone();
    assert_eq!((&output["permissionDecision"], &output["permissionDecisionReason"]), (&json!("deny"), &json!("plan mode is on, so nothing may change")));
}

#[test]
fn hook_error_asks() {
    let mut driver = echo();
    let hook = |id: &str, name: Value, input: Value| {
        let mut frame = frames(HOOKS).next().unwrap();
        frame["request_id"] = json!(id);
        frame["request"]["input"]["tool_use_id"] = json!(format!("call-{id}"));
        frame["request"]["input"]["tool_name"] = name;
        frame["request"]["input"]["tool_input"] = input;
        frame
    };
    for (id, name, input) in [("new", json!("FutureTool"), json!({"path":"/project"})), ("text", json!("Bash"), json!("rm -rf /")),
        ("null", json!("Edit"), Value::Null), ("nameless", Value::Null, json!({"command":"ls"}))]
    {
        driver.frame(&hook(id, name, input)).unwrap();
        assert_eq!(decide(&mut driver, Mode::Edits), Decided::Card, "{id}");
        assert_eq!(hook_answer(&mut driver, id), "ask", "{id}");
    }

    // Nothing ties these to a call. Claude asks again with a request of its own.
    let mut nameless = hook("no-call", json!("Bash"), json!({"command":"ls"}));
    nameless["request"]["input"]["tool_use_id"] = Value::Null;
    nameless["request"]["tool_use_id"] = Value::Null;
    let broken = json!({"type":"control_request","request_id":"broken","request":{"subtype":"hook_callback","input":null}});
    for frame in [nameless, broken] {
        driver.frame(&frame).unwrap();
        assert_eq!(hook_answer(&mut driver, strings(&frame["request_id"])), "ask");
        assert!(requested(&mut driver).is_empty());
    }

    // The policy came to no decision in time: the hook asks, and the decision goes to the request that follows.
    let late = hook("late", json!("Bash"), json!({"command":"cargo test"}));
    let wait = |driver: &mut ClaudeDriver| {
        driver.frame(&late).unwrap();
        assert_eq!(requested(driver).len(), 1);
        driver.late_hooks().unwrap();
        let Reply::Hook { until, .. } = &mut driver.pending.get_mut("late").unwrap().reply else { panic!("answered early") };
        *until = Instant::now();
    };
    let mut silent = parser();
    wait(&mut silent);
    assert!(silent.poll().unwrap().is_none());
    assert!(matches!(silent.pending["late"].reply, Reply::Following));
    wait(&mut driver);
    driver.late_hooks().unwrap();
    assert_eq!(hook_answer(&mut driver, "late"), "ask");
    assert_eq!(driver.decide(&"late".into(), Decision::Allow).unwrap(), Decided::Later);
    assert!(driver.decide(&"late".into(), Decision::Allow).is_err());
    driver.frame(&permission_request("permission", &late)).unwrap();
    assert_eq!(sent(&mut driver)["response"], json!({"behavior":"allow","updatedInput":{"command":"cargo test"}}));
    assert!(!driver.pending.contains_key("late") && requested(&mut driver).is_empty());
}

#[test]
fn claude_checks_what_frag_cannot_judge() {
    let mut driver = echo();
    let mut hook = frames(HOOKS).next().unwrap();
    hook["request"]["input"]["tool_input"] = json!({"command":"./tool --fix"});
    driver.frame(&hook).unwrap();
    assert_eq!(decide(&mut driver, Mode::Auto), Decided::Left);
    assert_eq!(hook_answer(&mut driver, "hook-1"), "");
    // Claude's check did not let it through either: now only the user can.
    driver.frame(&permission_request("permission", &hook)).unwrap();
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::PermissionCancelled { id }) if id == "hook-1"));
    assert_eq!(decide(&mut driver, Mode::Auto), Decided::Card);
    driver.decide(&"permission".into(), Decision::Allow).unwrap();
    assert_eq!(sent(&mut driver)["response"]["behavior"], "allow");

    // Only the auto mode has such a check.
    hook["request_id"] = json!("hook-2");
    hook["request"]["input"]["tool_use_id"] = json!("call-2");
    hook["request"]["input"]["permission_mode"] = json!("bypassPermissions");
    driver.frame(&hook).unwrap();
    assert_eq!(decide(&mut driver, Mode::Auto), Decided::Card);
    assert_eq!(hook_answer(&mut driver, "hook-2"), "ask");
}

#[test]
fn a_card_belongs_to_one_call_as_the_user_saw_it() {
    let mut driver = echo();
    let hook = frames(HOOKS).next().unwrap();
    driver.frame(&hook).unwrap();
    assert_eq!(decide(&mut driver, Mode::Ask), Decided::Card);
    assert_eq!(hook_answer(&mut driver, "hook-1"), "ask");
    // Another hook changed the command: a new card.
    let mut changed = permission_request("changed", &hook);
    changed["request"]["input"]["command"] = json!("git push --force");
    driver.frame(&changed).unwrap();
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::PermissionCancelled { id }) if id == "hook-1"));
    let (id, request) = requested(&mut driver).pop().unwrap();
    assert_eq!((id.as_str(), request.kind), ("changed", OwnedKind::Command("git push --force".into())));
    // The call ended without an answer, for example by a deny rule of the user.
    driver.frame(&json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"call-1","is_error":true,"content":"no"}]}})).unwrap();
    assert!(driver.events.iter().any(|event| matches!(event, DriverEvent::PermissionCancelled { id } if id == "changed")));
    assert!(driver.pending.is_empty());
}

/// The answer of the user can come before the request it is for.
#[test]
fn an_early_yes_counts_once_claude_has_it() {
    let hook = frames(HOOKS).nth(3).unwrap();
    let early = |decision: Decision| {
        let mut driver = echo();
        driver.frame(&hook).unwrap();
        assert_eq!(decide(&mut driver, Mode::Ask), Decided::Card);
        assert_eq!(hook_answer(&mut driver, "hook-4"), "ask");
        driver.events.clear();
        let decided = driver.decide(&"hook-4".into(), decision).unwrap();
        (driver, decided)
    };
    let gone = |driver: &ClaudeDriver| driver.events.iter().any(|event| matches!(event, DriverEvent::PermissionCancelled { id } if id == "hook-4"));
    let has = |driver: &ClaudeDriver| driver.events.iter().any(|event| matches!(event, DriverEvent::Answered { id } if id == "hook-4"));
    let (mut driver, decided) = early(Decision::Allow);
    assert_eq!(decided, Decided::Later);
    assert!(driver.events.is_empty(), "{:?}", driver.events);
    driver.frame(&permission_request("same", &hook)).unwrap();
    assert_eq!(sent(&mut driver)["response"]["behavior"], "allow");
    assert!(has(&driver) && !gone(&driver), "{:?}", driver.events);
    // Another hook changed the call, the call ended, or the user stopped the turn.
    let (mut driver, _) = early(Decision::Allow);
    let mut changed = permission_request("changed", &hook);
    changed["request"]["input"] = json!({"text":"other"});
    driver.frame(&changed).unwrap();
    assert!(gone(&driver) && !has(&driver), "{:?}", driver.events);
    let (mut driver, _) = early(Decision::Allow);
    let call = hook["request"]["input"]["tool_use_id"].clone();
    driver.frame(&json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":call,"is_error":true,"content":"no"}]}})).unwrap();
    assert!(gone(&driver) && !has(&driver), "{:?}", driver.events);
    // Claude ran the call without a request: the yes counted, also if the command failed then.
    for meta in [json!(null), json!([{"id":call, "non_execution_kind":null}])] {
        let (mut driver, _) = early(Decision::Allow);
        driver.frame(&json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":call,"is_error":!meta.is_null(),"content":"ok"}]},"tool_result_meta":meta})).unwrap();
        assert!(has(&driver) && !gone(&driver), "{:?}", driver.events);
        assert!(matches!(driver.events.front(), Some(DriverEvent::Answered { .. })), "{:?}", driver.events);
    }
    // A no is no yes, whatever Claude does.
    let (mut driver, _) = early(Decision::Deny { reason: "plan".into() });
    driver.frame(&json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":call,"content":"ok"}]}})).unwrap();
    assert!(!has(&driver), "{:?}", driver.events);
    // A no takes back a yes that is still on its way, but not the other way round.
    let (mut driver, _) = early(Decision::Allow);
    assert_eq!(driver.decide(&"hook-4".into(), Decision::Deny { reason: "plan".into() }).unwrap(), Decided::Answered);
    assert!(driver.decide(&"hook-4".into(), Decision::Allow).is_err());
    driver.frame(&permission_request("same", &hook)).unwrap();
    assert_eq!(sent(&mut driver)["response"]["behavior"], "deny");
    assert!(!has(&driver) && !gone(&driver), "{:?}", driver.events);
}

#[test]
fn a_decision_holds_only_for_the_same_call() {
    let hook = frames(HOOKS).nth(3).unwrap();
    for (field, value) in [("input", json!({"text":"other"})), ("tool_name", json!("mcp__notes__read_thing")), ("agent_id", json!("helper"))] {
        let mut driver = echo();
        driver.frame(&hook).unwrap();
        assert_eq!(decide(&mut driver, Mode::Ask), Decided::Card);
        assert_eq!(hook_answer(&mut driver, "hook-4"), "ask");
        driver.decide(&"hook-4".into(), Decision::Allow).unwrap();
        let mut changed = permission_request("changed", &hook);
        changed["request"][field] = value;
        driver.frame(&changed).unwrap();
        let (id, _) = requested(&mut driver).pop().unwrap_or_else(|| panic!("no new request for another {field}"));
        assert_eq!(driver.decide(&id, Decision::Deny { reason: "no".into() }).unwrap(), Decided::Answered);
        let reply = sent(&mut driver);
        assert_eq!((&reply["request_id"], &reply["response"]["behavior"]), (&json!("changed"), &json!("deny")), "{field}");
    }
    // Reverse direction: a subagent hook's approval must not carry over to a parent can_use_tool.
    let sub_hook = frames(HOOKS).nth(4).unwrap();
    let mut driver = echo();
    driver.frame(&sub_hook).unwrap();
    assert_eq!(decide(&mut driver, Mode::Ask), Decided::Card);
    assert_eq!(hook_answer(&mut driver, "hook-5"), "ask");
    driver.decide(&"hook-5".into(), Decision::Allow).unwrap();
    driver.frame(&permission_request("parent-call", &sub_hook)).unwrap();
    let (id, _) = requested(&mut driver).pop().expect("no new request for subagent -> parent");
    assert_eq!(driver.decide(&id, Decision::Deny { reason: "no".into() }).unwrap(), Decided::Answered);
    let reply = sent(&mut driver);
    assert_eq!((&reply["request_id"], &reply["response"]["behavior"]), (&json!("parent-call"), &json!("deny")));
}

#[test]
fn a_subagent_cannot_call_the_crews_tools() {
    let mut driver = echo();
    let mut hook = frames(HOOKS).nth(4).unwrap();
    hook["request"]["input"]["tool_name"] = json!("mcp__frag-crew__crew_report");
    hook["request"]["input"]["tool_input"] = json!({"status":"done","did":["x"]});
    driver.frame(&hook).unwrap();
    let output = sent(&mut driver)["response"]["hookSpecificOutput"].clone();
    assert_eq!((&output["permissionDecision"], &output["permissionDecisionReason"]),
        (&json!("deny"), &json!("a subagent may not call this tool, only the agent that started it")));
    assert!(matches!(driver.events.back(), Some(DriverEvent::Refused { reason, .. })
        if reason == "a subagent may not call this tool, only the agent that started it"));
    assert!(requested(&mut driver).is_empty());

    // Direct permission request from a subagent is refused too.
    driver.events.clear();
    driver.frame(&json!({"type":"control_request","request_id":"perm-sub","request":{
        "subtype":"can_use_tool","tool_name":"mcp__frag-crew__crew_job","tool_use_id":"call-sub-2",
        "agent_id":"sub-2","input":{}}})).unwrap();
    let reply = sent(&mut driver);
    assert_eq!((&reply["request_id"], &reply["response"]),
        (&json!("perm-sub"), &json!({"behavior":"deny","message":"a subagent may not call this tool, only the agent that started it"})));
    assert!(matches!(driver.events.back(), Some(DriverEvent::Refused { reason, .. })
        if reason == "a subagent may not call this tool, only the agent that started it"));
    assert!(requested(&mut driver).is_empty());

    // Reading tools of the ordinary frag server stay allowed for subagents.
    let mut read_hook = frames(HOOKS).nth(4).unwrap();
    read_hook["request_id"] = json!("hook-read");
    read_hook["request"]["input"]["tool_use_id"] = json!("call-read");
    read_hook["request"]["input"]["tool_name"] = json!("mcp__frag__history_search");
    read_hook["request"]["input"]["tool_input"] = json!({"query":"x"});
    driver.frame(&read_hook).unwrap();
    assert_eq!(decide(&mut driver, Mode::Ask), Decided::Answered);
    assert_eq!(hook_answer(&mut driver, "hook-read"), "allow");

    // The role itself may call the crew's tools.
    let mut own_hook = frames(HOOKS).nth(3).unwrap();
    own_hook["request_id"] = json!("hook-own");
    own_hook["request"]["input"]["tool_use_id"] = json!("call-own");
    own_hook["request"]["input"]["tool_name"] = json!("mcp__frag-crew__crew_report");
    own_hook["request"]["input"]["tool_input"] = json!({"status":"done","did":["x"]});
    driver.frame(&own_hook).unwrap();
    assert_eq!(decide(&mut driver, Mode::Ask), Decided::Answered);
    assert_eq!(hook_answer(&mut driver, "hook-own"), "allow");
}

#[test]
fn a_hook_gets_its_answer_while_a_call_waits() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("hook"), HOOKS.lines().next().unwrap().to_owned() + "\n").unwrap();
    let mut command = Command::new("sh");
    // Claude confirms the new mode only after the hook.
    command.current_dir(home.path()).args(["-c", r#"
        confirm() {
            id=$(printf '%s\n' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
            printf '{"type":"control_response","response":{"request_id":"%s","subtype":"success","response":{}}}\n' "$id"
        }
        IFS= read -r line; confirm
        IFS= read -r line; cat hook
        IFS= read -r answer; printf '%s\n' "$answer" > answer; confirm
        cat >/dev/null
    "#]);
    let def = RoleDef { access: Access::Write, ..def() };
    let servers = RoleServers { program: "/tool/frag".into() };
    let mut driver = ClaudeDriver::launch(command, &role(&def, None), servers, &Paths::with_home(home.path())).unwrap();
    let start = Instant::now();
    assert_eq!(driver.set_mode(Mode::Auto).unwrap(), Applied::Now);
    assert!(start.elapsed() < HOOK_TIMEOUT);
    let answer: Value = serde_json::from_str(&std::fs::read_to_string(home.path().join("answer")).unwrap()).unwrap();
    assert_eq!(answer["response"]["response"]["hookSpecificOutput"]["permissionDecision"], "ask");
    let (id, _) = requested(&mut driver).pop().unwrap();
    assert_eq!(driver.decide(&id, Decision::Ask).unwrap(), Decided::Card);
}

#[test]
fn mode_change_applies_to_the_running_role() {
    let def = RoleDef { access: Access::Write, ..def() };
    let read = RoleDef { access: Access::Read, ..def.clone() };
    use Applied::{Now, Restart};
    for (def, start, changes, controls) in [
        // In Bypass frag's hook allows everything, so Claude needs no other mode.
        (&def, Mode::Ask, &[(Mode::Edits, Now), (Mode::Auto, Now), (Mode::Bypass, Now), (Mode::Plan, Now)][..], &["auto", "default"][..]),
        (&def, Mode::Bypass, &[(Mode::Ask, Now), (Mode::Auto, Now)], &["default", "auto"]),
        // Edit tools that are missing cannot come back.
        (&def, Mode::Plan, &[(Mode::Plan, Now), (Mode::Auto, Restart), (Mode::Plan, Now)], &[]),
        (&read, Mode::Ask, &[(Mode::Bypass, Now), (Mode::Plan, Now), (Mode::Auto, Now)], &[]),
    ] {
        let home = tempfile::tempdir().unwrap();
        let mut driver = launch_role(home.path(), &RoleStart { mode: start, ..role(def, None) });
        for &(mode, applied) in changes { assert_eq!(driver.set_mode(mode).unwrap(), applied, "{start:?} to {mode:?}"); }
        let writes = std::fs::read_to_string(home.path().join("writes")).unwrap_or_default();
        let modes: Vec<_> = frames(&writes).map(|frame| {
            assert_eq!(frame["request"]["subtype"], "set_permission_mode");
            strings(&frame["request"]["mode"]).to_owned()
        }).collect();
        assert_eq!(modes, controls, "{start:?}");
    }
}

#[test]
fn stdio_roundtrip_sends_sdk_ask_and_denial_reason() {
    let project = tempfile::tempdir().unwrap();
    let mut command = Command::new("sh");
    let script = r#"
        IFS= read -r init || exit 1
        id=$(printf '%s\n' "$init" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
        printf '{"type":"control_response","response":{"request_id":"%s","subtype":"success","response":{"commands":[{"name":"checks","description":"Run checks","source":"project"},{"name":"notes","description":"","source":"user"},{"name":"docx","description":"","source":"synced"},{"name":"team:ask","description":""},{"name":"model","description":"","builtin":true},{"name":"verify","description":"","builtin":true}]}}}\n' "$id"
        IFS= read -r turn || exit 2
        cat fixture
        IFS= read -r hook || exit 3
        IFS= read -r decision || exit 4
        printf '%s\n' "$init" "$turn" "$hook" "$decision" > writes
        printf '%s\n' '{"type":"result","subtype":"success","result":"finished"}'
    "#;
    command.current_dir(project.path()).args(["-c", script]);
    let notes = project.path().join(".claude/skills/notes");
    std::fs::create_dir_all(&notes).unwrap();
    std::fs::write(notes.join("SKILL.md"), "---\nname: notes\n---\n").unwrap();
    let input = REQUESTS.lines().take(2).collect::<Vec<_>>().join("\n") + "\n";
    std::fs::write(project.path().join("fixture"), input).unwrap();
    let servers = RoleServers { program: "/tool/frag".into() };
    let mut driver = ClaudeDriver::launch(command, &role(&def(), Some(NATIVE)), servers, &Paths::with_home(project.path())).unwrap();
    let names = |driver: &mut ClaudeDriver| driver.commands().unwrap().into_iter().map(|known| format!("{}{}", if known.skill { "@" } else { "/" }, known.name)).collect::<Vec<_>>();
    assert_eq!(driver.commands().unwrap()[0], AgentCommand { name: "checks".into(), about: "Run checks".into(), skill: false });
    // The skill in the folder is known at once, a plugin's command only with the first turn. What changes Claude's session is left out.
    assert_eq!(names(&mut driver), ["/checks", "@notes", "@docx", "@team:ask", "/verify"]);
    for name in ["notes", "model"] { assert!(driver.run_command(name, "").is_err(), "{name}"); }
    assert!(driver.check_command("team:ask").unwrap_err().to_string().contains("write one first"));
    let first = |skills: Value| json!({"type":"system","subtype":"init","session_id":NATIVE,"skills":skills});
    let mut other = ClaudeDriver::new(JsonChild::spawn(&mut Command::new("cat")).unwrap(), &role(&def(), Some(NATIVE)), NATIVE.into());
    (other.commands, other.synced) = (driver.commands.clone(), driver.synced.clone());
    other.frame(&first(json!(["notes", "team:checks", "anthropic-skills:docx", "verify"]))).unwrap();
    // A plugin's skill with the name of the user's own command does not change that one.
    assert_eq!(names(&mut other), ["/checks", "@notes", "@docx", "/team:ask", "/verify"]);
    other.check_command("team:ask").unwrap();
    driver.run_command("checks", "alpha beta").unwrap();
    let end = Instant::now() + Duration::from_secs(2);
    let mut refusals = 0;
    loop {
        assert!(Instant::now() < end, "stub did not finish turn");
        match driver.poll().unwrap() {
            Some(DriverEvent::Request { id, request, .. }) => {
                assert_eq!(request.kind, OwnedKind::Command("git tag cb-ask".into()));
                assert_eq!(driver.decide(&id, Decision::Ask).unwrap(), Decided::Card);
                driver.decide(&id, Decision::Deny { reason: "needs review".into() }).unwrap();
            }
            Some(DriverEvent::Refused { what, reason }) => {
                assert_eq!((what.as_str(), reason.as_str()), ("git tag cb-ask", "needs review"));
                refusals += 1;
            }
            Some(DriverEvent::TurnDone { text, .. }) => {
                assert_eq!(text, "finished");
                break;
            }
            Some(event @ (DriverEvent::Exited { .. } | DriverEvent::ProtocolError(_))) => panic!("{event:?}"),
            Some(_) => {},
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    }
    assert_eq!(refusals, 1);
    let writes = std::fs::read_to_string(project.path().join("writes")).unwrap();
    let sent: Vec<Value> = frames(&writes).collect();
    assert_eq!(sent[0]["request"]["hooks"]["PreToolUse"][0]["timeout"], 4);
    assert_eq!(sent[1]["message"]["content"], "/checks alpha beta");
    assert_eq!(sent[2]["response"]["response"]["hookSpecificOutput"]["permissionDecision"], "ask");
    assert_eq!(sent[3]["response"]["response"], json!({"behavior":"deny","message":"needs review"}));
}

#[test]
fn a_turn_takes_the_images_of_the_user() {
    let home = tempfile::tempdir().unwrap();
    let image = home.path().join("shot.gif");
    std::fs::write(&image, b"GIF89a\x01\0\x01\0").unwrap();
    let mut driver = echo();
    driver.send(TurnInput { images: vec![image], .."What is this?".into() }).unwrap();
    let Some(Item::Json(frame)) = driver.child.read_until(Instant::now() + CONTROL_TIMEOUT) else { panic!("nothing was sent") };
    assert_eq!(frame["message"]["content"], json!([{"type":"text","text":"What is this?"},
        {"type":"image","source":{"type":"base64","media_type":"image/gif","data":"R0lGODlhAQABAA=="}}]));
}

#[test]
fn a_used_up_quota_is_no_failure_of_the_turn() {
    let limit = json!({"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1_800_000_000}});
    let failed = |text: &str| json!({"type":"result","subtype":"success","is_error":true,"result":text});
    for (frames, reset) in [(vec![limit.clone(), failed("Your limit is reached")], Some(Some(1_800_000_000))),
        (vec![failed("You've hit your usage limit")], Some(None)),
        (vec![limit, json!({"type":"result","subtype":"success","result":"finished"})], None)]
    {
        let mut driver = parser();
        driver.begin_turn();
        for frame in frames { driver.frame(&frame).unwrap(); }
        let limited = driver.events.iter().find_map(|event| if let DriverEvent::RateLimited { resets_at } = event { Some(*resets_at) } else { None });
        assert_eq!(limited, reset);
        assert!(!driver.events.iter().any(|event| matches!(event, DriverEvent::ProtocolError(_))));
        assert!(matches!(driver.events.back(), Some(DriverEvent::TurnDone { .. })));
    }
}

#[test]
fn the_role_text_of_a_resumed_session_is_marked_as_frags() {
    let mut driver = ClaudeDriver { child: echo().child, ..ClaudeDriver::new(
        JsonChild::spawn(&mut Command::new("cat")).unwrap(), &role(&def(), Some(NATIVE)), NATIVE.into()) };
    driver.send("Go on".into()).unwrap();
    let Some(Item::Json(frame)) = driver.child.read_until(Instant::now() + CONTROL_TIMEOUT) else { panic!("nothing was sent") };
    let text = frame["message"]["content"].as_str().unwrap();
    assert!(text.contains("Check tests"));
    assert_eq!(crate::noise::user_text(text), "Go on");
}

/// What a subagent thinks is not the role's.
#[test]
fn only_the_roles_own_thinking_is_told() {
    let mut driver = parser();
    let thinks = |text: &str, parent: Value| json!({"type":"assistant","parent_tool_use_id":parent,"message":{"content":[{"type":"thinking","thinking":text,"signature":"s"}]}});
    driver.frame(&thinks("Mine.", Value::Null)).unwrap();
    driver.frame(&thinks("Its.", json!("toolu_1"))).unwrap();
    let thoughts: Vec<&str> = driver.events.iter().filter_map(|event| if let DriverEvent::Thinking(text) = event { Some(text.as_str()) } else { None }).collect();
    assert_eq!(thoughts, ["Mine."]);
}

/// Claude ended a turn of its own while frag's text waited, and then says nothing more.
#[test]
fn a_turn_that_never_begins_ends_as_an_error() {
    let mut driver = parser();
    driver.send("go".into()).unwrap();
    driver.frame(&json!({"type":"result","subtype":"success","result":"The build passed.","origin":{"kind":"task-notification"}})).unwrap();
    assert!(driver.active && !driver.events.iter().any(|event| matches!(event, DriverEvent::TurnDone { .. })));
    assert!(matches!(driver.events.back(), Some(DriverEvent::TaskTurnOver)), "what it said so far is not for the user");
    driver.events.clear();
    driver.begins = Some(Instant::now());
    assert!(matches!(driver.poll().unwrap(), Some(DriverEvent::ProtocolError(_))));
    assert!(matches!(driver.poll().unwrap(), Some(DriverEvent::TurnDone { cut: true, text, .. }) if text.is_empty()));
    driver.send("again".into()).unwrap();
}

#[test]
fn task_line_lives_and_ends() -> Result<()> {
    let mut driver = parser();
    let mut recorded = frames(BG);
    for frame in recorded.by_ref().take(12) { driver.frame(&frame)?; }
    let tasks = driver.background()?;
    assert_eq!(tasks.len(), 2);
    assert!(tasks.iter().all(|task| task.running));
    assert!(tasks.iter().any(|task| task.id == "id-3" && task.title == "sleep 6; echo BG_DONE"));
    for frame in recorded { driver.frame(&frame)?; }
    assert!(driver.events.iter().any(|event| matches!(event, DriverEvent::TaskFinished { id, ok: Some(true), exit: Some(0), .. }
        if id == "id-3")));
    driver.events.clear();
    let tasks = driver.background()?;
    assert!(tasks.iter().any(|task| task.id == "id-4" && task.running));
    assert!(tasks.iter().any(|task| task.id == "id-3" && !task.running && task.ok == Some(true)));
    Ok(())
}

#[test]
fn a_plan_comes_from_claudes_own_lists() {
    let mut driver = parser();
    let call = |id: &str, name: &str, input: Value| json!({"type":"assistant","session_id":NATIVE,"message":{"content":[{"type":"tool_use","id":id,"name":name,"input":input}]}});
    let result = |id: &str, result: Value| json!({"type":"user","session_id":NATIVE,"tool_use_result":result,"message":{"content":[{"type":"tool_result","tool_use_id":id,"content":"ok"}]}});
    let todos = json!({"todos":[{"content":"server","status":"completed","activeForm":"Writing it"},{"content":"page","status":"in_progress"},{"content":"phone","status":"pending"}]});
    driver.frame(&call("a", "TodoWrite", todos.clone())).unwrap();
    assert_eq!(facts(&mut driver.events), ["server:Done page:Doing phone:Todo"]);
    // The plan of a subagent is not that of the role.
    let mut foreign = call("b", "TodoWrite", todos);
    foreign["parent_tool_use_id"] = json!("agent");
    driver.frame(&foreign).unwrap();
    assert!(facts(&mut driver.events).is_empty());

    for (id, subject) in [("1", "server"), ("2", "page")] {
        driver.frame(&call(id, "TaskCreate", json!({"subject":subject,"description":"long"}))).unwrap();
        driver.frame(&result(id, json!({"task":{"id":id,"subject":subject}}))).unwrap();
    }
    driver.frame(&call("c", "TaskUpdate", json!({"taskId":"1","status":"completed"}))).unwrap();
    driver.frame(&call("d", "TaskUpdate", json!({"taskId":"2","status":"in_progress","subject":"the page"}))).unwrap();
    driver.frame(&call("e", "TaskUpdate", json!({"taskId":"9","status":"completed"}))).unwrap();
    driver.frame(&call("f", "TaskUpdate", json!({"taskId":"1","status":"deleted"}))).unwrap();
    assert_eq!(facts(&mut driver.events), ["server:Todo", "server:Todo page:Todo", "server:Done page:Todo", "server:Done the page:Doing", "the page:Doing"]);
}

#[test]
fn the_context_is_that_of_the_roles_own_session() {
    let mut driver = parser();
    let says = |model: &str, used: u64| json!({"type":"assistant","session_id":NATIVE,"message":{"model":model,"content":[],
        "usage":{"input_tokens":3,"cache_read_input_tokens":used - 1003,"cache_creation_input_tokens":900,"output_tokens":100}}});
    driver.begin_turn();
    driver.frame(&says("claude-opus-5-6", 37_000)).unwrap();
    let mut foreign = says("claude-haiku", 9_000);
    foreign["parent_tool_use_id"] = json!("agent");
    driver.frame(&foreign).unwrap();
    // Only the end of a turn says how much fits, for every model that was used.
    driver.frame(&json!({"type":"result","subtype":"success","session_id":NATIVE,"result":"ok","modelUsage":{
        "claude-haiku":{"contextWindow":200_000},"claude-opus-5-6[1m]":{"contextWindow":1_000_000}}})).unwrap();
    assert_eq!(facts(&mut driver.events), ["37000 of None", "37000 of Some(1000000)"]);
    driver.frame(&says("claude-opus-5-6", 52_000)).unwrap();
    assert_eq!(facts(&mut driver.events), ["52000 of Some(1000000)"]);
}

#[test]
fn claude_makes_room_with_its_own_command() {
    let mut driver = echo();
    driver.make_room().unwrap();
    let Some(Item::Json(frame)) = driver.child.read_until(Instant::now() + CONTROL_TIMEOUT) else { panic!("nothing was sent") };
    assert_eq!((&frame["type"], &frame["message"]["content"]), (&json!("user"), &json!("/compact")));
    let made = |data: Value| json!({"type":"system","subtype":"compact_boundary","session_id":NATIVE,"compact_metadata":data});
    driver.frame(&made(json!({"trigger":"manual","pre_tokens":231_000,"post_tokens":40_000}))).unwrap();
    driver.frame(&made(json!({"trigger":"auto","pre_tokens":180_000}))).unwrap();
    assert_eq!(facts(&mut driver.events), ["Some(231000) to Some(40000)", "Some(180000) to None"]);
}

#[test]
fn a_plan_has_only_the_tasks_of_its_turn() {
    let mut driver = parser();
    let call = |id: &str, name: &str, input: Value| json!({"type":"assistant","session_id":NATIVE,"message":{"content":[{"type":"tool_use","id":id,"name":name,"input":input}]}});
    let create = |driver: &mut ClaudeDriver, id: &str, subject: &str| {
        driver.frame(&call(id, "TaskCreate", json!({"subject":subject}))).unwrap();
        driver.frame(&json!({"type":"user","session_id":NATIVE,"tool_use_result":{"task":{"id":id}},"message":{"content":[{"type":"tool_result","tool_use_id":id,"content":"ok"}]}})).unwrap();
    };
    let update = |driver: &mut ClaudeDriver, id: &str, status: &str| driver.frame(&call("u", "TaskUpdate", json!({"taskId":id,"status":status}))).unwrap();
    driver.begin_turn();
    // Of a process before a restart: nobody knows its text.
    update(&mut driver, "7", "completed");
    assert!(facts(&mut driver.events).is_empty());
    for (id, subject) in [("1", "server"), ("2", "page"), ("3", "phone")] { create(&mut driver, id, subject); }
    update(&mut driver, "1", "completed");
    assert_eq!(facts(&mut driver.events).last().unwrap(), "server:Done page:Todo phone:Todo");
    driver.frame(&json!({"type":"result","subtype":"success","session_id":NATIVE,"result":"ok"})).unwrap();

    driver.begin_turn();
    create(&mut driver, "4", "docs");
    update(&mut driver, "3", "in_progress");
    update(&mut driver, "1", "in_progress");
    assert_eq!(facts(&mut driver.events), ["docs:Todo", "phone:Doing docs:Todo"]);
}
