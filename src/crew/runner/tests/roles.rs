use super::*;

fn set(name: &str, role: Option<RoleDef>) -> Command { Command::SetRole { name: name.into(), role } }

#[test]
fn another_agent_gets_a_new_session_with_a_seed() {
    let mut crew = Crew::with(crew_without_checks(Mode::Edits));
    let line = || command("cargo install --path .");
    crew.agents.turn(COORDINATOR, [give("executor", "install it")]);
    crew.agents.turn("executor", [Step::Ask(line(), vec![report("done", "Installed 1.0."), done("")])]);
    crew.agents.turn(COORDINATOR, [done("ok")]);
    crew.say("install it");
    crew.allow(Scope::Crew);
    let codex = crew_without_checks(Mode::Auto).roles.remove("executor").unwrap();
    crew.tell(set("executor", Some(RoleDef { agent: AgentKind::Claude, ..codex })));
    crew.agents.turn(COORDINATOR, [give("executor", "and again")]);
    crew.agents.turn("executor", [Step::Ask(line(), vec![]), report("done", "ok"), done("")]);
    crew.agents.turn(COORDINATOR, [done("ok")]);
    assert_eq!(crew.say("again"), State::NeedsYou, "the answer was for the other agent");
    let last = crew.agents.world().started.last().cloned().unwrap();
    assert_eq!((last.role.as_str(), last.def.agent, last.resume), ("executor", AgentKind::Claude, None));
    let sent = crew.agents.sent("executor");
    assert!(sent[1].contains("Installed 1.0.") && sent[1].contains("and again"), "{}", sent[1]);
    assert!(!sent[0].contains("session"), "{}", sent[0]);
}

#[test]
fn another_model_keeps_the_session() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [done("ok")]);
    crew.agents.turn(COORDINATOR, [done("ok")]);
    crew.say("hello");
    let lead = crew_without_checks(Mode::Auto).roles.remove(COORDINATOR).unwrap();
    crew.tell(set(COORDINATOR, Some(RoleDef { model: "small".into(), ..lead })));
    crew.say("and now?");
    let world = crew.agents.world();
    assert_eq!(world.started[1].def.model, "small");
    assert!(world.started[1].resume.is_some());
    assert_eq!(world.sent[1].1.text, "and now?");
}

#[test]
fn a_role_that_works_changes_after_its_work() {
    let mut crew = Crew::new();
    let codex = crew_without_checks(Mode::Auto).roles.remove("executor").unwrap();
    let claude = RoleDef { agent: AgentKind::Claude, model: "opus".into(), ..codex.clone() };
    crew.agents.turn(COORDINATOR, [give("executor", "first"), give("executor", "second")]);
    crew.agents.turn("executor", [Step::Ask(command("cargo install x"), vec![report("done", "One."), done("")])]);
    crew.agents.turn("executor", [report("done", "Two."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Both.")]);
    assert_eq!(crew.say("go"), State::NeedsYou);
    // The last word counts.
    crew.tell(set("executor", None));
    crew.tell(set("executor", Some(claude.clone())));
    let view = crate::crew::view::View::open(&crew.store, &crew.session).unwrap();
    assert_eq!((&view.def.roles["executor"], &view.next_roles["executor"]), (&codex, &Some(claude.clone())));
    assert_eq!(crew.agents.world().started.iter().filter(|start| start.role == "executor").count(), 1);
    assert_eq!(crew.allow(Scope::Once), State::Idle);
    let agents: Vec<_> = crew.agents.world().started.iter().filter(|start| start.role == "executor").map(|start| (start.def.agent, start.def.model.clone())).collect();
    assert_eq!(agents, [(AgentKind::Codex, String::new()), (AgentKind::Claude, "opus".into())]);
    assert_eq!([crew.job(1).state, crew.job(2).state], [JobState::Done, JobState::Done]);
    let view = crate::crew::view::View::open(&crew.store, &crew.session).unwrap();
    assert!(view.def.roles["executor"] == claude && view.next_roles.is_empty());
}

#[test]
fn a_change_back_while_the_role_works_changes_nothing() {
    let mut crew = Crew::new();
    let codex = crew_without_checks(Mode::Auto).roles.remove("executor").unwrap();
    crew.agents.turn(COORDINATOR, [give("executor", "first")]);
    crew.agents.turn("executor", [Step::Wait]);
    crew.say("go");
    crew.tell(set("executor", None));
    crew.tell(set("executor", Some(codex)));
    crew.tell(Command::Stop);
    let view = crate::crew::view::View::open(&crew.store, &crew.session).unwrap();
    assert!(view.def.roles.contains_key("executor") && view.next_roles.is_empty() && view.off_roles.is_empty());
}

#[test]
fn a_change_that_waits_outlives_a_restart() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "first")]);
    crew.agents.turn("executor", [Step::Wait]);
    crew.say("go");
    crew.tell(set("executor", None));
    crew.restore();
    crew.run();
    let view = crate::crew::view::View::open(&crew.store, &crew.session).unwrap();
    assert!(!view.def.roles.contains_key("executor") && view.off_roles.contains_key("executor") && view.next_roles.is_empty());
    assert_eq!(crew.job(1).state, JobState::Partial);
}

