use super::*;
use crate::adapters::claude::{role_command, role_files};
use crate::crew::def::{Access, RunRule};

const NATIVE: &str = "00000000-0000-4000-8000-000000000001";
const BG: &str = include_str!("../../../../tests/fixtures/crew/task23-claude-background.jsonl");
const SUBAGENT: &str = include_str!("../../../../tests/fixtures/crew/task23-claude-subagent.jsonl");
const REQUESTS: &str = include_str!("../../../../tests/fixtures/crew/task23-claude-requests.jsonl");

fn def() -> RoleDef {
    RoleDef { agent: AgentKind::Claude, model: String::new(), effort: String::new(),
        job: String::new(), access: Access::Read, run: RunRule::OnRequest, subagents: true, lean: None }
}

fn role<'a>(def: &'a RoleDef, resume: Option<&'static str>) -> RoleStart<'a> {
    RoleStart { role: "tester", def, mode: Mode::Ask, cwd: Path::new("/project"),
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

#[test]
fn unknown_request_method_becomes_a_request_of_kind_unknown() {
    let mut driver = parser();
    driver.frame(&json!({"type":"control_request","request_id":"new","request":{"subtype":"future"}})).unwrap();
    assert!(matches!(driver.events.pop_front(), Some(DriverEvent::Request { id, request })
        if id == "new" && request.kind == OwnedKind::Unknown));
    driver.frame(&json!({"type":"control_request","request_id":"new","request":{"subtype":"future"}})).unwrap();
    assert!(matches!(driver.poll().unwrap(), Some(DriverEvent::ProtocolError(_))));
}

#[test]
fn an_unknown_request_is_never_accepted() {
    let mut driver = parser();
    driver.child = JsonChild::spawn(&mut Command::new("cat")).unwrap();
    driver.frame(&json!({"type":"control_request","request_id":"new","request":{"subtype":"future"}})).unwrap();
    driver.decide(&"new".into(), Decision::Allow).unwrap();
    let Some(Item::Json(reply)) = driver.child.read_until(Instant::now() + CONTROL_TIMEOUT) else { panic!("no reply") };
    assert_eq!((&reply["response"]["request_id"], &reply["response"]["subtype"]), (&json!("new"), &json!("error")));
    assert!(matches!(driver.events.back(), Some(DriverEvent::Refused { .. })));
}

#[test]
fn requests_preserve_command_folder_files_and_mcp_identity() {
    let mut driver = parser();
    for frame in frames(REQUESTS) { driver.frame(&frame).unwrap(); }
    let requests: Vec<_> = driver.events.iter().filter_map(|event|
        if let DriverEvent::Request { request, .. } = event { Some(request) } else { None }).collect();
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
        if let DriverEvent::CommandEnd { line, exit, .. } = event { Some((line.as_str(), *exit)) } else { None }).collect();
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
    driver.send(TurnInput { text: "start tasks".into() }).unwrap();
    for frame in frames(BG) { driver.frame(&frame).unwrap(); }
    let turns: Vec<_> = driver.events.iter().filter_map(|e| match e {
        DriverEvent::TurnStarted => Some("start"), DriverEvent::TurnDone { .. } => Some("done"), _ => None,
    }).collect();
    assert_eq!(turns, vec!["start", "done", "start", "done"]);
    let counts: Vec<_> = driver.events.iter().filter_map(|e| match e {
        DriverEvent::Usage { new, cached, out } => Some((*new, *cached, *out)), _ => None,
    }).collect();
    assert_eq!(counts, vec![(22059, 43141, 275), (435, 35379, 68)]);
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
fn a_result_ends_a_turn_once() {
    let mut driver = parser();
    let result = json!({"type":"result","subtype":"success","result":"done"});
    driver.send(TurnInput { text: "go".into() }).unwrap();
    driver.frame(&result).unwrap();
    driver.frame(&result).unwrap();
    assert!(matches!(driver.events.make_contiguous(),
        [DriverEvent::TurnStarted, DriverEvent::TurnDone { .. }, DriverEvent::ProtocolError(_)]));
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
            "--permission-prompts", "host", "--permission-prompt-tool", "stdio", "--permission-mode", "manual"];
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
        case $line in *'"subtype":"interrupt"'*)
            success
            printf '%s\n' '{"type":"result","subtype":"error_during_execution","is_error":true}'
        esac
    done
"#;

fn launch_stub(home: &Path, resume: Option<&'static str>) -> ClaudeDriver {
    let mut command = Command::new("sh");
    command.current_dir(home).args(["-c", STUB, "stub"]);
    let servers = RoleServers { program: "/tool/frag".into() };
    ClaudeDriver::launch(command, &role(&def(), resume), servers, &Paths::with_home(home)).unwrap()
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
    driver.send(TurnInput { text: "tag it".into() }).unwrap();
    driver.frame(&frames(REQUESTS).nth(2).unwrap()).unwrap();
    driver.events.clear();
    driver.interrupt().unwrap();
    let end = Instant::now() + Duration::from_secs(2);
    let mut events = Vec::new();
    while !matches!(events.last(), Some(DriverEvent::TurnDone { .. })) {
        assert!(Instant::now() < end, "{events:?}");
        events.extend(driver.poll().unwrap());
    }
    assert!(matches!(&events[..], [DriverEvent::PermissionCancelled { id }, DriverEvent::TurnDone { .. }] if id == "id-4"), "{events:?}");
    let writes = std::fs::read_to_string(home.path().join("writes")).unwrap();
    let sent: Vec<Value> = frames(&writes).collect();
    assert_eq!((&sent[1]["response"]["request_id"], &sent[1]["response"]["response"]["behavior"]), (&json!("id-4"), &json!("deny")));
    assert_eq!(sent[2]["request"]["subtype"], "interrupt");
}

#[test]
fn malformed_sdk_callback_is_reported_as_unknown() {
    let mut driver = parser();
    driver.frame(&json!({"type":"control_request","request_id":"broken",
        "request":{"subtype":"hook_callback","input":null}})).unwrap();
    assert!(matches!(driver.poll().unwrap(), Some(DriverEvent::Request { id, request })
        if id == "broken" && request.kind == OwnedKind::Unknown));
    assert!(matches!(driver.poll().unwrap(), Some(DriverEvent::ProtocolError(_))));
}

#[test]
fn stdio_roundtrip_sends_sdk_ask_and_denial_reason() {
    let project = tempfile::tempdir().unwrap();
    let mut command = Command::new("sh");
    let script = r#"
        IFS= read -r init || exit 1
        id=$(printf '%s\n' "$init" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
        printf '{"type":"control_response","response":{"request_id":"%s","subtype":"success","response":{"commands":[{"name":"checks","description":"Run checks"}]}}}\n' "$id"
        IFS= read -r turn || exit 2
        cat fixture
        IFS= read -r hook || exit 3
        IFS= read -r decision || exit 4
        printf '%s\n' "$init" "$turn" "$hook" "$decision" > writes
        printf '%s\n' '{"type":"result","subtype":"success","result":"finished"}'
    "#;
    command.current_dir(project.path()).args(["-c", script]);
    let input = REQUESTS.lines().take(2).collect::<Vec<_>>().join("\n") + "\n";
    std::fs::write(project.path().join("fixture"), input).unwrap();
    let servers = RoleServers { program: "/tool/frag".into() };
    let mut driver = ClaudeDriver::launch(command, &role(&def(), Some(NATIVE)), servers, &Paths::with_home(project.path())).unwrap();
    assert_eq!(driver.commands().unwrap(), [AgentCommand { name: "checks".into(), about: "Run checks".into() }]);
    driver.run_command("checks", "alpha beta").unwrap();
    let end = Instant::now() + Duration::from_secs(2);
    let mut refusals = 0;
    loop {
        assert!(Instant::now() < end, "stub did not finish turn");
        match driver.poll().unwrap() {
            Some(DriverEvent::Request { id, request }) => {
                assert_eq!(request.kind, OwnedKind::Command("git tag cb-ask".into()));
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
