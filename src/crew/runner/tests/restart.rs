use super::*;
use super::super::turns::End;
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
        crew.agents.turn("executor", [crew.writes("lib.rs", "fn one() {}\nfn two() {}\n"), changed(&file), report("done", "Edited."), Step::Wait]);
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
    assert_eq!(job.report.unwrap().status, crate::crew::report::Outcome::Done);
    assert!(crew.open_items().iter().any(|item| item.contains("frag was stopped")));
    let files: Vec<_> = job.seen.facts.changed.iter().map(|file| (&file.path, file.added)).collect();
    assert_eq!(files, [(&crew.project.join("lib.rs"), 1)]);
    let told = &crew.agents.sent(COORDINATOR)[0];
    assert!(told.contains("executor: partial") && told.contains("lib.rs"), "{told}");
    assert_eq!(crew.answers(), ["It is half done."]);
}

#[test]
fn recorder_checkpoint_does_not_confirm_delivery() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "add it"), done("")]);
    db::send(&crew.store.conn, &crew.session, &Command::Message("go".into())).unwrap();
    let runner = crew.runner.as_mut().unwrap();
    runner.step().unwrap();
    runner.listen().unwrap();
    // Commit the turn, then its recorder, without reaching dispatch.
    runner.atomic(|this| {
        this.go_on()?;
        this.effects.clear();
        Ok(())
    }).unwrap();
    let id = runner.live("executor").turn.as_ref().unwrap().id;
    runner.start_process("executor", id).unwrap();
    runner.open_turn("executor", id).unwrap();
    crew.agents.turn("executor", [report("done", "Added."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Added.")]);
    crew.restore();
    crew.run();
    assert_eq!(crew.agents.sent("executor").len(), 1);
    assert!(!crew.agents.sent("executor")[0].contains("You were interrupted."));
    assert_eq!(crew.job(1).state, JobState::Done);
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
    crew.agents.turn("executor", [Step::Event(DriverEvent::ProtocolError("no confirmation".into())), exited("agent terminated by signal 9")]);
    crew.agents.turn(COORDINATOR, [done("ok")]);
    crew.say("add it");
    assert!(crew.open_items()[0].contains("no confirmation"), "{:?}", crew.open_items());
}

/// A crew call that was still on its way when a turn broke off must not count for the next one.
#[test]
fn a_turn_that_broke_off_takes_its_process_with_it() {
    let tool = |name: &str| Step::Event(DriverEvent::ToolStart { id: "1".into(), name: name.into(), summary: String::new(), agent: None });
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

/// The message of a turn whose agent had to sign in first comes with the next one, also to the roles.
#[test]
fn a_message_the_coordinator_never_got_comes_with_the_next_one() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [done("Three are open.")]);
    crew.say("look at the pull requests");
    crew.agents.world().signed_out.insert(COORDINATOR.into());
    crew.restore();
    for text in ["merge only 22", "are you there?"] { assert_eq!(crew.say(text), State::Idle); }
    assert_eq!(crew.agents.sent(COORDINATOR).len(), 1);
    assert_eq!(crew.texts(Kind::Notice).iter().filter(|text| text.contains("goes along with your next message")).count(), 2, "{:?}", crew.texts(Kind::Notice));

    crew.agents.world().signed_out.clear();
    crew.agents.turn(COORDINATOR, [give("executor", "merge it")]);
    crew.agents.turn("executor", [report("done", "Merged."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Merged 22.")]);
    crew.agents.turn(COORDINATOR, [done("You are welcome.")]);
    crew.say("go on");
    let sent = crew.agents.sent(COORDINATOR);
    let at = |text: &str| sent[1].find(text).unwrap_or_else(|| panic!("{text}: {}", sent[1]));
    assert!(at("merge only 22") < at("are you there?") && at("are you there?") < at("go on") && sent[1].contains("Authentication required"), "{}", sent[1]);
    assert_eq!(sent[1].matches("Your own open items").count(), 1, "{}", sent[1]);
    for text in [&crew.agents.sent("executor")[0], &sent[2]] { assert!(text.contains("merge only 22\n\nare you there?\n\ngo on"), "{text}"); }
    // Then it has it, and it does not come again.
    crew.say("thanks");
    assert_eq!(own_words(&crew.agents.sent(COORDINATOR)[3]), "thanks");
}

/// The same for the results of jobs, and for an agent that runs but cannot answer. What the user stops is over.
#[test]
fn what_the_coordinator_could_not_take_up_is_not_lost() {
    let fails = || [Step::Event(DriverEvent::ProtocolError("Authentication required".into())), done("Authentication required")];
    for (stops, works) in [(false, false), (true, false), (false, true)] {
        let mut crew = Crew::new();
        crew.agents.turn(COORDINATOR, [give("executor", "build it")]);
        crew.agents.turn("executor", [report("done", "It is built."), done("")]);
        let work = works.then(|| Step::Event(DriverEvent::ToolStart { id: "1".into(), name: "Read".into(), summary: String::new(), agent: None }));
        crew.agents.turn(COORDINATOR, work.into_iter().chain(fails()));
        crew.say("build");
        if stops { crew.tell(Command::Stop); }
        crew.agents.turn(COORDINATOR, [done("Built.")]);
        crew.say("go on");
        let text = &crew.agents.sent(COORDINATOR)[2];
        assert_eq!(text.contains("It is built."), !stops && !works, "{stops} {works}: {text}");
        assert!(text.contains("go on"), "{text}");
    }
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

/// What a job of the Executor sends to its agent, how full its session is then, and its report.
fn works(cached: u64, used: u64, did: &str) -> [Step; 4] {
    [Step::Event(DriverEvent::Usage { new: 1_000, cached, out: 10 }), Step::Event(DriverEvent::Context { used, size: Some(258_000) }), report("done", did), done("")]
}

/// The sessions the Executor's processes went on with.
fn resumed(crew: &Crew) -> Vec<Option<String>> {
    crew.agents.world().started.iter().filter(|start| start.role == "executor").map(|start| start.resume.clone()).collect()
}

/// A second job for an Executor whose session holds `used`, `pause` after the first.
fn second_job(used: u64, pause: i64) -> Crew {
    let mut crew = Crew::new();
    for (said, did) in [("go", "Added one."), ("more", "Added two.")] {
        crew.agents.turn(COORDINATOR, [give("executor", "add it")]);
        crew.agents.turn("executor", works(5_000, used, did));
        crew.agents.turn(COORDINATOR, [done("It is there.")]);
        assert_eq!(crew.say(said), State::Idle);
        if said == "go" { crew.pass(pause); }
    }
    assert_eq!([crew.job(1).state, crew.job(2).state], [JobState::Done; 2]);
    crew
}

#[test]
fn a_large_session_that_rested_long_is_not_sent_again() {
    let mut crew = second_job(231_000, 31 * MINUTE);
    assert_eq!(resumed(&crew), [None, None]);
    assert_eq!(crew.texts(Kind::Notice), ["Executor (Codex) starts a new session: the old one holds 231k tokens, and after more than 30 minutes all of them would be sent again."]);
    // It knows what it did.
    let sent = crew.agents.sent("executor");
    assert!(sent[1].contains("Your earlier session") && sent[1].contains("Added one."), "{}", sent[1]);
    // The Coordinator talks with the user, so it goes on, however long that takes.
    let lead = |crew: &Crew| crew.agents.world().started.iter().filter(|start| start.role == COORDINATOR).count();
    assert_eq!(lead(&crew), 1);
    // The new one goes on in its turn, and also a new process of frag knows it. The log has the real time.
    crew.pass(-31 * MINUTE);
    crew.restore();
    crew.agents.turn(COORDINATOR, [give("executor", "add it")]);
    crew.agents.turn("executor", works(5_000, 40_000, "Added three."));
    crew.agents.turn(COORDINATOR, [done("It is there.")]);
    crew.say("and more");
    assert!(resumed(&crew)[2].is_some());
}

#[test]
fn a_small_or_a_warm_session_goes_on() {
    for (used, pause) in [(99_000, 600 * MINUTE), (231_000, 29 * MINUTE)] {
        let crew = second_job(used, pause);
        assert_eq!((resumed(&crew).len(), crew.texts(Kind::Notice)), (1, Vec::new()), "{used} {pause}");
    }
}

#[test]
fn a_job_that_was_begun_keeps_its_session() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "add it")]);
    let [usage, context, ..] = works(5_000, 231_000, "");
    crew.agents.turn("executor", [usage, context, Step::Wait]);
    assert_eq!(crew.say("go"), State::Works);
    crew.tell(Command::Pause(true));
    crew.pass(600 * MINUTE);
    crew.agents.turn("executor", works(5_000, 231_000, "Added."));
    crew.agents.turn(COORDINATOR, [done("It is there.")]);
    crew.tell(Command::Pause(false));
    let resumed = resumed(&crew);
    assert!(resumed.len() == 1 || resumed[1].is_some(), "{resumed:?}");
    assert_eq!((crew.job(1).state, crew.texts(Kind::Notice).iter().any(|text| text.contains("new session"))), (JobState::Done, false));
}

#[test]
fn a_background_task_keeps_the_session_of_its_role() {
    let task = BackgroundTask { id: "b1".into(), title: "npm run dev".into(), running: true, ok: None };
    let mut crew = Crew::new();
    crew.agents.world().tasks.insert("executor".into(), vec![task]);
    crew.agents.turn(COORDINATOR, [give("executor", "start it")]);
    let [usage, context, report, done_] = works(5_000, 231_000, "It runs.");
    crew.agents.turn("executor", [usage, context, Step::Event(DriverEvent::BackgroundChanged), report, done_]);
    crew.agents.turn(COORDINATOR, [done("It runs.")]);
    crew.say("go");
    crew.pass(600 * MINUTE);
    crew.agents.turn(COORDINATOR, [give("executor", "look at it")]);
    crew.agents.turn("executor", works(5_000, 231_000, "Looked."));
    crew.agents.turn(COORDINATOR, [done("Fine.")]);
    crew.say("and now?");
    assert_eq!(resumed(&crew), [None]);
    assert_eq!(crew.job(2).state, JobState::Done);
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
        // Only what the Coordinator made itself is the crew's.
        let natives = crew.runner.as_ref().unwrap().runtime.natives.clone().unwrap();
        assert_eq!(natives.len(), usize::from(!same), "{natives:?}");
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
    let joined = crate::workspace::WorkspaceRuntimeMeta {
        joined_at: Some(1_000), server_id: Some("server".into()), actor: Some("ann".into()), ..Default::default()
    };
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

#[test]
fn takeover_uses_the_linked_folder_and_names_it_if_missing() {
    let crew = Crew::home();
    let session = crew.ordinary(AgentKind::Codex);
    let elsewhere = tempfile::tempdir().unwrap();
    let create = || Runner::create(Store::open(&crew.paths.db).unwrap(), &crew.paths,
        crew_without_checks(Mode::Auto), "default", Some(&session), elsewhere.path());
    fs::rename(&crew.project, elsewhere.path().join("moved")).unwrap();
    let error = create().err().expect("the session folder has gone");
    assert!(format!("{error:#}").contains(crew.project.to_str().unwrap()));
    fs::rename(elsewhere.path().join("moved"), &crew.project).unwrap();
    assert_eq!(create().unwrap().recorder.cwd(), crew.project);
}

#[test]
fn a_report_survives_exit_and_recovery_as_partial() {
    for kill in [false, true] {
        let mut crew = Crew::new();
        crew.agents.turn(COORDINATOR, [give("executor", "do it")]);
        crew.agents.turn("executor", [report("done", "Added."), if kill { Step::Wait } else { exited("lost connection") }]);
        crew.agents.turn(COORDINATOR, [done("Interrupted.")]);
        crew.say("do it");
        if kill {
            crew.restore();
            crew.run();
        }
        let job = crew.job(1);
        assert_eq!(job.state, JobState::Partial);
        let report = job.report.unwrap();
        assert_eq!(report.status, crate::crew::report::Outcome::Done);
        assert_eq!(report.did, "Added.");
        let why = if kill { "frag was stopped" } else { "lost connection" };
        assert!(crew.open_items().iter().any(|item| item.contains(why)));
        assert_eq!(crew.events(Kind::Result).len(), 1);
    }
}

#[test]
fn finalization_rollback_keeps_the_snapshot_open() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "edit")]);
    crew.agents.turn("executor", [crew.writes("lib.rs", "// two\n"), changed(&crew.project.join("lib.rs")), Step::Wait]);
    crew.say("edit");
    let turn = db::open_turns(&crew.store.conn, &crew.session).unwrap()[0].id;
    crew.store.conn.execute_batch("CREATE TRIGGER fail_turn_end BEFORE INSERT ON crew_events WHEN NEW.kind='turn_end'
        BEGIN SELECT RAISE(ABORT, 'cut'); END;").unwrap();
    let runner = crew.runner.as_mut().unwrap();
    assert!(runner.end_turn("executor", End::Done).is_err());
    let saved = db::load(&crew.store.conn, &crew.session).unwrap();
    assert!(saved.recorder.open_turns().contains(&turn));
    crew.store.conn.execute_batch("DROP TRIGGER fail_turn_end").unwrap();
    crew.agents.turn(COORDINATOR, [done("Partial.")]);
    crew.restore();
    crew.run();
    assert_eq!(crew.job(1).seen.facts.changed.len(), 1);
    assert_eq!(crew.events(Kind::Result).len(), 1);
}

