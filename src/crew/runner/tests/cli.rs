use super::*;
use super::host::{LONG, Stage, only_host, until};
use crate::crew::cli::{follow, list, log, taken, word};
use crate::host::crew::Crews;

impl Stage {
    /// Sends a message as a terminal does, and gives what stands there.
    fn in_terminal(&self, message: &str) -> (Result<()>, String) {
        let store = Store::open(&self.paths.db).unwrap();
        let host = std::cell::RefCell::new(None);
        let crews = Crews::with_spawn(&store, &self.paths, &self.dir, Box::new(|_| {
            *host.borrow_mut() = Some(self.host("h1", LONG));
            Ok(only_host(&self.dir))
        }));
        let mut out = Vec::new();
        let result = follow(&store, &crews, &self.session, Some(&Command::Message(message.into())), &mut out);
        (result, String::from_utf8(out).unwrap())
    }
}

#[test]
fn the_terminal_waits_for_an_answer_from_another_one() {
    let line = "cargo install --offline --locked --path .";
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [say("I look."), Step::Ask(command(line), vec![done("Nainstalovane.\x1b[2J")])]);
    let stage = crew.stage();
    let (result, text) = std::thread::scope(|scope| {
        let terminal = scope.spawn(|| stage.in_terminal("naistaluj to"));
        until("the card", || !crew.cards().is_empty());
        let (request, ..) = crew.card();
        let crews = Crews::with_spawn(&crew.store, &crew.paths, &stage.dir, Box::new(|_| panic!("a host runs")));
        let wrong = Command::Decide { request: request + 1, decision: Decision::Allow, scope: Scope::Once };
        assert!(taken(&crew.store, &crews, &crew.session, &wrong).unwrap_err().to_string().contains("no open question"));
        taken(&crew.store, &crews, &crew.session, &Command::Decide { request, decision: Decision::Allow, scope: Scope::Once }).unwrap();
        terminal.join().unwrap()
    });
    result.unwrap();
    assert!(text.starts_with("> naistaluj to\n") && text.contains(line) && text.contains("frag crew answer"), "{text}");
    assert!(text.contains("Nainstalovane.") && !text.contains("I look.") && !text.contains('\x1b'), "{text}");
}

#[test]
fn a_taken_command_is_not_given_to_the_next_process() {
    let mut crew = Crew::new();
    let stage = crew.stage();
    // A process that ends at once, after it took the command.
    let ended = {
        let _host = stage.host("h1", LONG);
        only_host(&stage.dir)
    };
    let crews = Crews::with_spawn(&crew.store, &crew.paths, &stage.dir, Box::new(|_| Ok(ended.clone())));
    std::thread::scope(|scope| {
        let (paths, session) = (&crew.paths, &crew.session);
        scope.spawn(move || {
            let store = Store::open(&paths.db).unwrap();
            until("the command", || db::take(&store.conn, session).unwrap().is_some());
        });
        let error = taken(&crew.store, &crews, session, &Command::Message("only once".into())).unwrap_err();
        assert!(error.to_string().contains("unknown outcome"), "{error}");
    });
    drop(crews);
    crew.restore();
    assert!(db::take(&crew.store.conn, &crew.session).unwrap().is_none());
    assert_eq!(crew.run(), State::Idle);
    assert!(crew.events(Kind::User).is_empty());
}

/// Who waits for a command reads the state as soon as it is done, before the turn begins.
#[test]
fn a_command_that_is_done_shows_that_the_crew_works() {
    let mut crew = Crew::new();
    let id = db::send(&crew.store.conn, &crew.session, &Command::Message("go".into())).unwrap();
    crew.runner.as_mut().unwrap().obey().unwrap();
    assert_eq!(db::fate(&crew.store.conn, id).unwrap(), Fate::Applied);
    assert_eq!(db::state(&crew.store.conn, &crew.session).unwrap(), State::Works);
}

#[test]
fn a_crew_that_should_go_on_and_has_no_process_is_stopped() {
    assert_eq!([State::Works, State::Waits, State::NeedsYou, State::Paused].map(|state| word(state, false)),
        ["stopped", "stopped", "needs you", "paused"]);
    assert_eq!([State::Works, State::Waits].map(|state| word(state, true)), ["works", "waits"]);
}

