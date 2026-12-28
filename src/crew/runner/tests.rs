use super::*;
use crate::crew::db::{Card, Command, Decision, Event, Fate, JobState, Kind, Scope};
use crate::crew::def::{COORDINATOR, Mode, RoleDef, RunRule};
use crate::crew::driver::mock::{Agents, Step, command, cut, done, ended, say};
use crate::crew::driver::{self as agents, BackgroundTask, DriverEvent};
use crate::crew::policy::OwnedKind;
use crate::model::AgentKind;
use crate::noise;
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::process::Command as Program;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

mod background;
mod cli;
mod host;
mod later;
mod permissions;
mod queue;
mod quota;
mod restart;
mod roles;
mod room;
mod solo;
mod tasks;

const MINUTE: i64 = 60_000;

/// A crew of scripted agents in a git project of a temporary home.
struct Crew {
    _home: Option<tempfile::TempDir>,
    paths: Paths,
    project: PathBuf,
    agents: Agents,
    clock: Arc<AtomicI64>,
    store: Store,
    runner: Option<Runner>,
    session: String,
}

/// The default crew with the given mode, and without the roles that check changes.
fn crew_without_checks(mode: Mode) -> CrewDef {
    let mut def = CrewDef { mode, ..CrewDef::built_in() };
    def.roles.retain(|_, role| role.run == RunRule::OnRequest);
    def
}

/// Gives a runner the scripted agents and the clock of the test.
fn scripted(runner: &mut Runner, agents: &Agents, clock: &Arc<AtomicI64>) {
    let (agents, clock) = (agents.clone(), clock.clone());
    runner.start = Box::new(move |role| agents.start(role));
    runner.clock = Box::new(move || clock.load(Ordering::Relaxed));
    runner.explain = Arc::new(|_, _| anyhow::bail!("nobody explains"));
}

impl Crew {
    fn new() -> Self { Self::with(crew_without_checks(Mode::Auto)) }

    fn with(def: CrewDef) -> Self {
        let mut crew = Self::home();
        crew.open(def, None).unwrap();
        crew
    }

    /// The home and the project, before any crew.
    fn home() -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().canonicalize().unwrap();
        let project = root.join("Projects/app");
        fs::create_dir_all(project.join("tests")).unwrap();
        for (file, text) in [("lib.rs", "fn one() {}\n"), ("tests/one.rs", "// one\n")] { fs::write(project.join(file), text).unwrap(); }
        for args in [&["init", "-q"][..], &["add", "."], &["-c", "user.name=T", "-c", "user.email=t@example.com", "commit", "-qm", "start"]] {
            assert!(Program::new("git").args(args).current_dir(&project).env("GIT_CONFIG_GLOBAL", "/dev/null").status().unwrap().success());
        }
        Self::at(&root, Some(home))
    }

    fn at(root: &Path, home: Option<tempfile::TempDir>) -> Self {
        let (paths, project) = (Paths::with_home(root), root.join("Projects/app"));
        paths.ensure().unwrap();
        let (store, agents) = (Store::open(&paths.db).unwrap(), Agents::new(&paths.db));
        let clock = Arc::new(AtomicI64::new(crate::model::now_ms()));
        Crew { _home: home, paths, project, agents, clock, store, runner: None, session: String::new() }
    }

    fn open(&mut self, def: CrewDef, session: Option<&str>) -> Result<()> {
        let runner = Runner::create(Store::open(&self.paths.db)?, &self.paths, def, "default", session, &self.project)?;
        self.hold(runner);
        Ok(())
    }

    fn hold(&mut self, mut runner: Runner) {
        scripted(&mut runner, &self.agents, &self.clock);
        self.session = runner.session().to_owned();
        self.runner = Some(runner);
    }

    /// frag dies: nothing is written any more.
    fn kill(&mut self) { self.runner = None; }

    fn restore(&mut self) {
        self.kill();
        let runner = Runner::restore(Store::open(&self.paths.db).unwrap(), &self.paths, &self.session).unwrap();
        self.hold(runner);
    }

    /// Steps until nothing moves any more.
    fn run(&mut self) -> State {
        for _ in 0..500 {
            if let Progress::Rests(state) = self.runner.as_mut().expect("a runner").step().unwrap() { return state; }
        }
        panic!("the crew never rests");
    }

    fn tell(&mut self, command: Command) -> State {
        let id = db::send(&self.store.conn, &self.session, &command).unwrap();
        let state = self.run();
        assert_eq!(db::fate(&self.store.conn, id).unwrap(), Fate::Applied, "{command:?}");
        state
    }

    fn refused(&mut self, command: Command) -> String {
        let id = db::send(&self.store.conn, &self.session, &command).unwrap();
        self.run();
        match db::fate(&self.store.conn, id).unwrap() {
            Fate::Refused(why) => why,
            other => panic!("{command:?} was {other:?}"),
        }
    }

    fn say(&mut self, text: &str) -> State { self.tell(Command::Message(text.into())) }

    fn events(&self, kind: Kind) -> Vec<Event> {
        db::events(&self.store.conn, &self.session, 0).unwrap().into_iter().filter(|event| event.kind == kind).collect()
    }

    fn texts(&self, kind: Kind) -> Vec<String> { self.events(kind).into_iter().map(|event| event.text).collect() }

    fn answers(&self) -> Vec<String> { self.texts(Kind::Answer) }

    fn cards(&self) -> Vec<(i64, String, Card)> { db::cards(&self.store.conn, &self.session).unwrap() }

    /// The one open card, with what the role wants.
    fn card(&self) -> (i64, String, String) {
        match &self.cards()[..] {
            [(id, role, Card::Permission { what, .. })] => (*id, role.clone(), what.clone()),
            other => panic!("expected one permission card: {other:?}"),
        }
    }

    fn allow(&mut self, scope: Scope) -> State {
        let (request, ..) = self.card();
        self.tell(Command::Decide { request, decision: Decision::Allow, scope })
    }

    fn deny(&mut self, reason: &str) -> State {
        let (request, ..) = self.card();
        self.tell(Command::Decide { request, decision: Decision::Deny { reason: reason.into() }, scope: Scope::Once })
    }

    fn job(&self, id: i64) -> db::Job { db::job(&self.store.conn, &self.session, id).unwrap() }

    fn jobs(&self) -> usize { db::jobs(&self.store.conn, &self.session).unwrap().len() }

    fn open_items(&self) -> Vec<String> {
        db::open_items(&self.store.conn, &self.session).unwrap().into_iter().flat_map(|(_, items)| items).collect()
    }

    /// Writes a file when the agent gets there.
    fn writes(&self, file: impl AsRef<Path>, text: &'static str) -> Step {
        let path = self.project.join(file);
        Step::Do(Box::new(move || fs::write(path, text).unwrap()))
    }

    fn pass(&self, ms: i64) { self.clock.fetch_add(ms, Ordering::Relaxed); }
}

