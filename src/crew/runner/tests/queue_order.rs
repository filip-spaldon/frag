//! What a review of the queue found: messages that were lost, went to the wrong work or began too early.

use super::*;

fn pending(crew: &mut Crew, verdict: &'static str) -> impl FnOnce() + use<> {
    use crate::crew::queue::{Work, judge};
    model(crew, verdict);
    db::send(&crew.store.conn, &crew.session, &Command::Message("unrelated".into())).unwrap();
    let r = crew.runner.as_mut().unwrap();
    r.obey().unwrap();
    // In tests aside() runs synchronously. Hold the same verdict until the chosen step.
    let id = r.runtime.queue.arrived.back().unwrap().task.id;
    let (asked, think) = judge(&r.explain, id, &Work { task: "first".into(), now: "".into(), waiting: vec![] }, "unrelated");
    r.judging = vec![asked];
    think
}

#[test]
fn a_late_word_of_the_model_answers_no_question() {
    let (mut c, gate) = busy(Step::Call("crew_ask", json!({"question":"Which file?"})));
    let answer = pending(&mut c, "NEXT");
    c.agents.turn(COORDINATOR, [done("oops")]);
    gate.open();
    c.run();
    answer();
    assert_eq!(c.run(), State::NeedsYou);
    assert_eq!(waiting(&c), ["unrelated"]);
}

#[test]
fn tasks_keep_the_order_they_were_written_in() {
    let (mut c, _gate) = busy(done("one"));
    let answer = pending(&mut c, "NEXT");
    c.tell(next("third"));
    answer();
    c.run();
    assert_eq!(waiting(&c), ["unrelated", "third"]);
}

#[test]
fn stop_drops_the_question_that_held_the_queue() {
    let (mut c, gate) = busy(Step::Call("crew_ask", json!({"question":"Which file?"})));
    c.tell(next("second"));
    gate.open();
    assert_eq!(c.run(), State::NeedsYou);
    c.tell(Command::Stop);
    c.agents.turn(COORDINATOR, [done("two")]);
    c.tell(Command::Queue(Queued::Go));
    assert_eq!(c.answers(), ["two"]);
}

#[test]
fn an_image_that_was_added_goes_along_after_a_restart() {
    let (mut c, _gate) = busy(done("one"));
    model(&mut c, "WORK");
    c.agents.world().adds = Some(true);
    let shot = c.project.join("shot.gif");
    fs::write(&shot, b"GIF89a\x01\0\x01\0").unwrap();
    c.tell(Command::Images { text:"this one".into(), images: vec![shot], numbers: vec![3] });
    assert_eq!(c.agents.world().added[0].1.images.len(), 1);
    c.restore();
    c.agents.turn(COORDINATOR, [done("ok")]);
    c.run();
    let w = c.agents.world();
    assert!(w.sent[1].1.text.contains("this one"));
    assert_eq!(w.sent[1].1.images.len(), 1);
}

#[test]
fn stop_does_not_queue_what_an_agent_has_read() {
    let (mut c, _gate) = busy(done("one"));
    model(&mut c, "WORK");
    c.agents.world().adds = Some(true);
    db::send(&c.store.conn, &c.session, &Command::Message("already read".into())).unwrap();
    let r = c.runner.as_mut().unwrap();
    r.obey().unwrap();
    while r.atomic(Runner::sort_arrived).unwrap() {}
    r.live(COORDINATOR).read_ahead();
    assert!(matches!(r.live(COORDINATOR).events.front(), Some(DriverEvent::Added(true))));
    c.tell(Command::Stop);
    assert!(waiting(&c).is_empty(), "{:?}", waiting(&c));
}

#[test]
fn a_failure_does_not_end_what_stop_holds() {
    let (mut c, _gate) = busy(done("one"));
    c.tell(next("second"));
    c.tell(Command::Stop);
    c.agents.turn(COORDINATOR, [cut("")]);
    c.say("between");
    c.agents.turn(COORDINATOR, [done("recovered")]);
    c.agents.turn(COORDINATOR, [done("two")]);
    c.say("retry");
    assert_eq!(waiting(&c), ["second"]);
}

