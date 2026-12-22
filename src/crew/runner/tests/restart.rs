use super::*;
use crate::handoff;
use crate::memory::privacy::Scrubber;
use crate::model::SegmentMeta;
use crate::store::SegmentUpsert;
use std::io::{BufRead, BufReader};

const NATIVE: &str = "019f0000-0000-7000-8000-000000000001";

fn exited(error: &str) -> Step { Step::Event(DriverEvent::Exited { code: Some(101), error: Some(error.into()) }) }

/// The test runs its own program again, in which the crew works, and kills it.
#[test]
fn restore_after_kill() {
    const CHILD: &str = "FRAG_TEST_KILLED_CREW";
    let script = |crew: &Crew| {
        let file = crew.project.join("lib.rs");
        crew.agents.turn(COORDINATOR, [give("executor", "add the function")]);
        crew.agents.turn("executor", [crew.writes("lib.rs", "fn one() {}\nfn two() {}\n"), changed(&file), Step::Wait]);
    };
    if let Some(root) = std::env::var_os(CHILD) {
        let mut crew = Crew::at(Path::new(&root), None);
        crew.open(crew_without_checks(Mode::Auto), None).unwrap();
        script(&crew);
        assert_eq!(crew.say("add it"), State::Works);
        println!("\nworks {}", crew.session);
        std::thread::sleep(std::time::Duration::from_secs(60));
        return;
    }
    let mut crew = Crew::home();
    let name = std::thread::current().name().unwrap().to_owned();
    let mut child = Program::new(std::env::current_exe().unwrap()).args(["--exact", &name, "--nocapture"])
        .env(CHILD, &crew.paths.home).stdout(std::process::Stdio::piped()).spawn().unwrap();
    let said = BufReader::new(child.stdout.take().unwrap()).lines()
        .find_map(|line| line.unwrap().strip_prefix("works ").map(str::to_owned));
    child.kill().unwrap();
    child.wait().unwrap();
    crew.session = said.expect("a crew that works");

    crew.agents.turn(COORDINATOR, [done("It is half done.")]);
    crew.restore();
    assert_eq!(crew.run(), State::Idle);
    let job = crew.job(1);
    assert_eq!(job.state, JobState::Partial);
    let files: Vec<_> = job.seen.facts.changed.iter().map(|file| (&file.path, file.added)).collect();
    assert_eq!(files, [(&crew.project.join("lib.rs"), 1)]);
    let told = &crew.agents.sent(COORDINATOR)[0];
    assert!(told.contains("executor: partial") && told.contains("lib.rs"), "{told}");
    assert_eq!(crew.answers(), ["It is half done."]);
}

#[test]
fn a_crash_ends_the_job_with_what_is_known() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "add it")]);
    crew.agents.turn("executor", [crew.writes("lib.rs", "// two\n"), exited("out of memory")]);
    crew.agents.turn(COORDINATOR, [give("executor", "once more")]);
    crew.agents.turn("executor", [report("done", "Added."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Added in the second try.")]);
    assert_eq!(crew.say("add it"), State::Idle);
    let job = crew.job(1);
    assert_eq!(job.state, JobState::Partial);
    assert_eq!(job.seen.facts.changed.len(), 1);
    assert!(crew.agents.sent(COORDINATOR)[1].contains("out of memory"));
    let world = crew.agents.world();
    let resumed: Vec<bool> = world.started.iter().filter(|role| role.role == "executor").map(|role| role.resume.is_some()).collect();
    assert_eq!(resumed, [false, true]);
}

/// frag ends a process that breaks the protocol. The cause is not the signal.
#[test]
fn a_process_that_frag_ended_is_reported_with_its_cause() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "add it")]);
    crew.agents.turn("executor", [Step::Event(DriverEvent::ProtocolError("no confirmation".into())), exited("role terminated by signal 9")]);
    crew.agents.turn(COORDINATOR, [done("ok")]);
    crew.say("add it");
    assert!(crew.open_items()[0].contains("no confirmation"), "{:?}", crew.open_items());
}