/// The computer went down while the crew asked: nobody can take an answer any more.
#[test]
fn a_crew_that_asked_for_a_permission_goes_on_without_its_process() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [Step::Ask(command("cargo install x"), vec![])]);
    assert_eq!(crew.say("install it"), State::NeedsYou);
    let state = |crew: &Crew| db::state(&crew.store.conn, &crew.session).unwrap();
    assert_eq!((word(state(&crew), true), word(state(&crew), false)), ("needs you", "stopped"));
    assert_eq!(db::states(&crew.store.conn).unwrap()[&crew.session], state(&crew));
    let stage = crew.stage();
    let text = list(&crew.store, &crew.paths).unwrap();
    assert!(text.contains("stopped") && !text.contains("needs you"), "{text}");
    crew.agents.turn(COORDINATOR, [done("Installed.")]);
    let host = std::cell::RefCell::new(None);
    let crews = Crews::with_spawn(&crew.store, &crew.paths, &stage.dir, Box::new(|_| {
        *host.borrow_mut() = Some(stage.host("h1", LONG));
        Ok(only_host(&stage.dir))
    }));
    let mut out = Vec::new();
    // What `frag crew open` does.
    follow(&crew.store, &crews, &crew.session, None, &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("withdrawn") && text.contains("Installed."), "{text}");
    assert!(crew.cards().is_empty());

    // Another question still waits for the user, with or without a process.
    db::set_state(&crew.store.conn, &crew.session, State::NeedsYou).unwrap();
    db::add_card(&crew.store.conn, &crew.session, COORDINATOR, 1, &Card::Rounds).unwrap();
    assert_eq!(word(state(&crew), false), "needs you");
}

#[test]
fn the_list_and_the_log_show_what_matters() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "publish it")]);
    crew.agents.turn("executor", [crew.writes("lib.rs", "// two\n"), ended("cargo test", 101, "one failed"), report("done", "Published."), done("")]);
    crew.agents.turn(COORDINATOR, [done("A test fails.")]);
    crew.say("publish it");
    let text = log(&crew.store, &crew.session).unwrap();
    let at = |part: &str| text.find(part).unwrap_or_else(|| panic!("{part} is missing: {text}"));
    let order = ["> publish it", "executor, partial (reported done): Published.", "A test fails.",
        "open: job 1: executor: failed with exit 101: cargo test"].map(at);
    assert!(order.is_sorted(), "{text}");
    at("lib.rs");
    let text = list(&crew.store, &crew.paths).unwrap();
    assert!(text.contains(&crew.session[..8]) && text.contains("idle") && text.contains("publish it") && text.contains("~/Projects/app"), "{text}");
}

#[test]
fn a_refused_try_is_one_line_in_the_log() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "publish it")]);
    crew.agents.turn("executor", [Step::Ask(command("git push origin dev"), vec![]), report("blocked", ""), done("")]);
    crew.agents.turn(COORDINATOR, [done("Not pushed.")]);
    crew.say("push it");
    crew.deny("not now");
    let text = log(&crew.store, &crew.session).unwrap();
    let refused: Vec<&str> = text.lines().filter(|line| line.starts_with("executor was refused: ")).collect();
    assert_eq!(refused, ["executor was refused: git push origin dev"], "{text}");
    assert_eq!(crew.events(Kind::Refused)[0].payload["origin"], "parent");
}

#[test]
fn subagent_refusal_keeps_driver_identity() {
    let mut crew = Crew::with(crew_without_checks(Mode::Plan));
    let request = crate::crew::policy::OwnedRequest {
        kind: command("git push origin dev"), cwd: crew.project.clone(), agent_note: Some("Subagent worker: approval requested".into()),
    };
    crew.agents.turn(COORDINATOR, [
        Step::Event(DriverEvent::SubagentStarted { native_id: "native-worker".into(), name: "worker".into() }),
        Step::Event(DriverEvent::Request { id: "child".into(), request, escalated: false }), done("Not pushed."),
    ]);
    crew.say("push it");
    let refused = crew.events(Kind::Refused);
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].payload["origin"], "subagent");
    assert_eq!(refused[0].payload["subagent"], "native-worker");
}