#[test]
fn work_given_up_for_its_quota_holds_the_queue() {
    let mut c = Crew::new();
    c.agents.turn(COORDINATOR, [Step::Event(DriverEvent::RateLimited { resets_at: None }), done("")]);
    c.say("first");
    c.tell(next("second"));
    let request = c.cards()[0].0;
    c.agents.turn(COORDINATOR, [done("two")]);
    c.tell(Command::Decide { request, decision: Decision::Deny { reason: String::new() }, scope: Scope::Once });
    assert_eq!(waiting(&c), ["second"]);
}

#[test]
fn checks_that_a_message_held_run_before_the_next_task() {
    let mut c = Crew::with(CrewDef { mode: Mode::Auto, ..CrewDef::built_in() });
    let gate = Gate::default();
    c.agents.turn(COORDINATOR, [give("executor", "change code")]);
    c.agents.turn("executor", [gate.step(), c.writes("lib.rs", "fn two() {}\n"), report("done", "edited"), done("")]);
    for name in ["reviewer", "tester"] { c.agents.turn(name, [report("done", "fine"), done("")]); }
    c.say("first");
    c.tell(next("second"));
    c.say("status?");
    c.agents.turn(COORDINATOR, [done("running")]);
    c.agents.turn(COORDINATOR, [done("checked")]);
    c.agents.turn(COORDINATOR, [done("two")]);
    gate.open();
    c.run();
    assert_eq!(c.answers(), ["running", "checked", "two"]);
    assert!(waiting(&c).is_empty());
}

#[test]
fn a_part_that_failed_stays_a_part() {
    let mut c = Crew::new();
    let later = || Step::Call("crew_later", json!({"task":"docs"}));
    c.agents.turn(COORDINATOR, [later(), done("one")]);
    c.agents.turn(COORDINATOR, [Step::Event(DriverEvent::Exited { code: Some(1), error: None })]);
    c.say("first and docs");
    c.agents.turn(COORDINATOR, [later(), done("ok")]);
    c.agents.turn(COORDINATOR, [done("docs")]);
    c.say("retry");
    assert!(c.agents.sent(COORDINATOR)[2].contains("docs"));
    assert!(c.agents.world().replies[1].is_err());
}

#[test]
fn a_part_outlives_the_quota_and_comes_once() {
    let mut c = Crew::new();
    let soon = (c.clock.load(Ordering::Relaxed) + MINUTE) / 1000;
    c.agents.turn(COORDINATOR, [Step::Call("crew_later", json!({"task":"docs"})), Step::Event(DriverEvent::RateLimited { resets_at: Some(soon) }), done("")]);
    assert_eq!(c.say("first and docs"), State::Waits);
    assert!(c.agents.world().replies[0].is_ok());
    c.agents.turn(COORDINATOR, [done("one")]);
    c.agents.turn(COORDINATOR, [done("docs")]);
    c.pass(5 * MINUTE);
    c.run();
    assert_eq!(c.answers(), ["one", "docs"]);
}

#[test]
fn no_number_is_given_twice() {
    let (mut c, _gate) = busy(done("one"));
    c.tell(next("old"));
    let old = queue(&c).tasks[0].id;
    c.tell(Command::Queue(Queued::Drop(old)));
    c.restore();
    c.agents.turn(COORDINATOR, [Step::Wait]);
    c.run();
    c.tell(next("new"));
    assert_ne!(queue(&c).tasks[0].id, old);
}

#[test]
fn what_was_not_heard_gets_a_turn_of_its_own() {
    let (mut c, gate) = busy(Step::Event(DriverEvent::Exited { code: Some(1), error: None }));
    c.tell(next("second"));
    gate.open();
    c.run();
    c.agents.turn(COORDINATOR, [done("ok")]);
    c.agents.turn(COORDINATOR, [done("ok")]);
    c.tell(Command::Queue(Queued::Go));
    assert!(!c.agents.sent(COORDINATOR).iter().any(|text| text.contains("first") && text.contains("second")));
}

#[test]
fn a_message_does_not_go_to_other_work() {
    let (mut c, gate) = busy(done("one"));
    c.tell(next("third"));
    let answer = pending(&mut c, "WORK");
    gate.open();
    c.run();
    c.agents.turn(COORDINATOR, [Step::Wait]);
    c.agents.world().adds = Some(true);
    c.say("other work");
    answer();
    c.run();
    assert!(c.agents.world().added.is_empty());
}