#[test]
fn a_role_changes_once_its_background_task_has_ended() {
    let task = |running| BackgroundTask { id: "b1".into(), title: "npm run dev".into(), running, ok: Some(true) };
    let changed = || Step::Event(DriverEvent::BackgroundChanged);
    let mut crew = Crew::new();
    crew.agents.world().tasks.insert("executor".into(), vec![task(true)]);
    crew.agents.turn(COORDINATOR, [give("executor", "start it")]);
    crew.agents.turn("executor", [changed(), report("done", "It runs."), done("")]);
    crew.agents.turn(COORDINATOR, [done("It runs.")]);
    crew.say("go");
    crew.tell(set("executor", None));
    assert!(crew.texts(Kind::Notice).iter().any(|text| text.contains("executor changes") && text.contains("npm run dev")));
    let on = |crew: &Crew| db::load(&crew.store.conn, &crew.session).unwrap().def.roles.contains_key("executor");
    assert!(on(&crew));
    crew.tell(Command::StopTask { role: "executor".into(), task: "b1".into() });
    assert!(!on(&crew));
}

#[test]
fn a_role_to_be_turned_off_ends_the_job_that_waited_for_a_task() {
    let task = |running| BackgroundTask { id: "b1".into(), title: "cargo test".into(), running, ok: Some(true) };
    let changed = || Step::Event(DriverEvent::BackgroundChanged);
    let waits = json!({"status":"partial","did":"Started the tests.","why":"they run","waits_for":["b1"]});
    let mut crew = Crew::new();
    crew.agents.world().tasks.insert("executor".into(), vec![task(true)]);
    let agents = crew.agents.clone();
    let end = Step::Do(Box::new(move || { agents.world().tasks.insert("executor".into(), vec![task(false)]); }));
    crew.agents.turn(COORDINATOR, [Step::Ask(command("cargo install x"), vec![give("executor", "test it"), done("")])]);
    crew.agents.turn("executor", [changed(), Step::Ask(command("cargo install y"), vec![Step::Call("crew_report", waits), done(""), end, changed()])]);
    crew.agents.turn("executor", [report("done", "Tests passed."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Passed.")]);
    crew.say("go");
    crew.allow(Scope::Once);
    crew.tell(set("executor", None));
    assert_eq!(crew.allow(Scope::Once), State::Idle);
    assert_eq!((crew.job(1).state, crew.answers()), (JobState::Done, vec!["Passed.".to_owned()]));
    assert!(!db::load(&crew.store.conn, &crew.session).unwrap().def.roles.contains_key("executor"));
}

#[test]
fn turned_off_and_on_a_role_keeps_what_the_user_wanted_last() {
    let mut crew = Crew::new();
    let codex = crew_without_checks(Mode::Auto).roles.remove("executor").unwrap();
    let claude = RoleDef { agent: AgentKind::Claude, model: "opus".into(), ..codex };
    crew.agents.turn(COORDINATOR, [give("executor", "first")]);
    crew.agents.turn("executor", [Step::Wait]);
    crew.say("go");
    crew.tell(set("executor", Some(claude.clone())));
    crew.tell(set("executor", None));
    crew.tell(Command::Stop);
    let view = crate::crew::view::View::open(&crew.store, &crew.session).unwrap();
    assert!(!view.def.roles.contains_key("executor"));
    assert_eq!(view.off_roles["executor"], claude);
}

#[test]
fn a_role_turned_off_can_be_turned_on_again_as_it_was() {
    let mut crew = Crew::new();
    let planner = crew_without_checks(Mode::Auto).roles.remove("planner").unwrap();
    crew.tell(set("planner", None));
    let view = crate::crew::view::View::open(&crew.store, &crew.session).unwrap();
    assert_eq!(view.off_roles["planner"], planner);
    crew.tell(set("planner", Some(view.off_roles["planner"].clone())));
    let view = crate::crew::view::View::open(&crew.store, &crew.session).unwrap();
    assert!(view.def.roles["planner"] == planner && view.off_roles.is_empty());
}

#[test]
fn a_role_that_is_turned_off_gives_its_job_back() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "wait"), give("planner", "plan it")]);
    crew.agents.turn("executor", [Step::Wait]);
    crew.say("go");
    assert!(crew.refused(set(COORDINATOR, None)).contains("coordinator"));
    assert!(crew.refused(set("nobody", None)).contains("nobody"));
    // Its waiting job goes back to the Coordinator.
    crew.tell(set("planner", None));
    assert_eq!(crew.job(2).state, JobState::Stopped);
    crew.tell(Command::Stop);
    crew.agents.turn(COORDINATOR, [done("ok")]);
    crew.say("what now?");
    let text = crew.agents.sent(COORDINATOR).pop().unwrap();
    assert!(text.contains("planner") && text.contains("plan it"), "{text}");
    // The Coordinator learns which roles there are.
    assert!(!crew.agents.world().started.last().unwrap().prompt.contains("- planner"));
}