#[test]
fn message_role_and_stop_rollback_with_flow() {
    let mut crew = Crew::with(CrewDef::built_in());
    crew.agents.turn(COORDINATOR, [give("executor", "first"), give("executor", "second")]);
    crew.agents.turn("executor", [Step::Wait]);
    crew.say("start");
    let commands = [
        Command::Message("queued".into()),
        Command::SetRole { name: "tester".into(), role: None },
        Command::Stop,
    ];
    crew.store.conn.execute_batch("CREATE TRIGGER fail_flow BEFORE UPDATE OF flow_json ON crews
        BEGIN SELECT RAISE(ABORT, 'cut'); END;").unwrap();
    for command in commands {
        db::send(&crew.store.conn, &crew.session, &command).unwrap();
        let _ = crew.runner.as_mut().unwrap().obey();
        assert_eq!(crew.texts(Kind::User), ["start"], "{command:?}");
        assert!(db::load(&crew.store.conn, &crew.session).unwrap().def.roles.contains_key("tester"), "{command:?}");
        assert_eq!(crew.job(2).state, JobState::Queued, "{command:?}");
    }
}

#[test]
fn a_committed_pause_survives_without_the_end_of_step() {
    // The first transaction is the command itself, the others end the turn.
    for cut in 2..=5 {
        let mut crew = Crew::new();
        crew.agents.turn(COORDINATOR, [give("executor", "first")]);
        crew.agents.turn("executor", [Step::Wait]);
        crew.say("start");
        let id = db::send(&crew.store.conn, &crew.session, &Command::Pause(true)).unwrap();
        let runner = crew.runner.as_mut().unwrap();
        runner.cut_after = Some(cut);
        let _ = runner.obey();
        assert_eq!(db::fate(&crew.store.conn, id).unwrap(), Fate::Applied);
        crew.restore();
        assert_eq!(crew.run(), State::Paused, "{cut}");
        assert_eq!(crew.agents.sent("executor").len(), 1);
        crew.agents.turn("executor", [report("done", "First."), done("")]);
        crew.agents.turn(COORDINATOR, [done("Done.")]);
        assert_eq!(crew.tell(Command::Pause(false)), State::Idle, "{cut}");
        assert_eq!(crew.job(1).state, JobState::Done, "{cut}");
    }
}

#[test]
fn coordinator_open_items_survive_delegation_and_restart() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [Step::Ask(command("cargo install x"), vec![]), give("executor", "check it")]);
    crew.agents.turn("executor", [Step::Wait]);
    crew.say("check this");
    crew.deny("local only");
    assert!(crew.open_items().iter().any(|item| item.contains("local only")));
    crew.agents.turn(COORDINATOR, [done("Checked.")]);
    crew.restore();
    crew.run();
    assert!(crew.agents.sent(COORDINATOR).last().unwrap().contains("local only"));
    assert!(crew.events(Kind::Answer)[0].payload["open"].to_string().contains("local only"));
    crew.tell(Command::Dismiss(0));
    assert!(!crew.open_items().iter().any(|item| item.contains("local only")));
}

