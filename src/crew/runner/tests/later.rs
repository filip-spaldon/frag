//! What the crew goes on with by itself: goals, what comes later, room for all roles, and commands every agent gets.

use super::*;
use crate::crew::later::{Every, GOAL_ROUNDS, Timer};
use crate::crew::view::View;

fn goal(text: &str) -> Command { Command::Goal(Some(text.into())) }

fn judge(status: &str) -> Step { Step::Call("crew_goal", json!({"status": status, "why": "cargo test passes"})) }

fn works(id: &str) -> Step { Step::Event(DriverEvent::ToolStart { id: id.into(), name: "Read".into(), summary: "a.rs".into(), agent: None }) }

fn view(crew: &Crew) -> View { View::open(&crew.store, &crew.session).unwrap() }

fn timer(crew: &Crew, text: &str, minutes: i64, every: Option<Every>) -> Command {
    let now = crew.clock.load(Ordering::Relaxed);
    let command = crate::crew::commands::resolve(text, None).unwrap();
    let crate::crew::commands::Resolved::Runner(command) = command else { panic!("{command:?}") };
    Command::Later(Box::new(Timer { text: text.into(), command, at: now + minutes * MINUTE, every, made: now }))
}

fn wait(crew: &mut Crew, minutes: i64) -> State {
    crew.clock.fetch_add(minutes * MINUTE, Ordering::Relaxed);
    crew.run()
}

#[test]
fn a_goal_goes_on_until_it_is_met() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [works("1"), done("Two tests fail.")]);
    crew.agents.turn(COORDINATOR, [give("executor", "fix them")]);
    crew.agents.turn("executor", [report("done", "Fixed."), done("")]);
    crew.agents.turn(COORDINATOR, [done("One is left.")]);
    crew.agents.turn(COORDINATOR, [judge("met"), done("All pass.")]);
    assert_eq!(crew.tell(goal("make the tests pass")), State::Idle);
    let sent = crew.agents.sent(COORDINATOR);
    assert_eq!(sent.len(), 4);
    assert!(own_words(&sent[0]).contains("/goal make the tests pass") && sent[0].contains("The user has set a goal:\nmake the tests pass"), "{}", sent[0]);
    assert!(sent[1].contains("not met yet") && sent[1].contains("(round 1)") && noise::only_crew_notes(&sent[1]), "{}", sent[1]);
    assert!(sent[2].contains("The user's goal still counts: make the tests pass"), "{}", sent[2]);
    assert!(sent[3].contains("(round 2)"), "{}", sent[3]);
    // A role knows what the user wants.
    assert!(crew.agents.sent("executor")[0].contains("make the tests pass"));
    assert!(crew.texts(Kind::Notice).contains(&"The goal is met: cargo test passes".to_owned()));
    assert!(view(&crew).goal.is_none());
    crew.agents.turn(COORDINATOR, [done("Welcome.")]);
    assert_eq!(crew.say("thanks"), State::Idle);
    assert_eq!(crew.agents.sent(COORDINATOR).len(), 5);
}

#[test]
fn a_goal_waits_for_the_user_when_it_is_blocked_fails_or_stands_still() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [judge("blocked"), done("Sign in first.")]);
    assert_eq!(crew.tell(goal("publish it")), State::NeedsYou);
    assert!(view(&crew).goal.unwrap().held);
    // The user's next message lets it go on. A question holds it, too.
    crew.agents.turn(COORDINATOR, [Step::Call("crew_ask", json!({"question": "Which name?"})), done("")]);
    assert_eq!(crew.say("done, go on"), State::NeedsYou);
    assert_eq!((crew.agents.sent(COORDINATOR).len(), view(&crew).goal.unwrap().held), (2, false));
    crew.agents.turn(COORDINATOR, [Step::Event(DriverEvent::ProtocolError("API error 500".into())), done("API error 500")]);
    assert_eq!(crew.say("app"), State::NeedsYou);
    assert_eq!(crew.agents.sent(COORDINATOR).len(), 3);
    assert!(crew.texts(Kind::Notice).iter().any(|text| text.contains("the Coordinator's turn failed")));
    // Words alone bring nothing.
    crew.agents.turn(COORDINATOR, [done("I think about it.")]);
    crew.agents.turn(COORDINATOR, [done("I still think.")]);
    assert_eq!(crew.say("again"), State::NeedsYou);
    assert_eq!(crew.agents.sent(COORDINATOR).len(), 5);
    assert!(crew.texts(Kind::Notice).last().unwrap().contains("did nothing more for it"));
    assert_eq!(crew.tell(Command::Goal(None)), State::Idle);
    assert_eq!(crew.refused(Command::Goal(None)), "there is no goal");
}