/// A crew call that was still on its way when a turn broke off must not count for the next one.
#[test]
fn a_turn_that_broke_off_takes_its_process_with_it() {
    let tool = |name: &str| Step::Event(DriverEvent::ToolStart { id: "1".into(), name: name.into(), summary: String::new() });
    let end = || Step::Event(DriverEvent::ToolEnd { id: "1".into(), ok: true, summary: String::new() });
    let call = "mcp__frag-crew__crew_run";
    for (what, steps, again) in [
        ("a whole turn", vec![tool(call), end(), done("ok")], false),
        ("another tool that still runs", vec![tool("Bash"), done("ok")], false),
        ("an interrupt or an error", vec![cut("ok")], true),
        ("a crew call without an end", vec![tool(call), done("ok")], true),
    ] {
        let mut crew = Crew::new();
        crew.agents.turn(COORDINATOR, steps);
        crew.agents.turn(COORDINATOR, [done("And now?")]);
        crew.say("go");
        crew.say("go on");
        let resumed: Vec<bool> = crew.agents.world().started.iter().map(|start| start.resume.is_some()).collect();
        assert_eq!(resumed, if again { vec![false, true] } else { vec![false] }, "{what}");
    }

    // Until then it has no tools, also when the agent goes on by itself.
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [cut("Broken."), Step::Event(DriverEvent::TurnStarted), give("executor", "too late"), done("Late.")]);
    crew.say("go");
    let replies = std::mem::take(&mut crew.agents.world().replies);
    assert!(matches!(&replies[..], [Err(why)] if why.contains("your turn has ended")), "{replies:?}");
    assert_eq!(crew.jobs(), 0);
}

#[test]
fn a_crash_of_the_coordinator_is_shown_and_the_next_message_goes_on() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [exited("lost its connection")]);
    assert_eq!(crew.say("hello"), State::Idle);
    assert!(crew.texts(Kind::Error)[0].contains("lost its connection"));
    crew.agents.turn(COORDINATOR, [done("Hello.")]);
    crew.say("hello?");
    assert_eq!(crew.answers(), ["Hello."]);
    assert!(crew.agents.world().started[1].resume.is_some());
}

#[test]
fn an_interrupted_turn_of_the_coordinator_goes_on() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [say("I look."), Step::Ask(command("cargo install x"), vec![])]);
    assert_eq!(crew.say("how many files?"), State::NeedsYou);
    let (request, ..) = crew.card();
    crew.agents.turn(COORDINATOR, [done("Two.")]);
    crew.restore();
    assert!(crew.cards().is_empty());
    assert_eq!(crew.run(), State::Idle);
    let text = &crew.agents.sent(COORDINATOR)[1];
    assert!(noise::only_crew_notes(text) && text.contains("how many files?"), "{text}");
    assert_eq!((crew.texts(Kind::User).len(), crew.answers()), (1, vec!["Two.".to_owned()]));
    assert!(crew.refused(Command::Decide { request, decision: Decision::Allow, scope: Scope::Once }).contains("no open question"));
}

#[test]
fn a_paused_job_goes_on_after_a_restart() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "add the function")]);
    crew.agents.turn("executor", [Step::Wait]);
    crew.say("add it");
    assert_eq!(crew.tell(Command::Pause(true)), State::Paused);
    assert!(crew.agents.world().alive.is_empty());
    crew.restore();
    assert_eq!(crew.run(), State::Paused);
    crew.agents.turn("executor", [report("done", "Added."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Added.")]);
    assert_eq!(crew.tell(Command::Pause(false)), State::Idle);
    assert!(crew.agents.sent("executor")[1].contains("add the function"));
    assert_eq!((crew.jobs(), crew.job(1).state), (1, JobState::Done));
}

#[test]
fn a_message_ends_a_pause_and_comes_before_the_job() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "add the function")]);
    crew.agents.turn("executor", [Step::Wait]);
    crew.say("add it");
    crew.tell(Command::Pause(true));
    crew.agents.turn(COORDINATOR, [Step::Call("crew_continue", json!({})), done("")]);
    crew.agents.turn("executor", [report("done", "Added."), done("")]);
    crew.agents.turn(COORDINATOR, [done("It is called two.")]);
    assert_eq!(crew.say("call it two"), State::Idle);
    let text = &crew.agents.sent(COORDINATOR)[1];
    assert!(own_words(text) == "call it two" && text.contains("add the function"), "{text}");
    assert_eq!((crew.jobs(), crew.job(1).state), (1, JobState::Done));
    assert_eq!(crew.answers(), ["It is called two."]);
}