fn give(role: &str, instruction: &str) -> Step { Step::Call("crew_run", json!({"role":role,"instruction":instruction})) }

fn report(status: &str, did: &str) -> Step {
    let why = if status == "done" { "" } else { "it stopped there" };
    Step::Call("crew_report", json!({"status":status,"did":did,"why":why}))
}

fn changed(path: &Path) -> Step { Step::Event(DriverEvent::FileChange { path: path.to_string_lossy().into_owned() }) }

/// The text without what frag marks as its own.
fn own_words(text: &str) -> String { noise::user_text(text) }

/// Whoever watches reads what the agent says when it goes on to work, not when it says the next thing.
#[test]
fn a_message_before_a_tool_is_in_the_log_at_once_and_only_once() {
    let mut crew = Crew::new();
    let tool = |id: &str| Step::Event(DriverEvent::ToolStart { id: id.into(), name: "Read".into(), summary: "a.rs".into(), agent: None });
    crew.agents.turn(COORDINATOR, [say("I look."), tool("1"), tool("2"), say("One more."), tool("3"), say("Two files."), done("Two files.")]);
    assert_eq!(crew.say("how many files?"), State::Idle);
    assert_eq!((crew.answers(), crew.texts(Kind::Said)), (vec!["Two files.".to_owned()], vec!["I look.".to_owned(), "One more.".into()]));
    let kinds: Vec<Kind> = db::events(&crew.store.conn, &crew.session, 0).unwrap().iter().map(|event| event.kind).filter(|kind| matches!(kind, Kind::Said | Kind::Tool)).collect();
    assert_eq!(kinds, [Kind::Said, Kind::Tool, Kind::Tool, Kind::Said, Kind::Tool]);
}

#[test]
fn a_question_is_answered_without_other_roles() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [say("I look."), say("Two files."), done("Two files.")]);
    assert_eq!(crew.say("how many files?"), State::Idle);
    assert_eq!(crew.answers(), ["Two files."]);
    assert_eq!(crew.texts(Kind::Said), ["I look."]);
    assert_eq!(crew.jobs(), 0);
    let world = crew.agents.world();
    assert_eq!(world.started.len(), 1);
    assert_eq!(world.sent[0].1.text, "how many files?");
}

/// The user got one result in three roles, in two languages.
#[test]
fn all_results_come_in_one_message_and_get_one_answer() {
    let mut crew = Crew::with(CrewDef::built_in());
    crew.agents.turn(COORDINATOR, [give("executor", "add the function"), say("I gave it to the Executor."), done("I gave it to the Executor.")]);
    crew.agents.turn("executor", [crew.writes("lib.rs", "fn one() {}\nfn two() {}\n"), changed(&crew.project.join("lib.rs")),
        report("done", "Added two()."), done("Done, in English.")]);
    crew.agents.turn("tester", [report("done", "All tests pass."), done("")]);
    crew.agents.turn("reviewer", [report("done", "No findings."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Hotovo, testy presli.")]);
    assert_eq!(crew.say("pridaj funkciu two"), State::Idle);
    assert_eq!(crew.answers(), ["Hotovo, testy presli."]);
    let results = crew.agents.sent(COORDINATOR).pop().unwrap();
    for part in ["executor: done", "Added two().", "M ", "lib.rs", "All tests pass.", "No findings.", "pridaj funkciu two"] {
        assert!(results.contains(part), "{part} is missing: {results}");
    }
    assert!(noise::only_crew_notes(&results));
    let job = &crew.agents.sent("executor")[0];
    assert!(job.contains("pridaj funkciu two") && job.contains("add the function"), "{job}");
    assert!(crew.agents.sent("tester")[0].contains("crew_diff"));
    assert_eq!(crew.texts(Kind::Result), ["Added two().", "No findings.", "All tests pass."]);
}

#[test]
fn a_role_without_a_report_counts_as_partial() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "do it")]);
    crew.agents.turn("executor", [Step::Event(DriverEvent::TextDelta("I did ".into())), Step::Event(DriverEvent::TextDelta("half.".into()))]);
    crew.agents.turn(COORDINATOR, [done("Half of it.")]);
    crew.say("go");
    let job = crew.job(1);
    assert_eq!(job.state, JobState::Partial);
    assert_eq!(job.report.unwrap().did, "I did half.");
    assert_eq!(crew.open_items(), ["executor: partial"]);
}