/// The log of an older frag holds what its judge decided. It is read as it was.
#[test]
fn a_crew_with_rulings_of_the_old_judge_opens_and_shows_them() {
    let mut crew = Crew::with(crew_without_checks(Mode::Auto));
    crew.agents.turn(COORDINATOR, [done("one")]);
    crew.say("first");
    crew.kill();
    let old = crate::crew::report::RefusedBy::Frag("nobody asked for it".into());
    assert_eq!(json!(old), json!({"Frag": "nobody asked for it"}));
    for (kind, text, info) in [(Kind::Settled, "allowed in auto: git push origin dev, as you wrote \"push it\"", json!({})), (Kind::Refused, "git push origin dev", json!({"by": {"Frag": "nobody asked for it"}}))] {
        db::event(&crew.store.conn, &crew.session, Entry::new(kind, text).role(COORDINATOR).with(info)).unwrap();
    }
    crew.restore();
    crew.agents.turn(COORDINATOR, [done("two")]);
    assert_eq!(crew.say("second"), State::Idle);
    assert_eq!(crew.answers(), ["one", "two"]);
    let refused = crew.events(Kind::Refused).pop().unwrap();
    assert_eq!(crate::crew::report::why_refused(&refused.payload).as_deref(), Some("nobody asked for it"));
    assert!(crew.texts(Kind::Settled).pop().unwrap().starts_with("allowed in auto"));
}

