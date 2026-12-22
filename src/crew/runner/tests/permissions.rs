use super::*;

/// The user's case: the crew could not install frag, and made a job of it.
#[test]
fn install_asks_and_then_runs() {
    let line = "cargo install --offline --locked --path .";
    let mut crew = Crew::with(CrewDef::built_in());
    crew.agents.turn(COORDINATOR, [Step::Ask(command(line), vec![ended(line, 0, ""), done("Nainstalovane.")])]);
    assert_eq!(crew.say("naistaluj to"), State::NeedsYou);
    let (_, role, what) = crew.card();
    assert_eq!((role.as_str(), what.as_str()), (COORDINATOR, line));
    assert_eq!(crew.allow(Scope::Once), State::Idle);
    assert_eq!(crew.answers(), ["Nainstalovane."]);
    assert_eq!(crew.jobs(), 0);
    assert!(crew.cards().is_empty());
    assert_eq!(crew.agents.world().decisions, [agents::Decision::Ask, agents::Decision::Allow]);
}

#[test]
fn denied_permission_reaches_the_coordinator_and_the_user() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "publish it")]);
    crew.agents.turn("executor", [Step::Ask(command("git push origin dev"), vec![]), report("done", "Pushed."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Not pushed.")]);
    assert_eq!(crew.say("push it"), State::NeedsYou);
    crew.deny("not before the review");
    let answer = crew.agents.world().decisions.pop();
    assert_eq!(answer, Some(agents::Decision::Deny { reason: "not before the review".into() }));
    let item = "executor: refused by you: git push origin dev: not before the review";
    assert!(crew.agents.sent(COORDINATOR)[1].contains(item));
    assert_eq!(crew.open_items(), [item]);
    crew.agents.turn(COORDINATOR, [done("You are welcome.")]);
    crew.say("thanks");
    crew.restore();
    assert_eq!(crew.open_items(), [item]);
    crew.tell(Command::Dismiss(1));
    assert!(crew.open_items().is_empty());
    assert!(crew.refused(Command::Dismiss(7)).contains("job 7"));
}

#[test]
fn every_role_asks_in_ask_mode() {
    for name in [COORDINATOR, "executor", "tester"] {
        let mut crew = Crew::with(CrewDef { mode: Mode::Ask, ..CrewDef::built_in() });
        let ask = |then| Step::Ask(command("cargo test"), then);
        if name == COORDINATOR {
            crew.agents.turn(name, [ask(vec![done("ok")])]);
        } else {
            crew.agents.turn(COORDINATOR, [give(name, "test it")]);
            crew.agents.turn(name, [ask(vec![report("done", "Passed."), done("")])]);
            crew.agents.turn(COORDINATOR, [done("ok")]);
        }
        assert_eq!(crew.say("test it"), State::NeedsYou, "{name}");
        let (_, role, what) = crew.card();
        assert_eq!((role.as_str(), what.as_str()), (name, "cargo test"));
        crew.allow(Scope::Once);
        assert_eq!(crew.answers(), ["ok"]);
    }
}

#[test]
fn planner_may_read_memory() {
    for mode in Mode::ALL {
        let mut crew = Crew::with(crew_without_checks(mode));
        let read = OwnedKind::Tool { server: "frag".into(), name: "memory_read".into() };
        crew.agents.turn(COORDINATOR, [give("planner", "plan it")]);
        crew.agents.turn("planner", [Step::Ask(read, vec![report("done", "Planned."), done("")])]);
        crew.agents.turn(COORDINATOR, [done("ok")]);
        assert_eq!(crew.say("plan it"), State::Idle, "{mode:?}");
        assert_eq!(crew.agents.world().decisions, [agents::Decision::Allow]);
    }
}

/// Asks for `kind` in a turn of the Coordinator and tells whether the user got a card.
fn asks(crew: &mut Crew, kind: OwnedKind) -> bool {
    crew.agents.turn(COORDINATOR, [Step::Ask(kind, vec![]), done("ok")]);
    crew.say("go") == State::NeedsYou
}

#[test]
fn an_answer_for_the_crew_holds_for_the_same_command_of_the_same_role() {
    let line = || command("cargo install --path .");
    let mut crew = Crew::new();
    assert!(asks(&mut crew, line()));
    crew.allow(Scope::Once);
    assert!(asks(&mut crew, line()));
    crew.allow(Scope::Crew);
    assert!(!asks(&mut crew, line()));
    assert!(asks(&mut crew, command("cargo install --path . --force")));
    crew.deny("no");
    crew.agents.turn(COORDINATOR, [give("executor", "install it")]);
    crew.agents.turn("executor", [Step::Ask(line(), vec![report("done", "ok"), done("")])]);
    crew.agents.turn(COORDINATOR, [done("ok")]);
    assert_eq!(crew.say("go"), State::NeedsYou, "another role");
    crew.allow(Scope::Once);
    // It cannot lift the limits of the mode, and it is gone with the crew.
    crew.tell(Command::Mode(Mode::Plan));
    assert!(!asks(&mut crew, line()));
    assert!(matches!(crew.agents.world().decisions.last(), Some(agents::Decision::Deny { .. })));
    crew.tell(Command::Mode(Mode::Auto));
    assert!(!asks(&mut crew, line()));
    crew.tell(Command::Finish);
    assert!(asks(&mut crew, line()));
    crew.allow(Scope::Crew);
    crew.restore();
    assert!(asks(&mut crew, line()));
}

#[test]
fn an_answer_for_the_crew_holds_for_edits_in_the_same_folder() {
    let mut crew = Crew::new();
    let notes = crew.paths.home.join("notes");
    fs::create_dir_all(notes.join("deep")).unwrap();
    fs::write(crew.paths.home.join("plan.md"), "plan\n").unwrap();
    std::os::unix::fs::symlink(crew.paths.home.join("plan.md"), notes.join("link.md")).unwrap();
    let edit = |files: &[&str]| OwnedKind::Edit(files.iter().map(|file| notes.join(file)).collect());
    assert!(asks(&mut crew, edit(&["a.md"])));
    crew.allow(Scope::Crew);
    assert!(!asks(&mut crew, edit(&["b.md"])));
    for other in [&["deep/c.md"][..], &["../notes-old/a.md"], &["link.md"], &["b.md", "../plan.md"]] {
        assert!(asks(&mut crew, edit(other)), "{other:?}");
        crew.deny("no");
    }
}

#[test]
fn what_frag_does_not_know_is_asked_every_time() {
    let mut crew = Crew::new();
    for kind in [OwnedKind::Unknown, OwnedKind::Tool { server: "github".into(), name: "create_issue".into() }] {
        assert!(asks(&mut crew, kind.clone()));
        let (request, ..) = crew.card();
        let lasting = Command::Decide { request, decision: Decision::Allow, scope: Scope::Crew };
        assert!(crew.refused(lasting).contains("once"));
        assert_eq!(crew.card().0, request);
        crew.allow(Scope::Once);
        assert!(asks(&mut crew, kind));
        crew.allow(Scope::Once);
    }
}

#[test]
fn what_leaves_the_sandbox_is_not_judged_by_its_text() {
    let leaves = |crew: &mut Crew, line| {
        crew.agents.turn(COORDINATOR, [Step::Escalate(line, vec![]), done("ok")]);
        crew.say("go") == State::NeedsYou
    };
    let mut crew = Crew::new();
    assert!(!asks(&mut crew, command("cargo test")));
    assert!(leaves(&mut crew, "cargo test"));
    let (request, _, what) = crew.card();
    assert_eq!(what, "cargo test");
    let lasting = Command::Decide { request, decision: Decision::Allow, scope: Scope::Crew };
    assert!(crew.refused(lasting).contains("once"));
    crew.allow(Scope::Once);
    // The answer for the crew was about the command in the sandbox.
    assert!(asks(&mut crew, command("cargo install x")));
    crew.allow(Scope::Crew);
    assert!(!asks(&mut crew, command("cargo install x")));
    assert!(leaves(&mut crew, "cargo install x"));
    crew.allow(Scope::Once);
    crew.tell(Command::Mode(Mode::Plan));
    assert!(!leaves(&mut crew, "ls"));
    let last = crew.agents.world().decisions.pop();
    assert!(matches!(last, Some(agents::Decision::Deny { .. })), "{last:?}");
    crew.tell(Command::Mode(Mode::Bypass));
    assert!(!leaves(&mut crew, "cargo test"));
    let last = crew.agents.world().decisions.pop();
    assert_eq!(last, Some(agents::Decision::Allow));
}

/// The user is told once what no mode of the crew can stop.
#[test]
fn rules_that_run_unasked_are_named_once() {
    let unasked = |rules: &[&str]| Step::Event(DriverEvent::Unasked(rules.iter().map(|rule| rule.to_string()).collect()));
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "tag it")]);
    crew.agents.turn("executor", [unasked(&["command(git tag)"]), report("done", "Tagged."), unasked(&["command(git tag)", "mcp(notes/*)"]), done("")]);
    crew.agents.turn(COORDINATOR, [done("ok")]);
    crew.say("tag it");
    assert_eq!(crew.texts(Kind::Notice), ["Codex runs this without asking frag, whatever the mode: command(git tag)",
        "Codex runs this without asking frag, whatever the mode: mcp(notes/*)"]);
}