#[test]
fn a_failed_turn_is_an_error_and_no_answer() {
    let fails = |why: &str| [Step::Event(DriverEvent::ProtocolError(why.into())), done(why)];
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, fails("API error 500"));
    assert_eq!(crew.say("hello"), State::Idle);
    assert_eq!((crew.answers().len(), crew.texts(Kind::Error)), (0, vec!["API error 500".to_owned()]));
    crew.agents.turn(COORDINATOR, [give("executor", "do it")]);
    crew.agents.turn("executor", fails("overloaded"));
    crew.agents.turn(COORDINATOR, []);
    crew.say("go");
    assert_eq!(crew.open_items(), ["coordinator: partial: API error 500", "executor: partial: overloaded"]);
    let notices = crew.texts(Kind::Notice);
    assert!(notices.len() == 2 && notices[0].contains("goes along with your next message") && notices[1] == "The Coordinator ended without an answer.", "{notices:?}");
}

#[test]
fn messages_reach_the_next_turn_once_and_word_for_word() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [Step::Ask(command("cargo install x"), vec![done("one")])]);
    crew.agents.turn(COORDINATOR, [done("two")]);
    assert_eq!(crew.say("first"), State::NeedsYou);
    crew.say("  same\ntext ");
    crew.say("  same\ntext ");
    assert_eq!(crew.agents.sent(COORDINATOR).len(), 1);
    crew.allow(Scope::Once);
    assert_eq!(crew.agents.sent(COORDINATOR)[1], "  same\ntext \n\n  same\ntext ");
    assert_eq!(crew.answers(), ["one", "two"]);
}

#[test]
fn a_message_holds_the_waiting_jobs_and_names_them() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "first part"), give("planner", "second part")]);
    crew.agents.turn("executor", [Step::Ask(command("cargo install x"), vec![report("done", "One."), done("")])]);
    crew.agents.turn(COORDINATOR, [Step::Call("crew_continue", json!({})), done("It goes on.")]);
    crew.agents.turn("planner", [report("done", "Two."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Both are done.")]);
    crew.say("build it");
    crew.say("how far is it?");
    assert_eq!(crew.allow(Scope::Once), State::Idle);
    let text = &crew.agents.sent(COORDINATOR)[1];
    assert_eq!(own_words(text), "how far is it?");
    assert!(text.contains("2") && text.contains("planner") && text.contains("second part"), "{text}");
    // The job keeps the message it was given for.
    assert!(crew.agents.sent("planner")[0].contains("build it"));
    assert_eq!(crew.answers(), ["Both are done."]);
}

#[test]
fn stop_ends_the_turn_and_says_what_was_not_sent() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "first"), give("planner", "second")]);
    crew.agents.turn("executor", [Step::Wait]);
    crew.agents.turn(COORDINATOR, [done("Yes.")]);
    assert_eq!(crew.say("build it"), State::Works);
    crew.say("and also this");
    assert_eq!(crew.tell(Command::Stop), State::Idle);
    let (sent, not_sent) = (crew.events(Kind::User), crew.events(Kind::NotSent));
    assert_eq!(not_sent.iter().map(|event| event.parent).collect::<Vec<_>>(), [Some(sent[1].id)]);
    assert_eq!([crew.job(1).state, crew.job(2).state], [JobState::Stopped, JobState::Stopped]);
    crew.say("are you there?");
    let text = &crew.agents.sent(COORDINATOR)[1];
    assert_eq!(own_words(text), "are you there?");
    assert!(text.contains("stopped") && text.contains("first"), "{text}");
    assert_eq!(crew.answers(), ["Yes."]);
}

#[test]
fn the_user_decides_about_a_fourth_round() {
    let mut crew = Crew::new();
    for round in 0..4 {
        crew.agents.turn(COORDINATOR, [give("executor", "again"), done("")]);
        if round < 3 { crew.agents.turn("executor", [report("done", "Once more."), done("")]); }
    }
    assert_eq!(crew.say("go"), State::NeedsYou);
    let cards = crew.cards();
    let [(request, _, Card::Rounds)] = &cards[..] else { panic!("{cards:?}") };
    crew.agents.turn("executor", [report("done", "The last time."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Enough.")]);
    assert_eq!(crew.tell(Command::Decide { request: *request, decision: Decision::Allow, scope: Scope::Once }), State::Idle);
    assert_eq!(crew.answers(), ["Enough."]);
}

#[test]
fn a_question_of_the_coordinator_waits_for_the_user() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [Step::Call("crew_ask", json!({"question":"Which one?","options":["a","b"]})), done("I asked.")]);
    crew.agents.turn(COORDINATOR, [done("a it is.")]);
    assert_eq!(crew.say("take one"), State::NeedsYou);
    let question = crew.events(Kind::Question).pop().unwrap();
    assert_eq!((question.text.as_str(), &question.payload["options"]), ("Which one?", &json!(["a", "b"])));
    assert!(crew.answers().is_empty());
    assert_eq!(crew.say("a"), State::Idle);
    assert_eq!(crew.answers(), ["a it is."]);
}

#[test]
fn a_question_of_a_role_goes_to_the_coordinator() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "name the file")]);
    crew.agents.turn("executor", [Step::Call("crew_ask", json!({"question":"Which name?"})), report("done", "I wait."), done("")]);
    crew.agents.turn(COORDINATOR, [give("executor", "name it lib.rs")]);
    crew.agents.turn("executor", [report("done", "Named."), done("")]);
    crew.agents.turn(COORDINATOR, [done("It is lib.rs.")]);
    assert_eq!(crew.say("name it"), State::Idle, "the user is not asked");
    assert_eq!([crew.job(1).state, crew.job(2).state], [JobState::Partial, JobState::Done]);
    assert!(crew.agents.sent(COORDINATOR)[1].contains("Which name?"));
    assert!(crew.texts(Kind::Question).is_empty());
    assert_eq!(crew.answers(), ["It is lib.rs."]);
    let started = crew.agents.world().started.iter().filter(|start| start.role == "executor").count();
    assert_eq!(started, 1, "the same agent goes on");
}