#[test]
fn a_job_for_a_role_that_was_turned_off_meanwhile_is_not_given() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("planner", "plan it"), Step::Ask(command("cargo install x"), vec![done("ok")])]);
    crew.say("plan it");
    crew.tell(set("planner", None));
    crew.agents.turn(COORDINATOR, [done("I plan it myself.")]);
    crew.allow(Scope::Once);
    assert_eq!(crew.jobs(), 0);
    crew.say("what now?");
    assert!(crew.agents.sent(COORDINATOR)[1].contains("plan it"));
}

#[test]
fn a_new_role_checks_the_next_changes() {
    let mut crew = Crew::new();
    let tester = CrewDef::built_in().roles.remove("tester");
    crew.tell(set("tester", tester));
    crew.agents.turn(COORDINATOR, [give("executor", "add it")]);
    crew.agents.turn("executor", [crew.writes("lib.rs", "// two\n"), report("done", "Added."), done("")]);
    let sneaky = [crew.writes("lib.rs", "// three\n"), crew.writes("tests/one.rs", "// two\n")];
    crew.agents.turn("tester", sneaky.into_iter().chain([report("done", "Passed."), done("")]));
    crew.agents.turn(COORDINATOR, [done("ok")]);
    assert_eq!(crew.say("add it"), State::Idle);
    let item = format!("tester: may only change tests, but changed {}", crew.project.join("lib.rs").display());
    assert!(crew.agents.sent(COORDINATOR)[1].contains(&item));
    assert_eq!(crew.open_items(), [item]);
}

/// Outside the project the rule about tests says nothing: its own check or the user has let it through.
#[test]
fn a_tester_may_make_helpers_outside_the_project() {
    let mut crew = Crew::new();
    crew.tell(set("tester", CrewDef::built_in().roles.remove("tester").unwrap().into()));
    let helper = crew.paths.home.join("Work/live/p1.sh");
    std::fs::create_dir_all(helper.parent().unwrap()).unwrap();
    crew.agents.turn(COORDINATOR, [give("tester", "test it")]);
    crew.agents.turn("tester", [Step::Ask(OwnedKind::Edit(vec![helper.clone()]), vec![crew.writes(&helper, "ls\n"), changed(&helper), report("done", "Passed."), done("")])]);
    crew.agents.turn(COORDINATOR, [done("ok")]);
    assert_eq!(crew.say("test it"), State::Idle);
    assert_eq!(crew.open_items(), Vec::<String>::new());
    assert!(crew.agents.sent(COORDINATOR)[1].contains(&format!("files written outside git:\n- {}", helper.display())));
}

#[test]
fn a_slash_command_is_a_turn_of_the_coordinator() {
    let mut crew = Crew::new();
    let review = || Command::RunCommand { name: "review".into(), args: "lib.rs".into(), typed: None };
    crew.agents.turn(COORDINATOR, [give("executor", "fix it"), done("")]);
    crew.agents.turn("executor", [Step::Wait]);
    assert_eq!(crew.tell(review()), State::Works);
    assert_eq!(crew.agents.sent(COORDINATOR), ["/review lib.rs"]);
    assert_eq!(crew.jobs(), 1);
    assert!(crew.refused(review()).contains("works"));
}

