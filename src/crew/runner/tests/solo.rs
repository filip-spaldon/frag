use super::*;
use crate::crew::def::{SOLO, tests::{names_roles, solo_of_all as solo}};
use crate::crew::prompts;

/// One of those that help Claude.
const HELPER: &str = "codex";

fn turned_on(crew: &Crew, agents: &[&str]) {
    std::fs::create_dir_all(&crew.paths.config_dir).unwrap();
    std::fs::write(crew.paths.config_dir.join("config.toml"), format!("[frag]\nagents = {agents:?}\n")).unwrap();
}

fn open() -> Crew {
    let mut crew = Crew::home();
    turned_on(&crew, &["claude", "codex", "agy"]);
    let runner = Runner::create(Store::open(&crew.paths.db).unwrap(), &crew.paths, solo(), SOLO, None, &crew.project).unwrap();
    crew.hold(runner);
    crew
}

fn help(instruction: &str) -> Step { Step::Call("helper_run", json!({"agent": HELPER, "instruction": instruction})) }

fn reports(status: &str, did: &str) -> Step {
    let why = if status == "done" { "" } else { "it stopped there" };
    Step::Call("job_report", json!({"status": status, "did": did, "why": why}))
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
    refuses(&mut crew, Command::SetRole { name: HELPER.into(), role: None }, "turned off in Settings");
    refuses(&mut crew, Command::SetRole { name: "tester".into(), role: solo().roles.remove(HELPER) }, "Tester is not here");
    refuses(&mut crew, Command::StopTask { role: COORDINATOR.into(), task: "7".into() }, "Claude:7");
    crew.agents.turn(COORDINATOR, [help("x"), Step::Call("helper_run", json!({"instruction": "y", "role": "z"})), Step::Call("helper_run", json!({"agent": "claude", "instruction": "y"})),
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
    crew.tell(swap(AgentKind::Codex));
    crew.agents.turn(COORDINATOR, [done("42.")]);
    crew.say("what was it?");
    let last = crew.agents.world().started.last().cloned().unwrap();
    assert_eq!((last.def.agent, last.resume), (AgentKind::Codex, None));
    assert!(last.prompt.contains("can help you: claude, agy."), "{}", last.prompt);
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
    assert!(db::turned(&crew.store.conn).unwrap().is_empty());
    crew.tell(become_crew());
    assert!(!db::is_solo(&crew.store.conn, &crew.session).unwrap());
    assert!(db::turned(&crew.store.conn).unwrap().contains(&crew.session));
    assert_eq!(db::names(&crew.store.conn).unwrap()[&crew.session], "default");
    crew.agents.turn(COORDINATOR, [give("executor", "two"), done("")]);
    crew.agents.turn("executor", [crew.writes("lib.rs", "fn two() {}\n"), changed(&crew.project.join("lib.rs")), report("done", "Two."), done("")]);
    for role in ["tester", "reviewer"] { crew.agents.turn(role, [report("done", "ok"), done("")]); }
    crew.agents.turn(COORDINATOR, [done("two")]);
    assert_eq!(crew.say("two"), State::Idle);
    crew.tell(Command::Become { name: SOLO.into(), def: Box::new(solo()) });
    crew.restore();
    let notices: Vec<_> = crew.events(Kind::Notice);
    let turned: Vec<_> = notices.iter().filter_map(crate::crew::view::Turned::of).map(|now| (now.solo, now.name, now.text)).collect();
    assert_eq!(turned, [(false, "default", "coordinator Claude, executor Codex, planner Claude, reviewer Agy, tester Claude."), (true, "", "Claude does the work, and Codex and Agy can help.")]);
    // What each turn was stays readable: the first one as Solo, the second one as the crew.
    let view = crate::crew::view::View::open(&crew.store, &crew.session).unwrap();
    let told: Vec<_> = view.turns.iter().filter(|turn| !turn.messages.is_empty()).map(|turn| (view.solo_in(Some(turn)), view.title_in(Some(turn), COORDINATOR))).collect();
    assert_eq!(told, [(true, "Claude".to_owned()), (false, "Coordinator".to_owned())]);
    crew.agents.turn(COORDINATOR, [done("three")]);
    assert_eq!(crew.say("three"), State::Idle);
    assert_eq!(crew.answers(), ["one", "two", "three"]);
    assert_eq!(db::native(&crew.store.conn, &crew.session, COORDINATOR).unwrap(), native, "the conversation goes on");
    let last = crew.agents.world().started.last().cloned().unwrap();
    assert!(last.resume == native && last.prompt == prompts::prompt(&solo(), COORDINATOR, &solo().roles[COORDINATOR]));
}

#[test]
fn a_new_session_keeps_the_helpers_it_was_made_with() {
    let mut crew = Crew::home();
    turned_on(&crew, &["claude", "codex", "agy"]);
    // Nobody is signed in to Agy, so the dialog left it out.
    let def = CrewDef::solo_for(&Config::load(&crew.paths).unwrap(), &[AgentKind::Claude, AgentKind::Codex]).unwrap();
    let runner = Runner::create(Store::open(&crew.paths.db).unwrap(), &crew.paths, def, SOLO, None, &crew.project).unwrap();
    crew.hold(runner);
    let helps = |crew: &Crew| db::definition(&crew.store.conn, &crew.session).unwrap().roles.contains_key("agy");
    crew.restore();
    assert!(!helps(&crew));
    // Codex is turned off before anything was said.
    turned_on(&crew, &["claude", "agy"]);
    crew.restore();
    assert_eq!(agents_of(&crew), [AgentKind::Claude, AgentKind::Agy]);
    turned_on(&crew, &["claude", "codex", "agy"]);
    crew.restore();
    assert_eq!(agents_of(&crew), [AgentKind::Claude, AgentKind::Agy], "one that helps is enough");
    crew.agents.turn(COORDINATOR, [done("one")]);
    crew.say("one");
    crew.restore();
    assert_eq!(agents_of(&crew), [AgentKind::Claude, AgentKind::Codex, AgentKind::Agy], "a later start looks again");
}

fn crew_again() -> Command { Command::Become { name: "default".into(), def: Box::new(CrewDef::built_in()) } }

impl Crew {
    fn send(&self, command: &Command) -> i64 { db::send(&self.store.conn, &self.session, command).unwrap() }

    fn says(&mut self, role: &str, events: impl IntoIterator<Item = DriverEvent>) { self.runner.as_mut().unwrap().live(role).events.extend(events); }
}

#[test]
fn a_session_that_works_does_not_turn() {
    let mut crew = open();
    crew.agents.turn(COORDINATOR, [done("one")]);
    crew.say("one");
    // The agent began a turn by itself, and frag has not looked at it yet.
    crew.says(COORDINATOR, [DriverEvent::TurnStarted, DriverEvent::Message("own".into())]);
    refuses(&mut crew, crew_again(), "Claude works");
    crew.says(COORDINATOR, [DriverEvent::TurnDone { text: "own".into(), refused: false, cut: false }]);
    crew.run();
    // A task that is next comes first, with the agents it was written for.
    let (next, turned) = (crew.send(&Command::Next { text: "two".into(), images: vec![], numbers: vec![] }), crew.send(&crew_again()));
    crew.agents.turn(COORDINATOR, [done("two")]);
    crew.run();
    assert_eq!(db::fate(&crew.store.conn, next).unwrap(), Fate::Applied);
    assert!(matches!(db::fate(&crew.store.conn, turned).unwrap(), Fate::Refused(why) if why.contains("the session works")));
    crew.tell(crew_again());
    assert_eq!(crew.answers(), ["one", "own", "two"]);
}

#[test]
fn a_task_that_ends_as_the_session_turns_is_not_lost() {
    let mut crew = open();
    crew.agents.world().tasks.insert(HELPER.into(), vec![BackgroundTask { id: "b1".into(), title: "cargo check".into(), running: true, ok: None }]);
    crew.agents.turn(COORDINATOR, [help("x"), done("")]);
    crew.agents.turn(HELPER, [Step::Event(DriverEvent::BackgroundChanged), reports("done", "ok"), done("")]);
    crew.agents.turn(COORDINATOR, [done("one")]);
    crew.say("one");
    let state = |crew: &Crew| db::all_tasks(&crew.store.conn, &crew.session).unwrap()[0].state;
    assert_eq!(state(&crew), db::TaskState::Works);
    crew.agents.world().tasks.clear();
    crew.says(HELPER, [DriverEvent::TaskFinished { id: "b1".into(), line: "cargo check".into(), ok: Some(true), exit: None, tail: String::new() }]);
    let sent = [crew.send(&Command::Wake), crew.send(&crew_again())];
    crew.agents.turn(COORDINATOR, [done("two")]);
    crew.run();
    assert_eq!(state(&crew), db::TaskState::Done);
    assert_eq!(db::fate(&crew.store.conn, sent[0]).unwrap(), Fate::Applied);
}

#[test]
fn what_subagents_did_stays_with_the_job_they_were_started_in() {
    let mut crew = open();
    let (begins, ends) = (|id: &str| Step::Event(DriverEvent::SubagentStarted { native_id: id.into(), name: "search".into() }),
        |id: &str| Step::Event(DriverEvent::SubagentEnded { native_id: id.into(), ok: Some(true), tokens: None }));
    crew.agents.turn(COORDINATOR, [help("first"), done("")]);
    crew.agents.turn(HELPER, [begins("a"), begins("b"), reports("done", "ok"), done("")]);
    crew.agents.turn(COORDINATOR, [help("second"), done("")]);
    let tool = DriverEvent::ToolStart { id: "t".into(), name: "Read".into(), summary: "lib.rs".into(), agent: Some("a".into()) };
    crew.agents.turn(HELPER, [Step::Event(tool), Step::Event(DriverEvent::ToolEnd { id: "t".into(), ok: true, summary: String::new() }), ends("a"), reports("done", "ok"), done("")]);
    crew.agents.turn(COORDINATOR, [done("done")]);
    crew.say("go");
    let ended = |crew: &Crew| crew.events(Kind::Subagent).into_iter().filter(|event| event.payload["ended"] == true).map(|event| (event.job, event.payload["before"] == true)).collect::<Vec<_>>();
    assert_eq!(ended(&crew), [(Some(1), false)]);
    let jobs: Vec<_> = [Kind::Tool, Kind::ToolEnd].map(|kind| crew.events(kind).into_iter().filter(|event| event.payload["agent"] == "a").map(|event| event.job).collect::<Vec<_>>()).into();
    assert_eq!(jobs, [vec![Some(1)], vec![Some(1)]]);
    // frag dies, and the other one with it. That is told once.
    crew.restore();
    crew.restore();
    assert_eq!(ended(&crew), [(Some(1), false), (Some(1), true)]);
    // One whose agent ends has ended.
    crew.agents.turn(COORDINATOR, [begins("c"), done("more")]);
    crew.say("more");
    crew.tell(Command::Finish);
    assert_eq!(ended(&crew).len(), 3);
    tells_no_roles(&crew);
}

#[test]
fn what_was_said_of_the_other_kind_is_forgotten() {
    let mut crew = open();
    let mut def = CrewDef::built_in();
    def.roles.insert(HELPER.into(), def.roles["executor"].clone());
    crew.agents.turn(COORDINATOR, [done("one")]);
    crew.say("one");
    crew.tell(Command::Become { name: "mine".into(), def: Box::new(def) });
    crew.agents.turn(COORDINATOR, [give(HELPER, "the job of a role"), done("")]);
    crew.agents.turn(HELPER, [report("done", "The Coordinator has it."), done("")]);
    crew.agents.turn(COORDINATOR, [done("two")]);
    crew.say("two");
    let solo_again = || Command::Become { name: SOLO.into(), def: Box::new(solo()) };
    crew.tell(solo_again());
    crew.tell(Command::Become { name: "default".into(), def: Box::new(CrewDef::built_in()) });
    crew.tell(solo_again());
    crew.agents.turn(COORDINATOR, [help("look"), done("")]);
    crew.agents.turn(HELPER, [reports("done", "ok"), done("")]);
    crew.agents.turn(COORDINATOR, [done("three")]);
    crew.say("three");
    let clean = |text: &str| assert_eq!(names_roles(text), None, "{text}");
    clean(&crew.agents.sent(COORDINATOR)[3]);
    clean(&crew.agents.sent(HELPER)[1]);
    assert!(!crew.agents.sent(HELPER)[1].contains("earlier session"));
}

#[test]
fn a_server_of_the_other_kind_is_not_frags() {
    let mut crew = open();
    let tool = |server: &str, name: &str| OwnedKind::Tool { server: server.into(), name: name.into() };
    let (own, foreign) = (tool("frag-work", "helper_run"), tool("frag-crew", "crew_run"));
    crew.tell(Command::Mode(Mode::Edits));
    crew.agents.turn(COORDINATOR, [Step::Ask(own, vec![]), Step::Ask(foreign, vec![done("one")])]);
    assert_eq!(crew.say("one"), State::NeedsYou);
    assert_eq!(crew.cards().len(), 1);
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

#[test]
fn a_second_window_does_not_turn_it_twice() {
    let mut crew = open();
    crew.agents.turn(COORDINATOR, [done("one")]);
    crew.say("one");
    crew.tell(crew_again());
    crew.agents.turn(COORDINATOR, [give("executor", "two"), done("")]);
    crew.agents.turn("executor", [report("done", "Two."), done("")]);
    crew.agents.turn(COORDINATOR, [done("two")]);
    crew.say("two");
    let native = db::native(&crew.store.conn, &crew.session, "executor").unwrap();
    assert!(native.is_some());
    assert!(crew.refused(crew_again()).contains("as a crew already"));
    assert_eq!(db::native(&crew.store.conn, &crew.session, "executor").unwrap(), native);
}

fn swap(agent: AgentKind) -> Command { Command::SetRole { name: COORDINATOR.into(), role: solo().led_by(agent).roles.remove(COORDINATOR) } }

/// Who leads, then who helps.
fn agents_of(crew: &Crew) -> Vec<AgentKind> {
    let def = db::definition(&crew.store.conn, &crew.session).unwrap();
    std::iter::once(def.roles[COORDINATOR].agent).chain(def.helpers().map(|(_, helper)| helper.agent)).collect()
}

#[test]
fn the_two_change_places_together_or_not_at_all() {
    use AgentKind::{Agy, Claude, Codex};
    let mut crew = open();
    crew.agents.turn(COORDINATOR, [help("x"), done("")]);
    crew.agents.turn(HELPER, [reports("done", "ok"), done("")]);
    crew.agents.turn(COORDINATOR, [done("one")]);
    crew.say("one");
    let native = db::native(&crew.store.conn, &crew.session, HELPER).unwrap();
    let held = ActiveSessionLock::try_acquire_agent(&crew.paths, &crew.session, Codex).unwrap();
    assert!(!crew.refused(swap(Codex)).is_empty());
    assert_eq!((agents_of(&crew), db::native(&crew.store.conn, &crew.session, HELPER).unwrap()), (vec![Claude, Codex, Agy], native));
    // Asked for while the agent works, it is the same. What was wanted of another one meanwhile still counts.
    crew.agents.turn(COORDINATOR, [Step::Ask(command("cargo install x"), vec![done("two")])]);
    assert_eq!(crew.say("two"), State::NeedsYou);
    crew.tell(swap(Codex));
    crew.tell(Command::SetRole { name: "agy".into(), role: Some(RoleDef { model: "gemini".into(), ..solo().roles["agy"].clone() }) });
    assert_eq!(agents_of(&crew), [Claude, Codex, Agy]);
    crew.allow(Scope::Once);
    assert_eq!(agents_of(&crew), [Claude, Codex, Agy]);
    assert_eq!(db::definition(&crew.store.conn, &crew.session).unwrap().roles["agy"].model, "gemini");
    assert!(crew.texts(Kind::Error).iter().any(|text| text.contains("stays as it is")), "{:?}", crew.texts(Kind::Error));
    drop(held);
    crew.tell(swap(Codex));
    assert_eq!(agents_of(&crew), [Codex, Claude, Agy]);
    crew.tell(swap(Agy));
    assert_eq!(agents_of(&crew), [Agy, Claude, Codex]);
    tells_no_roles(&crew);
}

#[test]
fn it_calls_the_one_the_user_wants_and_each_keeps_its_session() {
    let mut crew = open();
    let ask = |agent: &str, what: &str| Step::Call("helper_run", json!({"agent": agent, "instruction": what}));
    crew.agents.turn(COORDINATOR, [ask("agy", "draw it"), ask("codex", "test it"), done("")]);
    for name in ["agy", "codex"] { crew.agents.turn(name, [reports("done", "ok"), done("")]); }
    crew.agents.turn(COORDINATOR, [done("Both are done.")]);
    crew.say("let agy draw it and codex test it");
    assert_eq!((crew.job(1).role, crew.job(2).role), ("agy".to_owned(), "codex".to_owned()));
    let started = |crew: &Crew| crew.agents.world().started.iter().map(|started| started.def.agent).collect::<Vec<_>>();
    assert_eq!(started(&crew), [AgentKind::Claude, AgentKind::Agy, AgentKind::Codex]);
    crew.agents.turn(COORDINATOR, [ask("agy", "in green"), done("")]);
    crew.agents.turn("agy", [reports("done", "ok"), done("")]);
    crew.agents.turn(COORDINATOR, [done("Green.")]);
    crew.say("in green");
    assert_eq!((started(&crew).len(), crew.agents.sent("agy").len()), (3, 2), "it goes on where it was");
    tells_no_roles(&crew);
}

#[test]
fn it_knows_what_only_the_others_have() {
    let mut crew = Crew::home();
    let home = crew.paths.home.clone();
    for (folder, name) in [(".claude/skills", "design"), (".claude/skills", "both"), (".codex/skills", "both"), (".codex/skills", "charts")] {
        let folder = home.join(folder).join(name);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("SKILL.md"), format!("---\nname: {name}\ndescription: x\n---\n")).unwrap();
    }
    let runner = Runner::create(Store::open(&crew.paths.db).unwrap(), &crew.paths, solo().led_by(AgentKind::Codex), SOLO, None, &crew.project).unwrap();
    crew.hold(runner);
    crew.agents.turn(COORDINATOR, [done("one")]);
    crew.say("one");
    let prompt = crew.agents.world().started[0].prompt.clone();
    assert!(prompt.contains("Skills you do not have") && prompt.contains("- claude: design") && !prompt.contains("both") && !prompt.contains("charts"), "{prompt}");
}

#[test]
fn all_that_was_said_before_it_turns_is_kept() {
    let mut crew = open();
    crew.agents.turn(COORDINATOR, [done("one")]);
    crew.say("one");
    crew.says(COORDINATOR, (0..250).map(|n| DriverEvent::Notice(format!("notice {n}"))));
    crew.tell(crew_again());
    assert_eq!(crew.texts(Kind::Notice).iter().filter(|text| text.starts_with("notice ")).count(), 250);
}

#[test]
fn a_tool_that_ends_after_its_subagent_stays_with_the_job() {
    let mut crew = open();
    let tool = DriverEvent::ToolStart { id: "t".into(), name: "Read".into(), summary: "lib.rs".into(), agent: Some("a".into()) };
    crew.agents.turn(COORDINATOR, [help("first"), done("")]);
    crew.agents.turn(HELPER, [Step::Event(DriverEvent::SubagentStarted { native_id: "a".into(), name: "search".into() }), Step::Event(tool), reports("done", "ok"), done("")]);
    crew.agents.turn(COORDINATOR, [help("second"), done("")]);
    crew.agents.turn(HELPER, [Step::Event(DriverEvent::SubagentEnded { native_id: "a".into(), ok: Some(true), tokens: None }),
        Step::Event(DriverEvent::ToolEnd { id: "t".into(), ok: true, summary: String::new() }), reports("done", "ok"), done("")]);
    crew.agents.turn(COORDINATOR, [done("done")]);
    crew.say("go");
    let ends: Vec<_> = crew.events(Kind::ToolEnd).into_iter().filter(|event| event.payload["agent"] == "a").map(|event| event.job).collect();
    assert_eq!(ends, [Some(1)]);
}

#[test]
fn another_agent_hears_nothing_of_the_crew_before() {
    let mut crew = open();
    crew.agents.turn(COORDINATOR, [done("one")]);
    crew.say("one");
    crew.tell(crew_again());
    crew.agents.world().tasks.insert(COORDINATOR.into(), vec![BackgroundTask { id: "b1".into(), title: "cargo check".into(), running: true, ok: None }]);
    crew.agents.turn(COORDINATOR, [Step::Event(DriverEvent::BackgroundChanged), done("It is 42.")]);
    crew.say("remember 42");
    crew.agents.world().tasks.clear();
    crew.says(COORDINATOR, [DriverEvent::TaskFinished { id: "b1".into(), line: "cargo check".into(), ok: Some(true), exit: None, tail: String::new() }]);
    crew.run();
    crew.tell(Command::Become { name: SOLO.into(), def: Box::new(solo().led_by(AgentKind::Codex)) });
    crew.agents.turn(COORDINATOR, [done("42.")]);
    crew.say("what was it?");
    let told = crew.agents.sent(COORDINATOR).last().unwrap().clone();
    assert!(told.contains("remember 42") && told.contains("It is 42.") && told.contains("The background task 'cargo check' of Codex succeeded"), "{told}");
    assert_eq!(names_roles(&told), None, "{told}");
}

#[test]
fn they_change_places_once_both_have_ended_their_work() {
    use AgentKind::{Agy, Claude, Codex};
    let mut crew = open();
    crew.agents.turn(COORDINATOR, [help("x"), done("")]);
    crew.agents.turn(HELPER, [Step::Ask(command("cargo install x"), vec![reports("done", "ok"), done("")])]);
    assert_eq!(crew.say("one"), State::NeedsYou);
    let native = db::native(&crew.store.conn, &crew.session, COORDINATOR).unwrap();
    crew.tell(swap(Codex));
    assert_eq!(agents_of(&crew), [Claude, Codex, Agy]);
    // Wanted back before it came to it: nothing has happened.
    crew.tell(swap(Claude));
    assert_eq!(db::native(&crew.store.conn, &crew.session, COORDINATOR).unwrap(), native);
    crew.tell(swap(Codex));
    crew.agents.turn(COORDINATOR, [done("It is ok.")]);
    crew.allow(Scope::Once);
    assert_eq!((agents_of(&crew), crew.answers()), (vec![Codex, Claude, Agy], vec!["It is ok.".to_owned()]));
    let last = crew.agents.world().started.last().cloned().unwrap();
    assert!(last.def.agent == Codex && last.prompt.contains("can help you: claude, agy."), "{}", last.prompt);
    tells_no_roles(&crew);
}

#[test]
fn a_job_of_the_one_that_leads_now_is_done_by_it() {
    let mut crew = open();
    crew.agents.turn(COORDINATOR, [help("look at lib.rs"), Step::Ask(command("cargo install x"), vec![done("")])]);
    assert_eq!(crew.say("check it"), State::NeedsYou);
    crew.tell(swap(AgentKind::Codex));
    crew.agents.turn(COORDINATOR, [done("I looked: it is fine.")]);
    assert_eq!(crew.allow(Scope::Once), State::Idle);
    assert_eq!(crew.answers(), ["I looked: it is fine."]);
    let told = crew.agents.sent(COORDINATOR).last().unwrap().clone();
    assert!(told.contains("Its job was not done: look at lib.rs") && told.contains("answer the user") && told.contains("check it"), "{told}");
    tells_no_roles(&crew);
}

#[test]
fn the_question_about_more_rounds_goes_with_its_job() {
    let mut crew = open();
    crew.agents.turn(COORDINATOR, [help("x"), done("")]);
    for _ in 0..3 {
        crew.agents.turn(HELPER, [reports("partial", "a part"), done("")]);
        crew.agents.turn(COORDINATOR, [help("more"), done("")]);
    }
    assert_eq!(crew.say("go"), State::NeedsYou);
    assert!(crew.cards().iter().any(|(.., card)| matches!(card, Card::Rounds)));
    crew.agents.turn(COORDINATOR, [done("The rest is done.")]);
    assert_eq!(crew.tell(swap(AgentKind::Codex)), State::Idle);
    assert!(crew.cards().is_empty(), "{:?}", crew.cards());
    assert_eq!(crew.answers(), ["The rest is done."]);
}

#[test]
fn it_goes_on_with_the_agents_that_are_turned_on_now() {
    use AgentKind::{Agy, Claude, Codex};
    let mut crew = open();
    crew.agents.turn(COORDINATOR, [done("one")]);
    crew.say("one");
    let native = db::native(&crew.store.conn, &crew.session, COORDINATOR).unwrap();
    for (on, helpers) in [(&["claude", "agy"][..], vec![Agy]), (&["claude"], vec![Claude]), (&["codex"], vec![Codex]), (&["claude", "codex", "agy"], vec![Codex, Agy])] {
        turned_on(&crew, on);
        crew.restore();
        assert_eq!(agents_of(&crew), [vec![Claude], helpers].concat(), "{on:?}");
        db::definition(&crew.store.conn, &crew.session).unwrap().validate().unwrap();
    }
    assert_eq!(db::native(&crew.store.conn, &crew.session, COORDINATOR).unwrap(), native, "who leads goes on as before");
    // The one that led is turned off: another one takes its place and none that is off helps.
    turned_on(&crew, &["codex", "agy"]);
    crew.restore();
    crew.tell(swap(Codex));
    crew.restore();
    assert_eq!(agents_of(&crew), [Codex, Agy]);
    crew.agents.turn(COORDINATOR, [done("two")]);
    crew.say("two");
    tells_no_roles(&crew);
}

#[test]
fn the_only_agent_and_its_second_session_both_make_room() {
    let mut crew = open();
    turned_on(&crew, &["codex"]);
    let def = CrewDef::solo(&crate::config::Config::load(&crew.paths).unwrap()).unwrap();
    let runner = Runner::create(Store::open(&crew.paths.db).unwrap(), &crew.paths, def, SOLO, None, &crew.project).unwrap();
    crew.hold(runner);
    crew.agents.turn(COORDINATOR, [help("x"), done("")]);
    crew.agents.turn(HELPER, [reports("done", "ok"), done("")]);
    crew.agents.turn(COORDINATOR, [done("one")]);
    crew.say("one");
    let room = || [Step::Event(DriverEvent::Compacted { before: Some(90_000), after: Some(9_000) }), done("")];
    crew.agents.turn(COORDINATOR, room());
    crew.agents.turn(HELPER, room());
    crew.tell(Command::MakeRoomAll);
    let made: Vec<String> = crew.texts(Kind::Notice).into_iter().filter(|text| text.contains("made room")).collect();
    assert!(made.len() == 2 && made.iter().any(|text| text.starts_with("Helper")), "{made:?}");
    tells_no_roles(&crew);
}

#[test]
fn what_was_not_heard_loses_the_words_of_the_crew() {
    let mut crew = open();
    crew.tell(crew_again());
    crew.agents.turn(COORDINATOR, [give("executor", "add it"), done("")]);
    crew.agents.turn("executor", [report("done", "Added."), done("")]);
    crew.agents.turn(COORDINATOR, [Step::Event(DriverEvent::Exited { error: Some("it broke".into()), code: None })]);
    crew.say("add the button");
    crew.tell(Command::Become { name: SOLO.into(), def: Box::new(solo().led_by(AgentKind::Codex)) });
    crew.agents.turn(COORDINATOR, [done("It is there.")]);
    crew.say("and?");
    let told = crew.agents.sent(COORDINATOR).last().unwrap().clone();
    assert!(told.contains("add the button") && told.contains("Other agents have worked on it") && names_roles(&told).is_none(), "{told}");
}

/// In a crew the same words are only a note, see `review28_2_a_turn_for_a_task_of_the_turn_before_makes_no_answer`.
#[test]
fn what_the_agent_says_after_its_task_ended_is_an_answer() {
    use super::tasks::{finished, starts, task};
    let mut crew = open();
    crew.agents.turn(COORDINATOR, starts(&crew, COORDINATOR, vec![task("b1", "cargo build")]).into_iter()
        .chain([done("Started."), finished("b1", "cargo build", Some(true), Some(0), "Built"),
            Step::Event(DriverEvent::TurnStarted), done("The build passed.")]));
    crew.say("build, and tell me when it is over");
    assert_eq!((crew.answers(), crew.texts(Kind::Said)), (vec!["Started.".to_owned(), "The build passed.".into()], vec![]));
    let view = crate::crew::view::View::open(&crew.store, &crew.session).unwrap();
    assert_eq!(view.turns.iter().filter_map(|turn| turn.answer()).map(|answer| answer.text.as_str()).collect::<Vec<_>>(), ["Started.", "The build passed."]);
}