/// The turn that runs while the user writes knows nothing of it.
#[test]
fn a_verdict_counts_only_for_the_goal_the_turn_was_given() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [Step::Ask(command("cargo install x"), vec![judge("met"), done("A is done.")])]);
    assert_eq!(crew.tell(goal("A")), State::NeedsYou);
    let request = crew.cards()[0].0;
    db::send(&crew.store.conn, &crew.session, &goal("B")).unwrap();
    crew.run();
    crew.agents.turn(COORDINATOR, [judge("met"), done("B is done.")]);
    assert_eq!(crew.tell(Command::Decide { request, decision: Decision::Allow, scope: Scope::Once }), State::Idle);
    assert!(crew.agents.sent(COORDINATOR)[1].contains("The user has set a goal:\nB"), "{:?}", crew.agents.sent(COORDINATOR));
    assert_eq!(crew.texts(Kind::Notice).iter().filter(|text| text.starts_with("The goal is met")).count(), 1);

    // A failure does not hold what the user wrote meanwhile.
    crew.agents.turn(COORDINATOR, [Step::Ask(command("cargo install y"), vec![Step::Event(DriverEvent::ProtocolError("API error 500".into())), done("API error 500")])]);
    crew.tell(goal("C"));
    let request = crew.cards()[0].0;
    db::send(&crew.store.conn, &crew.session, &Command::Message("use the other mirror".into())).unwrap();
    crew.run();
    crew.agents.turn(COORDINATOR, [judge("met"), done("C is done.")]);
    assert_eq!(crew.tell(Command::Decide { request, decision: Decision::Allow, scope: Scope::Once }), State::Idle);
    assert!(view(&crew).goal.is_none() && crew.agents.sent(COORDINATOR).last().unwrap().contains("The user has set a goal:\nC"));
}

#[test]
fn a_goal_without_quota_waits_and_ends_with_its_round() {
    let mut crew = Crew::new();
    let limit = || Step::Event(DriverEvent::RateLimited { resets_at: None });
    crew.agents.turn(COORDINATOR, [works("1"), done("Not yet.")]);
    crew.agents.turn(COORDINATOR, [limit(), done("")]);
    assert_eq!(crew.tell(goal("find it")), State::NeedsYou);
    let [(card, _, Card::Quota { .. })] = &crew.cards()[..] else { panic!("{:?}", crew.cards()) };
    let card = *card;
    crew.tell(Command::Decide { request: card, decision: Decision::Deny { reason: String::new() }, scope: Scope::Once });
    assert!(view(&crew).goal.unwrap().held && crew.cards().is_empty());
    assert_eq!(crew.agents.sent(COORDINATOR).len(), 2);
    // The round that waits for the quota is no work any more once the goal is dropped.
    crew.agents.turn(COORDINATOR, [works("2"), done("Not yet.")]);
    crew.agents.turn(COORDINATOR, [limit(), done("")]);
    crew.say("try again");
    assert_eq!((crew.cards().len(), crew.agents.sent(COORDINATOR).len()), (1, 4));
    assert_eq!(crew.tell(Command::Goal(None)), State::Idle);
    assert!(crew.cards().is_empty());
    crew.agents.turn(COORDINATOR, [done("Yes.")]);
    assert_eq!(crew.say("are you there?"), State::Idle);
    assert_eq!(crew.agents.sent(COORDINATOR).len(), 5);
}

