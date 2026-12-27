use super::*;
use super::tasks::{finished, gate, starts, task, waits_for, with_claude};

const SECOND: i64 = 1_000;

fn limited(resets_at: Option<i64>) -> [Step; 2] { [Step::Event(DriverEvent::RateLimited { resets_at }), done("")] }

fn ends_well(crew: &Crew, role: &str) {
    crew.agents.turn(role, [report("done", "All of it."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Done.")]);
}

/// In seconds, as the agents give it.
fn after(crew: &Crew, ms: i64) -> i64 { (crew.clock.load(Ordering::Relaxed) + ms) / 1000 }

/// A crew whose Executor has no quota left.
fn with_limit(resets_at: impl Fn(&Crew) -> Option<i64>) -> Crew {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "the first part")]);
    crew.agents.turn("executor", limited(resets_at(&crew)));
    crew.say("go");
    crew
}

fn decide(crew: &mut Crew, decision: Decision) -> State {
    let cards = crew.cards();
    let [(request, _, Card::Quota { .. })] = cards[..] else { panic!("{cards:?}") };
    crew.tell(Command::Decide { request, decision, scope: Scope::Once })
}

#[test]
fn quota_precedes_a_report() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "first")]);
    crew.agents.turn("executor", [report("done", "Provisional."), Step::Event(DriverEvent::RateLimited { resets_at: None }), cut("")]);
    crew.say("go");
    assert_eq!(crew.job(1).state, JobState::Waits);
    assert!(crew.events(Kind::Result).is_empty());
    crew.restore();
    ends_well(&crew, "executor");
    assert_eq!(decide(&mut crew, Decision::Allow), State::Idle);
    assert!(crew.agents.sent("executor")[1].contains("Provisional."));
    assert_eq!(crew.job(1).state, JobState::Done);
}

#[test]
fn a_failed_job_ignores_task_waits_and_keeps_quota_hits() {
    let mut crew = with_limit(|_| None);
    let report = Step::Call("crew_report", json!({"status":"done","did":"Started.","waits_for":["b1"]}));
    crew.agents.turn("executor", starts(&crew, "executor", vec![task("b1", "build")]).into_iter()
        .chain([report, Step::Event(DriverEvent::ProtocolError("offline".into())), cut("")]));
    crew.agents.turn(COORDINATOR, [done("Partial.")]);
    decide(&mut crew, Decision::Allow);
    assert_eq!(crew.job(1).state, JobState::Partial);
    assert_eq!(crew.job(1).seen.interrupted, "offline");
    assert!(!crew.runner.as_mut().unwrap().live("executor").hits.is_empty());
}

#[test]
fn a_successful_wait_retires_the_provisional_quota_report() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "build")]);
    crew.agents.turn("executor", [report("done", "Provisional."), Step::Event(DriverEvent::RateLimited { resets_at: None }), cut("")]);
    crew.say("go");
    crew.agents.turn("executor", starts(&crew, "executor", vec![task("b1", "build")]).into_iter()
        .chain([waits_for("b1"), done(""), finished("b1", "build", Some(true), Some(0), "Built")]));
    ends_well(&crew, "executor");
    decide(&mut crew, Decision::Allow);
    let sent = crew.agents.sent("executor");
    assert!(sent[1].contains("Provisional."));
    assert!(sent[2].contains("Built") && !sent[2].contains("Provisional."), "{}", sent[2]);
    assert_eq!(crew.job(1).state, JobState::Done);
}

#[test]
fn giving_up_quota_preserves_partial_work() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "first")]);
    crew.agents.turn("executor", [report("done", "Provisional."), Step::Event(DriverEvent::RateLimited { resets_at: None }), cut("")]);
    crew.say("go");
    crew.agents.turn(COORDINATOR, [done("Stopped.")]);
    decide(&mut crew, Decision::Deny { reason: "stop".into() });
    assert_eq!(crew.job(1).state, JobState::Partial);
    assert_eq!(crew.job(1).report.unwrap().did, "Provisional.");
}