#[test]
fn an_answer_counts_only_for_its_open_card() {
    let mut crew = Crew::new();
    assert!(asks(&mut crew, command("cargo install x")));
    let (request, ..) = crew.card();
    let decide = |request| Command::Decide { request, decision: Decision::Allow, scope: Scope::Once };
    assert!(crew.refused(decide(request + 100)).contains("no open question"));
    crew.tell(Command::Stop);
    assert!(crew.cards().is_empty());
    assert!(crew.refused(decide(request)).contains("no open question"));
    assert_eq!(crew.agents.world().decisions, [agents::Decision::Ask]);
}

#[test]
fn what_cannot_be_recorded_does_not_run() {
    let mut crew = Crew::with(crew_without_checks(Mode::Bypass));
    let file = crew.paths.home.join(".profile");
    fs::write(&file, "old\n").unwrap();
    let snapshots = crew.paths.data_dir.join("snapshots");
    let breaks = Step::Do(Box::new(move || {
        fs::remove_dir_all(&snapshots).unwrap();
        fs::write(&snapshots, "").unwrap();
    }));
    let edit = OwnedKind::Edit(vec![file.clone()]);
    crew.agents.turn(COORDINATOR, [breaks, Step::Ask(edit, vec![crew.writes(&file, "new\n")]), done("ok")]);
    assert_eq!(crew.say("change my profile"), State::Idle);
    assert!(matches!(&crew.agents.world().decisions[..], [agents::Decision::Deny { reason }] if reason.contains("record")));
    assert_eq!(fs::read_to_string(&file).unwrap(), "old\n");
    assert!(!crew.texts(Kind::Error).is_empty());
}

