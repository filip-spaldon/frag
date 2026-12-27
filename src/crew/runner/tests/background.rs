use super::*;

fn task(id: &str, title: &str, running: bool) -> BackgroundTask {
    BackgroundTask { id: id.into(), title: title.into(), running, ok: (!running).then_some(false) }
}

fn tasks(crew: &Crew, role: &'static str, tasks: Vec<BackgroundTask>) -> Step {
    let agents = crew.agents.clone();
    Step::Do(Box::new(move || { agents.world().tasks.insert(role.into(), tasks); }))
}

fn changed_tasks() -> Step { Step::Event(DriverEvent::BackgroundChanged) }

#[test]
fn an_unrelated_wakeup_does_not_finish_a_waiting_job() {
    let mut crew = Crew::new();
    let waits = json!({"status":"partial","did":"Started both.","why":"Build still runs.","waits_for":["required"]});
    crew.agents.turn(COORDINATOR, [give("executor", "build")]);
    crew.agents.turn("executor", [
        tasks(&crew, "executor", vec![task("required", "build", true), task("other", "lint", true)]),
        changed_tasks(), Step::Call("crew_report", waits), done(""),
        tasks(&crew, "executor", vec![task("required", "build", true), task("other", "lint", false)]),
        changed_tasks(), Step::Event(DriverEvent::TurnStarted), done("Lint exited."),
    ]);
    assert_eq!(crew.say("build"), State::Works);
    assert_eq!(crew.job(1).state, JobState::Waits);
    assert_eq!(crew.agents.sent("executor").len(), 1);
}

#[test]
fn a_background_result_updates_its_original_job() {
    let mut crew = Crew::new();
    let line = "cargo test";
    crew.agents.turn(COORDINATOR, [give("executor", "start test"), give("executor", "do other work")]);
    crew.agents.turn("executor", [
        tasks(&crew, "executor", vec![task("same-id", line, true)]),
        changed_tasks(), report("done", "Started test."), done(""),
    ]);
    crew.agents.turn("executor", [
        tasks(&crew, "executor", vec![task("same-id", line, false)]),
        ended(line, 7, "failed"), changed_tasks(),
        report("done", "Other work done."), done(""),
    ]);
    crew.agents.turn(COORDINATOR, [done("Ended.")]);
    crew.say("go");
    assert_eq!(crew.job(1).seen.facts.failed[0].exit, 7);
    assert!(crew.job(2).seen.facts.failed.is_empty());
    assert_eq!(crew.events(Kind::Command).last().unwrap().job, Some(1));
}

#[test]
fn an_idle_roles_background_result_still_updates_its_job() {
    let mut crew = Crew::new();
    let line = "cargo test";
    crew.agents.turn(COORDINATOR, [give("executor", "start test")]);
    crew.agents.turn("executor", [
        tasks(&crew, "executor", vec![task("b1", line, true)]),
        changed_tasks(), report("done", "Started test."), done(""),
        tasks(&crew, "executor", vec![task("b1", line, false)]),
        changed_tasks(), ended(line, 7, "failed"),
    ]);
    crew.agents.turn(COORDINATOR, [done("Ended.")]);
    crew.say("go");
    assert_eq!(crew.job(1).seen.facts.failed[0].exit, 7);
    assert!(crew.job(1).seen.facts.background.is_empty());
}

#[test]
fn stopping_a_task_only_targets_its_own_role() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [
        tasks(&crew, COORDINATOR, vec![task("b1", "coordinator test", true)]),
        changed_tasks(), give("executor", "start a task"), done(""),
    ]);
    crew.agents.turn("executor", [
        tasks(&crew, "executor", vec![task("b1", "executor test", true)]),
        changed_tasks(), report("done", "Started."), done(""),
    ]);
    crew.agents.turn(COORDINATOR, [done("Started both.")]);
    crew.say("go");
    let request = json!({"stop_task":{"role":"executor","task":"b1"}});
    crew.tell(serde_json::from_value(request).unwrap());
    assert!(crew.agents.world().tasks[COORDINATOR][0].running);
    assert!(!crew.agents.world().tasks["executor"][0].running);
}

#[test]
fn unconfirmed_background_cleanup_stays_open() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [tasks(&crew, COORDINATOR, vec![task("b1", "build", true)]), changed_tasks(), done("Started.")]);
    crew.say("go");
    crew.restore();
    assert!(crew.refused(Command::StopTask { role: COORDINATOR.into(), task: "b1".into() }).contains("may still run"));
    assert!(crew.open_items().iter().any(|text| text.contains("may still run")));
}

