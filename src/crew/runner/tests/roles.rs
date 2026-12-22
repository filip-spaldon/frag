use super::*;

fn set(name: &str, role: Option<RoleDef>) -> Command { Command::SetRole { name: name.into(), role } }

#[test]
fn another_agent_gets_a_new_session_with_a_seed() {
    let mut crew = Crew::new();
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
fn a_role_that_works_cannot_change() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "wait"), give("planner", "plan it")]);
    crew.agents.turn("executor", [Step::Wait]);
    crew.say("go");
    let role = crew_without_checks(Mode::Auto).roles.remove("executor");
    assert!(crew.refused(set("executor", role)).contains("works"));
    assert!(crew.refused(set("executor", None)).contains("works"));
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

#[test]
fn a_slash_command_is_a_turn_of_the_coordinator() {
    let mut crew = Crew::new();
    let review = || Command::RunCommand { name: "review".into(), args: "lib.rs".into() };
    crew.agents.turn(COORDINATOR, [give("executor", "fix it"), done("")]);
    crew.agents.turn("executor", [Step::Wait]);
    assert_eq!(crew.tell(review()), State::Works);
    assert_eq!(crew.agents.sent(COORDINATOR), ["/review lib.rs"]);
    assert_eq!(crew.jobs(), 1);
    assert!(crew.refused(review()).contains("works"));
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