#[test]
fn large_escaped_message_is_refused_before_queueing() {
    let mut crew = Crew::new();
    let runner = crew.runner.as_mut().unwrap();
    let error = runner.carry_out(Command::Message("\0".repeat(12 << 20)), None).unwrap_err();
    assert!(error.to_string().contains("too large"));
    assert!(crew.events(Kind::User).is_empty());
    crew.agents.turn(COORDINATOR, [done("Here.")]);
    crew.say("next");
    assert_eq!(crew.answers(), ["Here."]);
}

#[test]
fn queued_images_and_replay_fit_separate_turns() {
    for replay in [false, true] {
        let mut crew = Crew::new();
        let shot = crew.project.join("shot.gif");
        fs::write(&shot, b"GIF89a\x01\0\x01\0").unwrap();
        let images = |text: &str| Command::Images { text: text.into(), images: vec![shot.clone(); 6], numbers: Vec::new() };
        if replay {
            crew.agents.turn(COORDINATOR, [Step::Event(DriverEvent::ProtocolError("offline".into())), cut("")]);
            crew.tell(images("first"));
        } else {
            db::send(&crew.store.conn, &crew.session, &images("first")).unwrap();
        }
        crew.agents.turn(COORDINATOR, [done("One.")]);
        crew.agents.turn(COORDINATOR, [done("Two.")]);
        crew.tell(images("second"));
        assert_eq!(crew.answers(), ["One.", "Two."]);
        assert!(crew.agents.world().sent.iter().all(|(_, turn)| turn.images.len() == 6));
        assert!(db::waiting_messages(&crew.store.conn, &crew.session).unwrap().is_empty());
    }
}

#[test]
fn failed_split_messages_pause_and_resume_in_order() {
    for replay in [false, true] {
        let mut crew = Crew::new();
        let shot = crew.project.join("shot.gif");
        fs::write(&shot, b"GIF89a\x01\0\x01\0").unwrap();
        let images = |text: &str| Command::Images { text: text.into(), images: vec![shot.clone(); 6], numbers: Vec::new() };
        let offline = || [Step::Event(DriverEvent::ProtocolError("offline".into())), cut("")];
        if replay {
            crew.agents.turn(COORDINATOR, offline());
            crew.tell(images("first batch"));
        } else {
            db::send(&crew.store.conn, &crew.session, &images("first batch")).unwrap();
        }
        crew.agents.turn(COORDINATOR, offline());
        crew.agents.turn(COORDINATOR, offline());
        crew.agents.turn(COORDINATOR, [done("One.")]);
        crew.agents.turn(COORDINATOR, [done("Two.")]);
        assert_eq!(crew.tell(images("second batch")), State::Paused);
        assert!(crew.texts(Kind::Notice).iter().any(|text| text.contains("paused") && text.contains("queued")));
        crew.restore();
        assert_eq!(crew.run(), State::Paused);
        assert_eq!(crew.tell(Command::Pause(false)), State::Paused);
        assert_eq!(crew.tell(Command::Pause(false)), State::Idle);
        assert_eq!(crew.answers(), ["One.", "Two."]);
        let sent = crew.agents.sent(COORDINATOR);
        assert_eq!(sent.len(), 4 + usize::from(replay));
        assert_eq!(sent[sent.len() - 3], sent[sent.len() - 2]);
        assert!(sent[..sent.len() - 1].iter().all(|text| text.contains("first batch") && !text.contains("second batch")));
        assert!(sent.last().unwrap().contains("second batch"));
        assert!(crew.agents.world().sent.iter().all(|(_, turn)| turn.images.len() == 6));
        assert!(db::waiting_messages(&crew.store.conn, &crew.session).unwrap().is_empty());
    }
}

#[test]
fn task_words_do_not_consume_user_input() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [say("The build passed."), Step::Event(DriverEvent::TaskTurnOver),
        Step::Event(DriverEvent::ProtocolError("did not begin".into())), cut("")]);
    crew.say("which build?");
    crew.agents.turn(COORDINATOR, [done("Yesterday's.")]);
    crew.say("again");
    assert!(crew.agents.sent(COORDINATOR)[1].contains("which build?"));
    assert_eq!(crew.answers(), ["Yesterday's."]);
}