#[test]
fn a_message_after_a_pause_replaces_the_turn_of_the_coordinator() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "the old way"), Step::Wait]);
    crew.say("do it the old way");
    crew.tell(Command::Pause(true));
    crew.restore();
    crew.agents.turn(COORDINATOR, [done("The new way.")]);
    assert_eq!(crew.say("no, the new way"), State::Idle);
    let sent = crew.agents.sent(COORDINATOR);
    assert_eq!((sent.len(), own_words(&sent[1]).as_str(), crew.jobs()), (2, "no, the new way", 0));
    assert!(sent[1].contains("paused") && sent[1].contains("do it the old way"), "{}", sent[1]);
    assert_eq!(crew.answers(), ["The new way."]);
}

#[test]
fn what_a_job_changed_before_a_pause_is_checked() {
    let mut crew = Crew::with(CrewDef::built_in());
    crew.agents.turn(COORDINATOR, [give("executor", "add it")]);
    crew.agents.turn("executor", [crew.writes("lib.rs", "// two\n"), changed(&crew.project.join("lib.rs")), Step::Wait]);
    crew.say("add it");
    crew.tell(Command::Pause(true));
    crew.agents.turn("executor", [report("done", "It was all there."), done("")]);
    for role in ["reviewer", "tester"] { crew.agents.turn(role, [report("done", "Good."), done("")]); }
    crew.agents.turn(COORDINATOR, [done("Added.")]);
    assert_eq!(crew.tell(Command::Pause(false)), State::Idle);
    assert_eq!((crew.jobs(), crew.answers()), (3, vec!["Added.".to_owned()]));
}

#[test]
fn the_question_about_another_round_can_be_answered_after_a_restart() {
    for (decision, last) in [(Decision::Allow, JobState::Done), (Decision::Deny { reason: String::new() }, JobState::Stopped)] {
        let mut crew = Crew::new();
        for round in 0..4 {
            crew.agents.turn(COORDINATOR, [give("executor", "again"), done("")]);
            if round < 3 { crew.agents.turn("executor", [report("done", "Once more."), done("")]); }
        }
        assert_eq!(crew.say("go"), State::NeedsYou);
        crew.restore();
        assert_eq!(crew.run(), State::NeedsYou);
        let cards = crew.cards();
        let [(request, _, Card::Rounds)] = &cards[..] else { panic!("{cards:?}") };
        crew.agents.turn("executor", [report("done", "The last time."), done("")]);
        crew.agents.turn(COORDINATOR, [done("Enough.")]);
        assert_eq!(crew.tell(Command::Decide { request: *request, decision, scope: Scope::Once }), State::Idle);
        assert_eq!(crew.job(4).state, last);
        assert!(crew.cards().is_empty());
    }
}

#[test]
fn resume_failure_starts_a_new_session_with_a_seed() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [done("It has two files.")]);
    crew.say("what is in the project?");
    assert_eq!(crew.agents.sent(COORDINATOR), ["what is in the project?"]);
    let gone = crew.agents.world().started[0].resume.clone();
    assert_eq!(gone, None);
    let native = db::native(&crew.store.conn, &crew.session, COORDINATOR).unwrap().unwrap();
    crew.agents.world().gone.insert(native.clone());
    crew.restore();
    crew.agents.turn(COORDINATOR, [done("lib.rs.")]);
    crew.say("and the first?");
    let text = &crew.agents.sent(COORDINATOR)[1];
    assert_eq!(own_words(text), "and the first?");
    assert!(text.contains("what is in the project?") && text.contains("It has two files."), "{text}");
    assert_ne!(db::native(&crew.store.conn, &crew.session, COORDINATOR).unwrap(), Some(native));
}

impl Crew {
    /// An ordinary session with one native session of `agent` in the index.
    fn ordinary(&self, agent: AgentKind) -> String {
        let file = crate::homes::transcript_folders(&self.paths, agent)[0].join("transcript");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "").unwrap();
        let meta = SegmentMeta { last_activity_at: Some(1), ..Default::default() };
        let segment = self.store.upsert_segment(&SegmentUpsert { agent, native_id: NATIVE,
            transcript_path: &file.to_string_lossy(), cwd: &self.project.to_string_lossy(), meta: &meta }).unwrap();
        self.store.conn.execute("INSERT INTO items(segment_id,ord,turn,kind,text,chars,io_chars,source_ref) VALUES(?1,0,1,'user','the goal',8,0,'0')",
            [&segment]).unwrap();
        self.store.ensure_session_for_segment(&segment).unwrap()
    }
}