#[test]
fn quota_uses_current_job_description() {
    let mut crew = Crew::new();
    runs_low(&mut crew, AgentKind::Codex, None);
    crew.agents.turn(COORDINATOR, [give("executor", "first")]);
    assert_eq!(crew.say("go"), State::NeedsYou);
    let request = crew.cards()[0].0;
    let mut role = crew.runner.as_ref().unwrap().def.roles["executor"].clone();
    role.job = "Use revised instructions.".into();
    crew.tell(Command::SetRole { name: "executor".into(), role: Some(role) });
    ends_well(&crew, "executor");
    crew.tell(Command::Decide { request, decision: Decision::Allow, scope: Scope::Once });
    assert!(crew.agents.sent("executor")[0].contains("Use revised instructions."));
}

#[test]
fn a_limit_stops_only_its_role_until_the_reset() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "first"), give("planner", "second"), give("executor", "third")]);
    crew.agents.turn("executor", limited(Some(after(&crew, 60 * MINUTE))));
    crew.agents.turn("planner", [report("done", "Planned."), done("")]);
    assert_eq!(crew.say("go"), State::Waits);
    assert_eq!([1, 2, 3].map(|id| crew.job(id).state), [JobState::Waits, JobState::Done, JobState::Waits]);
    assert!(matches!(&crew.cards()[..], [(_, role, Card::Quota { until: Some(_), .. })] if role == "executor"));
    crew.pass(60 * MINUTE);
    assert_eq!(crew.run(), State::Waits, "the agents' clocks differ a little");
    crew.agents.turn("executor", [report("done", "One."), done("")]);
    ends_well(&crew, "executor");
    crew.pass(31 * SECOND);
    assert_eq!(crew.run(), State::Idle);
    let sent = crew.agents.sent("executor");
    assert!(sent[1].contains("first") && sent[2].contains("third"), "{sent:?}");
    assert!(crew.cards().is_empty());
}

#[test]
fn a_limited_coordinator_goes_on_with_the_same_message() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, limited(Some(after(&crew, 60 * MINUTE))));
    assert_eq!(crew.say("how many files?"), State::Waits);
    crew.restore();
    assert_eq!(crew.run(), State::Waits);
    crew.agents.turn(COORDINATOR, [done("Two.")]);
    crew.pass(61 * MINUTE);
    crew.restore();
    assert_eq!(crew.run(), State::Idle);
    assert!(crew.agents.sent(COORDINATOR)[1].contains("how many files?"));
    assert_eq!(crew.answers(), ["Two."]);
}

#[test]
fn an_unknown_reset_waits_for_the_user() {
    let mut crew = with_limit(|_| None);
    crew.pass(6_000 * MINUTE);
    assert_eq!(crew.run(), State::NeedsYou);
    ends_well(&crew, "executor");
    assert_eq!(decide(&mut crew, Decision::Allow), State::Idle);
    assert_eq!(crew.job(1).state, JobState::Done);

    let mut crew = with_limit(|_| None);
    crew.agents.turn(COORDINATOR, [done("Not done.")]);
    assert_eq!(decide(&mut crew, Decision::Deny { reason: String::new() }), State::Idle);
    assert_eq!(crew.job(1).state, JobState::Partial);
    assert!(crew.agents.sent(COORDINATOR)[1].contains("quota"));
}

