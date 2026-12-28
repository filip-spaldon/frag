use super::*;
use crate::crew::def::{HELPER, SOLO, tests::names_roles};
use crate::crew::prompts;

fn solo() -> CrewDef { CrewDef::solo(&crate::config::Config::default()).unwrap() }

fn open() -> Crew {
    let mut crew = Crew::home();
    let runner = Runner::create(Store::open(&crew.paths.db).unwrap(), &crew.paths, solo(), SOLO, None, &crew.project).unwrap();
    crew.hold(runner);
    crew
}

fn help(instruction: &str) -> Step { Step::Call("helper_run", json!({"instruction": instruction})) }

fn reports(status: &str, did: &str) -> Step {
    let why = if status == "done" { "" } else { "it stopped there" };
    Step::Call("report", json!({"status": status, "did": did, "why": why}))
}

/// Everything the user and the agents have read so far. No word of it may tell of roles.
fn tells_no_roles(crew: &Crew) {
    let def = db::definition(&crew.store.conn, &crew.session).unwrap();
    let clean = |what: &str, text: &str| assert!(names_roles(text).is_none(), "{what}: {:?} in {text}", names_roles(text));
    for event in db::events(&crew.store.conn, &crew.session, 0).unwrap() { clean(&format!("{:?}", event.kind), &event.text); }
    for (_, items) in db::open_items(&crew.store.conn, &crew.session).unwrap() {
        for item in items { clean("open", &def.item(&item)); }
    }
    let world = crew.agents.world();
    for (_, turn) in world.sent.iter().chain(&world.added) { clean("sent", &turn.text); }
    for started in &world.started { clean("prompt", &started.prompt); }
    for reply in &world.replies { clean("reply", reply.as_ref().unwrap_or_else(|error| error)); }
    for decision in &world.decisions { if let agents::Decision::Deny { reason } = decision { clean("refusal", reason); } }
}

fn refuses(crew: &mut Crew, command: Command, why: &str) {
    let said = crew.refused(command);
    assert!(said.contains(why) && names_roles(&said).is_none(), "{said}");
}

#[test]
fn it_answers_alone_and_calls_the_helper_when_it_wants_to() {
    let mut crew = open();
    crew.agents.turn(COORDINATOR, [crew.writes("lib.rs", "fn two() {}\n"), changed(&crew.project.join("lib.rs")), done("Done.")]);
    assert_eq!(crew.say("rename it"), State::Idle);
    assert_eq!((crew.answers(), crew.jobs()), (vec!["Done.".to_owned()], 0), "nobody checks it by himself");
    crew.agents.turn(COORDINATOR, [help("look at lib.rs again"), done("I asked.")]);
    crew.agents.turn(HELPER, [reports("partial", "I looked at it."), done("")]);
    crew.agents.turn(COORDINATOR, [done("The helper found nothing.")]);
    assert_eq!(crew.say("let the helper look at it"), State::Idle);
    assert_eq!(crew.answers(), ["Done.", "The helper found nothing."]);
    assert_eq!((crew.jobs(), crew.job(1).role), (1, HELPER.to_owned()));
    let job = &crew.agents.sent(HELPER)[0];
    assert!(job.contains("let the helper look at it") && job.contains("look at lib.rs again"), "{job}");
    tells_no_roles(&crew);
}

#[test]
fn what_goes_wrong_names_no_role_either() {
    let mut crew = open();
    refuses(&mut crew, Command::Pause(false), "not paused");
    refuses(&mut crew, Command::MakeRoom { role: "executor".into() }, "not here");
    refuses(&mut crew, Command::MakeRoom { role: HELPER.into() }, "not worked yet");
    refuses(&mut crew, Command::SetRole { name: HELPER.into(), role: None }, "Solo is one agent and its helper");
    refuses(&mut crew, Command::SetRole { name: "tester".into(), role: solo().roles.remove(HELPER) }, "Solo is one agent and its helper");
    refuses(&mut crew, Command::StopTask { role: COORDINATOR.into(), task: "7".into() }, "Claude:7");
    crew.agents.turn(COORDINATOR, [help("x"), Step::Call("helper_run", json!({"instruction": "y", "role": "z"})),
        Step::Ask(command("sudo reboot"), vec![]), Step::Ask(command("cargo install x"), vec![done("")])]);
    assert_eq!(crew.say("go"), State::NeedsYou);
    refuses(&mut crew, Command::RunCommand { name: "x".into(), args: String::new(), typed: None }, "Claude works; a command needs a session that rests");
    crew.agents.world().adds = Some(true);
    crew.say("and one more thing");
    crew.agents.turn(COORDINATOR, [Step::Call("helper_continue", json!({})), done("")]);
    crew.agents.turn(HELPER, [Step::Event(DriverEvent::RateLimited { resets_at: None }), cut("")]);
    crew.deny("no");
    assert!(crew.cards().iter().any(|(.., card)| matches!(card, Card::Quota { .. })), "{:?}", crew.cards());
    crew.tell(Command::Stop);
    crew.agents.turn(COORDINATOR, [Step::Event(DriverEvent::Exited { error: Some("it broke".into()), code: None })]);
    crew.tell(Command::Goal(Some("all of it".into())));
    crew.tell(Command::Pause(true));
    refuses(&mut crew, Command::MakeRoomAll, "does not run");
    crew.tell(Command::Pause(false));
    crew.tell(Command::Finish);
    tells_no_roles(&crew);
}

