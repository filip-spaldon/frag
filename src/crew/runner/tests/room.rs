//! Plans of the agents, how full their contexts are, and room made on request.

use super::*;
use crate::crew::ContextUse;
use crate::crew::driver::{PlanStep, StepState};
use crate::crew::view::View;

fn fills(used: u64) -> Step { Step::Event(DriverEvent::Context { used, size: Some(258_000) }) }

fn room(before: Option<u64>, after: Option<u64>) -> Step { Step::Event(DriverEvent::Compacted { before, after }) }

fn plan(states: [StepState; 2]) -> Step {
    Step::Event(DriverEvent::Plan(["server", "page"].iter().zip(states).map(|(text, state)| PlanStep { text: text.to_string(), state }).collect()))
}

fn make(role: &str) -> Command { Command::MakeRoom { role: role.into() } }

/// A crew whose Executor has worked once.
fn worked(used: u64) -> Crew {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "add the function")]);
    crew.agents.turn("executor", [fills(used), report("done", "Added."), done("")]);
    crew.agents.turn(COORDINATOR, [done("It is there.")]);
    crew.say("go");
    crew
}

fn context(crew: &Crew, role: &str) -> Option<ContextUse> { View::open(&crew.store, &crew.session).unwrap().contexts.get(role).copied() }

#[test]
fn a_plan_is_written_when_it_changes() {
    use StepState::{Doing, Done, Todo};
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "do it")]);
    crew.agents.turn("executor", [plan([Doing, Todo]), plan([Doing, Todo]), plan([Done, Doing]), report("done", "Did it."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Done.")]);
    crew.say("go");
    let plans = crew.events(Kind::Plan);
    assert_eq!(plans.iter().map(|event| (event.job, event.payload["steps"][1]["state"].as_str().unwrap())).collect::<Vec<_>>(), [(Some(1), "todo"), (Some(1), "doing")]);
    let plan = View::open(&crew.store, &crew.session).unwrap().plan(1, 0);
    assert_eq!((plan.done(), plan.present().unwrap().text.as_str()), (1, "page"));
}

#[test]
fn a_role_makes_room_and_only_a_notice_tells_it() {
    let mut crew = worked(231_000);
    assert_eq!(context(&crew, "executor"), Some(ContextUse { used: Some(231_000), size: Some(258_000), room_at: None }));
    let before = View::open(&crew.store, &crew.session).unwrap().turns.len();
    crew.agents.turn("executor", [room(None, Some(40_000)), done("Compacted.")]);
    assert_eq!(crew.tell(make("executor")), State::Idle);
    assert_eq!(crew.texts(Kind::Notice), ["Executor (Codex) made room in its context · 231k → 40k"]);
    assert_eq!(crew.answers(), ["It is there."]);
    assert!(!crew.texts(Kind::Said).contains(&"Compacted.".to_owned()));
    let view = View::open(&crew.store, &crew.session).unwrap();
    assert!(view.turns.len() == before && view.rooms.is_empty() && view.only_room().is_none());
    // Also a new process of frag knows it.
    crew.restore();
    let now = crew.clock.load(Ordering::Relaxed);
    assert_eq!(context(&crew, "executor"), Some(ContextUse { used: Some(40_000), size: Some(258_000), room_at: Some(now) }));
    // The Coordinator is not told: no role has to do anything about it.
    crew.agents.turn(COORDINATOR, [done("Yes.")]);
    crew.say("still there?");
    assert!(!crew.agents.sent(COORDINATOR).pop().unwrap().contains("made room"));
}

#[test]
fn an_agent_that_made_no_room_says_so() {
    let mut crew = worked(9_000);
    crew.agents.turn("executor", [done("Not enough messages to compact.")]);
    crew.tell(make("executor"));
    assert_eq!(crew.texts(Kind::Notice), ["Executor (Codex) made no room in its context: Not enough messages to compact."]);
    assert_eq!(crew.answers().len(), 1);
}

#[test]
fn an_agent_makes_room_by_itself_in_the_middle_of_a_job() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "do it")]);
    crew.agents.turn("executor", [fills(250_000), room(None, None), report("done", "Did it."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Done.")]);
    crew.say("go");
    assert_eq!(crew.texts(Kind::Notice), ["Executor (Codex) made room in its context · it held 250k"]);
    let context = context(&crew, "executor").unwrap();
    assert!(context.used.is_none() && context.size == Some(258_000) && context.room_at.is_some());
    assert_eq!((crew.job(1).state, crew.answers()), (JobState::Done, vec!["Done.".to_owned()]));
}

#[test]
fn who_cannot_make_room_says_why() {
    let mut crew = Crew::with(CrewDef::built_in());
    assert!(crew.refused(make("nobody")).contains("no role"));
    assert!(crew.refused(make("reviewer")).contains("has not worked yet"));
    assert!(crew.refused(make("executor")).contains("has not worked yet"));
    let mut crew = worked(1_000);
    crew.agents.turn(COORDINATOR, [give("executor", "more")]);
    crew.agents.turn("executor", [Step::Wait]);
    assert_eq!(crew.say("and more"), State::Works);
    assert!(crew.refused(make("executor")).contains("once it rests"));
    crew.tell(Command::Stop);
}

/// Both would record the same file.
#[test]
fn a_role_that_makes_room_changes_nothing() {
    let mut crew = worked(9_000);
    crew.agents.turn("executor", [Step::Wait]);
    assert_eq!(crew.tell(make("executor")), State::Works);
    assert!(db::load(&crew.store.conn, &crew.session).unwrap().recorder.open_turns().is_empty());
    let before = crew.events(Kind::Changes).len();
    // Whoever works meanwhile, here the user.
    fs::write(crew.project.join("lib.rs"), "fn other() {}\n").unwrap();
    crew.tell(Command::Stop);
    assert_eq!(crew.events(Kind::Changes).len(), before);
}

#[test]
fn no_agent_starts_to_make_room_while_another_works() {
    let mut crew = worked(9_000);
    crew.restore();
    crew.agents.turn(COORDINATOR, [Step::Wait]);
    assert_eq!(crew.say("look at it"), State::Works);
    let started = crew.agents.world().started.len();
    let why = crew.refused(make("executor"));
    assert!(why.contains("Coordinator works") && why.contains("has to start first"), "{why}");
    assert_eq!(crew.agents.world().started.len(), started);
    crew.tell(Command::Stop);
    // Nobody works any more.
    crew.agents.turn("executor", [room(Some(9_000), Some(2_000))]);
    crew.tell(make("executor"));
    assert_eq!(crew.texts(Kind::Notice).last().unwrap(), "Executor (Codex) made room in its context · 9k → 2k");
}

#[test]
fn a_role_whose_agent_runs_makes_room_while_another_works() {
    let mut crew = worked(9_000);
    crew.agents.turn(COORDINATOR, [Step::Wait]);
    crew.say("look at it");
    crew.agents.turn("executor", [room(Some(9_000), Some(2_000))]);
    crew.tell(make("executor"));
    assert!(crew.texts(Kind::Notice).last().unwrap().contains("made room"));
    crew.tell(Command::Stop);
}