#[test]
fn a_reset_in_the_past_is_tried_later_and_later() {
    let mut crew = with_limit(|crew| Some(after(crew, -MINUTE)));
    for minutes in [1, 2, 4, 8] {
        crew.pass(minutes * MINUTE - SECOND);
        assert_eq!(crew.run(), State::Waits, "{minutes}");
        crew.agents.turn("executor", limited(Some(after(&crew, -MINUTE))));
        crew.pass(SECOND);
        crew.run();
    }
    assert_eq!(crew.agents.sent("executor").len(), 5);
    assert_eq!(crew.run(), State::NeedsYou);
    // A turn that works starts the count over.
    ends_well(&crew, "executor");
    decide(&mut crew, Decision::Allow);
    crew.agents.turn(COORDINATOR, [give("executor", "more")]);
    crew.agents.turn("executor", limited(Some(after(&crew, -MINUTE))));
    assert_eq!(crew.say("more"), State::Waits);
    assert!(matches!(crew.cards()[..], [(_, _, Card::Quota { hits: 1, .. })]));
}

#[test]
fn stop_ends_the_wait() {
    let mut crew = with_limit(|crew| Some(after(crew, MINUTE)));
    assert_eq!(crew.tell(Command::Stop), State::Idle);
    assert!(crew.cards().is_empty());
    crew.pass(60 * MINUTE);
    assert_eq!(crew.run(), State::Idle);
    assert_eq!(crew.agents.sent("executor").len(), 1);
}

#[test]
fn another_agent_or_model_has_its_own_limit() {
    for change in [|role: &mut RoleDef| role.model = "small".into(), |role: &mut RoleDef| role.agent = AgentKind::Claude] {
        let mut crew = with_limit(|_| None);
        let mut role = crew_without_checks(Mode::Auto).roles.remove("executor").unwrap();
        change(&mut role);
        ends_well(&crew, "executor");
        assert_eq!(crew.tell(Command::SetRole { name: "executor".into(), role: Some(role) }), State::Idle);
        assert!(crew.agents.sent("executor")[1].contains("the first part"));
        assert_eq!(crew.job(1).state, JobState::Done);
    }
}

#[test]
fn quota_denial_survives_before_dispatch() {
    let mut crew = with_limit(|_| None);
    let (request, ..) = crew.cards()[0].clone();
    let decision = Decision::Deny { reason: "move on".into() };
    let id = db::send(&crew.store.conn, &crew.session, &Command::Decide { request, decision, scope: Scope::Once }).unwrap();
    crew.runner.as_mut().unwrap().obey().unwrap();
    assert_eq!(db::fate(&crew.store.conn, id).unwrap(), Fate::Applied);
    crew.agents.turn(COORDINATOR, [done("No quota.")]);
    crew.agents.turn("executor", [report("done", "Reran."), done("")]);
    crew.restore();
    assert_eq!(crew.run(), State::Idle);
    assert_eq!(crew.job(1).state, JobState::Partial);
    assert_eq!(crew.agents.sent("executor").len(), 1);
    assert!(crew.cards().is_empty());
}

/// The error that comes with a used up quota is over when the job goes on.
#[test]
fn review26b_the_error_of_a_quota_does_not_stay_with_the_job() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "the first part")]);
    crew.agents.turn("executor", [Step::Event(DriverEvent::ProtocolError("usage limit reached".into()))].into_iter()
        .chain([Step::Event(DriverEvent::RateLimited { resets_at: None }), cut("")]));
    crew.say("go");
    assert_eq!(crew.job(1).state, JobState::Waits);
    ends_well(&crew, "executor");
    assert_eq!(decide(&mut crew, Decision::Allow), State::Idle);
    assert_eq!(crew.job(1).state, JobState::Done, "{:?}", crew.open_items());
}