#[test]
fn a_command_of_the_agent_runs_in_the_coordinator_session() {
    use crate::crew::commands::{Skills, discover_skills};
    use crate::crew::view::View;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    // Wait for a real child-process stub to finish its turn (Crew::run does not sleep on async stdio).
    let tell_stub = |crew: &mut Crew, command: Command| -> State {
        let id = db::send(&crew.store.conn, &crew.session, &command).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let progress = crew.runner.as_mut().unwrap().step().unwrap();
            if let Progress::Rests(state) = progress && state != State::Works {
                assert_eq!(db::fate(&crew.store.conn, id).unwrap(), Fate::Applied, "{command:?}");
                return state;
            }
            assert!(Instant::now() < deadline, "stub turn did not finish");
            if matches!(progress, Progress::Rests(_)) { std::thread::sleep(Duration::from_millis(5)); }
        }
    };

    // 1. Claude (S7): initialize lists commands; one runs as "/name args" user message in Coordinator only.
    {
        let mut def = crew_without_checks(Mode::Auto);
        def.roles.get_mut(COORDINATOR).unwrap().agent = AgentKind::Claude;
        let mut crew = Crew::with(def);
        fs::write(crew.project.join("plan.md"), "").unwrap();
        let log_file = crew.project.join("claude-wire.jsonl");
        let log_out = log_file.clone();
        let paths = crew.paths.clone();
        let non_coord = Arc::new(AtomicUsize::new(0));
        let non_coord_hit = non_coord.clone();
        crew.runner.as_mut().unwrap().start = Box::new(move |role| {
            if role.role != COORDINATOR { non_coord_hit.fetch_add(1, Ordering::Relaxed); anyhow::bail!("unexpected role"); }
            let mut cmd = Program::new("sh");
            cmd.current_dir(role.cwd).args(["-c", r#"
                IFS= read -r init || exit 1
                id=$(printf '%s\n' "$init" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
                printf '{"type":"control_response","response":{"request_id":"%s","subtype":"success","response":{"commands":[{"name":"spike-command","description":"Claude spike","source":"user"},{"name":"stop","description":"Clashing command","source":"user"}]}}}\n' "$id"
                while IFS= read -r line; do
                    printf '%s\n' "$line" >> "$WIRE_LOG"
                    printf '{"type":"result","subtype":"success","result":"claude-ok"}\n'
                done
            "#]).env("WIRE_LOG", &log_out);
            agents::start_with(cmd, &role, &paths)
        });

        let skills = Skills::from_protocol(vec![
            agents::AgentCommand { name: "spike-command".into(), about: "Claude spike".into(), skill: false },
            agents::AgentCommand { name: "stop".into(), about: "Clashing command".into(), skill: false },
        ]);
        let cmd1 = Command::RunCommand { name: "spike-command".into(), args: "ALPHA @plan.md".into(), typed: Some("/spike-command ALPHA @plan.md".into()) };
        assert_eq!(tell_stub(&mut crew, cmd1), State::Idle);
        // Live protocol list from running Coordinator driver.
        assert_eq!(crew.runner.as_mut().unwrap().coordinator_skills(), skills);
        let cmd2 = Command::RunCommand { name: "stop".into(), args: "now".into(), typed: Some("/skill:stop   now".into()) };
        assert_eq!(tell_stub(&mut crew, cmd2), State::Idle);

        assert_eq!(non_coord.load(Ordering::Relaxed), 0, "no other role started");
        assert_eq!(crew.texts(Kind::User), ["/spike-command ALPHA @plan.md", "/skill:stop   now"]);
        assert_eq!(crew.answers(), ["claude-ok", "claude-ok"]);
        let view = View::open(&crew.store, &crew.session).unwrap();
        assert_eq!(view.turns[1].messages[0].text, "/skill:stop   now");

        let wire: Vec<serde_json::Value> = fs::read_to_string(&log_file).unwrap()
            .lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        // What an `@` means stands behind the command.
        let sent = wire[0]["message"]["content"].as_str().unwrap();
        assert!(sent.starts_with("/spike-command ALPHA @plan.md\n\n<frag-note>\nPaths") && sent.contains(&crew.project.join("plan.md").display().to_string()), "{sent}");
        assert_eq!(wire[1]["message"]["content"], "/stop now");
    }

    // 2. Codex: skills/list tells the skills; its one command is a review, in Coordinator only.
    {
        let mut def = crew_without_checks(Mode::Auto);
        def.roles.get_mut(COORDINATOR).unwrap().agent = AgentKind::Codex;
        let mut crew = Crew::with(def);
        let skill_path = crew.project.join(".agents/skills/spike-skill/SKILL.md");
        fs::create_dir_all(skill_path.parent().unwrap()).unwrap();
        fs::write(&skill_path, "---\nname: spike-skill\ndescription: Codex spike\n---\n").unwrap();
        let log_file = crew.project.join("codex-wire.jsonl");
        let log_out = log_file.clone();
        let skill_env = skill_path.to_string_lossy().into_owned();
        let paths = crew.paths.clone();
        let non_coord = Arc::new(AtomicUsize::new(0));
        let non_coord_hit = non_coord.clone();
        crew.runner.as_mut().unwrap().start = Box::new(move |role| {
            if role.role != COORDINATOR { non_coord_hit.fetch_add(1, Ordering::Relaxed); anyhow::bail!("unexpected role"); }
            let mut cmd = Program::new("sh");
            cmd.current_dir(role.cwd).args(["-c", r#"
                while IFS= read -r line; do
                    printf '%s\n' "$line" >> "$WIRE_LOG"
                    id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                    case "$line" in
                        *'"method":"initialize"'*) printf '{"id":%s,"result":{}}\n' "$id" ;;
                        *'"method":"config/read"'*) printf '{"id":%s,"result":{"config":{}}}\n' "$id" ;;
                        *'"method":"thread/start"'*) printf '{"id":%s,"result":{"thread":{"id":"codex-coord"}}}\n' "$id" ;;
                        *'"method":"thread/name/set"'*) printf '{"id":%s,"result":{}}\n' "$id" ;;
                        *'"method":"thread/backgroundTerminals/list"'*) printf '{"id":%s,"result":{"data":[]}}\n' "$id" ;;
                        *'"method":"skills/list"'*) printf '{"id":%s,"result":{"data":[{"cwd":"%s","skills":[{"name":"spike-skill","description":"Codex spike","path":"%s","scope":"repo","enabled":true}]}]}}\n' "$id" "$PWD" "$SKILL_PATH" ;;
                        *'"method":"review/start"'*)
                            printf '{"id":%s,"result":{"turn":{"id":"turn-1"}}}\n' "$id"
                            printf '{"method":"turn/started","params":{"threadId":"codex-coord","turn":{"id":"turn-2","rootTurnId":"turn-1"}}}\n'
                            printf '{"method":"item/completed","params":{"threadId":"codex-coord","item":{"type":"agentMessage","id":"m1","text":"codex-ok"}}}\n'
                            printf '{"method":"turn/completed","params":{"threadId":"codex-coord","turn":{"id":"turn-1","status":"completed","items":[]}}}\n'
                            ;;
                    esac
                done
            "#]).env("WIRE_LOG", &log_out).env("SKILL_PATH", &skill_env);
            agents::start_with(cmd, &role, &paths)
        });

        let skills = discover_skills(&crew.paths, AgentKind::Codex, &crew.project);
        assert_eq!(crew.runner.as_mut().unwrap().coordinator_skills(), skills);
        let cmd = Command::RunCommand { name: "review".into(), args: "ALPHA BETA".into(), typed: Some("/review ALPHA BETA".into()) };
        assert_eq!(tell_stub(&mut crew, cmd), State::Idle);
        // After launch, live skills/list is queried via Codex protocol.
        let live = crew.runner.as_mut().unwrap().coordinator_skills();
        assert_eq!(live.list().iter().map(|known| (known.name.as_str(), known.skill)).collect::<Vec<_>>(), [("review", false), ("spike-skill", true)]);

        assert_eq!(non_coord.load(Ordering::Relaxed), 0, "no other role started");
        assert_eq!(crew.texts(Kind::User), ["/review ALPHA BETA"]);
        assert_eq!(crew.answers(), ["codex-ok"]);

        let wire: Vec<serde_json::Value> = fs::read_to_string(&log_file).unwrap()
            .lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let start = wire.iter().find(|f| f["method"] == "review/start").expect("review/start");
        assert_eq!(start["params"]["target"], json!({"type":"custom","instructions":"ALPHA BETA"}));
    }

    // 3. Agy (S7): available_commands_update lists commands; session/prompt sends "/name args" in Coordinator only.
    {
        let mut def = crew_without_checks(Mode::Auto);
        def.roles.get_mut(COORDINATOR).unwrap().agent = AgentKind::Agy;
        let mut crew = Crew::with(def);
        let log_file = crew.project.join("agy-wire.jsonl");
        let log_out = log_file.clone();
        let paths = crew.paths.clone();
        let non_coord = Arc::new(AtomicUsize::new(0));
        let non_coord_hit = non_coord.clone();
        crew.runner.as_mut().unwrap().start = Box::new(move |role| {
            if role.role != COORDINATOR { non_coord_hit.fetch_add(1, Ordering::Relaxed); anyhow::bail!("unexpected role"); }
            let mut cmd = Program::new("sh");
            cmd.current_dir(role.cwd).args(["-c", r#"
                while IFS= read -r line; do
                    printf '%s\n' "$line" >> "$WIRE_LOG"
                    id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                    case "$line" in
                        *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{}}}\n' "$id" ;;
                        *'"method":"session/new"'*)
                            printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"6bbadc53-3b21-47a6-80b6-1d775338254b","update":{"sessionUpdate":"available_commands_update","availableCommands":[{"name":"spikeskill","description":"Agy spike"}]}}}\n'
                            printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"6bbadc53-3b21-47a6-80b6-1d775338254b","configOptions":[{"id":"mode","currentValue":"default"}]}}\n' "$id"
                            ;;
                        *'"method":"session/set_config_option"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"configOptions":[{"id":"mode","currentValue":"auto"}]}}\n' "$id" ;;
                        *'"method":"session/prompt"'*)
                            printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"6bbadc53-3b21-47a6-80b6-1d775338254b","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"agy-ok"}}}}\n'
                            printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
                            ;;
                    esac
                done
            "#]).env("WIRE_LOG", &log_out);
            agents::start_with(cmd, &role, &paths)
        });

        let skills = Skills::from_protocol(vec![
            agents::AgentCommand { name: "spikeskill".into(), about: "Agy spike".into(), skill: false },
        ]);
        let cmd = Command::RunCommand { name: "spikeskill".into(), args: "ALPHA BETA".into(), typed: Some("/spikeskill ALPHA BETA".into()) };
        assert_eq!(tell_stub(&mut crew, cmd), State::Idle);
        assert_eq!(crew.runner.as_mut().unwrap().coordinator_skills(), skills);

        assert_eq!(non_coord.load(Ordering::Relaxed), 0, "no other role started");
        assert_eq!(crew.texts(Kind::User), ["/spikeskill ALPHA BETA"]);
        assert_eq!(crew.answers(), ["agy-ok"]);

        let wire: Vec<serde_json::Value> = fs::read_to_string(&log_file).unwrap()
            .lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let prompt = wire.iter().find(|f| f["method"] == "session/prompt").expect("session/prompt");
        assert_eq!(prompt["params"]["prompt"], json!([{"type":"text","text":"/spikeskill ALPHA BETA"}]));
    }
}