#[test]
fn continues_an_ordinary_session_as_a_crew() {
    for (agent, same) in [(AgentKind::Claude, true), (AgentKind::Codex, false)] {
        let mut crew = Crew::home();
        let session = crew.ordinary(agent);
        crew.open(crew_without_checks(Mode::Auto), Some(&session)).unwrap();
        assert_eq!(crew.session, session);
        crew.agents.turn(COORDINATOR, [done("Yes.")]);
        crew.agents.turn(COORDINATOR, [done("Yes.")]);
        crew.say("go on");
        crew.say("and on");
        let sent = crew.agents.sent(COORDINATOR);
        assert_eq!(sent[1], "and on");
        let resume = crew.agents.world().started[0].resume.clone();
        if same {
            assert_eq!((resume.as_deref(), sent[0].as_str()), (Some(NATIVE), "go on"));
            continue;
        }
        assert_eq!(resume, None);
        let (link, rest) = noise::split_link_line(&sent[0]).expect("a handoff");
        assert_eq!(rest.trim(), "go on");
        assert!(handoff::build(&crew.store, link, &Scrubber::new(&[]), 4_096).unwrap().text.contains("the goal"));
        // The index puts the new native session under this session.
        let native: String = crew.store.conn.query_row("SELECT native_id FROM agent_links WHERE link=?1", [link], |row| row.get(0)).unwrap();
        assert_eq!(db::native(&crew.store.conn, &session, COORDINATOR).unwrap(), Some(native));
        assert!(crew.open(crew_without_checks(Mode::Auto), Some(&session)).is_err());
    }
}

#[test]
fn a_new_crew_in_a_teams_folder_belongs_to_the_team() {
    let mut crew = Crew::home();
    let team = "[[workspaces.remote]]\nname = \"eng\"\nurl = \"http://127.0.0.1:1\"\nprojects = [\"app\"]\nrole = \"rw\"\n\
        auto_publish = \"live\"\nallow_insecure_http = true\n";
    fs::create_dir_all(&crew.paths.config_dir).unwrap();
    fs::write(crew.paths.config_dir.join("config.toml"), team).unwrap();
    let joined = crate::workspace::WorkspaceRuntimeMeta { joined_at: Some(1_000), ..Default::default() };
    crate::workspace::save_workspace_state(&crew.paths, "eng", joined).unwrap();
    crew.open(crew_without_checks(Mode::Auto), None).unwrap();
    let row: (String, i64) = crew.store.conn.query_row("SELECT workspace, (SELECT COUNT(*) FROM outbox WHERE key=s.id) FROM sessions s WHERE id=?1",
        [&crew.session], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
    assert_eq!(row, ("eng".into(), 1));
}

#[test]
fn the_coordinator_is_the_users_session_and_the_others_are_hidden() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "add it")]);
    crew.agents.turn("executor", [Step::Event(DriverEvent::SubagentStarted { native_id: "child".into(), name: "search".into() }),
        report("done", "Added."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Added.")]);
    crew.say("add it");
    let native = |role: &str| db::native(&crew.store.conn, &crew.session, role).unwrap().unwrap();
    let hidden = |agent, id: &str| crew.store.is_crew_native(agent, id).unwrap();
    assert!(!hidden(AgentKind::Claude, &native(COORDINATOR)));
    assert!(hidden(AgentKind::Codex, &native("executor")) && hidden(AgentKind::Codex, "child"));
    let linked: String = crew.store.conn.query_row("SELECT session_id FROM agent_links WHERE native_id=?1", [native(COORDINATOR)], |row| row.get(0)).unwrap();
    assert_eq!(linked, crew.session);
}

#[test]
fn one_runner_holds_a_crew() {
    let mut crew = Crew::new();
    let again = |crew: &Crew| Runner::restore(Store::open(&crew.paths.db).unwrap(), &crew.paths, &crew.session).map(drop);
    assert!(format!("{:#}", again(&crew).unwrap_err()).contains("already open"));
    crew.kill();
    again(&crew).unwrap();
}