#[test]
fn a_task_leaves_the_queue_only_with_its_turn() {
    let (mut c, gate) = busy(done("one"));
    c.tell(next("second"));
    c.agents.turn(COORDINATOR, [Step::Wait]);
    gate.open();
    while !waiting(&c).is_empty() { c.runner.as_mut().unwrap().step().unwrap(); }
    assert_eq!(c.agents.sent(COORDINATOR).len(), 2);
}

#[test]
fn an_added_message_stands_with_the_job_that_got_it() {
    let (mut c, gate) = (Crew::new(), Gate::default());
    c.agents.turn(COORDINATOR, [give("executor", "build"), done(""), gate.step(), Step::Event(DriverEvent::TurnStarted),
        Step::Event(DriverEvent::WokenByTask), done("task status")]);
    c.agents.turn("executor", [Step::Wait]);
    c.say("first");
    gate.open();
    c.run();
    model(&mut c, "WORK");
    c.agents.world().adds = Some(true);
    c.say("more");
    assert_eq!(c.agents.world().added[0].0, "executor");
    let v = crate::crew::view::View::open(&c.store, &c.session).unwrap();
    let turn = v.turns.iter().find(|t| t.jobs.contains(&1)).unwrap();
    assert!(turn.messages.iter().any(|m| m.text == "more"));
}

#[test]
fn another_task_does_not_renew_the_goal() {
    let (mut c, gate) = (Crew::new(), Gate::default());
    c.agents.turn(COORDINATOR, [gate.step(), Step::Call("crew_goal", json!({"status":"blocked","why":"needs sign in"})), done("sign in")]);
    c.tell(Command::Goal(Some("publish".into())));
    model(&mut c, "NEXT");
    c.say("other");
    assert_eq!(waiting(&c), ["other"]);
    gate.open();
    c.agents.turn(COORDINATOR, [Step::Wait]);
    assert_eq!(c.run(), State::NeedsYou);
}

#[test]
fn a_crew_without_a_queue_gets_one() {
    let mut c = Crew::new();
    c.agents.turn(COORDINATOR, [done("ok")]);
    c.say("earlier");
    c.kill();
    c.store.conn.execute("UPDATE crews SET runtime_json=json_remove(runtime_json,'$.queue')", []).unwrap();
    c.store.conn.execute("UPDATE crew_events SET payload_json=json_remove(payload_json,'$.added','$.split','$.written')", []).unwrap();
    c.restore();
    assert!(queue(&c).is_empty());
    let v = crate::crew::view::View::open(&c.store, &c.session).unwrap();
    assert!(v.queue.is_empty() && !v.turns[0].messages[0].split);
    c.agents.turn(COORDINATOR, [done("new")]);
    c.tell(next("next message"));
    assert_eq!(c.answers(), ["ok", "new"]);
}

#[test]
fn images_of_waiting_tasks_stay() {
    let (mut c, gate) = busy(done("one"));
    let image = crate::crew::images::put(&c.paths, &c.session, b"GIF89a\x01\0\x01\0").unwrap();
    c.tell(Command::Next { text: "pixel".into(), images: vec![image.clone()], numbers: vec![1] });
    crate::crew::images::drop_unused(&c.store.conn, &c.session, [image.clone()]);
    assert!(image.exists());
    c.agents.turn(COORDINATOR, [done("two")]);
    gate.open();
    c.run();
    assert_eq!(c.agents.world().sent[1].1.images, [image]);
}

fn wire_driver(c: &Crew, agent: AgentKind, script: &str) -> Box<dyn agents::Driver> {
    let mut def = crew_without_checks(Mode::Ask).roles.remove(COORDINATOR).unwrap();
    def.agent = agent;
    def.subagents = true;
    def.model.clear();
    def.effort.clear();
    let role = agents::RoleStart { solo: false, role: COORDINATOR, def: &def, mode: Mode::Ask, cwd: &c.project, resume: None,
        prompt: "", driver_id: "driver", session: &c.session };
    let mut cmd = Program::new("python3");
    cmd.current_dir(&c.project).env("HOME", c.project.parent().unwrap()).args(["-u", "-c", script]);
    agents::start_with(cmd, &role, &c.paths).unwrap()
}