#[test]
fn runner_publishes_live_protocol_skills_and_clears_on_close() {
    use std::time::{Duration, Instant};

    let mut def = crew_without_checks(Mode::Auto);
    def.roles.get_mut(COORDINATOR).unwrap().agent = AgentKind::Agy;
    let mut crew = Crew::with(def);
    let skill = crew.project.join(".agents/skills/notes/SKILL.md");
    fs::create_dir_all(skill.parent().unwrap()).unwrap();
    fs::write(&skill, "---\nname: notes\ndescription: Of the project.\n---\n").unwrap();
    let paths = crew.paths.clone();
    crew.runner.as_mut().unwrap().start = Box::new(move |role| {
        let mut cmd = Program::new("sh");
        cmd.current_dir(role.cwd).args(["-c", r#"
            while IFS= read -r line; do
                id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                case "$line" in
                    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{}}}\n' "$id" ;;
                    *'"method":"session/new"'*)
                        printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"6bbadc53-3b21-47a6-80b6-1d775338254b","update":{"sessionUpdate":"available_commands_update","availableCommands":[{"name":"grill-me","description":"Interview to align on a plan."}]}}}\n'
                        printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"6bbadc53-3b21-47a6-80b6-1d775338254b","configOptions":[{"id":"mode","currentValue":"default"}]}}\n' "$id"
                        ;;
                    *'"method":"session/set_config_option"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"configOptions":[{"id":"mode","currentValue":"auto"}]}}\n' "$id" ;;
                    *'"method":"session/prompt"'*)
                        printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"6bbadc53-3b21-47a6-80b6-1d775338254b","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"aligned"}}}}\n'
                        printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
                        ;;
                esac
            done
        "#]);
        agents::start_with(cmd, &role, &paths)
    });

    // Before Coordinator starts: no protocol skills in runtime_json.
    assert!(db::load(&crew.store.conn, &crew.session).unwrap().runtime["coordinator_commands"].is_null());

    // Run built-in /grill-me: Coordinator starts and publishes live protocol skills in runtime_json.
    let id = db::send(&crew.store.conn, &crew.session, &Command::RunCommand {
        name: "grill-me".into(), args: String::new(), typed: Some("/grill-me".into()),
    }).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let progress = crew.runner.as_mut().unwrap().step().unwrap();
        if let Progress::Rests(state) = progress && state != State::Works { break; }
        assert!(Instant::now() < deadline);
        if matches!(progress, Progress::Rests(_)) { std::thread::sleep(Duration::from_millis(5)); }
    }
    assert_eq!(db::fate(&crew.store.conn, id).unwrap(), Fate::Applied);
    let published = db::load(&crew.store.conn, &crew.session).unwrap().runtime["coordinator_commands"].clone();
    assert_eq!(published, json!([{"name":"grill-me","about":"Interview to align on a plan."}, {"name":"notes","about":"Of the project.","skill":true}]));

    // Ending the Coordinator clears coordinator_commands from runtime_json.
    assert_eq!(crew.tell(Command::Finish), State::Done);
    assert!(db::load(&crew.store.conn, &crew.session).unwrap().runtime["coordinator_commands"].is_null());
}