#[test]
fn a_goal_asks_after_its_rounds() {
    let mut crew = Crew::new();
    for id in 0..=GOAL_ROUNDS { crew.agents.turn(COORDINATOR, [works(&id.to_string()), done("Not yet.")]); }
    assert_eq!(crew.tell(goal("find it")), State::NeedsYou);
    let [(card, _, Card::Goal { rounds, .. })] = &crew.cards()[..] else { panic!("{:?}", crew.cards()) };
    assert_eq!(*rounds, GOAL_ROUNDS);
    // Also a new process of frag waits for the answer.
    crew.restore();
    assert_eq!((crew.run(), crew.agents.sent(COORDINATOR).len()), (State::NeedsYou, GOAL_ROUNDS as usize + 1));
    crew.agents.turn(COORDINATOR, [judge("met"), done("Found.")]);
    assert_eq!(crew.tell(Command::Decide { request: *card, decision: Decision::Allow, scope: Scope::Once }), State::Idle);
    assert_eq!(crew.answers().last().unwrap(), "Found.");

    for id in 0..=GOAL_ROUNDS { crew.agents.turn(COORDINATOR, [works(&id.to_string()), done("Not yet.")]); }
    crew.tell(goal("find more"));
    let card = crew.cards()[0].0;
    assert_eq!(crew.tell(Command::Decide { request: card, decision: Decision::Deny { reason: String::new() }, scope: Scope::Once }), State::Idle);
    assert!(view(&crew).goal.is_none());
}

#[test]
fn stop_ends_a_goal_and_only_names_what_comes_later() {
    let mut crew = Crew::new();
    crew.tell(timer(&crew, "look", 60, None));
    crew.agents.turn(COORDINATOR, [Step::Ask(command("cargo install x"), vec![done("one")])]);
    assert_eq!(crew.tell(goal("install it")), State::NeedsYou);
    crew.tell(Command::Stop);
    let view = view(&crew);
    assert!(view.goal.is_none() && view.timers.len() == 1);
    let notices = crew.texts(Kind::Notice);
    assert!(notices.iter().any(|text| text == "The goal has ended.") && notices.iter().any(|text| text.starts_with("1 message still comes later")), "{notices:?}");
    assert_eq!(crew.agents.sent(COORDINATOR).len(), 1);
    // The crew ends with all of it.
    crew.tell(Command::Finish);
    assert!(!crew.runner.as_ref().unwrap().has_timers());
}

#[test]
fn rejected_command_leaves_goal_held() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [judge("blocked"), done("Sign in first.")]);
    assert_eq!(crew.tell(goal("publish it")), State::NeedsYou);
    crew.agents.turn(COORDINATOR, [judge("met"), done("Unexpected work.")]);
    crew.agents.world().commands = vec!["known".into()];
    let command = Command::RunCommand { name: "missing".into(), args: String::new(), typed: None };
    assert!(crew.refused(command).contains("unknown mock command"));
    assert_eq!(crew.agents.sent(COORDINATOR).len(), 1);
    assert!(view(&crew).goal.unwrap().held);
}

#[test]
fn long_loop_ends_before_day_twelve() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [done("First.")]);
    crew.tell(timer(&crew, "check", 0, Some(Every::Ms(6 * 24 * 60 * MINUTE))));
    crew.agents.turn(COORDINATOR, [done("Last.")]);
    wait(&mut crew, 6 * 24 * 60);
    assert_eq!(crew.answers().len(), 2);
    assert!(view(&crew).timers.is_empty());
}