#[test]
fn cut_discards_calls_and_keeps_progress() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "do not run"), cut("Halfway.")]);
    crew.say("start");
    assert_eq!(crew.jobs(), 0);
    assert!(crew.answers().is_empty());
    assert_eq!(crew.texts(Kind::Said), ["Halfway."]);
    assert!(!crew.open_items().is_empty());
    crew.agents.turn(COORDINATOR, [give("executor", "go")]);
    crew.agents.turn("executor", [report("done", "Declared."), cut("Not done.")]);
    crew.agents.turn(COORDINATOR, [done("Partial.")]);
    crew.say("again");
    assert_eq!(crew.job(1).state, JobState::Partial);
}

#[test]
fn images_go_with_their_message_as_private_copies() {
    let mut crew = Crew::new();
    let shot = crew.project.join("shot.gif");
    fs::write(&shot, b"GIF89a\x01\0\x01\0").unwrap();
    crew.agents.turn(COORDINATOR, [done("A pixel.")]);
    crew.agents.turn(COORDINATOR, [done("Nothing new.")]);
    crew.tell(Command::Images { text: "what is this?".into(), images: vec![shot.clone()], numbers: vec![4] });
    fs::remove_file(&shot).unwrap();
    crew.say("and now?");
    let sent: Vec<Vec<PathBuf>> = crew.agents.world().sent.iter().map(|(_, turn)| turn.images.clone()).collect();
    assert_eq!((sent[0].len(), sent[1].len()), (1, 0));
    assert!(sent[0][0].starts_with(&crew.paths.data_dir) && sent[0][0].exists());
    assert!(crew.agents.world().sent[0].1.text.contains("The attached images are, in this order: [Image #4]."));
    let many = vec![shot; 11];
    assert!(crew.refused(Command::Images { text: String::new(), images: many, numbers: Vec::new() }).contains("10"));
}

#[test]
fn the_agents_are_told_what_an_at_means() {
    let mut crew = Crew::new();
    fs::create_dir_all(crew.project.join("src")).unwrap();
    crew.agents.turn(COORDINATOR, [done("Fine.")]);
    crew.agents.turn(COORDINATOR, [done("Fine.")]);
    crew.say("look at @src");
    crew.say("ask me@example.com");
    let sent: Vec<String> = crew.agents.world().sent.iter().map(|(_, turn)| turn.text.clone()).collect();
    assert!(sent[0].starts_with("look at @src\n") && sent[0].contains(&format!("- folder {}", crew.project.join("src").display())), "{}", sent[0]);
    assert!(!sent[1].contains("named with @"), "{}", sent[1]);
}

#[test]
fn only_a_silent_turn_is_a_stall() {
    let tool = |end: bool| Step::Event(if end { DriverEvent::ToolEnd { id: "1".into(), ok: true, summary: String::new() } }
        else { DriverEvent::ToolStart { id: "1".into(), name: "Bash".into(), summary: "cargo test".into(), agent: None } });
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [tool(false), Step::Wait]);
    assert_eq!(crew.say("test it"), State::Works);
    // A running tool may take as long as it wants.
    crew.pass(600 * MINUTE);
    assert_eq!(crew.run(), State::Works);
    crew.tell(Command::Stop);

    crew.agents.turn(COORDINATOR, [Step::Wait]);
    crew.say("again");
    // A computer that slept has not waited.
    crew.pass(600 * MINUTE);
    assert_eq!(crew.run(), State::Works);
    let rests: Vec<State> = (0..10).map(|_| { crew.pass(MINUTE); crew.run() }).collect();
    assert_eq!((rests[7], rests[9]), (State::Works, State::Paused));
    assert!(crew.texts(Kind::Notice).last().unwrap().contains("10 minutes"));
    assert!(crew.agents.world().alive.is_empty());
    crew.agents.turn(COORDINATOR, [done("Now it is.")]);
    assert_eq!(crew.tell(Command::Pause(false)), State::Idle);
    assert!(crew.agents.sent(COORDINATOR).last().unwrap().contains("again"));
    assert_eq!(crew.answers().last().unwrap(), "Now it is.");
}

/// A question that waits for the user is no silence of the agent. A yes that the agent does not fetch is one.
#[test]
fn an_agent_that_does_not_take_its_yes_is_silent() {
    let tool = |id: &str, name: &str| Step::Event(DriverEvent::ToolStart { id: id.into(), name: name.into(), summary: "cargo install x".into(), agent: None });
    // Also beside another tool, such as the subagent that asked.
    for subagent in [false, true] {
        let mut crew = Crew::with(crew_without_checks(Mode::Edits));
        (crew.agents.world().later, crew.agents.world().untaken) = (Some(true), true);
        let first = if subagent { tool("0", "Agent") } else { say("I install it.") };
        crew.agents.turn(COORDINATOR, [first, tool("1", "Bash"), Step::Ask(command("cargo install x"), vec![Step::Wait])]);
        assert_eq!(crew.say("install it"), State::NeedsYou);
        for _ in 0..20 { crew.pass(MINUTE); assert_eq!(crew.run(), State::NeedsYou); }
        let request = crew.card().0;
        db::send(&crew.store.conn, &crew.session, &Command::Decide { request, decision: Decision::Allow, scope: Scope::Once }).unwrap();
        assert_eq!(crew.run(), State::Works);
        let rests: Vec<State> = (0..11).map(|_| { crew.pass(MINUTE); crew.run() }).collect();
        assert_eq!((rests[7], rests[10]), (State::Works, State::Paused), "{subagent}");
        assert_eq!(crew.texts(Kind::Settled), ["withdrawn"]);
    }
}