#[test]
fn a_background_task_ends_with_a_notice() {
    let mut crew = Crew::new();
    crew.agents.world().tasks.insert(COORDINATOR.into(),
        vec![BackgroundTask { id: "b1".into(), title: "npm run dev".into(), running: true, ok: None }]);
    crew.agents.turn(COORDINATOR, [Step::Event(DriverEvent::BackgroundChanged), done("It runs.")]);
    crew.agents.turn(COORDINATOR, [done("ok")]);
    crew.say("start the server");
    assert!(crew.refused(Command::StopTask { role: COORDINATOR.into(), task: "b2".into() }).contains("b2"));
    crew.tell(Command::StopTask { role: COORDINATOR.into(), task: "b1".into() });
    assert!(crew.texts(Kind::Notice).iter().any(|text| text.contains("npm run dev")));
    crew.say("thanks");
    assert!(crew.agents.sent(COORDINATOR)[1].contains("npm run dev"));
}

#[test]
fn subagent_tokens_count_to_the_role() {
    use crate::crew::Tokens;

    let mut crew = Crew::new();
    let parent = Tokens { new: 40_000, cached: 900_000, out: 1_000 };
    let child = Tokens { new: 100, cached: 400, out: 20 };
    crew.agents.turn(COORDINATOR, [give("executor", "first"), give("executor", "second")]);
    crew.agents.turn("executor", [
        Step::Event(DriverEvent::SubagentStarted { native_id: "child".into(), name: "search".into() }),
        Step::Event(DriverEvent::SubagentEnded { native_id: "child".into(), ok: Some(true), tokens: None }),
        Step::Event(parent.into()),
        report("done", "First."), done(""),
    ]);
    // The provider can report a child's counters after the parent ended and the same role moved on.
    crew.agents.turn("executor", [
        Step::Event(DriverEvent::SubagentUsage { native_id: "child".into(), tokens: child }),
        Step::Event(parent.into()),
        report("done", "Second."), done(""),
    ]);
    crew.agents.turn(COORDINATOR, [done("Done.")]);
    crew.say("do both");
    let mut first = parent;
    first += child;
    assert_eq!(crew.job(1).seen.tokens, first);
    assert_eq!(crew.job(2).seen.tokens, parent);
    let role: (i64, i64, i64) = crew.store.conn.query_row(
        "SELECT tokens_new,tokens_cached,tokens_out FROM crew_roles WHERE session_id=?1 AND role='executor'",
        [&crew.session], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
    assert_eq!(role, ((first.new + parent.new) as i64, (first.cached + parent.cached) as i64, (first.out + parent.out) as i64));
}
