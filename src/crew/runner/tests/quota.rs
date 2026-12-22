use super::*;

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
    let (request, _, Card::QuotaWarning { alternative, .. }) = &crew.cards()[0] else { panic!("no quota warning") };
    assert_ne!(*alternative, AgentKind::Codex);
    assert_eq!(crew.tell(Command::Decide { request: *request, decision: Decision::WaitForQuota, scope: Scope::Once }), State::NeedsYou);
    crew.restore();
    assert_eq!(crew.tell(Command::Decide { request: *request, decision: Decision::UseAlternative, scope: Scope::Once }), State::Idle);
    let world = crew.agents.world();
    let agents: Vec<_> = world.started.iter().filter(|start| start.role == "executor").map(|start| start.def.agent).collect();
    assert_eq!(agents, [*alternative, AgentKind::Codex]);
    assert_eq!(crew.runner.as_ref().unwrap().def.roles["executor"].agent, AgentKind::Codex);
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