#[test]
fn it_changes_its_agents_and_goes_on() {
    let mut crew = open();
    crew.agents.turn(COORDINATOR, [done("It is 42.")]);
    crew.say("remember 42");
    let codex = solo().led_by(AgentKind::Codex);
    for (name, role) in &codex.roles { crew.tell(Command::SetRole { name: name.clone(), role: Some(role.clone()) }); }
    crew.agents.turn(COORDINATOR, [done("42.")]);
    crew.say("what was it?");
    let last = crew.agents.world().started.last().cloned().unwrap();
    assert_eq!((last.def.agent, last.resume), (AgentKind::Codex, None));
    assert!(last.prompt.contains("a helper, Claude"), "{}", last.prompt);
    assert!(crew.agents.sent(COORDINATOR)[1].contains("It is 42."));
    tells_no_roles(&crew);
}

#[test]
fn it_becomes_a_crew_and_solo_again() {
    let mut crew = open();
    let become_crew = || Command::Become { name: "default".into(), def: Box::new(CrewDef::built_in()) };
    crew.agents.turn(COORDINATOR, [Step::Ask(command("cargo install x"), vec![done("one")])]);
    crew.say("one");
    assert!(!crew.refused(become_crew()).is_empty(), "it works");
    crew.allow(Scope::Once);
    let native = db::native(&crew.store.conn, &crew.session, COORDINATOR).unwrap();
    crew.tell(become_crew());
    assert!(!db::is_solo(&crew.store.conn, &crew.session).unwrap());
    assert_eq!(db::names(&crew.store.conn).unwrap()[&crew.session], "default");
    crew.agents.turn(COORDINATOR, [give("executor", "two"), done("")]);
    crew.agents.turn("executor", [crew.writes("lib.rs", "fn two() {}\n"), changed(&crew.project.join("lib.rs")), report("done", "Two."), done("")]);
    for role in ["tester", "reviewer"] { crew.agents.turn(role, [report("done", "ok"), done("")]); }
    crew.agents.turn(COORDINATOR, [done("two")]);
    assert_eq!(crew.say("two"), State::Idle);
    crew.tell(Command::Become { name: SOLO.into(), def: Box::new(solo()) });
    crew.restore();
    crew.agents.turn(COORDINATOR, [done("three")]);
    assert_eq!(crew.say("three"), State::Idle);
    assert_eq!(crew.answers(), ["one", "two", "three"]);
    assert_eq!(db::native(&crew.store.conn, &crew.session, COORDINATOR).unwrap(), native, "the conversation goes on");
    let last = crew.agents.world().started.last().cloned().unwrap();
    assert!(last.resume == native && last.prompt == prompts::prompt(&solo(), COORDINATOR, &solo().roles[COORDINATOR]));
}

#[test]
fn it_does_not_hang_on_the_switch_of_the_crews() {
    let crew = Crew::home();
    crate::config::set_crew(&crew.paths, false).unwrap();
    let new = |def: CrewDef, name: &str| Runner::create(Store::open(&crew.paths.db).unwrap(), &crew.paths, def, name, None, &crew.project);
    assert!(new(CrewDef::built_in(), "default").is_err());
    let mut crew = Crew { runner: None, ..crew };
    let runner = Runner::create(Store::open(&crew.paths.db).unwrap(), &crew.paths, solo(), SOLO, None, &crew.project).unwrap();
    crew.hold(runner);
    let why = crew.refused(Command::Become { name: "default".into(), def: Box::new(CrewDef::built_in()) });
    assert_eq!(why, crate::config::CREWS_OFF);
    crew.agents.turn(COORDINATOR, [done("ok")]);
    assert_eq!(crew.say("go"), State::Idle);
    let dir = crew.paths.home.join("hosts");
    let crews = crate::host::crew::Crews::with_spawn(&crew.store, &crew.paths, &dir, Box::new(|_| anyhow::bail!("it would start")));
    crew.runner = None;
    assert_eq!(crews.wake(&crew.session).unwrap_err().to_string(), "it would start");
}
