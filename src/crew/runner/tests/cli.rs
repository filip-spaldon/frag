use super::*;
use crate::crew::cli::{answered, drive, list, log};
use std::time::Duration;

impl Crew {
    /// Runs the crew with a message as a terminal does, and gives what stands there.
    fn in_terminal(&mut self, message: &str, stop: impl Fn() -> bool) -> (Result<()>, String) {
        let id = db::send(&self.store.conn, &self.session, &Command::Message(message.into())).unwrap();
        let mut out = Vec::new();
        let result = drive(&self.store, self.runner.as_mut().unwrap(), Some(id), &mut out, &stop);
        (result, String::from_utf8(out).unwrap())
    }
}

#[test]
fn the_terminal_waits_for_an_answer_from_another_one() {
    let line = "cargo install --offline --locked --path .";
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [say("I look."), Step::Ask(command(line), vec![done("Nainstalovane.\x1b[2J")])]);
    let (db, session) = (crew.paths.db.clone(), crew.session.clone());
    let (result, text) = std::thread::scope(|scope| {
        scope.spawn(move || {
            let store = Store::open(&db).unwrap();
            for _ in 0..500 {
                if let Some((request, ..)) = db::cards(&store.conn, &session).unwrap().first() {
                    db::send(&store.conn, &session, &Command::Decide { request: *request, decision: Decision::Allow, scope: Scope::Once }).unwrap();
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        });
        crew.in_terminal("naistaluj to", || false)
    });
    result.unwrap();
    assert!(text.contains(line) && text.contains("frag crew answer") && text.contains("Nainstalovane."), "{text}");
    assert!(!text.contains("I look.") && !text.contains('\x1b'), "{text}");
}

#[test]
fn an_interrupted_terminal_leaves_a_paused_crew() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [Step::Wait]);
    let (result, _) = crew.in_terminal("go", || true);
    result.unwrap();
    assert_eq!(crew.run(), State::Paused);
    assert!(crew.agents.world().alive.is_empty());
}

#[test]
fn terminal_stays_for_unawaited_background_task() {
    let mut crew = Crew::new();
    crew.agents.world().tasks.insert(COORDINATOR.into(), vec![BackgroundTask {
        id: "bg".into(), title: "build".into(), running: true, ok: None,
    }]);
    crew.agents.turn(COORDINATOR, [Step::Event(DriverEvent::BackgroundChanged), done("Build started.")]);
    let (store, session) = (Store::open(&crew.paths.db).unwrap(), crew.session.clone());
    let checks = std::cell::Cell::new(0);
    let (result, text) = crew.in_terminal("start build", || {
        if db::events(&store.conn, &session, 0).unwrap().iter().any(|event| event.kind == Kind::Answer) {
            checks.set(checks.get() + 1);
            if checks.get() == 2 {
                db::send(&store.conn, &session, &Command::StopTask { role: COORDINATOR.into(), task: "bg".into() }).unwrap();
            }
        }
        checks.get() > 10
    });
    result.unwrap();
    assert!(text.contains("The background task 'build' of coordinator has ended."), "{text}");
}

#[test]
fn a_command_for_another_frag_is_taken_or_taken_back() {
    let crew = Crew::new();
    let soon = std::time::Duration::from_millis(1);
    let conn = &crew.store.conn;
    let id = db::send(conn, &crew.session, &Command::Stop).unwrap();
    assert!(answered(&crew.store, id, 3, soon, || true).unwrap_err().to_string().contains("no frag"));
    assert_eq!(db::fate(conn, id).unwrap(), Fate::Cancelled);
    let id = db::send(conn, &crew.session, &Command::Dismiss(4)).unwrap();
    db::take(conn, &crew.session).unwrap();
    db::finish(conn, id, &Err(anyhow::anyhow!("job 4 has no open items"))).unwrap();
    assert_eq!(answered(&crew.store, id, 3, soon, || true).unwrap_err().to_string(), "job 4 has no open items");
    let id = db::send(conn, &crew.session, &Command::Stop).unwrap();
    db::take(conn, &crew.session).unwrap();
    db::finish(conn, id, &Ok(())).unwrap();
    answered(&crew.store, id, 3, soon, || true).unwrap();
}

#[test]
fn a_taken_command_has_a_bounded_unknown_outcome() {
    let crew = Crew::new();
    let id = db::send(&crew.store.conn, &crew.session, &Command::Stop).unwrap();
    assert_eq!(db::take(&crew.store.conn, &crew.session).unwrap().unwrap().0, id);
    std::thread::scope(|scope| {
        let (send, receive) = std::sync::mpsc::channel();
        let db_path = &crew.paths.db;
        scope.spawn(move || {
            let store = Store::open(db_path).unwrap();
            let _ = send.send(answered(&store, id, 2, Duration::from_millis(1), || true));
        });
        let result = receive.recv_timeout(Duration::from_secs(2));
        if result.is_err() { db::finish(&crew.store.conn, id, &Ok(())).unwrap(); }
        let error = result.expect("the sender waited forever for a taken command").unwrap_err();
        assert!(error.to_string().contains("unknown outcome"), "{error}");
        assert_eq!(db::fate(&crew.store.conn, id).unwrap(), Fate::Taken);
        assert!(db::take(&crew.store.conn, &crew.session).unwrap().is_none());
    });
}

#[test]
fn a_taken_command_is_not_replayed_when_the_runner_is_gone() {
    let mut crew = Crew::new();
    let id = db::send(&crew.store.conn, &crew.session, &Command::Message("only once".into())).unwrap();
    db::take(&crew.store.conn, &crew.session).unwrap();
    crew.kill();
    let still_active = || crate::launch::is_session_active(&crew.paths, &crew.session);
    let error = answered(&crew.store, id, 1, Duration::from_millis(1), still_active).unwrap_err();
    assert_eq!(error.to_string(), "the crew runner is gone; unknown outcome");
    crew.restore();
    let error = answered(&crew.store, id, 1, Duration::ZERO, || true).unwrap_err();
    assert!(error.to_string().contains("unknown outcome"), "{error}");
    assert!(db::take(&crew.store.conn, &crew.session).unwrap().is_none());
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