#[test]
fn a_done_report_with_a_refusal_is_shown_as_partial() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "publish it")]);
    crew.agents.turn("executor", [Step::Ask(command("git push"), vec![]), report("done", "Prepared.")]);
    crew.agents.turn(COORDINATOR, [done("Prepared.")]);
    crew.say("publish it");
    crew.deny("local only");
    assert_eq!(crew.job(1).state, JobState::Partial);
    let result = &crew.events(Kind::Result)[0].payload;
    assert_eq!(result["status"], "partial");
    assert_eq!(result["declared_status"], "done");
}

#[test]
fn crash_at_each_step_checkpoint() {
    for stopping in [false, true] {
        let mut cuts = 0;
        for cut in 1..=16 {
            let mut crew = Crew::new();
            crew.agents.turn(COORDINATOR, [give("executor", "first"), give("executor", "second")]);
            crew.agents.turn("executor", [crew.writes("lib.rs", "// changed\n"),
                changed(&crew.project.join("lib.rs")), report("done", "Edited."), Step::Wait]);
            crew.agents.turn("executor", [report("done", "Second."), done("")]);
            crew.say("start");
            if stopping { crew.say("discard this"); }
            let command = if stopping { Command::Stop } else { Command::Message("keep this".into()) };
            let id = db::send(&crew.store.conn, &crew.session, &command).unwrap();
            let runner = crew.runner.as_mut().unwrap();
            if !stopping { runner.live("executor").events.push_back(DriverEvent::TurnDone { text: String::new(), refused: false, cut: false }); }
            runner.cut_after = Some(cut);
            match runner.step() {
                Ok(_) => break,
                Err(error) => assert!(error.to_string().contains("test cut"), "{error:#}"),
            }
            cuts += 1;
            let applied = db::fate(&crew.store.conn, id).unwrap() == Fate::Applied;
            // Enough scripts for either the queued message or final results, including a resumed Coordinator.
            for _ in 0..3 {
                crew.agents.turn(COORDINATOR, [Step::Call("crew_continue", json!({})), done("Acknowledged.")]);
            }
            crew.restore();
            assert_eq!(crew.run(), State::Idle);
            crew.restore();
            assert_eq!(crew.run(), State::Idle);
            assert_eq!(crew.job(1).seen.facts.changed.len(), 1);
            let log = crew.events(Kind::User);
            let message = if stopping { "discard this" } else { "keep this" };
            assert_eq!(log.iter().filter(|event| event.text == message).count(), usize::from(stopping || applied));
            let ended = crew.events(Kind::TurnEnd);
            for turn in crew.events(Kind::Turn) {
                assert_eq!(ended.iter().filter(|event| event.parent == Some(turn.id)).count(), 1);
            }
            if stopping && applied {
                assert_eq!(crew.job(2).state, JobState::Stopped);
                assert_eq!(crew.texts(Kind::NotSent), ["discard this"]);
                assert_eq!(crew.agents.sent("executor").len(), 1);
                assert!(crew.agents.sent(COORDINATOR).iter().all(|text| !text.contains("discard this")));
            } else {
                assert_eq!(crew.job(2).state, JobState::Done);
                assert_eq!(crew.agents.sent("executor").len(), 2);
                for job in [1, 2] {
                    assert_eq!(crew.events(Kind::Result).iter().filter(|event| event.job == Some(job)).count(), 1);
                }
                if applied && !stopping {
                    assert_eq!(crew.agents.sent(COORDINATOR).iter()
                        .filter(|text| own_words(text) == "keep this" || text.contains("what you were given:\n\nkeep this")).count(), 1);
                }
            }
        }
        assert!(cuts >= 4, "{cuts} checkpoints covered");
    }
}