#[test]
fn quota_warning_before_a_job() {
    for percent in [Some(0.96), Some(0.94), None] {
        let mut crew = Crew::new();
        let reset = crew.clock.load(Ordering::Relaxed) + MINUTE;
        if let Some(percent) = percent {
            crew.runner.as_mut().unwrap().test_quota.insert(AgentKind::Codex, crate::usage::LiveQuota {
                limits: vec![crate::usage::QuotaWindow { label: "Session".into(), percent, resets_at_ms: Some(reset) }],
                ..Default::default()
            });
        }
        crew.agents.turn(COORDINATOR, [give("executor", "first")]);
        ends_well(&crew, "executor");
        if percent == Some(0.96) {
            assert_eq!(crew.say("go"), State::NeedsYou);
            assert!(crew.agents.sent("executor").is_empty());
            assert_eq!(crew.cards().len(), 1);
            let request = crew.cards()[0].0;
            assert_eq!(crew.tell(Command::Decide { request, decision: Decision::Allow, scope: Scope::Once }), State::Idle);
        } else {
            assert_eq!(crew.say("go"), State::Idle);
        }
        assert_eq!(crew.agents.sent("executor").len(), 1);
    }
}

#[test]
fn quota_alternative_is_for_one_job_and_survives_restore() {
    let mut crew = Crew::new();
    crew.runner.as_mut().unwrap().test_quota.insert(AgentKind::Codex, crate::usage::LiveQuota {
        limits: vec![crate::usage::QuotaWindow { label: "Session".into(), percent: 0.96, resets_at_ms: None }],
        ..Default::default()
    });
    crew.agents.turn(COORDINATOR, [give("executor", "first"), give("executor", "second")]);
    crew.agents.turn("executor", [report("done", "First."), done("")]);
    ends_well(&crew, "executor");
    assert_eq!(crew.say("go"), State::NeedsYou);
    let (request, _, Card::QuotaWarning { alternative: Some(alternative), .. }) = &crew.cards()[0] else { panic!("no quota warning") };
    assert_ne!(*alternative, AgentKind::Codex);
    let wait = crew.refused(Command::Decide { request: *request, decision: Decision::WaitForQuota, scope: Scope::Once });
    assert!(wait.contains("does not know when the quota resets"), "{wait}");
    assert_eq!(crew.run(), State::NeedsYou);
    crew.restore();
    assert_eq!(crew.tell(Command::Decide { request: *request, decision: Decision::UseAlternative, scope: Scope::Once }), State::Idle);
    let world = crew.agents.world();
    let agents: Vec<_> = world.started.iter().filter(|start| start.role == "executor").map(|start| start.def.agent).collect();
    assert_eq!(agents, [*alternative, AgentKind::Codex]);
    assert_eq!(crew.runner.as_ref().unwrap().def.roles["executor"].agent, AgentKind::Codex);
}