#[test]
fn what_an_agent_only_tells_is_no_failure_of_its_job() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "do it")]);
    crew.agents.turn("executor", [Step::Event(DriverEvent::Notice("It has no auto.".into())), report("done", "Did it."), done("")]);
    crew.agents.turn(COORDINATOR, [done("ok")]);
    assert_eq!(crew.say("do it"), State::Idle);
    assert_eq!(crew.job(1).state, JobState::Done);
    assert!(crew.texts(Kind::Notice).contains(&"It has no auto.".to_owned()) && crew.texts(Kind::Error).is_empty());
}

#[test]
fn a_turn_the_agent_starts_itself_is_a_turn_of_the_role() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [done("Started."), Step::Event(DriverEvent::TurnStarted), say("The build passed."), done("The build passed.")]);
    assert_eq!(crew.say("build in the background"), State::Idle);
    assert_eq!(crew.answers(), ["Started.", "The build passed."]);
    crew.agents.turn(COORDINATOR, [done("Yes.")]);
    crew.say("still there?");
    assert_eq!(crew.answers().len(), 3);
}

#[test]
fn a_job_goes_on_when_the_task_it_waits_for_ends() {
    let task = |running| BackgroundTask { id: "b1".into(), title: "cargo test".into(), running, ok: Some(true) };
    let mut crew = Crew::new();
    crew.agents.world().tasks.insert("executor".into(), vec![task(true)]);
    let changed = || Step::Event(DriverEvent::BackgroundChanged);
    let waits = json!({"status":"partial","did":"Started the tests.","why":"they run","waits_for":["b1", "unknown"]});
    let agents = crew.agents.clone();
    let end = Step::Do(Box::new(move || { agents.world().tasks.insert("executor".into(), vec![task(false)]); }));
    crew.agents.turn(COORDINATOR, [give("executor", "test it")]);
    crew.agents.turn("executor", [changed(), Step::Call("crew_report", waits), done(""), end, changed()]);
    crew.agents.turn("executor", [report("done", "Tests passed."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Passed.")]);
    assert_eq!(crew.say("go"), State::Idle);
    assert!(crew.agents.sent("executor")[1].contains("b1"));
    assert_eq!(crew.job(1).state, JobState::Done);
    assert_eq!(crew.answers(), ["Passed."]);
}

#[test]
fn tokens_are_counted_and_never_stop_a_crew() {
    let usage = || Step::Event(DriverEvent::Usage { new: 900_000_000, cached: 7, out: 5 });
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [usage(), give("executor", "a lot")]);
    crew.agents.turn("executor", [usage(), usage(), report("done", "A lot."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Fine.")]);
    assert_eq!(crew.say("go"), State::Idle);
    let tokens = crew.job(1).seen.tokens;
    assert_eq!((tokens.new, tokens.cached, tokens.out), (1_800_000_000, 14, 10));
    let total: i64 = crew.store.conn.query_row("SELECT SUM(tokens_new) FROM crew_roles WHERE session_id=?1", [&crew.session], |row| row.get(0)).unwrap();
    assert_eq!(total, 2_700_000_000);
}

#[test]
fn commands_of_an_earlier_runner_are_not_applied() {
    let mut crew = Crew::new();
    let old = db::send(&crew.store.conn, &crew.session, &Command::Message("old".into())).unwrap();
    crew.restore();
    assert_eq!(crew.run(), State::Idle);
    assert_eq!(db::fate(&crew.store.conn, old).unwrap(), Fate::Cancelled);
    assert!(crew.agents.world().sent.is_empty());
    let back = db::send(&crew.store.conn, &crew.session, &Command::Message("no".into())).unwrap();
    assert!(db::cancel(&crew.store.conn, back).unwrap());
    crew.run();
    assert!(!db::cancel(&crew.store.conn, back).unwrap());
    assert!(crew.agents.world().sent.is_empty());
    // Taken once, whatever happens next.
    let taken = db::send(&crew.store.conn, &crew.session, &Command::Stop).unwrap();
    assert_eq!(db::take(&crew.store.conn, &crew.session).unwrap(), Some((taken, Command::Stop)));
    assert_eq!(db::take(&crew.store.conn, &crew.session).unwrap(), None);
}

#[test]
fn finish_and_drop_end_every_agent() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "wait")]);
    crew.agents.turn("executor", [Step::Wait]);
    crew.say("go");
    assert_eq!(crew.agents.world().alive.len(), 2);
    assert_eq!(crew.tell(Command::Finish), State::Done);
    assert!(crew.agents.world().alive.is_empty());
    crew.agents.turn(COORDINATOR, [Step::Wait]);
    crew.restore();
    crew.say("once more");
    assert_eq!(crew.agents.world().alive.len(), 1);
    crew.kill();
    assert!(crew.agents.world().alive.is_empty());
}

#[test]
fn a_file_outside_git_is_only_named_to_the_checks() {
    let mut crew = Crew::new();
    crew.tell(Command::SetRole { name: "tester".into(), role: CrewDef::built_in().roles.remove("tester") });
    let file = crew.paths.home.join(".profile");
    fs::write(&file, "old\n").unwrap();
    let edit = OwnedKind::Edit(vec![file.clone()]);
    crew.agents.turn(COORDINATOR, [give("executor", "change my profile")]);
    crew.agents.turn("executor", [Step::Ask(edit, vec![crew.writes(&file, "new\n"), changed(&file), changed(Path::new("/tmp/frag-notes.txt")), report("done", "Changed."), done("")])]);
    crew.agents.turn("tester", [report("done", "Fine."), done("")]);
    crew.agents.turn(COORDINATOR, [done("ok")]);
    crew.say("change my profile");
    while let Some(State::NeedsYou) = crew.runner.as_ref().map(|runner| runner.state) { crew.allow(Scope::Once); }
    assert_eq!(fs::read_to_string(&file).unwrap(), "new\n");
    let listed: Vec<_> = crew.events(Kind::Changes).into_iter().filter(|event| event.payload["files"].as_array().is_some_and(|files| !files.is_empty())).collect();
    assert!(listed.is_empty(), "frag follows no files outside git");
    let jobs = db::jobs(&crew.store.conn, &crew.session).unwrap();
    assert_eq!(jobs[0].seen.facts.outside, std::slice::from_ref(&file));
    let checks: Vec<_> = crew.events(Kind::Turn).into_iter().filter(|turn| turn.job.is_some_and(|job| job > 1)).collect();
    assert!(!checks.is_empty() && checks.iter().all(|turn| turn.text.contains(file.to_str().unwrap()) && !turn.text.contains("frag-notes")), "{checks:?}");
}

/// Git lists neither, so the checks would not know of them.
#[test]
fn ignored_files_and_agent_settings_are_named_too() {
    let mut crew = Crew::new();
    assert!(std::process::Command::new("git").args(["init", "-q"]).current_dir(&crew.project).status().unwrap().success());
    fs::write(crew.project.join(".gitignore"), ".env.local\n").unwrap();
    // The recorder looks for the repository when the crew begins.
    let session = crew.session.clone();
    let recorder = crate::crew::record::Recorder::open(&crew.project, &crew.paths, &session).unwrap();
    crew.runner.as_mut().unwrap().recorder = recorder;
    let (local, listed) = (crew.project.join(".env.local"), crew.project.join("app.rs"));
    let (settings, state) = (crew.paths.home.join(".claude/settings.json"), crew.paths.home.join(".claude/history.jsonl"));
    crew.agents.turn(COORDINATOR, [give("executor", "set the port")]);
    let edits = [changed(&local), changed(&listed), changed(&settings), changed(&state)];
    crew.agents.turn("executor", edits.into_iter().chain([report("done", "Set."), done("")]));
    crew.agents.turn(COORDINATOR, [done("ok")]);
    crew.say("set the port");
    assert_eq!(db::jobs(&crew.store.conn, &crew.session).unwrap()[0].seen.facts.outside, [local, settings]);
}

#[test]
fn review26b_a_protocol_error_after_a_done_report_is_partial() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "do it")]);
    crew.agents.turn("executor", [report("done", "Completed the work."),
        Step::Event(DriverEvent::ProtocolError("connection broke".into())), cut("")]);
    crew.agents.turn(COORDINATOR, [done("")]);

    crew.say("go");
    let job = crew.job(1);
    assert_eq!(job.state, JobState::Partial);
    let report = job.report.unwrap();
    assert_eq!(report.status, crate::crew::report::Outcome::Done);
    assert_eq!(report.did, "Completed the work.");
    assert_eq!(crew.open_items(), ["executor: partial: connection broke"]);
}