/// frag dies before each transaction of a whole message, one after the other.
#[test]
fn a_kill_at_any_write_loses_nothing_and_repeats_nothing() {
    const THREADS: usize = 8;
    std::thread::scope(|scope| {
        for first in 1..=THREADS {
            scope.spawn(move || {
                let last = (first..).step_by(THREADS).find(|cut| !killed_at(*cut)).unwrap();
                assert!(last > 25, "only {last} writes");
            });
        }
    });
}

/// Whether a whole message has so many transactions that frag died.
fn killed_at(cut: usize) -> bool {
    let task = |running| BackgroundTask { id: "b1".into(), title: "build".into(), running, ok: Some(true) };
    let both = || [give("executor", "first"), give("planner", "second"), done("")];
    let mut crew = Crew::with(crew_without_checks(Mode::Ask));
    let file = crew.project.join("lib.rs");
    let tasks = |running| {
        let agents = crew.agents.clone();
        [Step::Do(Box::new(move || { agents.world().tasks.insert("executor".into(), vec![task(running)]); })), Step::Event(DriverEvent::BackgroundChanged)]
    };
    let edit = Step::Ask(OwnedKind::Edit(vec![file.clone()]), vec![crew.writes("lib.rs", "// new\n"), changed(&file)]);
    let waits = Step::Call("crew_report", json!({"status":"partial","did":"It runs.","why":"It still runs.","waits_for":["b1"]}));
    crew.agents.turn(COORDINATOR, both());
    crew.agents.turn("executor", [edit].into_iter().chain(tasks(true)).chain([waits, done("")]).chain(tasks(false)));
    crew.agents.turn("executor", [report("done", "First."), done("")]);
    crew.agents.turn("planner", [report("done", "Second."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Both.")]);

    let sent = db::send(&crew.store.conn, &crew.session, &Command::Message("do both".into())).unwrap();
    crew.runner.as_mut().unwrap().cut_after = Some(cut);
    let dead = loop {
        match crew.runner.as_mut().unwrap().step() {
            Ok(Progress::Rests(State::NeedsYou)) => {
                let (request, ..) = crew.card();
                db::send(&crew.store.conn, &crew.session, &Command::Decide { request, decision: Decision::Allow, scope: Scope::Once }).unwrap();
            }
            Ok(Progress::Rests(_)) => break false,
            Ok(Progress::Moved) => {}
            Err(error) => break error.to_string().contains("test cut") || panic!("{error:#}"),
        }
    };
    let ended: Vec<Option<i64>> = crew.events(Kind::Result).iter().map(|event| event.job).collect();
    if dead {
        crew.agents = Agents::new(&crew.paths.db);
        if crew.jobs() == 0 { crew.agents.turn(COORDINATOR, both()); }
        crew.agents.turn(COORDINATOR, [done("Both.")]);
        for _ in 0..2 {
            crew.agents.turn("executor", [report("done", "First."), done("")]);
            crew.agents.turn("planner", [report("done", "Second."), done("")]);
        }
        crew.restore();
        assert_eq!(crew.run(), State::Idle, "{cut}");
    }

    let taken = db::fate(&crew.store.conn, sent).unwrap() == Fate::Applied;
    assert_eq!(crew.texts(Kind::User).len(), usize::from(taken), "{cut}");
    assert_eq!(crew.answers(), if taken { vec!["Both."] } else { vec![] }, "{cut}");
    for job in (1..=2).filter(|_| taken) {
        assert_eq!(crew.events(Kind::Result).iter().filter(|event| event.job == Some(job)).count(), 1, "{cut}: job {job}");
        let role = ["executor", "planner"][job as usize - 1];
        assert!(!dead || !ended.contains(&Some(job)) || crew.agents.sent(role).is_empty(), "{cut}: job {job} ran again");
    }
    assert_eq!(crew.jobs(), if taken { 2 } else { 0 }, "{cut}");
    let recorded = taken && crew.job(1).seen.facts.changed.iter().any(|changed| changed.path == file);
    assert_eq!(recorded, fs::read_to_string(&file).unwrap() == "// new\n", "{cut}");
    let ends = crew.events(Kind::TurnEnd);
    for turn in crew.events(Kind::Turn) { assert_eq!(ends.iter().filter(|end| end.parent == Some(turn.id)).count(), 1, "{cut}"); }
    assert!(crew.cards().is_empty(), "{cut}");
    assert!(db::load(&crew.store.conn, &crew.session).unwrap().recorder.open_turns().is_empty(), "{cut}");
    let log = |crew: &Crew| db::events(&crew.store.conn, &crew.session, 0).unwrap().len();
    let before = log(&crew);
    crew.restore();
    assert_eq!((crew.run(), log(&crew)), (State::Idle, before), "{cut}: nothing is left to do");
    dead
}

/// What a new session has to know reaches it, also when frag dies before the first text.
#[test]
fn a_seed_outlives_a_kill() {
    for cut in 1.. {
        let mut crew = Crew::new();
        crew.agents.turn(COORDINATOR, [done("The port is 8080.")]);
        crew.say("which port?");
        let role = RoleDef { agent: AgentKind::Codex, ..crew_without_checks(Mode::Auto).roles[COORDINATOR].clone() };
        crew.tell(Command::SetRole { name: COORDINATOR.into(), role: Some(role) });
        for _ in 0..2 { crew.agents.turn(COORDINATOR, [done("Yes.")]); }
        db::send(&crew.store.conn, &crew.session, &Command::Message("sure?".into())).unwrap();
        let runner = crew.runner.as_mut().unwrap();
        runner.cut_after = Some(cut);
        let dead = loop {
            match runner.step() {
                Ok(Progress::Moved) => {}
                Ok(Progress::Rests(_)) => break false,
                Err(_) => break true,
            }
        };
        if dead { crew.restore(); crew.run(); }
        let texts = crew.agents.sent(COORDINATOR);
        if texts.len() > 1 { assert!(texts[1].contains("The port is 8080."), "{cut}: {}", texts[1]); }
        if !dead { break; }
    }
}

#[test]
fn seed_send_failure_preserves_the_preface_for_retry() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [done("The port is 8080.")]);
    crew.say("which port?");
    let role = RoleDef { agent: AgentKind::Codex, ..crew_without_checks(Mode::Auto).roles[COORDINATOR].clone() };
    crew.tell(Command::SetRole { name: COORDINATOR.into(), role: Some(role) });

    // The mock has no script for this send, so the new driver's send fails.
    crew.say("sure?");
    assert!(crew.open_items().iter().any(|item| item.contains("no script for this turn")));
    assert_eq!(crew.agents.sent(COORDINATOR).len(), 1);
    crew.restore();
    crew.agents.turn(COORDINATOR, [done("Yes.")]);
    crew.say("check again");
    let texts = crew.agents.sent(COORDINATOR);
    // The open items behind the message quote the text that was not sent, with the seed in it.
    let (before, _) = texts[1].split_once("check again").unwrap();
    assert!(before.contains("The port is 8080."), "seed lost: {}", texts[1]);
}

#[test]
fn seed_send_more_checkpoints_only_after_delivery() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [done("Hello.")]);
    crew.say("hello");
    let runner = crew.runner.as_mut().unwrap();
    let turn = db::last_turn(&crew.store.conn, &crew.session, COORDINATOR, None).unwrap().unwrap().id;
    runner.atomic(|this| {
        this.runtime.prefaces.insert(COORDINATOR.into(), "Remember the port.".into());
        Ok(())
    }).unwrap();

    let error = runner.send_more(COORDINATOR, turn, "continue".into()).unwrap_err();
    assert!(error.to_string().contains("no script for this turn"), "{error:#}");
    crew.agents.turn(COORDINATOR, [done("Yes.")]);
    runner.send_more(COORDINATOR, turn, "continue".into()).unwrap();
    let texts = crew.agents.sent(COORDINATOR);
    assert!(texts[1].contains("Remember the port."), "seed lost: {}", texts[1]);
    let saved = db::load(&crew.store.conn, &crew.session).unwrap();
    assert!(saved.runtime["prefaces"][COORDINATOR].is_null(), "seed still in checkpoint");
}