#[test]
fn a_new_mode_holds_from_the_next_request() {
    let mut def = crew_without_checks(Mode::Auto);
    def.roles.get_mut("planner").unwrap().agent = AgentKind::Agy;
    let mut crew = Crew::with(def);
    crew.agents.turn(COORDINATOR, [give("planner", "plan it")]);
    crew.agents.turn("planner", [report("done", "Planned."), done("")]);
    crew.agents.turn(COORDINATOR, [done("ok")]);
    crew.say("plan it");
    crew.tell(Command::Mode(Mode::Ask));
    crew.agents.turn(COORDINATOR, [Step::Ask(command("cargo test"), vec![]), give("planner", "again")]);
    crew.agents.turn("planner", [report("done", "Planned."), done("")]);
    crew.agents.turn(COORDINATOR, [done("ok")]);
    assert_eq!(crew.say("again"), State::NeedsYou);
    crew.allow(Scope::Once);
    let world = crew.agents.world();
    // Antigravity gets its limits when it starts, the others in the running process.
    let started: Vec<_> = world.started.iter().map(|role| (role.role.as_str(), role.mode, role.resume.is_some())).collect();
    assert_eq!(started, [(COORDINATOR, Mode::Auto, false), ("planner", Mode::Auto, false), ("planner", Mode::Ask, true)]);
}

/// The new limits hold also for the rest of a turn that goes on after a refusal.
#[test]
fn a_refused_turn_goes_on_in_the_process_of_the_new_mode() {
    let mut def = crew_without_checks(Mode::Auto);
    def.roles.get_mut("executor").unwrap().agent = AgentKind::Agy;
    let mut crew = Crew::with(def);
    crew.agents.turn(COORDINATOR, [give("executor", "do it")]);
    crew.agents.turn("executor", [Step::Ask(command("cargo install x"), vec![])]);
    crew.agents.turn("executor", [report("done", "Did the rest."), done("")]);
    crew.agents.turn(COORDINATOR, [done("ok")]);
    assert_eq!(crew.say("do it"), State::NeedsYou);
    crew.tell(Command::Mode(Mode::Ask));
    assert_eq!(crew.deny("not that"), State::Idle);
    assert_eq!((crew.jobs(), crew.job(1).report.unwrap().did.as_str()), (1, "Did the rest."), "its tools work there");
    let started: Vec<_> = crew.agents.world().started.iter().filter(|role| role.role == "executor").map(|role| (role.mode, role.resume.is_some())).collect();
    assert_eq!(started, [(Mode::Auto, false), (Mode::Ask, true)]);
}

/// A refusal ends Antigravity's turn; its reason reaches the agent with a further one.
#[test]
fn antigravity_goes_on_after_a_refusal() {
    let mut def = crew_without_checks(Mode::Auto);
    def.roles.get_mut("planner").unwrap().agent = AgentKind::Agy;
    let mut crew = Crew::with(def);
    crew.agents.turn(COORDINATOR, [give("planner", "plan it")]);
    crew.agents.turn("planner", [Step::Ask(command("touch x"), vec![])]);
    crew.agents.turn("planner", [report("done", "Planned."), done("")]);
    crew.agents.turn(COORDINATOR, [done("ok")]);
    assert_eq!(crew.say("plan it"), State::Idle);
    assert_eq!((crew.jobs(), crew.job(1).state), (1, JobState::Done));
    // One that never gives up does not go on for ever.
    crew.agents.turn(COORDINATOR, [give("planner", "again")]);
    for _ in 0..9 { crew.agents.turn("planner", [Step::Ask(command("touch x"), vec![])]); }
    crew.agents.turn(COORDINATOR, [done("ok")]);
    assert_eq!(crew.say("again"), State::Idle);
    assert_eq!(crew.job(2).state, JobState::Partial);
}