#[test]
fn review26b_a_failed_refusal_followup_closes_the_driver_and_keeps_the_report() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "do it")]);
    crew.agents.turn("executor", [report("done", "Completed the work."),
        Step::Event(DriverEvent::TurnDone { text: String::new(), refused: true, cut: false })]);
    crew.agents.turn(COORDINATOR, [done("")]);

    crew.say("go");
    let job = crew.job(1);
    assert_eq!(job.state, JobState::Partial);
    assert_eq!(job.report.unwrap().did, "Completed the work.");
    assert!(crew.open_items().iter().any(|item| item.contains("no script for this turn of executor")));
    assert!(crew.runner.as_mut().unwrap().live("executor").process.is_none());
}

fn tool() -> Step { Step::Event(DriverEvent::ToolStart { id: "t".into(), name: "Read".into(), summary: "lib.rs".into(), agent: None }) }

/// What a role thinks stands in the log between its steps, and is no answer.
#[test]
fn thinking_is_logged_before_the_next_step() {
    for (agent, whole) in [(AgentKind::Claude, "Look at it.\n\nThen change it."), (AgentKind::Agy, "Look at it.Then change it.")] {
        let mut def = crew_without_checks(Mode::Auto);
        def.roles.get_mut(COORDINATOR).unwrap().agent = agent;
        let mut crew = Crew::with(def);
        let think = |text: &str| Step::Event(DriverEvent::Thinking(text.into()));
        crew.agents.turn(COORDINATOR, [think("Look at it."), think("Then change it."), say("I look."), think("  "), think("Now the file."), tool(), think("All is well."), done("Ready.")]);
        assert_eq!(crew.say("go"), State::Idle);
        let log: Vec<(Kind, String)> = db::events(&crew.store.conn, &crew.session, 0).unwrap().into_iter()
            .filter(|event| matches!(event.kind, Kind::Said | Kind::Thinking | Kind::Tool | Kind::Answer)).map(|event| (event.kind, event.text)).collect();
        let log: Vec<(Kind, &str)> = log.iter().map(|(kind, text)| (*kind, text.as_str())).collect();
        assert_eq!(log, [(Kind::Thinking, whole), (Kind::Said, "I look."), (Kind::Thinking, "Now the file."), (Kind::Tool, "lib.rs"), (Kind::Thinking, "All is well."), (Kind::Answer, "Ready.")], "{agent:?}");
    }
}