#[test]
fn an_answer_makes_up_for_a_failed_turn() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [exited("lost its connection")]);
    crew.say("hello");
    assert!(crew.open_items()[0].contains("lost its connection"));
    crew.agents.turn(COORDINATOR, [done("Hello.")]);
    crew.say("hello?");
    assert!(crew.open_items().is_empty(), "{:?}", crew.open_items());
}

/// The Coordinator can go on by itself while a job runs.
#[test]
fn a_turn_beside_a_job_keeps_what_the_coordinator_left_open() {
    let mut crew = Crew::with(crew_without_checks(Mode::Plan));
    crew.agents.turn(COORDINATOR, [Step::Ask(command("git push origin a"), vec![]), give("executor", "wait"), done("")]);
    crew.agents.turn("executor", [Step::Wait]);
    assert_eq!(crew.say("go"), State::Works);
    crew.runner.as_mut().unwrap().live(COORDINATOR).events.extend([DriverEvent::TurnStarted,
        DriverEvent::Refused { what: "git push origin b".into(), reason: "no".into() }, DriverEvent::TurnDone { text: String::new(), refused: false, cut: false }]);
    assert_eq!(crew.run(), State::Works);
    let items = crew.open_items();
    assert!(["origin a", "origin b"].iter().all(|line| items.iter().any(|item| item.contains(line))), "{items:?}");
}