#[test]
fn a_loop_comes_again_and_not_while_the_crew_works_or_asks() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [done("Green.")]);
    assert_eq!(crew.tell(timer(&crew, "check the build", 0, Some(Every::Ms(30 * MINUTE)))), State::Idle);
    assert_eq!((crew.answers(), crew.runner.as_ref().unwrap().has_timers()), (vec!["Green.".to_owned()], true));
    assert_eq!(view(&crew).turns.last().unwrap().messages[0].comes.as_deref(), Some("every 30m"));
    // Its agents need not run meanwhile.
    crew.runner.as_mut().unwrap().leave().unwrap();
    assert!(crew.agents.world().alive.is_empty());
    assert_eq!(wait(&mut crew, 29), State::Idle);
    assert_eq!(crew.agents.sent(COORDINATOR).len(), 1);
    crew.agents.turn(COORDINATOR, [Step::Call("crew_ask", json!({"question": "It is red. Fix it?"})), done("")]);
    assert_eq!(wait(&mut crew, 1), State::NeedsYou);
    // It would count as the answer.
    wait(&mut crew, 300);
    assert_eq!(crew.agents.sent(COORDINATOR).len(), 2);
    crew.agents.turn(COORDINATOR, [done("Fixed.")]);
    crew.agents.turn(COORDINATOR, [done("Green again.")]);
    assert_eq!(crew.say("yes"), State::Idle);
    assert_eq!(crew.answers(), ["Green.", "Fixed.", "Green again."]);
    // Frag ended meanwhile: the next process goes on with it.
    crew.restore();
    crew.agents.turn(COORDINATOR, [done("Still green.")]);
    wait(&mut crew, 24 * 60);
    assert_eq!(crew.answers().len(), 4);
    // It does not run for ever.
    wait(&mut crew, 7 * 24 * 60);
    assert_eq!(crew.answers().len(), 4);
    assert!(view(&crew).timers.is_empty() && crew.texts(Kind::Notice).iter().any(|text| text.contains("loop expired after 7 days")));
}

#[test]
fn what_missed_its_time_is_told_and_not_done() {
    let mut crew = Crew::new();
    crew.agents.world().commands = vec!["other".into()];
    crew.tell(timer(&crew, "publish it", 60, None));
    crew.tell(timer(&crew, "/goal clean up", 90, None));
    crew.tell(timer(&crew, "/nothing", 600, None));
    crew.kill();
    crew.clock.fetch_add(125 * MINUTE, Ordering::Relaxed);
    crew.agents.turn(COORDINATOR, [judge("met"), done("Clean.")]);
    crew.restore();
    assert_eq!(crew.run(), State::Idle);
    assert_eq!(crew.answers(), ["Clean."]);
    let notices = crew.texts(Kind::Notice);
    assert!(notices.iter().any(|text| text.starts_with("Not done, because the crew did not run") && text.ends_with("publish it")), "{notices:?}");
    // One the agent refuses says so.
    wait(&mut crew, 480);
    assert!(crew.texts(Kind::Error).last().unwrap().contains("What was due now was not done: unknown mock command"), "{:?}", crew.texts(Kind::Error));
    assert!(view(&crew).timers.is_empty());
}

#[test]
fn a_timer_is_taken_back_only_if_it_is_still_the_same() {
    let mut crew = Crew::new();
    // Two that say the same, made at the same moment.
    crew.tell(timer(&crew, "one", 60, None));
    crew.tell(timer(&crew, "one", 90, None));
    let timers = view(&crew).timers;
    crew.tell(Command::DropLater { made: timers[0].made });
    assert!(crew.refused(Command::DropLater { made: timers[0].made }).contains("not there any more"));
    assert_eq!(view(&crew).timers, timers[1..]);
    for n in 1..crate::crew::later::MAX_TIMERS { crew.tell(timer(&crew, &n.to_string(), 60, None)); }
    let more = timer(&crew, "more", 60, None);
    assert!(crew.refused(more).contains("at most 10"));
    crew.tell(Command::Pause(true));
    let paused = timer(&crew, "more", 60, None);
    assert!(crew.refused(paused).contains("the crew is paused"));
}

#[test]
fn all_roles_make_room_one_after_another() {
    let mut crew = Crew::new();
    assert!(crew.refused(Command::MakeRoomAll).contains("nobody has worked yet"));
    crew.agents.turn(COORDINATOR, [give("executor", "add the function")]);
    crew.agents.turn("executor", [report("done", "Added."), done("")]);
    crew.agents.turn(COORDINATOR, [done("It is there.")]);
    crew.say("go");
    // The new process of frag has no agent that runs yet.
    crew.restore();
    let room = || Step::Event(DriverEvent::Compacted { before: Some(90_000), after: Some(9_000) });
    crew.agents.turn(COORDINATOR, [room(), done("")]);
    crew.agents.turn("executor", [room(), done("")]);
    assert_eq!(crew.tell(Command::MakeRoomAll), State::Idle);
    let made: Vec<String> = crew.texts(Kind::Notice).into_iter().filter(|text| text.contains("made room")).collect();
    assert_eq!(made, ["Coordinator (Claude) made room in its context · 90k → 9k", "Executor (Codex) made room in its context · 90k → 9k"]);
    assert!(crew.refused(Command::MakeRoom { role: "nobody".into() }).contains("this crew has coordinator, executor, planner"));
}