/// What a role thought last is there also when the user stops it.
#[test]
fn a_stopped_role_leaves_its_last_thought() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [Step::Event(DriverEvent::Thinking("Half a thought".into())), Step::Wait]);
    crew.say("go");
    assert!(crew.texts(Kind::Thinking).is_empty());
    crew.tell(Command::Stop);
    assert_eq!(crew.texts(Kind::Thinking), ["Half a thought"]);
}

/// The words of the crew's log, from its start.
fn words(crew: &Crew) -> Vec<(Kind, String)> {
    db::events(&crew.store.conn, &crew.session, 0).unwrap().into_iter()
        .filter(|event| matches!(event.kind, Kind::Said | Kind::Answer | Kind::Result)).map(|event| (event.kind, event.text)).collect()
}

#[test]
fn a_message_before_a_tool_that_becomes_the_answer_is_in_the_log_once() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [say("I look."), tool(), say("It is done."), tool(), Step::Wait]);
    crew.say("go");
    // A window has read it as progress by now.
    let mut view = crate::crew::view::View::open(&crew.store, &crew.session).unwrap();
    let texts = |view: &crate::crew::view::View| view.turns[0].events.iter().filter(|event| matches!(event.kind, Kind::Said | Kind::Answer))
        .map(|event| (event.kind, event.text.clone())).collect::<Vec<_>>();
    assert_eq!(texts(&view), [(Kind::Said, "I look.".to_owned()), (Kind::Said, "It is done.".into())]);
    crew.tell(Command::Stop);
    // Stopped, so it is no answer and stays as it is.
    assert_eq!(words(&crew), [(Kind::Said, "I look.".to_owned()), (Kind::Said, "It is done.".into())]);

    let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let until = ready.clone();
    crew.agents.turn(COORDINATOR, [say("All good."), tool(), Step::Until(Box::new(move || until.load(Ordering::Relaxed))), done("All good.")]);
    crew.say("again");
    view.update(&crew.store, &crew.session).unwrap();
    ready.store(true, Ordering::Relaxed);
    crew.run();
    let new = [(Kind::Said, "I look.".to_owned()), (Kind::Said, "It is done.".into()), (Kind::Answer, "All good.".into())];
    assert_eq!(words(&crew), new);
    view.update(&crew.store, &crew.session).unwrap();
    assert_eq!(view.turns.iter().flat_map(|turn| &turn.events).filter(|event| event.text == "All good.").map(|event| event.kind).collect::<Vec<_>>(), [Kind::Answer]);
    // So has the text for a new session.
    let events = db::events(&crew.store.conn, &crew.session, 0).unwrap();
    let seed = crate::crew::transcript::seed(&events, COORDINATOR, &crate::memory::privacy::Scrubber::new(&[])).unwrap();
    assert_eq!(seed.matches("All good.").count(), 1, "{seed}");
}

#[test]
fn the_last_words_of_a_job_are_in_the_log_once() {
    for reports in [false, true] {
        let mut crew = Crew::new();
        crew.agents.turn(COORDINATOR, [give("executor", "do it")]);
        let mut steps = vec![say("Added it."), tool()];
        if reports { steps.push(report("done", "Added it.")); }
        steps.push(done("Added it."));
        crew.agents.turn("executor", steps);
        crew.agents.turn(COORDINATOR, [done("Done.")]);
        crew.say("go");
        assert_eq!(words(&crew), [(Kind::Result, "Added it.".to_owned()), (Kind::Answer, "Done.".into())], "{reports}");
    }
}

#[test]
fn words_before_a_failure_or_the_end_of_a_task_are_said_once() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [say("Halfway."), tool(), Step::Event(DriverEvent::ProtocolError("API error 500".into())), done("API error 500")]);
    crew.say("go");
    assert_eq!(words(&crew), [(Kind::Said, "Halfway.".to_owned())]);
    crew.agents.turn(COORDINATOR, [say("The build passed."), tool(), Step::Event(DriverEvent::TaskTurnOver), done("Ready.")]);
    crew.say("and now");
    assert_eq!(words(&crew)[1..], [(Kind::Said, "The build passed.".to_owned()), (Kind::Answer, "Ready.".into())]);
}

/// A newer frag has written them.
#[test]
fn an_unknown_command_is_refused_and_an_unknown_event_left_out() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [done("Hello.")]);
    crew.say("hello");
    let conn = &crew.store.conn;
    conn.execute("INSERT INTO crew_events(session_id,ts,kind,text,payload_json) VALUES(?1,1,'of_tomorrow','x','{}')", [&crew.session]).unwrap();
    conn.execute("INSERT INTO crew_inbox(session_id,role,turn_id,kind,payload_json,status,created_at) VALUES(?1,'user','','command','{\"fly\":{\"to\":1}}','waits',1)", [&crew.session]).unwrap();
    let unknown = conn.last_insert_rowid();
    // The next one is still done.
    crew.agents.turn(COORDINATOR, [done("Yes.")]);
    crew.say("still there?");
    assert!(matches!(db::fate(&crew.store.conn, unknown).unwrap(), Fate::Refused(why) if why.contains("another version")));
    assert_eq!(crew.answers(), ["Hello.", "Yes."]);
    crew.restore();
    assert_eq!(crate::crew::view::View::open(&crew.store, &crew.session).unwrap().turns.len(), 2);
}
