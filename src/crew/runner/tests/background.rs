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
    assert!(crew.runner.as_ref().unwrap().has_background_tasks());

    fs::write(crew.project.join("lib.rs"), "late\n").unwrap();
    crew.restore();
    let changes = crew.events(Kind::Changes);
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].parent, Some(initial_turn));
    assert_eq!(changes[0].job, Some(1));
    assert!(crew.job(1).seen.facts.changed.iter().any(|file| file.path == crew.project.join("lib.rs")));
    assert!(!crew.runner.as_ref().unwrap().has_background_tasks());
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
        tasks(&crew, "executor", vec![]), changed_tasks(),
        Step::Event(DriverEvent::TurnStarted), Step::Ask(command("ls"), vec![report("done", "Built."), done("")]),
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
    assert!(crew.runner.as_ref().unwrap().has_background_tasks());
    assert_eq!(crew.agents.world().alive, [COORDINATOR]);
    assert!(crew.open_items().is_empty(), "the user knows what he stopped: {:?}", crew.open_items());
    crew.say("does it run?");
    assert_eq!(crew.answers(), ["Yes."]);
}