#[test]
fn a_command_for_every_agent_is_its_own_or_a_message() {
    let mut crew = Crew::new();
    let run = |name: &str| Command::RunCommand { name: name.into(), args: "the parser".into(), typed: Some(format!("/{name} the parser")) };
    crew.agents.world().commands = vec!["code-review".into()];
    crew.agents.turn(COORDINATOR, [done("The plan.")]);
    crew.tell(run("plan"));
    let sent = &crew.agents.sent(COORDINATOR)[0];
    assert!(own_words(sent).contains("/plan the parser") && sent.contains("Change no files"), "{sent}");
    assert_eq!(crew.answers(), ["The plan."]);
    assert_eq!(crew.texts(Kind::User), ["/plan the parser"]);
    // The agent's own stays, also under its other name.
    crew.agents.turn(COORDINATOR, [done("No bugs.")]);
    crew.tell(run("review"));
    assert_eq!(crew.agents.sent(COORDINATOR)[1], "/code-review the parser");
    assert_eq!(crew.texts(Kind::User)[1], "/review the parser");
    assert!(crew.refused(run("other")).contains("unknown mock command"));
}

/// Its commands are known before the first message, and nothing of that start stays behind.
#[test]
fn the_coordinators_agent_starts_without_a_message() {
    let mut crew = Crew::new();
    crew.agents.world().commands = vec!["init".into()];
    let started = |crew: &Crew| crew.agents.world().started.iter().map(|start| start.resume.clone()).collect::<Vec<_>>();
    let known = |crew: &Crew| db::load(&crew.store.conn, &crew.session).unwrap().runtime["coordinator_commands"][0]["name"].clone();
    let native = |crew: &Crew| db::native(&crew.store.conn, &crew.session, COORDINATOR).unwrap();
    assert_eq!(crew.tell(Command::Wake), State::Idle);
    assert_eq!((started(&crew), known(&crew)), (vec![None], json!("init")));
    assert!(crew.agents.sent(COORDINATOR).is_empty() && crew.events(Kind::Turn).is_empty());
    crew.tell(Command::Wake);
    assert_eq!(started(&crew).len(), 1, "it runs");
    assert!(crew.refused(Command::MakeRoom { role: COORDINATOR.into() }).contains("has not worked yet"));
    // Without a message there is no session to go on with.
    crew.runner.as_mut().unwrap().leave().unwrap();
    assert_eq!((native(&crew), known(&crew)), (None, json!(null)));
    crew.restore();
    crew.tell(Command::Wake);
    crew.agents.turn(COORDINATOR, [done("Hello.")]);
    crew.say("hello");
    assert_eq!((started(&crew), crew.answers()), (vec![None, None], vec!["Hello.".to_owned()]));
    assert!(crew.texts(Kind::Notice).is_empty() && crew.texts(Kind::Error).is_empty());
    // One with a message goes on.
    let own = native(&crew);
    crew.restore();
    crew.tell(Command::Wake);
    assert_eq!((started(&crew)[2].clone(), native(&crew)), (own.clone(), own));
    // Another agent starts at once.
    let mut role = crew.runner.as_ref().unwrap().def.roles[COORDINATOR].clone();
    role.agent = AgentKind::Codex;
    crew.agents.world().commands = vec!["review".into()];
    assert_eq!(crew.tell(Command::SetRole { name: COORDINATOR.into(), role: Some(role) }), State::Idle);
    assert_eq!((started(&crew).len(), started(&crew)[3].clone(), known(&crew)), (4, None, json!("review")));
    // A paused crew stays as it is.
    crew.tell(Command::Finish);
    crew.tell(Command::Wake);
    assert_eq!(started(&crew).len(), 5, "an ended crew can go on, so its list is full too");
}
