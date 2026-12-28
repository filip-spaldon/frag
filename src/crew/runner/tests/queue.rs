//! Messages that come while the crew works: to the work, or behind it.

#[path = "queue_order.rs"]
mod order;

use super::*;
use crate::crew::db::Queued;
use crate::crew::queue::{Held, Queue};
use std::sync::atomic::AtomicBool;

/// Lets a turn go on when the test says so.
#[derive(Clone, Default)]
struct Gate(Arc<AtomicBool>);

impl Gate {
    fn step(&self) -> Step {
        let open = self.0.clone();
        Step::Until(Box::new(move || open.load(Ordering::Relaxed)))
    }

    fn open(&self) { self.0.store(true, Ordering::Relaxed); }
}

fn next(text: &str) -> Command { Command::Next { text: text.into(), images: Vec::new(), numbers: Vec::new() } }

/// The model says this about every message.
fn model(crew: &mut Crew, says: &'static str) {
    crew.runner.as_mut().unwrap().explain = Arc::new(move |prompt, _| {
        anyhow::ensure!(prompt.contains("Answer with one word, WORK or NEXT."), "another question");
        Ok(says.into())
    });
}

fn queue(crew: &Crew) -> &Queue { &crew.runner.as_ref().unwrap().runtime.queue }

fn waiting(crew: &Crew) -> Vec<String> { queue(crew).tasks.iter().map(|task| task.text.clone()).collect() }

/// A crew whose Coordinator works on "first" until the gate opens.
fn busy(then: Step) -> (Crew, Gate) {
    let (mut crew, gate) = (Crew::new(), Gate::default());
    crew.agents.turn(COORDINATOR, [gate.step(), then]);
    assert_eq!(crew.say("first"), State::Works);
    (crew, gate)
}

#[test]
fn another_task_waits_and_gets_its_own_turn() {
    let (mut crew, gate) = busy(done("One."));
    model(&mut crew, "NEXT");
    assert_eq!(crew.say("second"), State::Works);
    assert_eq!(crew.say("third"), State::Works);
    assert_eq!(waiting(&crew), ["second", "third"]);
    assert_eq!(crew.texts(Kind::User), ["first"]);
    crew.agents.turn(COORDINATOR, [done("Two.")]);
    crew.agents.turn(COORDINATOR, [done("Three.")]);
    gate.open();
    assert_eq!(crew.run(), State::Idle);
    assert_eq!(crew.answers(), ["One.", "Two.", "Three."]);
    assert_eq!(crew.texts(Kind::User), ["first", "second", "third"]);
    assert!(crew.events(Kind::User)[1].payload["written"].is_i64());
    let sent = crew.agents.sent(COORDINATOR);
    assert!(own_words(&sent[1]).contains("second") && !sent[1].contains("third"), "{}", sent[1]);
}

#[test]
fn the_next_task_waits_for_the_jobs_and_checks_of_the_one_before() {
    let (mut crew, gate) = (Crew::with(CrewDef { mode: Mode::Auto, ..CrewDef::built_in() }), Gate::default());
    model(&mut crew, "NEXT");
    let file = crew.project.join("lib.rs");
    crew.agents.turn(COORDINATOR, [give("executor", "do it")]);
    crew.agents.turn("executor", [gate.step(), Step::Do(Box::new(move || fs::write(&file, "fn two() {}\n").unwrap())), report("done", "Did it."), done("")]);
    for name in ["reviewer", "tester"] { crew.agents.turn(name, [report("done", "Fine."), done("")]); }
    crew.agents.turn(COORDINATOR, [done("One.")]);
    crew.agents.turn(COORDINATOR, [done("Two.")]);
    crew.say("first");
    crew.say("second");
    gate.open();
    assert_eq!(crew.run(), State::Idle);
    assert_eq!(crew.answers(), ["One.", "Two."]);
}

#[test]
fn what_belongs_to_the_work_goes_to_the_agent_that_does_it() {
    let (mut crew, gate) = busy(done("One, and in green."));
    model(&mut crew, "WORK");
    crew.agents.world().adds = Some(true);
    assert_eq!(crew.say("in green please"), State::Works);
    let world = crew.agents.world();
    assert_eq!((world.added.len(), world.added[0].0.as_str()), (1, COORDINATOR));
    assert!(own_words(&world.added[0].1.text).contains("in green please"));
    drop(world);
    assert_eq!(crew.events(Kind::User)[1].payload["added"], COORDINATOR);
    gate.open();
    assert_eq!(crew.run(), State::Idle);
    // It was in the turn, so there is none for it.
    assert_eq!((crew.answers().len(), crew.agents.sent(COORDINATOR).len()), (1, 1));
}