#[test]
fn a_background_snapshot_survives_turn_end_and_restore() {
    let mut crew = Crew::with(crew_without_checks(Mode::Ask));
    let line = "printf 'late\n' > ./lib.rs";
    let launched = vec![tasks(&crew, "executor", vec![task("b1", line, true)]), changed_tasks()];
    crew.agents.turn(COORDINATOR, [give("executor", "start writing")]);
    crew.agents.turn("executor", [
        Step::Ask(command(line), launched), report("done", "Scheduled the write."), done(""),
    ]);
    crew.agents.turn(COORDINATOR, [done("Scheduled.")]);
    assert_eq!(crew.say("go"), State::NeedsYou);
    assert_eq!(crew.allow(Scope::Once), State::Idle);
    let initial_turn = crew.events(Kind::Turn).iter().find(|event| event.job == Some(1)).unwrap().id;
    assert!(crew.job(1).seen.facts.changed.is_empty());
    assert!(crew.runner.as_ref().unwrap().busy());

    fs::write(crew.project.join("lib.rs"), "late\n").unwrap();
    crew.restore();
    let changes = crew.events(Kind::Changes);
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].parent, Some(initial_turn));
    assert_eq!(changes[0].job, Some(1));
    assert!(crew.job(1).seen.facts.changed.iter().any(|file| file.path == crew.project.join("lib.rs")));
    assert!(!crew.runner.as_ref().unwrap().busy());
    let rows = db::tasks(&crew.store.conn, &crew.session).unwrap();
    assert_eq!((rows[0].job, rows[0].state), (Some(1), db::TaskState::Unknown));
    crew.restore();
    assert_eq!(crew.events(Kind::Changes).len(), 1);
}