/// The user turned the others off, so the card offers none of them.
#[test]
fn a_quota_warning_offers_only_agents_that_are_turned_on() {
    for (agents, other) in [(r#"["codex"]"#, None), (r#"["codex", "claude"]"#, Some(AgentKind::Claude)), (r#"["codex", "agy"]"#, Some(AgentKind::Agy))] {
        let mut crew = Crew::new();
        fs::create_dir_all(&crew.paths.config_dir).unwrap();
        fs::write(crew.paths.config_dir.join("config.toml"), format!("[frag]\nagents = {agents}\n")).unwrap();
        runs_low(&mut crew, AgentKind::Codex, None);
        crew.agents.turn(COORDINATOR, [give("executor", "first")]);
        assert_eq!(crew.say("go"), State::NeedsYou);
        let (request, _, Card::QuotaWarning { alternative, .. }) = crew.cards()[0].clone() else { panic!("no quota warning") };
        assert_eq!(alternative, other, "{agents}");
        let answers = if other.is_some() { "use-alternative|once" } else { "once" };
        assert_eq!(crew.events(Kind::Card)[0].payload["answers"], answers);
        if other.is_some() { continue; }
        let told = crew.refused(Command::Decide { request, decision: Decision::UseAlternative, scope: Scope::Once });
        assert!(told.contains("no other agent is turned on"), "{told}");
        ends_well(&crew, "executor");
        assert_eq!(crew.tell(Command::Decide { request, decision: Decision::Allow, scope: Scope::Once }), State::Idle);
    }
}

#[test]
fn quota_wait_uses_the_advertised_reset() {
    let mut crew = Crew::new();
    let reset = crew.clock.load(Ordering::Relaxed) + MINUTE;
    crew.runner.as_mut().unwrap().test_quota.insert(AgentKind::Codex, crate::usage::LiveQuota {
        limits: vec![crate::usage::QuotaWindow { label: "Weekly".into(), percent: 0.96, resets_at_ms: Some(reset) }],
        ..Default::default()
    });
    crew.agents.turn(COORDINATOR, [give("executor", "first")]);
    ends_well(&crew, "executor");
    assert_eq!(crew.say("go"), State::NeedsYou);
    let (request, _, Card::QuotaWarning { reset: Some(at), .. }) = &crew.cards()[0] else { panic!("no quota warning") };
    assert_eq!(*at, reset);
    assert_eq!(crew.tell(Command::Decide { request: *request, decision: Decision::WaitForQuota, scope: Scope::Once }), State::Waits);
    crew.restore();
    crew.pass(MINUTE - 1);
    assert_eq!(crew.run(), State::Waits);
    assert!(crew.agents.sent("executor").is_empty());
    crew.pass(1);
    assert_eq!(crew.run(), State::Idle);
    assert_eq!(crew.agents.sent("executor").len(), 1);
}

/// Almost nothing is left of an agent's quota.
fn runs_low(crew: &mut Crew, agent: AgentKind, resets_at_ms: Option<i64>) {
    crew.runner.as_mut().unwrap().test_quota.insert(agent, crate::usage::LiveQuota {
        limits: vec![crate::usage::QuotaWindow { label: "Session".into(), percent: 0.96, resets_at_ms }], ..Default::default()
    });
}

fn choose(crew: &mut Crew, decision: Decision) -> State {
    let cards = crew.cards();
    let [(request, _, Card::QuotaWarning { .. })] = cards[..] else { panic!("{cards:?}") };
    crew.tell(Command::Decide { request, decision, scope: Scope::Once })
}

fn agents_of(crew: &Crew, role: &str) -> Vec<AgentKind> {
    crew.agents.world().started.iter().filter(|start| start.role == role).map(|start| start.def.agent).collect()
}

fn executor(agent: AgentKind) -> Command {
    let mut role = crew_without_checks(Mode::Auto).roles.remove("executor").unwrap();
    role.agent = agent;
    Command::SetRole { name: "executor".into(), role: Some(role) }
}

#[test]
fn review_r4_1_a_role_that_is_turned_off_takes_its_question_along() {
    let mut crew = Crew::new();
    runs_low(&mut crew, AgentKind::Codex, None);
    crew.agents.turn(COORDINATOR, [give("executor", "first")]);
    assert_eq!(crew.say("go"), State::NeedsYou);
    assert_eq!(crew.tell(Command::SetRole { name: "executor".into(), role: None }), State::Idle);
    assert!(crew.cards().is_empty(), "{:?}", crew.cards());
    assert_eq!((crew.job(1).state, crew.texts(Kind::Settled)), (JobState::Stopped, vec!["withdrawn".to_owned()]));
}

#[test]
fn review_r4_2_a_changed_role_drops_the_agent_for_one_job() {
    let mut crew = Crew::new();
    runs_low(&mut crew, AgentKind::Codex, None);
    crew.agents.turn(COORDINATOR, [give("executor", "first")]);
    crew.say("go");
    crew.agents.turn("executor", limited(None));
    assert_eq!(choose(&mut crew, Decision::UseAlternative), State::NeedsYou);
    ends_well(&crew, "executor");
    assert_eq!(crew.tell(executor(AgentKind::Agy)), State::Idle);
    assert_eq!(agents_of(&crew, "executor"), [AgentKind::Claude, AgentKind::Agy]);
    assert!(crew.agents.world().started.last().unwrap().resume.is_some(), "the Coordinator's");
    assert!(crew.agents.world().started.iter().filter(|start| start.role == "executor").all(|start| start.resume.is_none()));
    assert_eq!((crew.job(1).state, crew.cards().len()), (JobState::Done, 0));
}

#[test]
fn review_r4_2_a_changed_role_does_not_wait_for_the_old_agent() {
    let mut crew = Crew::new();
    let reset = crew.clock.load(Ordering::Relaxed) + 240 * MINUTE;
    runs_low(&mut crew, AgentKind::Codex, Some(reset));
    crew.agents.turn(COORDINATOR, [give("executor", "first")]);
    crew.say("go");
    assert_eq!(choose(&mut crew, Decision::WaitForQuota), State::Waits);
    crew.agents.turn(COORDINATOR, [done("It waits.")]);
    crew.say("what is it doing?");
    crew.tell(executor(AgentKind::Claude));
    crew.agents.turn(COORDINATOR, [Step::Call("crew_continue", json!({})), done("")]);
    ends_well(&crew, "executor");
    assert_eq!(crew.say("go on"), State::Idle);
    assert_eq!((crew.job(1).state, agents_of(&crew, "executor")), (JobState::Done, vec![AgentKind::Claude]));
}

/// Job 1 goes on with its own agent, whatever process of the role works then.
#[test]
fn review_r4_4_the_agent_for_one_job_takes_no_other_job() {
    let mut crew = Crew::new();
    let (hold, open) = gate();
    crew.agents.turn(COORDINATOR, [give("executor", "first"), give("executor", "second")]);
    crew.agents.turn("executor", starts(&crew, "executor", vec![task("t1", "build")]).into_iter().chain([hold, waits_for("t1"), done("")]));
    assert_eq!(crew.say("go"), State::Works);
    runs_low(&mut crew, AgentKind::Codex, None);
    open();
    assert_eq!(crew.run(), State::NeedsYou);
    choose(&mut crew, Decision::UseAlternative);
    crew.agents.turn("executor", [report("done", "Second."), done(""), Step::Event(DriverEvent::TurnStarted), say("One more thing."), done("")]);
    crew.hears("executor", finished("t1", "build", Some(true), Some(0), ""));
    crew.agents.world().tasks.clear();
    ends_well(&crew, "executor");
    assert_eq!(crew.run(), State::Idle);
    assert_eq!(crew.job(2).state, JobState::Done);
    assert_eq!(agents_of(&crew, "executor"), [AgentKind::Codex, AgentKind::Claude, AgentKind::Codex]);
    assert_eq!(crew.job(1).report.unwrap().did, "All of it.");
}

#[test]
fn review_r4_4_a_woken_agent_starts_no_job_that_waits_for_its_quota() {
    let mut crew = with_claude();
    let (hold, open) = gate();
    crew.agents.turn(COORDINATOR, [give("executor", "first")]);
    crew.agents.turn("executor", starts(&crew, "executor", vec![task("b0", "serve")]).into_iter().chain([report("done", "First."), done(""),
        hold, finished("b0", "serve", None, None, ""), Step::Event(DriverEvent::TurnStarted), say("It has ended."), done("")]));
    crew.agents.turn(COORDINATOR, [done("Done.")]);
    assert_eq!(crew.say("one"), State::Idle);
    let reset = crew.clock.load(Ordering::Relaxed) + 240 * MINUTE;
    runs_low(&mut crew, AgentKind::Claude, Some(reset));
    crew.agents.turn(COORDINATOR, [give("executor", "second")]);
    crew.say("two");
    assert_eq!(choose(&mut crew, Decision::WaitForQuota), State::Waits);
    crew.agents.turn(COORDINATOR, [done("It waits.")]);
    crew.say("what is it doing?");
    // Both in one step: the job may go on, and the Executor wakes.
    crew.agents.turn(COORDINATOR, [Step::Call("crew_continue", json!({})), Step::Do(Box::new(open)), done("")]);
    assert_eq!(crew.say("go on"), State::Waits);
    assert_eq!((crew.job(2).state, crew.agents.sent("executor").len()), (JobState::Waits, 1));
    ends_well(&crew, "executor");
    crew.pass(240 * MINUTE);
    assert_eq!(crew.run(), State::Idle);
    assert_eq!(crew.job(2).state, JobState::Done);
}

#[test]
fn review_r4_5_a_task_in_the_way_of_another_agent_is_named_once() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "first")]);
    crew.agents.turn("executor", starts(&crew, "executor", vec![task("b1", "npm run dev")]).into_iter().chain([report("done", "First."), done("")]));
    crew.agents.turn(COORDINATOR, [done("Done.")]);
    crew.say("one");
    runs_low(&mut crew, AgentKind::Codex, None);
    crew.agents.turn(COORDINATOR, [give("executor", "second")]);
    crew.say("two");
    choose(&mut crew, Decision::UseAlternative);
    let named = |crew: &Crew| crew.texts(Kind::Notice).iter().filter(|text| text.contains("npm run dev") && text.contains("top it or wait")).count();
    assert_eq!(named(&crew), 1, "{:?}", crew.texts(Kind::Notice));
    crew.pass(MINUTE);
    crew.run();
    assert_eq!((named(&crew), agents_of(&crew, "executor").len()), (1, 1));
    ends_well(&crew, "executor");
    assert_eq!(crew.tell(Command::StopTask { role: "executor".into(), task: "b1".into() }), State::Idle);
    assert_eq!(agents_of(&crew, "executor"), [AgentKind::Codex, AgentKind::Claude]);
}