#[test]
fn a_role_that_writes_gets_it_and_the_coordinator_is_told() {
    let (mut crew, gate) = (Crew::new(), Gate::default());
    model(&mut crew, "WORK");
    crew.agents.world().adds = Some(true);
    crew.agents.turn(COORDINATOR, [give("executor", "paint it")]);
    crew.agents.turn("executor", [gate.step(), report("done", "Painted."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Done.")]);
    crew.say("first");
    crew.say("in green please");
    assert_eq!(crew.agents.world().added[0].0, "executor");
    gate.open();
    assert_eq!(crew.run(), State::Idle);
    let sent = crew.agents.sent(COORDINATOR);
    assert!(sent.len() == 2 && sent[1].contains("in green please"), "{sent:?}");
}

#[test]
fn what_the_agent_does_not_take_goes_to_the_coordinator() {
    for adds in [None, Some(false)] {
        let (mut crew, gate) = busy(done("One."));
        model(&mut crew, "WORK");
        crew.agents.world().adds = adds;
        crew.say("in green please");
        crew.agents.turn(COORDINATOR, [done("Green.")]);
        gate.open();
        assert_eq!(crew.run(), State::Idle);
        assert_eq!(crew.answers(), ["One.", "Green."], "{adds:?}");
        assert_eq!(crew.texts(Kind::User), ["first", "in green please"]);
    }
}

#[test]
fn a_model_without_an_answer_loses_nothing() {
    for says in ["", "I do not know"] {
        let (mut crew, gate) = busy(done("One."));
        if !says.is_empty() { model(&mut crew, says); }
        crew.say("second");
        assert!(queue(&crew).is_empty());
        crew.agents.turn(COORDINATOR, [done("Two.")]);
        gate.open();
        assert_eq!(crew.run(), State::Idle);
        assert_eq!(crew.answers(), ["One.", "Two."]);
    }
}

#[test]
fn a_command_to_queue_asks_no_model_and_the_user_orders_the_queue() {
    let (mut crew, gate) = busy(done("One."));
    crew.runner.as_mut().unwrap().explain = Arc::new(|_, _| panic!("nothing to judge"));
    for text in ["a", "b", "c"] { crew.tell(next(text)); }
    assert!(crew.refused(next("  ")).contains("/next TEXT"));
    let id = |crew: &Crew, text: &str| queue(crew).tasks.iter().find(|task| task.text == text).unwrap().id;
    crew.tell(Command::Queue(Queued::Shift { id: id(&crew, "c"), up: true }));
    assert_eq!(waiting(&crew), ["a", "c", "b"]);
    let gone = id(&crew, "a");
    crew.tell(Command::Queue(Queued::Drop(gone)));
    assert!(crew.refused(Command::Queue(Queued::Drop(gone))).contains("does not wait any more"));
    // It belongs to the work after all.
    crew.agents.world().adds = Some(true);
    crew.tell(Command::Queue(Queued::Add(id(&crew, "b"))));
    assert_eq!(waiting(&crew), ["c"]);
    assert_eq!(crew.agents.world().added.len(), 1);
    crew.agents.turn(COORDINATOR, [done("C.")]);
    gate.open();
    assert_eq!(crew.run(), State::Idle);
    assert_eq!(crew.answers(), ["One.", "C."]);
}

#[test]
fn a_task_for_a_crew_at_rest_begins_at_once() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [done("One.")]);
    assert_eq!(crew.tell(next("first")), State::Idle);
    assert_eq!(crew.answers(), ["One."]);
}

#[test]
fn stop_holds_the_queue_until_the_user_lets_it_go() {
    let (mut crew, _gate) = busy(done("One."));
    model(&mut crew, "NEXT");
    crew.say("second");
    crew.tell(Command::Stop);
    assert_eq!(crew.run(), State::Idle);
    assert_eq!((waiting(&crew), queue(&crew).held), (vec!["second".to_owned()], Some(Held::Stopped)));
    // Another message is its own work and leaves the queue as it is.
    crew.agents.turn(COORDINATOR, [done("Between.")]);
    assert_eq!(crew.say("between"), State::Idle);
    assert_eq!(waiting(&crew), ["second"]);
    crew.agents.turn(COORDINATOR, [done("Two.")]);
    assert_eq!(crew.tell(Command::Queue(Queued::Go)), State::Idle);
    assert_eq!(crew.answers(), ["Between.", "Two."]);
}

#[test]
fn failed_work_holds_the_queue_until_an_answer() {
    let (mut crew, gate) = busy(Step::Event(DriverEvent::ProtocolError("API error 500".into())));
    crew.tell(next("second"));
    gate.open();
    crew.run();
    assert_eq!((waiting(&crew), queue(&crew).held), (vec!["second".to_owned()], Some(Held::Failed)));
    crew.agents.turn(COORDINATOR, [done("One.")]);
    crew.agents.turn(COORDINATOR, [done("Two.")]);
    assert_eq!(crew.say("try again"), State::Idle);
    assert_eq!(crew.answers(), ["One.", "Two."]);
}

#[test]
fn a_question_holds_the_queue_and_gets_the_next_message() {
    let (mut crew, gate) = busy(Step::Call("crew_ask", json!({"question": "Which name?"})));
    model(&mut crew, "NEXT");
    crew.tell(next("second"));
    gate.open();
    assert_eq!(crew.run(), State::NeedsYou);
    assert_eq!(waiting(&crew), ["second"]);
    crew.agents.turn(COORDINATOR, [done("One.")]);
    crew.agents.turn(COORDINATOR, [done("Two.")]);
    assert_eq!(crew.say("app"), State::Idle);
    assert_eq!(crew.texts(Kind::User), ["first", "app", "second"]);
}

#[test]
fn a_limit_holds_the_work_and_what_waits_behind_it() {
    let mut crew = Crew::new();
    let soon = (crew.clock.load(Ordering::Relaxed) + MINUTE) / 1000;
    crew.agents.turn(COORDINATOR, [Step::Event(DriverEvent::RateLimited { resets_at: Some(soon) }), done("")]);
    assert_eq!(crew.say("first"), State::Waits);
    model(&mut crew, "NEXT");
    assert_eq!(crew.say("second"), State::Waits);
    // It belongs to the work, which goes on with it after the limit.
    model(&mut crew, "WORK");
    assert_eq!(crew.say("in green please"), State::Waits);
    assert_eq!((waiting(&crew), queue(&crew).held), (vec!["second".to_owned()], None));
    for text in ["One.", "Two.", "Three."] { crew.agents.turn(COORDINATOR, [done(text)]); }
    crew.clock.fetch_add(5 * MINUTE, Ordering::Relaxed);
    assert_eq!(crew.run(), State::Idle);
    assert_eq!(crew.texts(Kind::User), ["first", "in green please", "second"]);
    assert!(own_words(crew.agents.sent(COORDINATOR).last().unwrap()).contains("second"));
}

#[test]
fn the_queue_outlives_frag() {
    let (mut crew, _gate) = busy(done("One."));
    model(&mut crew, "NEXT");
    crew.say("second");
    // This one is given to the agent, which dies before it says that it has it.
    model(&mut crew, "WORK");
    crew.agents.world().adds = Some(true);
    crew.agents.world().adds_silently = true;
    crew.say("in green please");
    assert_eq!((crew.agents.world().added.len(), queue(&crew).arrived.len()), (1, 1));
    crew.restore();
    assert_eq!(waiting(&crew), ["second"]);
    for text in ["Again.", "Two.", "Three."] { crew.agents.turn(COORDINATOR, [done(text)]); }
    crew.run();
    let mut users = crew.texts(Kind::User);
    users.sort();
    assert_eq!(users, ["first", "in green please", "second"]);
    assert!(queue(&crew).is_empty());
}

#[test]
fn the_coordinator_puts_a_part_behind_the_work_but_not_for_ever() {
    let mut crew = Crew::new();
    let later = || Step::Call("crew_later", json!({"task": "Write the docs."}));
    crew.agents.turn(COORDINATOR, [later(), done("Fixed. The docs follow.")]);
    crew.agents.turn(COORDINATOR, [later(), done("Written.")]);
    assert_eq!(crew.say("Fix the bug. Also write the docs."), State::Idle);
    assert_eq!(crew.answers(), ["Fixed. The docs follow.", "Written."]);
    assert_eq!(crew.texts(Kind::User)[1], "Write the docs.");
    let world = crew.agents.world();
    assert!(world.replies[0].is_ok() && world.replies[1].as_ref().unwrap_err().contains("do it now"), "{:?}", world.replies);
}