#[test]
fn a_file_of_a_background_task_is_not_charged_to_the_job_that_runs() {
    let mut crew = Crew::with(crew_without_checks(Mode::Ask));
    let line = "vendor-tool ./made.txt";
    crew.agents.turn(COORDINATOR, [give("executor", "start the tool"), give("planner", "write the plan")]);
    crew.agents.turn("executor", [
        Step::Ask(command(line), vec![tasks(&crew, "executor", vec![task("b1", line, true)]), changed_tasks()]),
        report("done", "Started."), done(""),
    ]);
    // The tool writes while the other job works.
    crew.agents.turn("planner", [crew.writes("made.txt", "late\n"), crew.writes("lib.rs", "// planned\n"),
        changed(&crew.project.join("lib.rs")), report("done", "Planned."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Both are done.")]);
    assert_eq!(crew.say("go"), State::NeedsYou);
    assert_eq!(crew.allow(Scope::Once), State::Idle);
    crew.tell(Command::StopTask { role: "executor".into(), task: "b1".into() });
    let files = |job| -> Vec<PathBuf> { crew.job(job).seen.facts.changed.iter().map(|file| file.path.clone()).collect() };
    assert_eq!([files(1), files(2)], [[crew.project.join("made.txt")], [crew.project.join("lib.rs")]]);
}

/// Claude goes on by itself when its task has ended. That is the next turn of the job, with its tools.
#[test]
fn an_agent_that_wakes_after_its_task_goes_on_with_the_job() {
    let mut crew = Crew::new();
    let waits = json!({"status":"partial","did":"Started it.","why":"It still runs.","waits_for":["b1"]});
    crew.agents.turn(COORDINATOR, [give("executor", "build")]);
    crew.agents.turn("executor", [
        tasks(&crew, "executor", vec![task("b1", "build", true)]), changed_tasks(), Step::Call("crew_report", waits), done(""),
        tasks(&crew, "executor", vec![BackgroundTask { ok: Some(true), ..task("b1", "build", false) }]), changed_tasks(),
        Step::Event(DriverEvent::TurnStarted), Step::Ask(OwnedKind::Tool { server: "frag-crew".into(), name: "crew_diff".into() }, vec![report("done", "Built."), done("")]),
    ]);
    crew.agents.turn(COORDINATOR, [done("Built.")]);
    assert_eq!(crew.say("build"), State::Idle);
    assert_eq!((crew.job(1).state, crew.job(1).report.unwrap().did.as_str()), (JobState::Done, "Built."));
    assert_eq!(crew.agents.sent("executor").len(), 1, "it is not told a second time");
    assert_eq!(crew.jobs(), 1);
}

#[test]
fn stop_leaves_the_process_and_its_background_tasks() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [tasks(&crew, COORDINATOR, vec![task("b1", "npm run dev", true)]), changed_tasks(), Step::Wait]);
    crew.agents.turn(COORDINATOR, [done("Yes.")]);
    crew.say("start it");
    assert_eq!(crew.tell(Command::Stop), State::Idle);
    assert!(crew.runner.as_ref().unwrap().busy());
    assert_eq!(crew.agents.world().alive, [COORDINATOR]);
    assert!(crew.open_items().is_empty(), "the user knows what he stopped: {:?}", crew.open_items());
    crew.say("are you ready?");
    assert!(crew.answers().is_empty(), "a cut turn waits for its task before restarting its driver");
    crew.tell(Command::StopTask { role: COORDINATOR.into(), task: "b1".into() });
    assert_eq!(crew.answers(), ["Yes."]);
}

#[test]
fn awaited_task_resumes_its_role() {
    let mut crew = Crew::new();
    let line = "cargo test";
    let tail = format!("{}END", "x".repeat(20_000));
    let waits = json!({"status":"partial","did":"Started tests.","why":"Still testing.","waits_for":["test"]});
    crew.agents.turn(COORDINATOR, [give("executor", "test")]);
    crew.agents.turn("executor", [
        tasks(&crew, "executor", vec![task("test", line, true)]), changed_tasks(),
        Step::Call("crew_report", waits), done(""),
        ended(line, 0, &tail),
        tasks(&crew, "executor", vec![BackgroundTask { ok: Some(true), ..task("test", line, false) }]),
        changed_tasks(),
    ]);
    crew.agents.turn("executor", [report("done", "Tested."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Tested.")]);
    crew.say("test");
    let sent = crew.agents.sent("executor");
    assert_eq!(sent.len(), 2);
    assert!(sent[1].contains(&tail[tail.len() - 16 * 1024..]));
    assert!(!sent[1].contains(&tail[tail.len() - 16 * 1024 - 1..]));
}

#[test]
fn vanished_task_is_unknown_not_failed() {
    let mut crew = Crew::new();
    let waits = json!({"status":"partial","did":"Started tests.","why":"Still testing.","waits_for":["test"]});
    crew.agents.turn(COORDINATOR, [give("executor", "test")]);
    crew.agents.turn("executor", [
        tasks(&crew, "executor", vec![task("test", "cargo test", true)]), changed_tasks(),
        Step::Call("crew_report", waits), done(""),
        tasks(&crew, "executor", vec![]), changed_tasks(),
    ]);
    crew.agents.turn("executor", [report("partial", "Result lost."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Result lost.")]);
    crew.say("test");
    assert!(crew.agents.sent("executor")[1].contains("unknown"));
    assert!(crew.job(1).seen.background_failures.is_empty());
}

#[test]
fn driver_stays_open_while_its_task_runs() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [
        tasks(&crew, COORDINATOR, vec![task("first", "first check", true), task("second", "second check", true)]),
        changed_tasks(), done("Started both."),
    ]);
    assert_eq!(crew.say("start both"), State::Idle);
    let list = || db::tasks(&crew.store.conn, &crew.session).unwrap();
    assert_eq!(list().iter().map(|task| task.state).collect::<Vec<_>>(), [db::TaskState::Works; 2]);
    assert!(crew.runner.as_ref().unwrap().busy());
    let refused = crew.refused(Command::StopWithTasks { stop_tasks: None });
    assert!(refused.contains("first check") && refused.contains("second check"));
    crew.tell(Command::StopWithTasks { stop_tasks: Some(false) });
    assert_eq!(crew.agents.world().alive, [COORDINATOR]);

    crew.tell(Command::StopTask { role: COORDINATOR.into(), task: "first".into() });
    let rows = db::tasks(&crew.store.conn, &crew.session).unwrap();
    assert_eq!((rows[0].state, rows[1].state), (db::TaskState::Unknown, db::TaskState::Works));
    assert!(rows[0].ended.unwrap() >= rows[0].started);
    assert_eq!(rows[1].line, "second check");
    assert!(crew.runner.as_ref().unwrap().busy());
    crew.tell(Command::StopWithTasks { stop_tasks: Some(true) });
    assert!(!crew.runner.as_ref().unwrap().busy());
}

#[test]
fn other_task_only_shows_a_notice() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [
        tasks(&crew, COORDINATOR, vec![task("check", "cargo check", true)]), changed_tasks(), done("Started."),
        Step::Event(DriverEvent::TaskFinished { id: "check".into(), line: "cargo check".into(),
            ok: Some(true), exit: Some(0), tail: "Finished".into() }),
        Step::Event(DriverEvent::TurnStarted), done("The check passed."),
    ]);
    crew.say("check it");
    assert!(crew.texts(Kind::Notice).iter().any(|text| text.contains("cargo check") && text.contains("succeeded")));
    assert_eq!(crew.agents.sent(COORDINATOR).len(), 1);
    assert_eq!(crew.answers(), ["Started."]);
    let rows = db::tasks(&crew.store.conn, &crew.session).unwrap();
    assert_eq!(rows[0].state, db::TaskState::Done);
    assert_eq!(rows[0].tail, "Finished");
}

#[test]
fn review26b_an_ambiguous_command_failure_is_open_on_both_jobs() {
    let mut crew = Crew::with(crew_without_checks(Mode::Ask));
    let line = "cargo test";
    crew.agents.turn(COORDINATOR, [give("executor", "start tests"), give("executor", "run tests again")]);
    crew.agents.turn("executor", [
        Step::Ask(command(line), vec![tasks(&crew, "executor", vec![task("b1", line, true)]), changed_tasks()]),
        report("done", "Started tests."), done(""),
    ]);
    crew.agents.turn("executor", [
        Step::Ask(command(line), vec![ended(line, 101, "failed")]),
        report("done", "Ran tests."), done(""),
    ]);
    crew.agents.turn(COORDINATOR, [done("")]);

    assert_eq!(crew.say("go"), State::NeedsYou);
    assert_eq!(crew.allow(Scope::Once), State::NeedsYou);
    crew.allow(Scope::Once);
    let items = db::open_items(&crew.store.conn, &crew.session).unwrap();
    for job in [1, 2] {
        assert_eq!(crew.job(job).state, JobState::Partial, "job {job}");
        assert!(items.iter().any(|(id, items)| *id == job && items.iter().any(|item|
            item.contains(line) && item.contains("101") && item.contains("unclear"))), "{items:?}");
    }
    assert_eq!(crew.events(Kind::Command).last().unwrap().job, None);
}

/// When the background task then says that it succeeded, only the other job can have failed.
#[test]
fn review26b_a_clear_success_settles_an_unclear_failure() {
    let mut crew = Crew::with(crew_without_checks(Mode::Bypass));
    let line = "cargo test";
    crew.agents.turn(COORDINATOR, [give("executor", "start tests"), give("executor", "run tests again")]);
    crew.agents.turn("executor", [
        Step::Ask(command(line), vec![tasks(&crew, "executor", vec![task("b1", line, true)]), changed_tasks()]),
        report("done", "Started tests."), done(""),
    ]);
    crew.agents.turn("executor", [
        Step::Ask(command(line), vec![ended(line, 101, "failed"), Step::Event(DriverEvent::TaskFinished {
            id: "b1".into(), line: line.into(), ok: Some(true), exit: Some(0), tail: String::new() })]),
        report("done", "Ran tests."), done(""),
    ]);
    crew.agents.turn(COORDINATOR, [done("")]);
    crew.say("go");
    assert_eq!([crew.job(1).state, crew.job(2).state], [JobState::Done, JobState::Partial]);
    assert!(crew.job(1).seen.background_failures.is_empty());
}

/// A search that finds nothing is no failure.
#[test]
fn review26b_an_unclear_end_of_a_reading_command_is_not_open() {
    let mut crew = Crew::with(crew_without_checks(Mode::Bypass));
    let line = "grep -r nothing .";
    crew.agents.turn(COORDINATOR, [give("executor", "search"), give("executor", "search again")]);
    crew.agents.turn("executor", [
        Step::Ask(command(line), vec![tasks(&crew, "executor", vec![task("b1", line, true)]), changed_tasks()]),
        report("done", "Started."), done(""),
    ]);
    crew.agents.turn("executor", [Step::Ask(command(line), vec![ended(line, 1, "")]), report("done", "Nothing."), done("")]);
    crew.agents.turn(COORDINATOR, [done("")]);
    crew.say("go");
    assert_eq!(crew.job(2).state, JobState::Done);
    assert!(crew.job(1).seen.background_failures.is_empty());
}