#[test]
fn review_r4_7_a_limit_belongs_to_the_agent_that_hit_it() {
    let mut crew = Crew::new();
    runs_low(&mut crew, AgentKind::Codex, None);
    crew.agents.turn(COORDINATOR, [give("executor", "first"), give("executor", "second")]);
    crew.say("go");
    crew.runner.as_mut().unwrap().test_quota.clear();
    crew.agents.turn("executor", limited(None));
    crew.agents.turn("executor", [report("done", "Second."), done("")]);
    assert_eq!(choose(&mut crew, Decision::UseAlternative), State::NeedsYou);
    assert_eq!([1, 2].map(|id| crew.job(id).state), [JobState::Waits, JobState::Done]);
    let asked = crew.texts(Kind::Card).pop().unwrap();
    assert!(asked.contains("Claude") && !asked.contains("Codex"), "{asked}");
    crew.restore();
    assert_eq!(crew.run(), State::NeedsYou);
    crew.agents.turn(COORDINATOR, [done("One of two.")]);
    assert_eq!(decide(&mut crew, Decision::Deny { reason: String::new() }), State::Idle);
    assert!(crew.job(1).report.unwrap().why.contains("Claude"));
}

#[test]
fn review_r4_1_a_cancelled_job_takes_the_quota_of_its_own_agent_along() {
    for stop in [true, false] {
        let mut crew = Crew::new();
        runs_low(&mut crew, AgentKind::Codex, None);
        crew.agents.turn(COORDINATOR, [give("executor", "first")]);
        crew.say("go");
        crew.agents.turn("executor", limited(None));
        assert_eq!(choose(&mut crew, Decision::UseAlternative), State::NeedsYou);
        let state = if stop {
            crew.tell(Command::Stop)
        } else {
            crew.agents.turn(COORDINATOR, [Step::Call("crew_cancel", json!({"job": 1})), done("Cancelled.")]);
            crew.say("forget it")
        };
        assert_eq!((state, crew.cards().len(), crew.job(1).state), (State::Idle, 0, JobState::Stopped));
        assert_eq!(crew.texts(Kind::Settled).last().unwrap(), "withdrawn");
    }
}