fn wire_event(driver: &mut dyn agents::Driver) -> DriverEvent {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(14);
    while std::time::Instant::now() < end {
        if let Some(event) = driver.poll().unwrap()
            && !matches!(event, DriverEvent::Ready { .. } | DriverEvent::TurnStarted) { return event; }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("no event");
}

#[test]
fn an_error_of_agy_does_not_take_the_second_prompt() {
    let c = Crew::new();
    let mut driver = wire_driver(&c, AgentKind::Agy, r#"
import json,sys
def read(): return json.loads(input())["id"]
def send(i, **body): print(json.dumps(dict(jsonrpc="2.0",id=i,**body)))
send(read(),result=dict(protocolVersion=1))
send(read(),result=dict(sessionId="11111111-1111-4111-8111-111111111111",configOptions=[dict(id="mode",currentValue="default")]))
first,second = read(),read()
send(first,error=dict(code=-32603,message="API error"))
send(second,error=dict(code=-32603,message="not accepted"))
sys.stdin.read()
"#);
    driver.send("first".into()).unwrap();
    assert!(driver.add(&"second".into()).unwrap());
    let event = wire_event(driver.as_mut());
    assert!(!matches!(event, DriverEvent::Added(true)), "an error acknowledged a different prompt");
}

#[test]
fn claude_may_think_long_about_what_came_late() {
    let c = Crew::new();
    let mut driver = wire_driver(&c, AgentKind::Claude, r#"
import json,time,sys
def send(**body): print(json.dumps(body))
send(type="control_response",response=dict(request_id=json.loads(input())["request_id"],subtype="success",response={}))
input()
more = json.loads(input())
send(type="result",subtype="success",result="first")
send(**more,isReplay=True)
time.sleep(11)
send(type="result",subtype="success",result="second")
sys.stdin.read()
"#);
    driver.send("first".into()).unwrap();
    assert!(driver.add(&"second".into()).unwrap());
    assert!(matches!(wire_event(driver.as_mut()), DriverEvent::Added(true)));
    let last = wire_event(driver.as_mut());
    assert!(matches!(last, DriverEvent::TurnDone { cut: false, .. }), "{last:?}");
}

#[test]
fn codex_takes_one_more_at_a_time() {
    let c = Crew::new();
    let mut driver = wire_driver(&c, AgentKind::Codex, r#"
import json,sys
pending = None
for line in sys.stdin:
    f = json.loads(line)
    if "id" not in f: continue
    i,m = f["id"],f["method"]
    if m == "turn/steer":
        if pending is None:
            pending = i
            continue
        print(json.dumps(dict(id=i,error=dict(code=-32600,message="no active turn"))))
        print(json.dumps(dict(id=pending,result=dict(turnId="t"))))
    else:
        body = {"config/read":{"config":{}},"thread/start":{"thread":{"id":"a"}},"turn/start":{"turn":{"id":"t"}}}
        print(json.dumps(dict(id=i,result=body.get(m,{}))))
"#);
    driver.send("go".into()).unwrap();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !driver.add(&"first".into()).unwrap() {
        assert!(std::time::Instant::now() < until);
        driver.poll().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    if !driver.add(&"second".into()).unwrap() { return; }
    // Added has no id, so the first response has to describe "first".
    let first = wire_event(driver.as_mut());
    let second = wire_event(driver.as_mut());
    assert!(matches!(first, DriverEvent::Added(true)) && matches!(second, DriverEvent::Added(false)), "{first:?} {second:?}");
}

#[test]
fn a_part_that_was_split_off_does_not_open_an_ended_crew() {
    let mut c = Crew::new();
    c.agents.turn(COORDINATOR, [Step::Call("crew_later", json!({"task":"docs"})), Step::Wait]);
    c.say("work and docs");
    assert_eq!(c.tell(Command::Finish), State::Done);
    assert_eq!(waiting(&c), ["docs"]);
}

#[test]
fn a_part_that_is_split_off_twice_waits_once() {
    let mut c = Crew::new();
    let later = || Step::Call("crew_later", json!({"task":"docs"}));
    c.agents.turn(COORDINATOR, [later(), later(), Step::Event(DriverEvent::RateLimited { resets_at: None }), done("")]);
    c.say("work and docs");
    let request = c.cards()[0].0;
    c.agents.turn(COORDINATOR, [later(), done("one")]);
    c.agents.turn(COORDINATOR, [done("docs")]);
    c.tell(Command::Decide { request, decision: Decision::Allow, scope: Scope::Once });
    assert_eq!(c.texts(Kind::User), ["work and docs", "docs"]);
    assert_eq!(c.answers(), ["one", "docs"]);
}

#[test]
fn stop_hears_also_after_much_talk_that_a_message_was_read() {
    let (mut c, gate) = (Crew::new(), Gate::default());
    c.agents.turn(COORDINATOR, [gate.step()].into_iter()
        .chain((0..201).map(|_| Step::Event(DriverEvent::Thinking("x".into()))))
        .chain([Step::Event(DriverEvent::Added(true)), Step::Wait]));
    c.say("first");
    model(&mut c, "WORK");
    c.agents.world().adds = Some(true);
    c.agents.world().adds_silently = true;
    c.say("already read");
    gate.open();
    c.tell(Command::StopWithTasks { stop_tasks: Some(true) });
    assert!(waiting(&c).is_empty());
}

#[test]
fn a_late_correction_and_new_work_are_two_works() {
    let (mut c, gate) = busy(done("one"));
    c.tell(next("third"));
    let answer = pending(&mut c, "WORK");
    gate.open();
    c.run();
    c.agents.turn(COORDINATOR, [Step::Wait]);
    model(&mut c, "NEXT");
    c.say("other work");
    answer();
    c.run();
    let sent = c.agents.sent(COORDINATOR);
    assert!(sent[1].contains("unrelated") && !sent[1].contains("other work"), "{}", sent[1]);
    assert_eq!(waiting(&c), ["third", "other work"]);
}

#[test]
fn what_was_added_to_a_second_try_is_in_the_third_too() {
    let fail = || Step::Event(DriverEvent::Exited { code: Some(1), error: None });
    let (mut c, gate) = (Crew::new(), Gate::default());
    c.agents.turn(COORDINATOR, [fail()]);
    c.say("first task");
    c.agents.turn(COORDINATOR, [gate.step(), fail()]);
    c.say("continue");
    model(&mut c, "WORK");
    c.agents.world().adds = Some(true);
    c.say("new detail");
    c.tell(next("third"));
    gate.open();
    c.run();
    c.agents.turn(COORDINATOR, [Step::Wait]);
    c.tell(Command::Queue(Queued::Go));
    let sent = c.agents.sent(COORDINATOR);
    assert_eq!((sent[2].matches("new detail").count(), sent[2].matches("Your own open items").count()), (1, sent[1].matches("Your own open items").count()), "{}", sent[2]);
}

#[test]
fn stop_puts_a_task_back_that_no_agent_has_got() {
    let (mut c, gate) = busy(cut(""));
    for text in ["second", "third"] { c.tell(next(text)); }
    gate.open();
    c.run();
    assert_eq!(queue(&c).held, Some(Held::Failed));
    db::send(&c.store.conn, &c.session, &Command::Queue(Queued::Go)).unwrap();
    c.runner.as_mut().unwrap().step().unwrap();
    assert_eq!(c.agents.sent(COORDINATOR).len(), 1);
    c.tell(Command::Stop);
    assert_eq!((waiting(&c), queue(&c).held), (vec!["second".into(), "third".into()], Some(Held::Stopped)));
}

#[test]
fn a_correction_does_not_overtake_the_one_before() {
    let (mut c, gate) = (Crew::new(), Gate::default());
    c.agents.turn(COORDINATOR, [gate.step(), Step::Event(DriverEvent::Added(false)), done("done")]);
    c.say("first");
    model(&mut c, "WORK");
    c.agents.world().adds = Some(true);
    c.agents.world().adds_silently = true;
    c.say("set color red");
    model(&mut c, "invalid");
    c.say("no, green");
    c.agents.turn(COORDINATOR, [Step::Wait]);
    gate.open();
    c.run();
    assert_eq!(c.texts(Kind::User), ["first", "set color red", "no, green"]);
}

#[test]
fn codex_says_what_it_read_before_the_end_of_its_turn() {
    let c = Crew::new();
    let mut driver = wire_driver(&c, AgentKind::Codex, r#"
import json,sys
for line in sys.stdin:
    f = json.loads(line)
    if "id" not in f: continue
    i,m = f["id"],f["method"]
    if m == "turn/steer":
        print(json.dumps(dict(method="turn/completed",params=dict(threadId="a",turn=dict(id="t",status="completed")))))
        print(json.dumps(dict(id=i,result=dict(turnId="t"))))
    else:
        body = {"config/read":{"config":{}},"thread/start":{"thread":{"id":"a"}},"turn/start":{"turn":{"id":"t"}}}
        print(json.dumps(dict(id=i,result=body.get(m,{}))))
"#);
    driver.send("go".into()).unwrap();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !driver.add(&"extra".into()).unwrap() {
        assert!(std::time::Instant::now() < until);
        driver.poll().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let events: Vec<_> = (0..3).map(|_| wire_event(driver.as_mut())).filter(|event| !matches!(event, DriverEvent::BackgroundChanged)).collect();
    assert!(matches!(events[..], [DriverEvent::Added(true), DriverEvent::TurnDone { .. }]), "{events:?}");
}

#[test]
fn agy_has_taken_what_it_ends_early() {
    let c = Crew::new();
    let mut driver = wire_driver(&c, AgentKind::Agy, r#"
import json,sys
def read(): return json.loads(input())["id"]
def send(i, **body): print(json.dumps(dict(jsonrpc="2.0",id=i,**body)))
send(read(),result=dict(protocolVersion=1))
session="11111111-1111-4111-8111-111111111111"
send(read(),result=dict(sessionId=session,configOptions=[dict(id="mode",currentValue="default")]))
first,second = read(),read()
send(first,result=dict(stopReason="cancelled"))
send(second,result=dict(stopReason="max_tokens",usage=dict(inputTokens=100,outputTokens=15)))
sys.stdin.read()
"#);
    driver.send("first".into()).unwrap();
    assert!(driver.add(&"second".into()).unwrap());
    let added = (0..5).find_map(|_| if let DriverEvent::Added(has) = wire_event(driver.as_mut()) { Some(has) } else { None });
    assert_eq!(added, Some(true));
}

#[test]
fn what_was_added_outlives_a_restart_and_another_try() {
    let fail = || Step::Event(DriverEvent::Exited { code: Some(1), error: None });
    let (mut c, gate) = (Crew::new(), Gate::default());
    c.agents.turn(COORDINATOR, [fail()]);
    c.say("first task");
    c.agents.turn(COORDINATOR, [gate.step(), Step::Wait]);
    c.say("continue");
    model(&mut c, "WORK");
    c.agents.world().adds = Some(true);
    c.say("new detail");
    let event = db::open_turns(&c.store.conn, &c.session).unwrap().remove(0);
    let bare = event.payload["bare"].as_u64().unwrap() as usize;
    assert!(event.text[..bare].ends_with("new detail") && event.text[bare..].contains("Your own open items"), "{}", event.text);
}

#[test]
fn a_correction_of_what_the_coordinator_gets_next_goes_there_too() {
    let (mut c, gate) = busy(done("one"));
    model(&mut c, "WORK");
    c.agents.world().adds = Some(false);
    c.say("set color red");
    c.agents.world().adds = Some(true);
    c.say("no, green");
    c.agents.turn(COORDINATOR, [Step::Wait]);
    gate.open();
    c.run();
    assert_eq!(c.agents.world().added.len(), 1, "only the first was tried");
    let sent = c.agents.sent(COORDINATOR);
    assert!(sent[1].find("set color red").unwrap() < sent[1].find("no, green").unwrap());
}

#[test]
fn the_model_knows_the_work_that_is_about_to_begin() {
    let (mut c, gate) = busy(done("one"));
    c.tell(next("third"));
    let answer = pending(&mut c, "NEXT");
    gate.open();
    c.run();
    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = asked.clone();
    c.runner.as_mut().unwrap().explain = Arc::new(move |prompt, _| { seen.lock().unwrap().push(prompt.to_owned()); Ok("WORK".into()) });
    c.agents.turn(COORDINATOR, [Step::Wait]);
    c.agents.world().adds = Some(true);
    c.say("add a search bar");
    c.say("limit search to titles");
    answer();
    c.run();
    let asked = asked.lock().unwrap();
    assert!(asked.last().unwrap().contains(r#""task":"add a search bar""#), "{asked:?}");
    assert_eq!(waiting(&c), ["third", "unrelated"]);
}

#[test]
fn stop_keeps_the_order_of_what_nobody_got() {
    let (mut c, _gate) = busy(done("one"));
    model(&mut c, "invalid");
    c.say("to the coordinator");
    let _answer = pending(&mut c, "WORK");
    c.tell(Command::Stop);
    assert_eq!((waiting(&c), queue(&c).held), (vec!["to the coordinator".into(), "unrelated".into()], Some(Held::Stopped)));
}
