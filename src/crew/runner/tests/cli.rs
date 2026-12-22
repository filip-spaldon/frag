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
fn a_crew_that_should_go_on_and_has_no_process_is_stopped() {
    assert_eq!([State::Works, State::Waits, State::NeedsYou, State::Paused].map(|state| word(state, false)),
        ["stopped", "stopped", "needs you", "paused"]);
    assert_eq!([State::Works, State::Waits].map(|state| word(state, true)), ["works", "waits"]);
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
    let order = ["> publish it", "Published.", "A test fails.", "open: job 1: executor: failed with exit 101: cargo test"].map(at);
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
    // tests/live_crew.rs counts these lines.
    let text = log(&crew.store, &crew.session).unwrap();
    let refused: Vec<&str> = text.lines().filter(|line| line.starts_with("executor was refused: ")).collect();
    assert_eq!(refused, ["executor was refused: git push origin dev"], "{text}");
}
