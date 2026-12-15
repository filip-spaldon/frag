use super::config::{CrewConfig, Memory};
use super::db;
use super::driver::mock::MockDriver;
use super::driver::{Answer, Applied, Driver, DriverEvent, DriverFactory, DriverSource, RequestId, StubFactory, TurnInput, mock::Script};
use super::config::RoleConfig;
use super::engine::{Command, Engine, NewCrew};
use super::model::{Approvals, Changes, Check, ContextUsage, Questions, Role, Routing, TaskStatus};
use super::{prompts, tools, transcript};
use crate::config::{Config, Paths};
use crate::mcp::Server;
use crate::model::AgentKind;
use crate::store::Store;
use anyhow::Result;
use serde_json::{Value, json};
use std::fs;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

struct Fixture {
    _temp: tempfile::TempDir,
    paths: Paths,
    folder: PathBuf,
    script: Script,
}

impl Fixture {
    fn new(script: Script) -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let folder = root.join("work");
        fs::create_dir(&folder)?;
        fs::create_dir(folder.join("tests"))?;
        let paths = Paths::with_home(&root.join("home"));
        paths.ensure()?;
        Ok(Self { _temp: temp, paths, folder, script })
    }

    fn store(&self) -> Result<Store> { Store::open(&self.paths.db) }

    fn create(&self, cfg: CrewConfig) -> Result<Engine> {
        Engine::create(self.store()?, self.paths.clone(), cfg, self.script.clone(), NewCrew {
            title: "Mock fixture", goal: "Update the sample", folder: &self.folder, preset: "default",
            extra: &[], bypass_confirmation: None,
        })
    }

    fn restore(&self, id: &str) -> Result<Engine> {
        Engine::restore(self.store()?, self.paths.clone(), id, self.script.clone())
    }
}

fn call(name: &str, arguments: Value) -> DriverEvent {
    DriverEvent::ToolCall { name: name.into(), arguments }
}

fn message(text: &str) -> DriverEvent {
    DriverEvent::TurnDone { text: text.into(), structured: None }
}

fn write(path: &str, text: &str) -> DriverEvent {
    DriverEvent::MockWrite { path: path.into(), text: text.into() }
}

fn task() -> Value {
    json!({"tasks":[{"title":"Update sample","details_md":"Set the sample value","verify_md":"Inspect the sample"}]})
}

fn assign(role: Role) -> DriverEvent {
    call("crew_run", json!({"role":role,"instruction":"Do the next work"}))
}

fn direct() -> Vec<DriverEvent> {
    vec![call("crew_set_tasks", task()), assign(Role::Executor)]
}

fn done() -> DriverEvent {
    call("crew_done", json!({"summary":"Updated the sample","verification":"Sample checked"}))
}

fn test(result: &str) -> DriverEvent {
    call("crew_test", json!({"result":result,"evidence":"Fixture check","failures":[]}))
}

fn review(verdict: &str) -> DriverEvent {
    call("crew_review", json!({"verdict":verdict,"findings":[]}))
}

fn drive(engine: &mut Engine) -> Result<()> {
    for _ in 0..200 {
        if !engine.step()? {
            return Ok(());
        }
    }
    anyhow::bail!("fixture failed to reach a stable state")
}

fn plan_summary() -> Vec<DriverEvent> {
    vec![message("Plan: update the sample and verify the result. Approve?")]
}

// Reply as soon as the summary finishes, before an idle step shuts down live test drivers.
fn approve_plan(engine: &mut Engine, fixture: &Fixture) -> Result<()> {
    for _ in 0..200 {
        let state = runtime(fixture, engine.id())?;
        if state["plan_pending_approval"] == true && state["active"].is_null()
            && texts(fixture, engine.id(), "message")?.last().is_some_and(|text| text.starts_with("Plan:")) {
            assert!(texts(fixture, engine.id(), "task_dispatched")?.is_empty());
            assert!(rejected(fixture, engine.id())?.is_empty());
            engine.command(Command::Message("Approved".into()))?;
            assert_eq!(runtime(fixture, engine.id())?["plan_pending_approval"], false);
            return Ok(());
        }
        assert!(engine.step()?);
    }
    anyhow::bail!("Coordinator never summarized the plan")
}

fn off() -> CrewConfig {
    CrewConfig { changes: Changes::Off, ..CrewConfig::default() }
}

/// A crew whose work is worth a memory pass: a second task, skipped, beside the one that runs.
fn memory_fixture(final_turn: Vec<DriverEvent>, pass: Vec<DriverEvent>) -> Result<Fixture> {
    let mut first = direct();
    first.splice(1..1, [call("crew_set_tasks", json!({"tasks":[{"title":"Optional","verify_md":"None"}]})),
        call("crew_task", json!({"id":2,"status":"skipped","note":"not needed"}))]);
    Fixture::new(Script([
        (Role::Coordinator, vec![first, final_turn, pass,
            vec![message("Status only")], direct(), vec![message("Second summary")], vec![message("Saved nothing again")]]),
        (Role::Executor, vec![vec![done()], vec![done()]]),
    ].into()))
}

fn memory_passes(fixture: &Fixture, sid: &str) -> Result<usize> {
    Ok(db::events(&fixture.store()?.conn, sid)?.iter().filter(|event| event.kind == "memory_pass").count())
}

#[test]
fn memory_pass_runs_once_per_new_accepted_work() -> Result<()> {
    let fixture = memory_fixture(vec![message("Final summary")], vec![message("Saved nothing")])?;
    let mut engine = fixture.create(off())?;
    drive(&mut engine)?;
    let sid = engine.id().to_owned();
    let store = fixture.store()?;
    assert_eq!(db::crew(&store.conn, &sid)?.status, "done");
    let events = db::events(&store.conn, &sid)?;
    assert!(events.iter().any(|e| e.kind == "message" && e.text == "Saved nothing"));
    assert!(events.iter().any(|e| e.kind == "turn_usage" && e.payload["reason"] == "memory_pass"));
    assert_eq!(memory_passes(&fixture, &sid)?, 1);
    drop(engine);
    let mut engine = fixture.restore(&sid)?;
    assert!(!engine.step()?);
    engine.command(Command::Message("Summarize".into()))?;
    drive(&mut engine)?;
    assert_eq!(memory_passes(&fixture, &sid)?, 1);
    engine.command(Command::Message("Do one more task".into()))?;
    drive(&mut engine)?;
    assert_eq!(memory_passes(&fixture, &sid)?, 2);
    assert_eq!(db::crew(&store.conn, &sid)?.status, "done");
    Ok(())
}

#[test]
fn memory_pass_is_skipped_for_other_exit_paths() -> Result<()> {
    for (final_turn, command, status) in [
        (vec![message("Final summary")], Some(Command::Pause), "paused"),
        (vec![message("Final summary")], Some(Command::Stop), "stopped"),
        (vec![DriverEvent::Exited { code: Some(1), error: None }], None, "paused"),
        (vec![DriverEvent::RateLimited { resets_at: None }], None, "paused"),
    ] {
        let fixture = memory_fixture(final_turn, vec![message("Unexpected pass")])?;
        let mut engine = fixture.create(off())?;
        let store = fixture.store()?;
        while !db::tasks(&store.conn, engine.id())?.iter().any(|task| task.status == TaskStatus::Accepted) {
            assert!(engine.step()?);
        }
        if let Some(command) = command { engine.command(command)?; }
        drive(&mut engine)?;
        assert_eq!(db::crew(&store.conn, engine.id())?.status, status);
        assert_eq!(memory_passes(&fixture, engine.id())?, 0);
    }
    let fixture = memory_fixture(vec![message("Final summary")], vec![message("Unexpected pass")])?;
    let mut engine = fixture.create(CrewConfig { memory: Memory::Off, ..off() })?;
    drive(&mut engine)?;
    assert_eq!(memory_passes(&fixture, engine.id())?, 0);
    let fixture = Fixture::new(Script([(Role::Coordinator, vec![vec![message("Advice only")]])].into()))?;
    let mut engine = fixture.create(off())?;
    drive(&mut engine)?;
    assert_eq!(memory_passes(&fixture, engine.id())?, 0);
    Ok(())
}

#[test]
fn memory_pass_failure_keeps_done_without_retry() -> Result<()> {
    for pass in [
        vec![DriverEvent::RateLimited { resets_at: None }],
        vec![DriverEvent::Exited { code: Some(1), error: None }],
    ] {
        let fixture = memory_fixture(vec![message("Final summary")], pass)?;
        let mut engine = fixture.create(off())?;
        let sid = engine.id().to_owned();
        drive(&mut engine)?;
        assert!(!engine.step()?);
        assert_eq!(memory_passes(&fixture, &sid)?, 1);
        let store = fixture.store()?;
        assert_eq!(db::crew(&store.conn, &sid)?.status, "done");
        let events = db::events(&store.conn, &sid)?;
        assert_eq!(events.iter().filter(|e| e.kind == "memory_error").count(), 1);
        assert!(events.iter().any(|e| e.kind == "turn_usage" && e.payload["reason"] == "memory_pass"));
    }
    Ok(())
}

#[test]
fn legacy_accepted_work_does_not_trigger_a_status_only_memory_pass() -> Result<()> {
    let fixture = memory_fixture(vec![message("Final summary")], vec![message("Status only")])?;
    let mut engine = fixture.create(CrewConfig { memory: Memory::Off, ..off() })?;
    drive(&mut engine)?;
    let sid = engine.id().to_owned();
    drop(engine);
    let store = fixture.store()?;
    store.conn.execute("UPDATE crews SET runtime_json=json_set(json_remove(runtime_json,'$.memory_accepted','$.config.memory'), '$.status', 'done')
        WHERE session_id=?1", [&sid])?;
    let mut engine = fixture.restore(&sid)?;
    engine.command(Command::Message("Only report the current status".into()))?;
    drive(&mut engine)?;
    assert_eq!(memory_passes(&fixture, &sid)?, 0);
    assert_eq!(runtime(&fixture, &sid)?["memory_accepted"], 1);
    assert_eq!(db::crew(&store.conn, &sid)?.status, "done");
    Ok(())
}

#[test]
fn streamed_summaries_schedule_and_complete_a_memory_pass() -> Result<()> {
    let fixture = memory_fixture(vec![delta("Final summary"), message("")], vec![delta("Saved nothing"), message("")])?;
    let mut engine = fixture.create(off())?;
    drive(&mut engine)?;
    assert_eq!(memory_passes(&fixture, engine.id())?, 1);
    let events = db::events(&fixture.store()?.conn, engine.id())?;
    assert!(events.iter().any(|e| e.kind == "message" && e.text == "Saved nothing"));
    assert!(!events.iter().any(|e| e.kind == "memory_error"));
    Ok(())
}

#[test]
fn memory_pass_prompt_and_history_stay_separate_from_normal_work() -> Result<()> {
    let fixture = memory_fixture(vec![message("Final summary")], vec![
        DriverEvent::ToolStart { id: "read".into(), parent: None,
            name: "mcp__frag__memory_read".into(), summary: "Private query".into() },
        DriverEvent::ToolEnd { id: "read".into(), ok: true, summary: "Private note body".into() },
        message("Private pass result"),
    ])?;
    let roles = fixture.paths.config_dir.join("roles");
    fs::create_dir_all(&roles)?;
    fs::write(roles.join("coordinator.md"), "Use this local role addition.")?;
    let (mut engine, stats) = real_memory_crew(&fixture)?;
    drive(&mut engine)?;
    // Keep an ordinary turn after the pass in the next history seed too.
    engine.command(Command::Message("Summarize".into()))?;
    drive(&mut engine)?;
    engine.command(Command::Message("Do one more task".into()))?;
    assert!(engine.step()?);
    assert!(engine.step()?);
    let store = fixture.store()?;
    let sid = engine.id();
    let executor = role_session(&store, sid, Role::Executor)?;
    let sent = coordinator_sends(&stats);
    assert!(sent[2].text.contains(&executor) && sent[2].text.contains("Task results:"));
    let normal = &sent[4].text;
    for private in [executor.as_str(), "Task results:", "Private query", "Private note body", "Private pass result"] {
        assert!(!normal.contains(private), "{normal}");
    }
    assert!(normal.contains("Final summary") && normal.contains("Status only"), "{normal}");
    let stats = stats.lock().unwrap();
    let instructions: Vec<_> = stats.builds.iter().zip(&stats.instructions)
        .filter_map(|((role, _), prompt)| (*role == Role::Coordinator).then_some(prompt)).collect();
    assert!(instructions.first().unwrap().contains("Use this local role addition."));
    // The pass is a turn of the same session, so it never brings its own instructions.
    assert!(instructions.iter().all(|prompt| prompt == &instructions[0]), "{instructions:?}");
    assert!(sent[2].text.starts_with("The crew is done. Review its work for shared memory"), "{}", sent[2].text);
    // One process up to and with the pass, then one for each message to the finished crew.
    assert_eq!(instructions.len(), 3);
    Ok(())
}

#[test]
fn finish_revokes_a_started_memory_pass_even_if_it_fails() -> Result<()> {
    use super::changes::EndAction;
    for dirty in [false, true] {
        let fixture = memory_fixture(vec![message("Final summary")], vec![message("Unexpected replay")])?;
        for args in [vec!["init", "-q"], vec!["-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid",
            "commit", "-q", "--allow-empty", "-m", "Base"]] {
            let result = std::process::Command::new("git").args(args).current_dir(&fixture.folder).output()?;
            assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        }
        let mut engine = fixture.create(CrewConfig { changes: Changes::Git, ..off() })?;
        let sid = engine.id().to_owned();
        while memory_passes(&fixture, &sid)? == 0 { assert!(engine.step()?); }
        assert!(engine.step()?); // The pass has reached the driver.
        if dirty { fs::write(fixture.folder.join("dirty"), "user edit")?; }
        assert_eq!(engine.command(Command::Finish(EndAction::Merge, None)).is_err(), dirty);
        assert!(runtime(&fixture, &sid)?["active"].is_null());
        drive(&mut engine)?;
        assert_eq!(memory_passes(&fixture, &sid)?, 1);
        assert!(!db::events(&fixture.store()?.conn, &sid)?.iter().any(|e| e.text == "Unexpected replay"));
    }
    Ok(())
}

#[test]
fn undo_cancels_the_pending_digest_and_marks_historical_acceptance() -> Result<()> {
    use super::model::Check;
    for (undos, status, remaining) in [
        (vec![(1, None)], "; fully undone", [false, false]),
        (vec![(1, Some("first"))], "; partially undone", [false, true]),
        (vec![(1, Some("first")), (1, Some("second"))], "; fully undone", [false, false]),
        (vec![(1, None), (-1, Some("first"))], "; partially undone", [true, false]),
        (vec![(1, None), (-1, None)], "", [true, true]),
        (vec![(1, None), (-1, None), (-2, None)], "; fully undone", [false, false]),
    ] {
        let mut fixture = memory_fixture(vec![message("Final summary")], vec![message("Stale digest")])?;
        fixture.script.0.get_mut(&Role::Coordinator).unwrap().remove(3); // Next message adds task 2.
        fixture.script.0.get_mut(&Role::Executor).unwrap()[0] = vec![write("first", "new"), write("second", "new"), done()];
        let mut engine = fixture.create(CrewConfig { changes: Changes::Snapshots, test: Check::Off, review: Check::Off, ..off() })?;
        let sid = engine.id().to_owned();
        while memory_passes(&fixture, &sid)? == 0 { assert!(engine.step()?); }
        for (task, path) in undos {
            engine.command(Command::Undo(task, path.map(PathBuf::from), "undo".into()))?;
        }
        assert_eq!(["first", "second"].map(|file| fixture.folder.join(file).exists()), remaining);
        assert!(runtime(&fixture, &sid)?["active"].is_null());
        assert_eq!(runtime(&fixture, &sid)?["memory_accepted"], 1);
        drop(engine);
        let mut engine = Engine::restore(fixture.store()?, fixture.paths.clone(), &sid, fixture.script.clone())?;
        engine.command(Command::Message("Do new work".into()))?;
        drive(&mut engine)?;
        assert_eq!(memory_passes(&fixture, &sid)?, 2);
        let events = db::events(&fixture.store()?.conn, &sid)?;
        assert!(!events.iter().any(|e| e.text == "Stale digest"));
        let digest = &events.iter().rev().find(|e| e.kind == "turn" && e.text.contains("Task results:")).unwrap().text;
        assert!(digest.contains(&format!("#1 Update sample [accepted{status};")), "{digest}");
    }
    Ok(())
}

#[test]
fn memory_pass_digest_includes_results_and_bounds_output() -> Result<()> {
    let fixture = memory_fixture(vec![message("Final summary")], vec![message("Saved nothing")])?;
    let mut engine = fixture.create(off())?;
    drive(&mut engine)?;
    let store = fixture.store()?;
    let sid = engine.id();
    let stored = db::events(&store.conn, sid)?.into_iter().find(|event|
        event.kind == "turn" && event.text.contains("Role sessions:")).unwrap().text;
    assert!(stored.contains(&role_session(&store, sid, Role::Executor)?));
    assert!(stored.contains("memory_query first"));
    let mut tasks = db::tasks(&store.conn, sid)?;
    let mut failed = tasks[0].clone();
    failed.id += 1;
    failed.status = TaskStatus::Skipped;
    failed.tries = 3;
    failed.test = Some(json!({"result":"pass"}));
    failed.review = Some(json!({"verdict":"fail"}));
    tasks.push(failed.clone());
    let tracker = serde_json::from_str(&db::crew(&store.conn, sid)?.tracker)?;
    let digest = super::engine::memory_digest(&store.conn, sid, &tasks, &tracker)?;
    let result = done();
    let DriverEvent::ToolCall { arguments, .. } = result else { unreachable!() };
    assert!(digest.contains(arguments["summary"].as_str().unwrap()), "{digest}");
    assert!(digest.contains("[accepted; tries 1]"));
    assert!(digest.contains("[skipped; tries 3] Executor: none | Tester: pass | Reviewer: fail"));
    failed.input.title = "é".repeat(900);
    tasks.resize(200, failed);
    let digest = super::engine::memory_digest(&store.conn, sid, &tasks, &tracker)?;
    assert!(digest.len() <= 6_000 && digest.ends_with("See role history.\n"));
    Ok(())
}

#[test]
fn routes_question_without_starting_other_roles() -> Result<()> {
    let fixture = Fixture::new(Script([(Role::Coordinator, vec![vec![message("Use the existing fixture.")]])].into()))?;
    let mut engine = fixture.create(off())?;
    drive(&mut engine)?;
    let store = fixture.store()?;
    let turns: Vec<_> = db::events(&store.conn, engine.id())?.into_iter().filter(|e| e.kind == "turn").collect();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].role, Some(Role::Coordinator));
    assert!(db::tasks(&store.conn, engine.id())?.is_empty());
    assert_eq!(db::crew(&store.conn, engine.id())?.status, "done");
    Ok(())
}

#[test]
fn planner_executor_tester_reviewer_and_retry_order() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![vec![assign(Role::Planner)], plan_summary(), vec![assign(Role::Executor)], vec![message("Accepted.")]]),
        (Role::Planner, vec![vec![call("crew_submit_plan", task())]]),
        (Role::Executor, vec![vec![write("sample", "first"), done()], vec![write("sample", "fixed"), done()]]),
        (Role::Tester, vec![vec![test("fail")], vec![write("tests/sample", "test fixture"), test("pass")]]),
        (Role::Reviewer, vec![vec![call("crew_diff", json!({"task":1})), review("pass")]]),
    ].into()))?;
    let mut engine = fixture.create(CrewConfig { memory: Memory::Off, ..CrewConfig::default() })?;
    approve_plan(&mut engine, &fixture)?;
    drive(&mut engine)?;
    let store = fixture.store()?;
    let roles: Vec<_> = db::events(&store.conn, engine.id())?.iter().filter(|e| e.kind == "turn").map(|e| e.role.unwrap()).collect();
    assert_eq!(roles, [Role::Coordinator, Role::Planner, Role::Coordinator, Role::Coordinator, Role::Executor, Role::Tester,
        Role::Executor, Role::Tester, Role::Reviewer, Role::Coordinator]);
    let tasks = db::tasks(&store.conn, engine.id())?;
    assert_eq!(tasks[0].status, TaskStatus::Accepted);
    assert_eq!(tasks[0].tries, 2);
    assert!(tasks[0].diff_stat.as_ref().unwrap().contains("tests/sample"));
    assert_eq!(fs::read_to_string(fixture.folder.join("sample"))?, "fixed");
    Ok(())
}

fn two_task_plan(first_check: DriverEvent) -> Result<(Fixture, Engine)> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![vec![assign(Role::Planner)], plan_summary(), vec![assign(Role::Executor)], vec![message("Done.")]]),
        (Role::Planner, vec![vec![call("crew_submit_plan", json!({"tasks":[finding("First"), finding("Second")]}))]]),
        (Role::Executor, vec![vec![write("one", "first"), done()], vec![write("one", "fixed"), done()],
            vec![write("two", "second"), done()]]),
        (Role::Tester, vec![vec![first_check], vec![test("pass")], vec![test("pass")]]),
    ].into()))?;
    let mut engine = fixture.create(CrewConfig { test: Check::Always, review: Check::Off, memory: Memory::Off, ..off() })?;
    approve_plan(&mut engine, &fixture)?;
    Ok((fixture, engine))
}

#[test]
fn failed_check_and_approved_plan_next_task_dispatch_executor_directly_without_coordinator() -> Result<()> {
    let (fixture, mut engine) = two_task_plan(call("crew_test", json!({
        "result":"fail","evidence":"suite failed","failures":["missing validation"]
    })))?;
    let store = fixture.store()?;
    for _ in 0..50 {
        assert!(engine.step()?);
        let first = &db::tasks(&store.conn, engine.id())?[0];
        if first.tries == 2 {
            assert!(first.test.is_none());
            break;
        }
    }
    drive(&mut engine)?;
    let sid = engine.id();
    let events = db::events(&store.conn, sid)?;
    let turns = events.iter().filter(|e| e.kind == "turn").collect::<Vec<_>>();
    assert_eq!(turns.iter().filter(|t| t.role == Some(Role::Coordinator)).count(), 4);
    assert_eq!(turns.iter().map(|t| t.role.unwrap()).collect::<Vec<_>>(), [
        Role::Coordinator, Role::Planner, Role::Coordinator, Role::Coordinator,
        Role::Executor, Role::Tester, Role::Executor, Role::Tester, Role::Executor, Role::Tester, Role::Coordinator,
    ]);
    assert_eq!(turns[6].payload["reason"], "rework");
    assert!(turns[6].text.contains("missing validation"));
    assert_eq!(turns[7].payload["reason"], "recheck");
    assert!(turns[8].text.contains("Work on task 2: Second"));
    assert_eq!(turns[10].payload["reason"], "final_summary");
    assert_eq!(statuses(&fixture, sid)?, [TaskStatus::Accepted, TaskStatus::Accepted]);
    assert!(rejected(&fixture, sid)?.is_empty());
    Ok(())
}

#[test]
fn user_message_or_stoj_takes_priority_over_direct_rework_and_next_task() -> Result<()> {
    for (result, first) in [("pass", TaskStatus::Accepted), ("fail", TaskStatus::Running)] {
        let (fixture, mut engine) = two_task_plan(test(result))?;
        for _ in 0..50 {
            if engine.active_role_key().is_some_and(|(role, _)| role == Role::Tester) { break; }
            assert!(engine.step()?);
        }
        assert!(engine.active_role_key().is_some_and(|(role, _)| role == Role::Tester));
        engine.command(Command::Message("stoj".into()))?;
        drive(&mut engine)?;
        let sid = engine.id();
        let events = db::events(&fixture.store()?.conn, sid)?;
        let turns = events.iter().filter(|e| e.kind == "turn").collect::<Vec<_>>();
        assert_eq!(turns.len(), 7);
        assert_eq!(turns[6].role, Some(Role::Coordinator));
        assert_eq!(turns[6].text, "stoj");
        assert_eq!(texts(&fixture, sid, "task_dispatched")?.len(), 1);
        assert_eq!(statuses(&fixture, sid)?, [first, TaskStatus::Pending]);
        assert_eq!(runtime(&fixture, sid)?["status"], "done");
        assert!(texts(&fixture, sid, "followup")?.is_empty());
    }
    Ok(())
}

#[test]
fn git_acceptance_retries_review_after_an_index_conflict_and_names_late_edits() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![direct(), vec![message("Accepted.")]]),
        (Role::Executor, vec![vec![write("sample", "reviewed"), done()]]),
        (Role::Reviewer, vec![vec![review("pass")], vec![review("pass")]]),
    ].into()))?;
    let git = |args: &[&str]| -> Result<String> {
        let out = std::process::Command::new("git").current_dir(&fixture.folder).args(args).output()?;
        anyhow::ensure!(out.status.success(), "git: {}", String::from_utf8_lossy(&out.stderr));
        Ok(String::from_utf8(out.stdout)?.trim().to_owned())
    };
    git(&["init", "-q", "-b", "base"])?;
    git(&["config", "user.name", "Fixture"])?;
    git(&["config", "user.email", "fixture@example.test"])?;
    fs::write(fixture.folder.join("sample"), "base")?;
    git(&["add", "sample"])?;
    git(&["commit", "-qm", "Base"])?;
    let base = git(&["rev-parse", "HEAD"])?;
    let mut engine = fixture.create(CrewConfig { changes: Changes::Git, test: Check::Off, review: Check::Always,
        memory: Memory::Off, ..CrewConfig::default() })?;
    let store = fixture.store()?;
    let sid = engine.id().to_owned();
    for _ in 0..50 {
        if db::tasks(&store.conn, &sid)?.first().is_some_and(|task| task.status == TaskStatus::Reviewing) { break; }
        assert!(engine.step()?);
    }
    let reviewed = db::tasks(&store.conn, &sid)?[0].after_ref.clone().unwrap();
    let blob = git(&["rev-parse", "HEAD:sample"])?;
    let mut index = std::process::Command::new("git").current_dir(&fixture.folder).args(["update-index", "--index-info"])
        .stdin(std::process::Stdio::piped()).spawn()?;
    use std::io::Write;
    write!(index.stdin.take().unwrap(), "0 {}\tsample\n100644 {blob} 1\tsample\n100644 {blob} 2\tsample\n", "0".repeat(blob.len()))?;
    assert!(index.wait()?.success());
    for _ in 0..50 {
        if db::events(&store.conn, &sid)?.iter().any(|event| event.kind == "tool_rejected" && event.role == Some(Role::Reviewer)) { break; }
        assert!(engine.step()?);
    }
    let task = &db::tasks(&store.conn, &sid)?[0];
    assert_eq!(task.status, TaskStatus::Reviewing);
    assert!(task.review.is_none());
    assert_eq!(git(&["rev-parse", "HEAD"])?, base);
    assert!(!git(&["ls-files", "-u"])?.is_empty());
    git(&["read-tree", "HEAD"])?;
    fs::write(fixture.folder.join("sample"), "late save")?;
    drive(&mut engine)?;
    assert_eq!(db::tasks(&store.conn, &sid)?[0].status, TaskStatus::Accepted);
    assert_eq!(git(&["rev-parse", "HEAD^{tree}"])?, reviewed);
    assert_eq!(fs::read_to_string(fixture.folder.join("sample"))?, "late save");
    assert!(db::events(&store.conn, &sid)?.iter().any(|event|
        event.kind == "post_review" && event.text.contains("sample") && event.text.contains("left uncommitted")));
    Ok(())
}

#[test]
fn reviewer_rejection_counts_toward_try_limit() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![direct()]),
        (Role::Executor, (0..3).map(|_| vec![write("sample", "new"), done()]).collect()),
        (Role::Tester, (0..3).map(|_| vec![test("pass")]).collect()),
        (Role::Reviewer, (0..3).map(|_| vec![review("fail")]).collect()),
    ].into()))?;
    let mut engine = fixture.create(off())?;
    engine.command(Command::Routing(Routing::Fixed))?; // The Planner stays out of the retries.
    drive(&mut engine)?;
    let store = fixture.store()?;
    assert_eq!(db::crew(&store.conn, engine.id())?.status, "waiting");
    let tasks = db::tasks(&store.conn, engine.id())?;
    assert_eq!(tasks[0].status, TaskStatus::Blocked);
    assert_eq!(tasks[0].tries, 3);
    engine.command(Command::Answer("stop".into()))?;
    assert_eq!(db::crew(&store.conn, engine.id())?.status, "stopped");
    Ok(())
}

#[test]
fn asks_coordinator_then_user_and_resumes_the_asking_role() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![direct(),
            vec![call("crew_answer", json!({"question_id":3,"text":"Use local fixture."}))],
            vec![
                call("crew_answer", json!({"question_id":5,"text":"Invalid guess"})),
                call("crew_ask_user", json!({"for":5,"question":"Confirm scope?","reason":"The requested scope requires your decision."})),
            ],
            vec![message("Accepted.")],
        ]),
        (Role::Executor, vec![
            vec![call("crew_ask", json!({"question":"Which fixture?","scope":"ordinary"})), write("unexpected", "blocked")],
            vec![call("crew_ask", json!({"question":"Confirm scope?","scope":"sensitive"}))],
            vec![done()],
        ]),
    ].into()))?;
    let mut engine = fixture.create(off())?;
    drive(&mut engine)?;
    let store = fixture.store()?;
    assert_eq!(db::crew(&store.conn, engine.id())?.status, "waiting");
    assert!(!fixture.folder.join("unexpected").exists());
    let id = engine.id().to_owned();
    drop(engine);
    let mut engine = fixture.restore(&id)?;
    engine.command(Command::Answer("Use sample only".into()))?;
    drive(&mut engine)?;
    let events = db::events(&store.conn, &id)?;
    assert!(events.iter().any(|e| e.kind == "ask_user" && e.text == "Confirm scope?"
        && e.payload["reason"] == "The requested scope requires your decision."));
    assert!(events.iter().any(|e| e.kind == "tool_rejected" && e.text.contains("user must answer")));
    assert!(events.iter().any(|e| e.kind == "turn" && e.role == Some(Role::Executor) && e.text.contains("Coordinator answer")));
    assert!(events.iter().any(|e| e.kind == "turn" && e.role == Some(Role::Executor) && e.text.contains("User answer: Use sample only")));
    assert_eq!(db::tasks(&store.conn, &id)?[0].tries, 1);
    Ok(())
}

#[test]
fn assume_handles_only_ordinary_questions_and_caps_repeats() -> Result<()> {
    let ordinary = || call("crew_ask", json!({"question":"Use the existing format?","scope":"ordinary"}));
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![direct(), vec![call("crew_ask_user", json!({"for":4,"question":"Confirm format?"}))]]),
        (Role::Executor, vec![vec![ordinary()], vec![ordinary()], vec![ordinary()]]),
    ].into()))?;
    let cfg = CrewConfig { max_questions_per_task: 1, questions: Questions::Assume, ..off() };
    let mut engine = fixture.create(cfg)?;
    drive(&mut engine)?;
    let store = fixture.store()?;
    assert_eq!(db::crew(&store.conn, engine.id())?.status, "waiting");
    engine.command(Command::Answer("Use JSON".into()))?;
    drive(&mut engine)?;
    let events = db::events(&store.conn, engine.id())?;
    assert_eq!(events.iter().filter(|e| e.kind == "assumption_requested").count(), 1);
    assert!(events.iter().any(|e| e.kind == "paused" && e.text.contains("question limit")));
    Ok(())
}

#[test]
fn approvals_apply_next_turn_and_pin_one_fixture_write() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![direct()]),
        (Role::Executor, vec![vec![write("sample", "first"), done()], vec![
            DriverEvent::Permission { id: "p".into(), description: "Change sample".into(), path: Some("sample".into()), edit: None, scope_unknown: false, kind: None },
            write("sample", "allowed"), write("other", "blocked"), done(),
        ]]),
        (Role::Tester, vec![vec![test("fail")]]),
    ].into()))?;
    let mut engine = fixture.create(off())?;
    engine.command(Command::Routing(Routing::Fixed))?; // The Planner stays out of the retry.
    let store = fixture.store()?;
    while db::events(&store.conn, engine.id())?.iter().filter(|e| e.kind == "turn").count() < 2 {
        assert!(engine.step()?);
    }
    assert!(engine.command(Command::Approvals(Approvals::Bypass, None)).is_err());
    engine.command(Command::Approvals(Approvals::Ask, None))?;
    drive(&mut engine)?;
    assert_eq!(fs::read_to_string(fixture.folder.join("sample"))?, "first");
    let id = engine.id().to_owned();
    drop(engine);
    let mut engine = fixture.restore(&id)?;
    assert_eq!(db::crew(&store.conn, &id)?.status, "waiting");
    assert!(engine.command(Command::Answer("allow".into())).is_err());
    engine.command(Command::Permission(true))?;
    assert!(drive(&mut engine).unwrap_err().to_string().contains("needs permission"));
    assert_eq!(fs::read_to_string(fixture.folder.join("sample"))?, "allowed");
    assert!(!fixture.folder.join("other").exists());
    let approvals: Vec<_> = db::events(&store.conn, &id)?.into_iter().filter(|e| e.kind == "turn")
        .map(|e| (e.role.unwrap(), e.payload["approvals"].clone())).collect();
    assert_eq!(approvals, [(Role::Coordinator, Value::Null), (Role::Executor, json!("auto")),
        (Role::Tester, json!("ask")), (Role::Executor, json!("ask"))]);
    Ok(())
}

#[test]
fn rate_limit_pause_and_script_resumes_without_replay() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![vec![DriverEvent::RateLimited { resets_at: Some(5) }],
            vec![DriverEvent::Usage { input: Some(5), cache_read: None, output: Some(5) }, message("Finished")]]),
    ].into()))?;
    let mut engine = fixture.create(off())?;
    drive(&mut engine)?;
    let id = engine.id().to_owned();
    let store = fixture.store()?;
    assert_eq!(db::crew(&store.conn, &id)?.status, "paused");
    drop(engine);
    let mut engine = fixture.restore(&id)?;
    engine.command(Command::Resume)?;
    drive(&mut engine)?;
    let events = db::events(&store.conn, &id)?;
    assert_eq!(events.iter().filter(|e| e.kind == "rate_limit").count(), 1);
    assert_eq!(events.iter().filter(|e| e.kind == "message" && e.text == "Finished").count(), 1);
    assert_eq!(db::crew(&store.conn, &id)?.status, "done");
    Ok(())
}

#[test]
fn tokens_and_time_never_pause_a_crew_and_the_clock_restarts() -> Result<()> {
    let usage = || DriverEvent::Usage { input: Some(5_000_000), cache_read: None, output: Some(1) };
    let fixture = Fixture::new(Script([(Role::Coordinator, vec![
        vec![usage(), message("First")], vec![usage(), message("Second")],
    ])].into()))?;
    let mut engine = fixture.create(off())?;
    // The crew started long ago and works on one turn since.
    engine.set_started_at(1);
    drive(&mut engine)?;
    let id = engine.id().to_owned();
    let store = fixture.store()?;
    assert_eq!(db::crew(&store.conn, &id)?.status, "done");
    assert_eq!(runtime(&fixture, &id)?["window_at"], 0);
    // A message to the finished crew starts the clock again.
    let before = crate::model::now_ms();
    engine.command(Command::Message("Go on".into()))?;
    assert!(runtime(&fixture, &id)?["window_at"].as_i64().unwrap() >= before);
    drive(&mut engine)?;
    let events = db::events(&store.conn, &id)?;
    assert!(events.iter().any(|e| e.kind == "message" && e.text == "Second"));
    assert!(!events.iter().any(|e| e.kind == "paused"));
    // The totals shown to the user cover the whole crew.
    assert_eq!(runtime(&fixture, &id)?["tokens"], 10_000_002);
    Ok(())
}

#[test]
fn a_saved_crew_with_the_removed_budget_keys_resumes_past_them() -> Result<()> {
    let fixture = Fixture::new(Script([(Role::Coordinator, vec![
        vec![DriverEvent::Usage { input: Some(50), cache_read: None, output: Some(0) }, message("Finished")],
    ])].into()))?;
    let engine = fixture.create(off())?;
    let id = engine.id().to_owned();
    let store = fixture.store()?;
    assert!(!db::crew(&store.conn, &id)?.runtime.contains("budget"));
    let budget: String = store.conn.query_row("SELECT budget_json FROM crews WHERE session_id=?1", [&id], |r| r.get(0))?;
    assert_eq!(budget, "{}");
    drop(engine);
    // As an older frag saved it: paused at its budget, long after the start.
    store.conn.execute("UPDATE crews SET status='paused',budget_json='{\"tokens\":10,\"minutes\":1}',runtime_json=json_set(runtime_json,
        '$.status','paused','$.config.budget_tokens',10,'$.config.budget_minutes',1,
        '$.window_tokens',0,'$.tokens',600,'$.started_at',1) WHERE session_id=?1", [&id])?;
    let saved: Value = serde_json::from_str(include_str!("../../tests/fixtures/crew/legacy-budget-pause.json"))?;
    db::event(&store.conn, &id, db::EventInput {
        kind: saved["kind"].as_str().unwrap(), role: Some(saved["role"].as_str().unwrap().parse()?),
        task: None, parent: None, text: saved["text"].as_str().unwrap(), payload: saved["payload"].clone(),
    })?;
    let mut engine = fixture.restore(&id)?;
    assert!(!engine.resume_if_due()?);
    assert!(!engine.step()?);
    assert_eq!(db::crew(&store.conn, &id)?.status, "paused");
    assert!(!db::events(&store.conn, &id)?.iter().any(|event| event.kind == "turn"));
    assert_eq!(db::current_pause(&store.conn, &id)?.unwrap().reason, "Paused. Resume to continue.");
    engine.command(Command::Resume)?;
    drive(&mut engine)?;
    assert_eq!(db::crew(&store.conn, &id)?.status, "done");
    assert!(db::current_pause(&store.conn, &id)?.is_none());
    assert_eq!(db::events(&store.conn, &id)?.iter().filter(|event| event.kind == "paused").count(), 1);
    assert_eq!(runtime(&fixture, &id)?["tokens"], 650);
    assert!(!db::crew(&store.conn, &id)?.runtime.contains("budget"));
    Ok(())
}

#[test]
fn interrupted_turn_restarts_at_durable_cursor() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![direct(), vec![message("Finished")]]),
        (Role::Executor, vec![vec![DriverEvent::Usage { input: Some(5), cache_read: None, output: Some(2) },
            write("sample", "new"), done()]]),
        (Role::Tester, vec![vec![test("pass")]]),
        (Role::Reviewer, vec![vec![review("pass")]]),
    ].into()))?;
    let mut engine = fixture.create(CrewConfig { review: Check::Always, ..off() })?;
    for _ in 0..30 {
        engine.step()?;
        if fixture.folder.join("sample").exists() {
            break;
        }
    }
    assert!(fixture.folder.join("sample").exists());
    let id = engine.id().to_owned();
    drop(engine);
    let mut engine = fixture.restore(&id)?;
    drive(&mut engine)?;
    let store = fixture.store()?;
    let tokens: i64 = store.conn.query_row("SELECT tokens_in+tokens_out FROM crew_roles
        WHERE role='executor' AND session_id=?1", [&id], |r| r.get(0))?;
    assert_eq!(tokens, 7);
    let events = db::events(&store.conn, &id)?;
    assert_eq!(events.iter().filter(|e| e.kind == "file_change").count(), 1);
    assert_eq!(db::tasks(&store.conn, &id)?[0].status, TaskStatus::Accepted);
    Ok(())
}

#[test]
fn missing_handoff_gets_one_followup_and_read_only_role_cannot_edit() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![vec![assign(Role::Planner)]]),
        (Role::Planner, vec![vec![message("No plan yet")], vec![message("Still no plan")]]),
    ].into()))?;
    let mut engine = fixture.create(off())?;
    drive(&mut engine)?;
    let store = fixture.store()?;
    assert_eq!(db::crew(&store.conn, engine.id())?.status, "paused");
    assert_eq!(db::events(&store.conn, engine.id())?.iter().filter(|e| e.kind == "followup").count(), 1);

    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![vec![assign(Role::Planner)]]),
        (Role::Planner, vec![vec![write("sample", "denied"), call("crew_submit_plan", task())]]),
    ].into()))?;
    let mut engine = fixture.create(off())?;
    assert!(drive(&mut engine).unwrap_err().to_string().contains("no write access"));
    assert!(!fixture.folder.join("sample").exists());
    Ok(())
}

#[test]
fn rejected_coordinator_action_gets_a_followup_with_its_error() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![vec![assign(Role::Reviewer)], vec![message("Dispatched")]]),
    ].into()))?;
    let mut engine = fixture.create(off())?;
    drive(&mut engine)?;
    let store = fixture.store()?;
    let events = db::events(&store.conn, engine.id())?;
    assert_eq!(events.iter().filter(|e| e.kind == "followup").count(), 1);
    assert!(events.iter().any(|e| e.kind == "turn" && e.text.contains("crew_run rejected: checks start from the task workflow")
        && e.text.contains("no crew tool")));
    // A summary without a crew tool after the follow-up ends the crew.
    assert_eq!(db::crew(&store.conn, engine.id())?.status, "done");
    Ok(())
}

#[test]
fn rejected_coordinator_followup_requires_a_summary_or_handoff() -> Result<()> {
    for (first, retry) in [
        (vec![assign(Role::Reviewer)], ""),
        (vec![call("crew_set_tasks", task()), assign(Role::Reviewer)], "Updated the sample"),
    ] {
        let fixture = Fixture::new(Script([
            (Role::Coordinator, vec![first, vec![message(retry)]]),
        ].into()))?;
        let mut engine = fixture.create(off())?;
        drive(&mut engine)?;
        let store = fixture.store()?;
        assert_eq!(db::crew(&store.conn, engine.id())?.status, "paused");
        let events = db::events(&store.conn, engine.id())?;
        assert_eq!(events.iter().filter(|e| e.kind == "followup").count(), 1);
        assert!(events.iter().any(|e| e.kind == "tool_rejected"));
    }
    Ok(())
}

#[test]
fn queued_tool_replies_omit_action_ids_and_respect_role_scope() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![vec![message("Handed off")]]),
        (Role::Planner, vec![vec![message("Planning")]]),
    ].into()))?;
    let mut engine = fixture.create(off())?;
    assert!(engine.step()?);
    let store = fixture.store()?;
    let scope = tools::Scope::bind(&store.conn, engine.id(), Role::Coordinator, None)?;
    let reply = scope.call(&store.conn, "crew_run", &json!({"role":"planner","instruction":"Plan"}))?;
    assert_eq!(reply, "Action queued. The crew applies it when your turn ends.");
    assert!(engine.step()?);
    assert!(engine.step()?);
    let scope = tools::Scope::bind(&store.conn, engine.id(), Role::Planner, None)?;
    let reply = scope.call(&store.conn, "crew_submit_plan", &task())?;
    assert_eq!(reply, "Plan queued. The crew applies it when your turn ends.");
    Ok(())
}

#[test]
fn mcp_lists_scoped_tools_and_rejects_stale_connections() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![vec![message("Handed off")]]),
        (Role::Planner, vec![vec![message("Planning")]]),
    ].into()))?;
    let mut engine = fixture.create(off())?;
    assert!(engine.step()?);
    let store = fixture.store()?;
    let scope = tools::Scope::bind(&store.conn, engine.id(), Role::Coordinator, None)?;
    assert!(tools::Scope::bind(&store.conn, engine.id(), Role::Executor, None).is_err());
    assert!(tools::Scope::bind(&store.conn, engine.id(), Role::Coordinator, Some("wrong-role-session")).is_err());
    let server = Server { store, paths: fixture.paths.clone(), cfg: Config::default(), session: Some(scope.role_session.clone()),
        agent: None, cwd: Some(fixture.folder.clone()), workspace: Some("personal".into()), crew: Some(scope) };
    let list = server.handle(&json!({"id":1,"method":"tools/list"})).unwrap().to_string();
    assert!(list.contains("crew_run"));
    assert!(!list.contains("crew_diff"));
    assert!(list.contains("history_tool_output"));
    assert_eq!(server.call(&json!({"name":"crew_done","arguments":{"summary":"denied","verification":"denied"}}))["isError"], true);
    assert_eq!(server.call(&json!({"name":"memory_write","arguments":{}}))["isError"], true);
    assert_ne!(server.call(&json!({"name":"crew_status"}))["isError"], true);
    assert_ne!(server.call(&json!({"name":"crew_run","arguments":{"role":"planner","instruction":"Plan"}}))["isError"], true);
    assert!(engine.step()?); // Coordinator consumes the MCP inbox and hands off.
    assert!(engine.step()?); // Planner begins a separate turn.
    assert_eq!(server.call(&json!({"name":"crew_status"}))["isError"], true);
    let planner = tools::Scope::bind(&server.store.conn, engine.id(), Role::Planner, None)?;
    assert!(planner.call(&server.store.conn, "crew_run", &json!({"role":"executor","instruction":"denied"})).is_err());
    assert!(planner.call(&server.store.conn, "crew_ask", &json!({"question":"Which fixture?"}))?.contains("End your turn"));
    Ok(())
}

fn scoped(fixture: &Fixture, sid: &str, role: Role) -> Result<Server> {
    let store = fixture.store()?;
    let session = role_session(&store, sid, role)?;
    let scope = tools::Scope::bind_driver(&store.conn, sid, role, &session, "driver")?;
    Ok(Server { store, paths: fixture.paths.clone(), cfg: Config::default(),
        session: Some(scope.role_session.clone()), agent: None, cwd: Some(fixture.folder.clone()),
        workspace: Some("personal".into()), crew: Some(scope) })
}

fn names(server: &Server) -> Vec<String> {
    let list = server.handle(&json!({"id":1,"method":"tools/list"})).unwrap();
    list["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_owned()).collect()
}

#[test]
fn mcp_memory_pass_tools_are_bound_to_the_pass_turn() -> Result<()> {
    let fixture = memory_fixture(vec![message("Final summary")],
        vec![call("crew_status", json!({})), message("Saved a note")])?;
    let (mut engine, stats) = real_memory_crew(&fixture)?;
    let sid = engine.id().to_owned();
    let server = |role| driver_server(&fixture, &sid, role, &stats);
    let write = json!({"name":"memory_write","arguments":{"title":"Fixture lesson","body":"Verified the fixture value."}});
    let feedback = json!({"name":"memory_feedback","arguments":{"id":"fixture-lesson","signal":"helpful"}});
    assert!(engine.step()?);
    let coordinator = server(Role::Coordinator)?;
    for action in [&write, &feedback] {
        assert!(names(&coordinator).iter().any(|name| name == action["name"].as_str().unwrap()));
        assert_eq!(coordinator.call(action)["isError"], true);
    }
    let executor = loop {
        assert!(engine.step()?);
        if let Ok(executor) = server(Role::Executor) { break executor; }
    };
    assert!(names(&executor).iter().any(|name| name == "crew_done"));
    assert_ne!(executor.call(&write)["isError"], true);
    let updated = executor.call(&feedback);
    assert_ne!(updated["isError"], true, "{updated}");
    while memory_passes(&fixture, &sid)? == 0 { assert!(engine.step()?); }
    assert!(engine.step()?);
    // The pass runs in the Coordinator's live session: same connection, same tool list, other rights.
    let pass = server(Role::Coordinator)?;
    assert_eq!(names(&pass), names(&coordinator));
    for action in [&write, &feedback] {
        let response = pass.call(action);
        assert_ne!(response["isError"], true, "{response}");
    }
    let read = pass.call(&json!({"name":"history_show","arguments":{"session":executor.session,"turns":"1"}}));
    assert_ne!(read["isError"], true, "{read}");
    assert!(read["content"][0]["text"].as_str().unwrap().contains("Executor history fixture"), "{read}");
    assert_eq!(pass.call(&json!({"name":"crew_status"}))["isError"], true);
    assert!(pass.crew.as_ref().unwrap().call(&pass.store.conn, "crew_status", &json!({})).is_err());
    drive(&mut engine)?;
    assert_eq!(db::crew(&pass.store.conn, &sid)?.status, "done");
    let events = db::events(&pass.store.conn, &sid)?;
    assert!(events.iter().any(|e| e.kind == "tool_rejected" && e.text.contains("memory pass")));
    assert!(!events.iter().any(|e| e.kind == "followup"));
    assert_eq!(pass.call(&write)["isError"], true);
    Ok(())
}

fn driver_server(fixture: &Fixture, sid: &str, role: Role, stats: &Shared) -> Result<Server> {
    let store = fixture.store()?;
    let active = &runtime(fixture, sid)?["active"];
    anyhow::ensure!(active["role"] == role.to_string(), "different active role");
    let stats = stats.lock().unwrap();
    let (session, driver_id) = stats.bindings.get(&role).ok_or_else(|| anyhow::anyhow!("driver has not started"))?;
    assert_eq!(active["driver_id"], driver_id.as_str());
    let scope = tools::Scope::bind_driver(&store.conn, sid, role, session, driver_id)?;
    Ok(Server { store, paths: fixture.paths.clone(), cfg: Config::default(),
        session: Some(scope.role_session.clone()), agent: None, cwd: Some(fixture.folder.clone()),
        workspace: Some("personal".into()), crew: Some(scope) })
}

fn real_memory_crew(fixture: &Fixture) -> Result<(Engine, Shared)> {
    let mut script = fixture.script.clone();
    script.0.get_mut(&Role::Executor).unwrap()[0].insert(0, DriverEvent::Message("Executor history fixture".into()));
    let stats = Shared::default();
    let source = DriverSource::Real(Box::new(CountingFactory { script, stats: stats.clone() }));
    let engine = Engine::create(fixture.store()?, fixture.paths.clone(), off(), source, NewCrew {
        title: "Real driver fixture", goal: "Update the sample", folder: &fixture.folder, preset: "default",
        extra: &[], bypass_confirmation: None,
    })?;
    Ok((engine, stats))
}

fn start_real_memory_pass(fixture: &Fixture) -> Result<(Engine, Server)> {
    let (mut engine, stats) = real_memory_crew(fixture)?;
    while memory_passes(fixture, engine.id())? == 0 { assert!(engine.step()?); }
    assert!(engine.step()?);
    let server = driver_server(fixture, engine.id(), Role::Coordinator, &stats)?;
    assert!(names(&server).iter().any(|name| name == "memory_write"));
    Ok((engine, server))
}

#[test]
fn memory_pass_writes_locally_and_reports_redaction() -> Result<()> {
    let fixture = memory_fixture(vec![message("Final summary")], vec![message("Saved one note")])?;
    let (_engine, mut pass) = start_real_memory_pass(&fixture)?;
    pass.cfg.memory.redact_patterns.push("fixture-private-value".into());
    let args = json!({"title":"Local lesson","body":"Verified, with fixture-private-value omitted."});
    for workspace in ["auto", "eng"] {
        let mut args = args.clone();
        args["workspace"] = json!(workspace);
        let response = pass.call(&json!({"name":"memory_write","arguments":args}));
        assert_eq!(response["isError"], true, "{response}");
        assert!(text(response).contains("crew history and memory are local"));
    }
    let response = pass.call(&json!({"name":"memory_write","arguments":args}));
    assert_ne!(response["isError"], true, "{response}");
    let report = text(response);
    assert!(report.contains("warning: redacted 1 secret(s)"), "{report}");
    let path = report.lines().find_map(|line| line.strip_prefix("path: ")).unwrap();
    let contents = fs::read_to_string(fixture.paths.memory_dir().join(path))?;
    assert!(contents.contains("Verified, with") && !contents.contains("fixture-private-value"), "{contents}");
    assert!(!fixture.paths.quarantine_dir().exists());
    Ok(())
}

#[test]
fn a_published_memory_grant_dies_with_its_engine_and_never_replays() -> Result<()> {
    let fixture = memory_fixture(vec![message("Final summary")], vec![message("Must never replay")])?;
    let (engine, pass) = start_real_memory_pass(&fixture)?;
    let sid = engine.id().to_owned();
    let binding = runtime(&fixture, &sid)?["active"]["driver_id"].clone();
    assert!(binding.is_string());
    drop(engine);
    assert_eq!(runtime(&fixture, &sid)?["active"]["driver_id"], binding);
    let response = pass.call(&json!({"name":"memory_write","arguments":{"title":"Stale lesson","body":"This must be rejected."}}));
    assert_eq!(response["isError"], true);
    assert_eq!(pass.call(&json!({"name":"memory_query","arguments":{"query":"fixture"}}))["isError"], true);
    let engine = Engine::restore(fixture.store()?, fixture.paths.clone(), &sid, DriverSource::Real(Box::new(StubFactory)))?;
    assert_eq!(super::engine::foreground(engine, Command::Run)?, "done");
    assert_eq!(db::crew(&pass.store.conn, &sid)?.status, "done");
    assert!(runtime(&fixture, &sid)?["active"].is_null());
    assert_eq!(memory_passes(&fixture, &sid)?, 1);
    let events = db::events(&pass.store.conn, &sid)?;
    assert_eq!(events.iter().filter(|e| e.kind == "memory_error").count(), 1);
    assert!(!events.iter().any(|e| e.text == "Must never replay"));
    Ok(())
}

#[test]
fn admitted_memory_mutations_are_refused_after_owner_loss() -> Result<()> {
    use std::{cell::RefCell, sync::mpsc, thread, time::Duration};
    thread_local! {
        static ON_BUSY: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    }

    for action in ["write", "helpful", "archive"] {
        let fixture = memory_fixture(vec![message("Final summary")], vec![message("Finished pass")])?;
        let (engine, mut pass) = start_real_memory_pass(&fixture)?;
        let sid = engine.id().to_owned();
        let note = pass.call(&json!({"name":"memory_write","arguments":{
            "title":"Existing note","body":"Verified fixture.","scope":"global","pinned":false
        }}));
        assert_ne!(note["isError"], true, "{note}");
        let root = fixture.paths.memory_dir();
        let existing = root.join("notes/existing-note.md");
        let original = fs::read(&existing)?;
        let locker = fixture.store()?;
        let salience = || locker.conn.query_row(
            "SELECT salience FROM memory_pages WHERE path='notes/existing-note.md'", [], |row| row.get::<_, f64>(0));
        let previous_salience = salience()?;
        // Force write and archive to wait during their pre-mutation sync. Helpful
        // can skip that sync's write phase and wait inside its own transaction.
        if action != "helpful" {
            fs::write(root.join("notes/unsynced.md"), "# Unsynced fixture")?;
        }
        let tx = locker.immediate_tx()?;
        let request = if action == "write" {
            json!({"name":"memory_write","arguments":{"title":"Orphaned note","body":"Must not land.",
                "scope":"global","supersedes":["notes/existing-note.md"]}})
        } else {
            json!({"name":"memory_feedback","arguments":{"id":"notes/existing-note.md","signal":action}})
        };
        let (blocked, admitted) = mpsc::channel();
        let (resume, proceed) = mpsc::channel();
        let writer = thread::spawn(move || {
            ON_BUSY.with(|slot| {
                slot.replace(Some(Box::new(move || {
                    blocked.send(()).unwrap();
                    proceed.recv_timeout(Duration::from_secs(5)).unwrap();
                })));
            });
            pass.store.conn.busy_handler(Some(|_| ON_BUSY.with(|slot| {
                slot.take().is_some_and(|unblock| { unblock(); true })
            })))?;
            Ok::<_, anyhow::Error>(pass.call(&request))
        });
        admitted.recv_timeout(Duration::from_secs(5))?;
        drop(engine);
        assert!(!crate::launch::is_memory_pass_live(&fixture.paths, &sid));
        tx.rollback()?;
        resume.send(())?;
        let response = writer.join().unwrap()?;
        assert_eq!(response["isError"], true, "{action}: {response}");
        assert!(response["content"][0]["text"].as_str().unwrap().contains("memory pass owner or driver has ended"), "{response}");
        assert!(!root.join("notes/orphaned-note.md").exists());
        assert_eq!(fs::read(&existing)?, original);
        assert_eq!(salience()?, previous_salience);
    }
    Ok(())
}

#[test]
fn memory_mutations_and_pass_closure_share_a_transition_lock() -> Result<()> {
    use std::{sync::mpsc, thread, time::Duration};
    let fixture = memory_fixture(vec![message("Final summary")], vec![message("Finished pass")])?;
    let (mut engine, pass) = start_real_memory_pass(&fixture)?;
    let sid = engine.id().to_owned();
    let lock = crate::launch::lock_memory_mutation(&fixture.paths, &sid)?;
    let (started, ready) = mpsc::channel();
    let (sent, received) = mpsc::channel();
    let writer = thread::spawn(move || {
        started.send(())?;
        sent.send(pass.call(&json!({"name":"memory_write","arguments":{"title":"Serialized lesson","body":"A verified fixture."}})))?;
        Ok::<(), anyhow::Error>(())
    });
    ready.recv()?;
    let early_write = received.recv_timeout(Duration::from_millis(100));
    drop(lock);
    writer.join().unwrap()?;
    assert_eq!(early_write.unwrap_err(), mpsc::RecvTimeoutError::Timeout);
    let response = received.recv()?;
    assert_ne!(response["isError"], true, "{response}");

    let lock = crate::launch::lock_memory_mutation(&fixture.paths, &sid)?;
    let (started, ready) = mpsc::channel();
    let (sent, received) = mpsc::channel();
    let closer = thread::spawn(move || {
        started.send(()).unwrap();
        sent.send(engine.step()).unwrap(); // Terminal event closes the pass.
    });
    ready.recv()?;
    let early_close = received.recv_timeout(Duration::from_millis(100));
    assert!(!runtime(&fixture, &sid)?["active"].is_null());
    drop(lock);
    closer.join().unwrap();
    assert_eq!(early_close.unwrap_err(), mpsc::RecvTimeoutError::Timeout);
    assert!(!received.recv()??);
    assert!(runtime(&fixture, &sid)?["active"].is_null());
    Ok(())
}

#[test]
fn a_message_submitted_while_the_pass_driver_shuts_down_is_applied() -> Result<()> {
    use std::{sync::mpsc, time::Duration};
    let fixture = memory_fixture(vec![message("Final summary")], vec![message("Finished pass")])?;
    let (engine, stats) = real_memory_crew(&fixture)?;
    let sid = engine.id().to_owned();
    let (closing, closed_turn) = mpsc::channel();
    let (release, proceed) = mpsc::channel();
    stats.lock().unwrap().pass_shutdown = Some((closing, proceed));
    let hosted = super::engine::host(engine, Command::Run, Default::default(), None)?;
    closed_turn.recv_timeout(Duration::from_secs(5))?;
    assert!(runtime(&fixture, &sid)?["active"].is_null());
    let command = Command::Message("Message concurrent with pass completion".into());
    let item = super::engine::enqueue_running_user(&fixture.store()?, &fixture.paths, &sid, &command, None)?
        .expect("closing engine still owns the crew");
    release.send(())?;
    assert_eq!(hosted.job.join().unwrap()?, "done");
    assert_eq!(inbox_status(&fixture, &sid, item)?.0, "applied");
    assert!(super::engine::enqueue_running_user(&fixture.store()?, &fixture.paths, &sid, &command, None)?.is_none());
    assert_eq!(memory_passes(&fixture, &sid)?, 1);
    Ok(())
}

#[test]
fn pausing_a_live_memory_pass_revokes_the_driver_and_keeps_done() -> Result<()> {
    let fixture = memory_fixture(vec![message("Final summary")], vec![message("Must never replay")])?;
    let (mut engine, pass) = start_real_memory_pass(&fixture)?;
    engine.command(Command::Pause)?;
    assert!(runtime(&fixture, engine.id())?["active"].is_null());
    assert_eq!(db::crew(&pass.store.conn, engine.id())?.status, "done");
    // The list stays the same for the prompt cache; the call is refused.
    assert_eq!(pass.call(&json!({"name":"memory_write","arguments":{"title":"Late note","body":"Too late."}}))["isError"], true);
    Ok(())
}

#[test]
fn mcp_each_role_sees_only_its_own_tools() -> Result<()> {
    let fixture = Fixture::new(Script(Default::default()))?;
    let mut config = CrewConfig::default();
    config.presets.entry("default".into()).or_default().insert(Role::Planner, "claude:haiku:low".into());
    let engine = fixture.create(config)?;
    let own = [
        (Role::Coordinator, &["crew_run", "crew_set_tasks", "crew_task", "crew_ask_user", "crew_answer"][..]),
        (Role::Planner, &["crew_submit_plan", "crew_ask"]),
        (Role::Executor, &["crew_done", "crew_ask", "memory_write", "memory_feedback"]),
        (Role::Tester, &["crew_diff", "crew_test", "crew_ask"]),
        (Role::Reviewer, &["crew_diff", "crew_review", "crew_ask"]),
    ];
    let every: Vec<&str> = own.iter().flat_map(|(_, tools)| tools.iter().copied()).collect();
    for (role, tools) in own {
        let server = scoped(&fixture, engine.id(), role)?;
        let list = names(&server);
        for common in ["crew_status", "history_search", "history_show", "memory_query", "memory_read"] {
            assert!(list.iter().any(|n| n == common), "{role} lacks {common}");
        }
        for name in &every {
            // The Coordinator's list also has the tools of its memory pass; outside it they are refused below.
            let pass = role == Role::Coordinator && name.starts_with("memory_");
            assert_eq!(list.iter().any(|n| n == name), tools.contains(name) || pass, "{role} and {name}");
        }
        assert!(!list.iter().any(|n| n.starts_with("workspace_")), "{role} sees team tools");
        for name in every.iter().filter(|n| !tools.contains(n)) {
            let out = server.call(&json!({"name":name,"arguments":{}}));
            assert_eq!(out["isError"], true, "{role} called {name}");
            assert!(out.to_string().contains("unavailable"), "{role} called {name}: {out}");
        }
    }
    Ok(())
}

#[test]
fn mcp_crew_tools_need_a_running_crew_and_both_variables() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![vec![message("Handed off")]]),
    ].into()))?;
    let store = fixture.store()?;
    let server = Server { store, paths: fixture.paths.clone(), cfg: Config::default(), session: None,
        agent: None, cwd: None, workspace: None, crew: None };
    assert!(!names(&server).iter().any(|n| n.starts_with("crew_")));
    assert_eq!(server.call(&json!({"name":"crew_status"}))["isError"], true);
    let conn = &server.store.conn;
    assert!(crate::mcp::bind_crew(conn, None, None, None)?.is_none());
    assert!(crate::mcp::bind_crew(conn, Some("x".into()), None, None).is_err());
    assert!(crate::mcp::bind_crew(conn, None, Some("planner".into()), None).is_err());
    assert!(crate::mcp::bind_crew(conn, Some("missing".into()), Some("coordinator".into()), None).is_err());
    let mut engine = fixture.create(off())?;
    assert!(engine.step()?);
    assert!(crate::mcp::bind_crew(conn, Some(engine.id().into()), Some("coordinator".into()), None)?.is_some());
    assert!(crate::mcp::bind_crew(conn, Some(engine.id().into()), Some("nobody".into()), None).is_err());
    Ok(())
}

#[test]
fn mcp_role_cannot_reach_another_crew_or_a_team_workspace() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![vec![message("Handed off")]]),
    ].into()))?;
    let mut a = fixture.create(off())?;
    let mut b = fixture.create(off())?;
    assert!(a.step()? && b.step()?);
    let store = fixture.store()?;
    let scope_a = tools::Scope::bind(&store.conn, a.id(), Role::Coordinator, None)?;
    let scope_b = tools::Scope::bind(&store.conn, b.id(), Role::Coordinator, None)?;
    // A role session of crew B never binds to crew A.
    assert!(tools::Scope::bind(&store.conn, a.id(), Role::Coordinator, Some(&scope_b.role_session)).is_err());
    let server = Server { store, paths: fixture.paths.clone(), cfg: Config::default(),
        session: Some(scope_a.role_session.clone()), agent: None, cwd: Some(fixture.folder.clone()),
        workspace: Some("personal".into()), crew: Some(scope_a) };
    let status = server.call(&json!({"name":"crew_status"})).to_string();
    assert!(status.contains(a.id()) && !status.contains(b.id()), "{status}");
    let out = server.call(&json!({"name":"history_search","arguments":{"query":"x","workspace":"team"}}));
    assert_eq!(out["isError"], true);
    assert!(out.to_string().contains("local"), "{out}");
    // Crew B's queue holds nothing crew A sent.
    assert!(server.call(&json!({"name":"crew_task","arguments":{"id":1,"status":"skipped","note":"x"}}))["isError"] != true);
    let queued: i64 = server.store.conn.query_row("SELECT count(*) FROM crew_inbox WHERE session_id=?1", [b.id()], |r| r.get(0))?;
    assert_eq!(queued, 0);
    Ok(())
}

#[test]
fn role_session_trashed_on_its_own_stays_trashed_when_the_crew_returns() -> Result<()> {
    let fixture = Fixture::new(Script([(Role::Coordinator, vec![vec![message("Hi")]])].into()))?;
    let engine = fixture.create(off())?;
    let store = fixture.store()?;
    let roles: Vec<String> = store.conn.prepare("SELECT role_session_id FROM crew_roles WHERE session_id=?1")?
        .query_map([engine.id()], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    assert!(roles.len() >= 2);
    store.set_status(&roles[0], "trashed")?;
    std::thread::sleep(std::time::Duration::from_millis(5));
    store.set_status(engine.id(), "trashed")?;
    store.set_status(engine.id(), "active")?;
    let status = |id: &str| -> Result<String> {
        Ok(store.conn.query_row("SELECT status FROM sessions WHERE id=?1", [id], |r| r.get(0))?)
    };
    assert_eq!(status(&roles[0])?, "trashed");
    assert_eq!(status(&roles[1])?, "active");
    Ok(())
}

#[test]
fn real_source_fails_with_stub_error_and_stays_resumable() -> Result<()> {
    let fixture = Fixture::new(Script::default())?;
    let mut engine = Engine::create(fixture.store()?, fixture.paths.clone(), off(), DriverSource::Real(Box::new(StubFactory)), NewCrew {
        title: "Real", goal: "Update the sample", folder: &fixture.folder, preset: "default", extra: &[], bypass_confirmation: None,
    })?;
    drive(&mut engine)?;
    let id = engine.id().to_owned();
    let store = fixture.store()?;
    assert_eq!(db::crew(&store.conn, &id)?.status, "paused");
    let events = db::events(&store.conn, &id)?;
    assert!(events.iter().any(|e| e.kind == "paused" && e.text.contains("real claude driver not built yet")), "{events:?}");
    drop(engine);
    // A real crew restores only with a real source, and a mock crew only with its script.
    assert!(fixture.restore(&id).is_err());
    let mut engine = Engine::restore(fixture.store()?, fixture.paths.clone(), &id, DriverSource::Real(Box::new(StubFactory)))?;
    engine.command(Command::Resume)?;
    drive(&mut engine)?;
    assert_eq!(db::crew(&store.conn, &id)?.status, "paused");
    let mock = fixture.create(off())?;
    assert!(Engine::restore(fixture.store()?, fixture.paths.clone(), mock.id(), DriverSource::Real(Box::new(StubFactory))).is_err());
    Ok(())
}

type Seen = Arc<Mutex<Vec<TurnInput>>>;

/// A real-source factory that replays a script and records every first message it is given.
struct SpyFactory {
    script: Script,
    skip: Mutex<BTreeMap<Role, usize>>,
    seen: Seen,
}

struct Spy(MockDriver, Seen);

impl Driver for Spy {
    fn send(&mut self, turn: TurnInput) -> Result<()> {
        self.1.lock().unwrap().push(turn.clone());
        self.0.send(turn)
    }
    fn steer(&mut self, text: &str) -> Result<bool> { self.0.steer(text) }
    fn interrupt(&mut self) -> Result<()> { self.0.interrupt() }
    fn edit_tool_id(&self, request: &str) -> Option<&str> {
        match request { "first" => Some("edit"), "second" => Some("edit2"), _ => None }
    }
    fn answer(&mut self, id: RequestId, answer: Answer) -> Result<()> { self.0.answer(id, answer) }
    fn set_model(&mut self, model: &str, effort: Option<&str>) -> Result<Applied> { self.0.set_model(model, effort) }
    fn native_id(&self) -> Option<&str> { self.0.native_id() }
    fn poll(&mut self) -> Result<Option<DriverEvent>> { self.0.poll() }
    fn shutdown(self: Box<Self>) -> Result<()> { Ok(()) }
}

impl DriverFactory for SpyFactory {
    fn build(&self, role: Role, _: &RoleConfig, _: Approvals, context: &super::driver::BuildContext<'_>) -> Result<Box<dyn Driver>> {
        anyhow::ensure!(context.resume.is_none(), "this agent cannot resume");
        let mut skip = self.skip.lock().unwrap();
        let cursor = skip.entry(role).or_default();
        let driver = MockDriver::from_script(&self.script, role, *cursor);
        *cursor += 1;
        Ok(Box::new(Spy(driver, self.seen.clone())))
    }
}

fn spy(script: &Script, skip: BTreeMap<Role, usize>) -> (DriverSource, Seen) {
    let seen = Seen::default();
    (DriverSource::Real(Box::new(SpyFactory { script: script.clone(), skip: Mutex::new(skip), seen: seen.clone() })), seen)
}

#[test]
fn role_context_persists_latest_sample_and_clears_on_native_respawn() -> Result<()> {
    let context = |input| DriverEvent::ContextUsage(ContextUsage::from_counts(Some(input), Some(1000)));
    let script = Script(BTreeMap::from([(Role::Coordinator, vec![
        vec![context(320), DriverEvent::Usage { input: Some(660), cache_read: None, output: Some(10) }, context(340), message("Finished")],
        vec![message("Finished again")],
    ])]));
    let fixture = Fixture::new(script.clone())?;
    let (source, _) = spy(&script, BTreeMap::new());
    let mut engine = Engine::create(fixture.store()?, fixture.paths.clone(), off(), source, NewCrew {
        title: "Context fixture", goal: "Summarize", folder: &fixture.folder, preset: "default",
        extra: &[], bypass_confirmation: None,
    })?;
    drive(&mut engine)?;
    let sid = engine.id().to_owned();
    drop(engine);

    let store = fixture.store()?;
    let runtime = || -> Result<Value> { Ok(serde_json::from_str(&db::crew(&store.conn, &sid)?.runtime)?) };
    let (source, _) = spy(&script, BTreeMap::from([(Role::Coordinator, 1)]));
    let mut engine = Engine::restore(fixture.store()?, fixture.paths.clone(), &sid, source)?;
    let previous = runtime()?;
    assert_eq!(previous["role_context"], json!({"coordinator":{"input":340,"window":1000}}));
    assert_eq!(previous["tokens"], 670);
    engine.command(Command::Message("Summarize again".into()))?;
    assert!(engine.step()?);
    assert_eq!(runtime()?["role_context"], json!({}));
    drive(&mut engine)?;
    assert_eq!(runtime()?["tokens"], 670);
    Ok(())
}

fn role_session(store: &Store, sid: &str, role: Role) -> Result<String> {
    Ok(store.conn.query_row("SELECT role_session_id FROM crew_roles WHERE session_id=?1 AND role=?2", [sid, &role.to_string()], |r| r.get(0))?)
}

fn history(fixture: &Fixture, session: &str) -> Result<Server> {
    Ok(Server { store: fixture.store()?, paths: fixture.paths.clone(), cfg: Config::default(), session: Some(session.into()),
        agent: None, cwd: Some(fixture.folder.clone()), workspace: Some("personal".into()), crew: None })
}

fn text(value: Value) -> String {
    value["content"][0]["text"].as_str().unwrap_or_default().to_owned()
}

fn delta(text: &str) -> DriverEvent { DriverEvent::TextDelta(text.into()) }

#[test]
fn role_events_become_searchable_items_and_deltas_fold() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![direct(), vec![message("Accepted.")]]),
        (Role::Executor, vec![vec![
            delta("Cleaning "), delta("pelicans"), DriverEvent::Message("Cleaning pelicans".into()),
            DriverEvent::ToolStart { id: "b1".into(), parent: None, name: "Bash".into(), summary: "ls walrus".into() },
            DriverEvent::ToolEnd { id: "b1".into(), ok: true, summary: "x".repeat(20_000) },
            write("sample", "first"),
            DriverEvent::FileChange { tool_id: None, path: "sample".into(), added: 1, removed: 0, patch: None, kind: None },
            done(), delta("All "), delta("done"), DriverEvent::Message("All done".into()), message("All done"),
        ]]),
    ].into()))?;
    let mut engine = fixture.create(off())?;
    drive(&mut engine)?;
    let store = fixture.store()?;
    let session = role_session(&store, engine.id(), Role::Executor)?;
    let seg: String = store.conn.query_row("SELECT id FROM segments WHERE session_id=?1", [&session], |r| r.get(0))?;
    let rows: Vec<(String, Option<String>, Option<String>)> = store.conn.prepare("SELECT kind,text,marker FROM items WHERE segment_id=?1 ORDER BY ord")?
        .query_map([&seg], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
    let assistant: Vec<_> = rows.iter().filter(|r| r.0 == "assistant").filter_map(|r| r.1.clone()).collect();
    assert_eq!(assistant, ["Cleaning pelicans", "All done"], "{rows:?}");
    let logged: Vec<_> = db::events(&store.conn, engine.id())?.into_iter()
        .filter(|event| event.kind == "message").map(|event| event.text).collect();
    assert_eq!(logged, ["Cleaning pelicans", "All done"]);
    assert_eq!(rows[0].0, "user");
    assert!(rows.iter().any(|r| r.2.as_deref().is_some_and(|m| m.contains("file change sample +1 -0"))));
    let output: String = store.conn.query_row("SELECT tool_output FROM items WHERE segment_id=?1 AND tool_call_id='b1'", [&seg], |r| r.get(0))?;
    assert!(output.len() < 9_000);
    let server = history(&fixture, &session)?;
    let hits = text(server.call(&json!({"name":"history_search","arguments":{"query":"pelicans"}})));
    assert_eq!(hits.lines().count(), 1, "{hits}");
    assert!(hits.contains("assistant"));
    assert!(text(server.call(&json!({"name":"history_search","arguments":{"query":"walrus"}}))).contains("walrus"));
    let shown = text(server.call(&json!({"name":"history_show","arguments":{"turns":"1"}})));
    assert!(shown.contains("Cleaning pelicans") && shown.contains("Do the next work"), "{shown}");
    // Crew role segments have no native file for ingest or trash to touch.
    let (path, source): (String, String) = store.conn.query_row("SELECT transcript_path,source FROM segments WHERE id=?1", [&seg], |r| Ok((r.get(0)?, r.get(1)?)))?;
    assert_eq!((path.as_str(), source.as_str()), ("", "crew"));
    assert!(crate::trash::native_files(&store, engine.id())?.is_empty());
    let native = store.upsert_segment(&crate::store::SegmentUpsert { agent: crate::model::AgentKind::Claude, native_id: "native1",
        transcript_path: "/native1.jsonl", cwd: "/w", meta: &Default::default() })?;
    assert!(store.attach_segment(&native, &session).is_err());
    Ok(())
}

#[test]
fn delta_only_turn_is_recorded_once_with_the_final_text() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![vec![delta("Use the "), delta("fixture."), message("Use the fixture.")]]),
    ].into()))?;
    let mut engine = fixture.create(off())?;
    drive(&mut engine)?;
    let store = fixture.store()?;
    let session = role_session(&store, engine.id(), Role::Coordinator)?;
    let texts: Vec<String> = store.conn.prepare("SELECT i.text FROM items i JOIN segments s ON s.id=i.segment_id WHERE s.session_id=?1 AND i.kind='assistant'")?
        .query_map([&session], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    assert_eq!(texts, ["Use the fixture."]);
    Ok(())
}

#[test]
fn respawned_role_gets_a_seed_and_the_first_turn_does_not() -> Result<()> {
    let script: Script = Script([
        (Role::Coordinator, vec![vec![assign(Role::Planner)], plan_summary(), vec![assign(Role::Executor)], vec![message("Accepted.")]]),
        (Role::Planner, vec![vec![call("crew_submit_plan", task())]]),
        (Role::Executor, vec![vec![delta("First pass"), write("sample", "first"), done()], vec![write("sample", "fixed"), done()]]),
        (Role::Tester, vec![vec![test("fail")], vec![write("tests/sample", "test fixture"), test("pass")]]),
        (Role::Reviewer, vec![vec![call("crew_diff", json!({"task":1})), review("pass")]]),
    ].into());
    let fixture = Fixture::new(script.clone())?;
    let (source, seen) = spy(&script, BTreeMap::new());
    let mut engine = Engine::create(fixture.store()?, fixture.paths.clone(), CrewConfig::default(), source, NewCrew {
        title: "Spy", goal: "Update the sample", folder: &fixture.folder, preset: "default", extra: &[], bypass_confirmation: None,
    })?;
    approve_plan(&mut engine, &fixture)?;
    // Stop once the Executor has finished its first turn, as a frag restart would.
    for _ in 0..200 {
        engine.step()?;
        let status: String = fixture.store()?.conn.query_row("SELECT status FROM crew_roles WHERE session_id=?1 AND role='tester'", [engine.id()], |r| r.get(0))?;
        if seen.lock().unwrap().iter().any(|t| t.role == Role::Tester) && status == "running" {
            break;
        }
    }
    let id = engine.id().to_owned();
    drop(engine);
    let first = seen.lock().unwrap().iter().find(|t| t.role == Role::Executor).cloned().unwrap();
    assert!(!first.text.contains("Context from your earlier work"), "{}", first.text);
    assert!(first.text.starts_with("Do the next work"));
    // Restart: the cursors resume where the saved crew was; the Executor's second turn is seeded.
    let skip = BTreeMap::from([(Role::Coordinator, 3), (Role::Planner, 1), (Role::Executor, 1), (Role::Tester, 0)]);
    let (source, seen) = spy(&script, skip);
    let mut engine = Engine::restore(fixture.store()?, fixture.paths.clone(), &id, source)?;
    drive(&mut engine)?;
    let again = seen.lock().unwrap().iter().find(|t| t.role == Role::Executor).cloned().unwrap();
    assert!(again.text.starts_with("Context from your earlier work"), "{}", again.text);
    assert!(again.text.contains("First pass") && again.text.contains("Goal: Update the sample"), "{}", again.text);
    assert!(again.text.contains("=== Current assignment ===\nFix the tester findings for task 1"));
    assert!(again.text.len() < transcript::SEED_BUDGET + 100);
    assert!(!again.text.contains("omitted"));
    Ok(())
}

#[test]
fn seed_trims_oldest_turns_under_the_budget_and_says_so() -> Result<()> {
    let fixture = Fixture::new(Script::default())?;
    let engine = fixture.create(off())?;
    let store = fixture.store()?;
    let sid = engine.id().to_owned();
    for n in 0..12 {
        let key = format!("k{n}");
        transcript::user(&store.conn, &sid, Role::Executor, &key, &format!("Step {n}"))?;
        transcript::record(&store.conn, &sid, Role::Executor, &key, &DriverEvent::Message(format!("Outcome {n} {}", "w".repeat(3_000))))?;
    }
    transcript::user(&store.conn, &sid, Role::Executor, "now", "Current step")?;
    let seed = transcript::seed(&store.conn, &sid, Role::Executor, "now", "Card text", &["Decision A".into()], 6_000)?.unwrap();
    assert!(seed.len() <= 6_000, "{}", seed.len());
    assert!(seed.contains("Outcome 11") && seed.contains("Decision A") && seed.contains("Card text"));
    assert!(seed.contains("older turns omitted") && seed.contains("history_show"), "{}", &seed[..400]);
    assert!(seed.contains("t1:") && seed.contains("t12:"));
    assert!(!seed.contains("Current step"));
    assert!(transcript::seed(&store.conn, &sid, Role::Reviewer, "x", "c", &[], transcript::SEED_BUDGET)?.is_none());
    Ok(())
}

#[derive(Default)]
struct Stats {
    builds: Vec<(Role, crate::model::AgentKind)>,
    instructions: Vec<String>,
    bindings: BTreeMap<Role, (String, String)>,
    sends: Vec<TurnInput>,
    shutdowns: usize,
    approvals: Vec<Approvals>,
    models: Vec<(String, Option<String>)>,
    /// Native sessions the engine asked to resume; refused unless `can_resume`.
    resumes: Vec<(Role, String)>,
    can_resume: bool,
    fail_resume_on_poll: bool,
    catalog: Option<crate::live::ModelInfo>,
    built_specs: Vec<RoleConfig>,
    pass_shutdown: Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
}

type Shared = Arc<Mutex<Stats>>;

/// Builds script drivers that count builds, record every turn input and count shutdowns.
struct CountingFactory {
    script: Script,
    stats: Shared,
}

struct Counting(MockDriver, Shared, bool, bool);

impl Driver for Counting {
    fn send(&mut self, turn: TurnInput) -> Result<()> {
        self.2 = turn.text.starts_with("The crew is done. Review its work for shared memory");
        if !self.3 { self.1.lock().unwrap().sends.push(turn.clone()); }
        self.0.send(turn)
    }
    fn steer(&mut self, text: &str) -> Result<bool> { self.0.steer(text) }
    fn interrupt(&mut self) -> Result<()> { self.0.interrupt() }
    fn answer(&mut self, id: RequestId, answer: Answer) -> Result<()> { self.0.answer(id, answer) }
    fn set_model(&mut self, model: &str, effort: Option<&str>) -> Result<Applied> {
        self.1.lock().unwrap().models.push((model.into(), effort.map(String::from)));
        self.0.set_model(model, effort)
    }
    fn native_id(&self) -> Option<&str> { self.0.native_id() }
    fn poll(&mut self) -> Result<Option<DriverEvent>> { self.0.poll() }
    fn shutdown(self: Box<Self>) -> Result<()> {
        let mut stats = self.1.lock().unwrap_or_else(|e| e.into_inner());
        stats.shutdowns += 1;
        if self.2 && let Some((closing, proceed)) = stats.pass_shutdown.take() {
            drop(stats);
            closing.send(())?;
            proceed.recv()?;
        }
        Ok(())
    }
}

impl DriverFactory for CountingFactory {
    fn models(&self, _: &Paths, _: AgentKind) -> std::sync::mpsc::Receiver<Vec<crate::live::ModelInfo>> {
        let (send, receive) = std::sync::mpsc::channel();
        if let Some(model) = self.stats.lock().unwrap().catalog.clone() { send.send(vec![model]).unwrap(); }
        receive
    }

    fn build(&self, role: Role, spec: &RoleConfig, approvals: Approvals, context: &super::driver::BuildContext<'_>) -> Result<Box<dyn Driver>> {
        let mut stats = self.stats.lock().unwrap();
        stats.resumes.extend(context.resume.map(|id| (role, id.to_owned())));
        anyhow::ensure!(context.resume.is_none() || stats.can_resume, "this agent cannot resume");
        stats.approvals.push(approvals);
        stats.bindings.insert(role, (context.frag_session.into(), context.driver_id.into()));
        // A new process continues the script where the earlier ones stopped.
        let cursor = stats.sends.iter().filter(|t| t.role == role).count();
        stats.builds.push((role, spec.agent));
        stats.built_specs.push(spec.clone());
        stats.instructions.push(context.instructions.into());
        let fail = context.resume.is_some() && stats.fail_resume_on_poll;
        let driver = if fail {
            let failed = Script([(role, vec![vec![DriverEvent::Exited { code: Some(1), error: Some("session missing".into()) }]])].into());
            MockDriver::from_script(&failed, role, 0)
        } else {
            MockDriver::from_script(&self.script, role, cursor)
        };
        Ok(Box::new(Counting(driver, self.stats.clone(), false, fail)))
    }
}

fn loop_script(coordinator: Vec<Vec<DriverEvent>>) -> Script {
    Script([
        (Role::Coordinator, coordinator),
        (Role::Planner, vec![vec![call("crew_submit_plan", task())]]),
        (Role::Executor, vec![vec![delta("First pass"), write("sample", "first"), done()], vec![write("sample", "fixed"), done()]]),
        (Role::Tester, vec![vec![test("fail")], vec![write("tests/sample", "test fixture"), test("pass")]]),
        (Role::Reviewer, vec![vec![call("crew_diff", json!({"task":1})), review("pass")]]),
    ].into())
}

fn counting_crew(fixture: &Fixture, script: &Script) -> Result<(Engine, Shared)> {
    let stats = Shared::default();
    let source = DriverSource::Real(Box::new(CountingFactory { script: script.clone(), stats: stats.clone() }));
    let config = CrewConfig { memory: Memory::Off, ..CrewConfig::default() };
    let engine = Engine::create(fixture.store()?, fixture.paths.clone(), config, source, NewCrew {
        title: "Live", goal: "Update the sample", folder: &fixture.folder, preset: "default", extra: &[], bypass_confirmation: None,
    })?;
    Ok((engine, stats))
}

fn seeded(turn: &TurnInput) -> bool { turn.text.starts_with("Context from your earlier work") }

fn count(stats: &Shared, role: Role) -> usize {
    stats.lock().unwrap().builds.iter().filter(|b| b.0 == role).count()
}

fn coordinator_sends(stats: &Shared) -> Vec<TurnInput> {
    stats.lock().unwrap().sends.iter().filter(|t| t.role == Role::Coordinator).cloned().collect()
}

#[test]
fn real_roles_keep_one_live_driver_and_later_turns_are_not_seeded() -> Result<()> {
    let script = standard_script();
    let fixture = Fixture::new(script.clone())?;
    let (mut engine, stats) = counting_crew(&fixture, &script)?;
    approve_plan(&mut engine, &fixture)?;
    drive(&mut engine)?;
    assert_eq!(db::crew(&fixture.store()?.conn, engine.id())?.status, "done");
    let sends = coordinator_sends(&stats);
    assert_eq!(sends.len(), 4);
    assert_eq!(count(&stats, Role::Coordinator), 1);
    assert_eq!(count(&stats, Role::Executor), 1);
    assert!(sends.iter().all(|t| !seeded(t)), "{sends:?}");
    // The crew finished: every live driver was shut down.
    let stats = stats.lock().unwrap();
    assert_eq!(stats.shutdowns, stats.builds.len());
    Ok(())
}

#[test]
fn exited_driver_is_respawned_with_a_seed() -> Result<()> {
    let script = loop_script(vec![vec![assign(Role::Planner)], vec![DriverEvent::Exited { code: Some(1), error: None }],
        plan_summary(), vec![assign(Role::Executor)], vec![message("Accepted.")]]);
    let fixture = Fixture::new(script.clone())?;
    let (mut engine, stats) = counting_crew(&fixture, &script)?;
    drive(&mut engine)?;
    assert_eq!(db::crew(&fixture.store()?.conn, engine.id())?.status, "paused");
    assert_eq!(count(&stats, Role::Coordinator), 1);
    assert_eq!(stats.lock().unwrap().shutdowns, 1, "only the exited coordinator is shut down; the others stay alive");
    engine.command(Command::Resume)?;
    approve_plan(&mut engine, &fixture)?;
    drive(&mut engine)?;
    assert_eq!(count(&stats, Role::Coordinator), 2);
    let sends = coordinator_sends(&stats);
    assert!(!seeded(&sends[0]) && !seeded(&sends[1]), "{sends:?}");
    assert!(seeded(&sends[2]), "{}", sends[2].text);
    assert!(!seeded(&sends[3]), "{}", sends[3].text);
    Ok(())
}

#[test]
fn continued_history_reaches_a_respawned_coordinator() -> Result<()> {
    let script = loop_script(vec![vec![assign(Role::Planner)], vec![DriverEvent::Exited { code: Some(1), error: None }],
        plan_summary(), vec![assign(Role::Executor)], vec![message("Accepted.")]]);
    let fixture = Fixture::new(script.clone())?;
    let (mut engine, stats) = counting_crew(&fixture, &script)?;
    engine.set_context("HISTORY-MARKER old pelican talk")?;
    drive(&mut engine)?;
    engine.command(Command::Resume)?;
    approve_plan(&mut engine, &fixture)?;
    drive(&mut engine)?;
    let sends = coordinator_sends(&stats);
    assert!(sends[0].text.starts_with("Background from the earlier session") && sends[0].text.contains("HISTORY-MARKER"), "{}", sends[0].text);
    assert!(!sends[1].text.contains("HISTORY-MARKER"), "a live process keeps it");
    assert!(sends[2].text.contains("HISTORY-MARKER") && seeded_or_background(&sends[2]), "{}", sends[2].text);
    Ok(())
}

fn seeded_or_background(turn: &TurnInput) -> bool {
    turn.text.starts_with("Background from the earlier session")
}

#[test]
fn agent_change_respawns_the_role_with_a_seed() -> Result<()> {
    let script = standard_script();
    let fixture = Fixture::new(script.clone())?;
    let (mut engine, stats) = counting_crew(&fixture, &script)?;
    approve_plan(&mut engine, &fixture)?;
    for _ in 0..200 {
        engine.step()?;
        if coordinator_sends(&stats).len() == 3 && db::crew(&fixture.store()?.conn, engine.id())?.runtime.contains("\"active\":null") {
            break;
        }
    }
    assert_eq!(count(&stats, Role::Coordinator), 1);
    engine.set_role_agent(Role::Coordinator, crate::model::AgentKind::Codex);
    drive(&mut engine)?;
    let sends = coordinator_sends(&stats);
    assert_eq!(count(&stats, Role::Coordinator), 2);
    assert_eq!(stats.lock().unwrap().builds.iter().rfind(|b| b.0 == Role::Coordinator).unwrap().1, crate::model::AgentKind::Codex);
    assert!(!seeded(&sends[0]) && !seeded(&sends[1]) && !seeded(&sends[2]) && seeded(&sends[3]), "{sends:?}");
    Ok(())
}

#[test]
fn stop_and_drop_shut_every_live_driver_down() -> Result<()> {
    let script = standard_script();
    let fixture = Fixture::new(script.clone())?;
    let (mut engine, stats) = counting_crew(&fixture, &script)?;
    for _ in 0..200 {
        engine.step()?;
        if count(&stats, Role::Planner) == 1 && coordinator_sends(&stats).len() == 2 {
            break;
        }
    }
    let live = stats.lock().unwrap().builds.len();
    assert!(live >= 2 && stats.lock().unwrap().shutdowns < live);
    engine.command(Command::Stop)?;
    assert_eq!(stats.lock().unwrap().shutdowns, live);
    drop(engine);
    let (mut engine, stats) = counting_crew(&fixture, &script)?;
    engine.step()?;
    engine.step()?;
    assert_eq!(stats.lock().unwrap().builds.len(), 1);
    drop(engine);
    assert_eq!(stats.lock().unwrap().shutdowns, 1);
    Ok(())
}

#[derive(clap::Parser)]
struct Parsed {
    #[command(subcommand)]
    cmd: super::cli::CrewCmd,
}

#[test]
fn cli_parses_every_user_subcommand() {
    use clap::Parser;
    let ok = |args: &[&str]| {
        let mut full = vec!["crew"];
        full.extend_from_slice(args);
        Parsed::try_parse_from(full).map(|p| p.cmd).map_err(|e| e.to_string())
    };
    assert!(ok(&["new", "--prompt", "goal", "--cwd", ".", "--approvals", "ask", "--changes", "off"]).is_ok());
    assert!(ok(&["show", "abc"]).is_ok());
    assert!(ok(&["log", "abc"]).is_ok());
    assert!(ok(&["run", "abc"]).is_ok());
    assert!(ok(&["message", "abc", "hello", "there"]).is_ok());
    assert!(ok(&["message", "abc"]).is_err());
    assert!(ok(&["answer", "abc", "7", "yes", "please"]).is_ok());
    assert!(ok(&["answer", "abc", "x", "yes"]).is_err());
    for mode in ["auto", "bypass", "ask"] {
        assert!(ok(&["approvals", "abc", mode]).is_ok(), "{mode}");
    }
    assert!(ok(&["approvals", "abc", "bypass", "--confirm", "bypass"]).is_ok());
    assert!(ok(&["approvals", "abc", "sometimes"]).is_err());
    for word in ["pause", "resume", "stop"] {
        assert!(ok(&[word, "abc"]).is_ok(), "{word}");
    }
    assert!(ok(&["undo", "abc", "3", "--confirm", "undo"]).is_ok());
    assert!(ok(&["undo", "abc", "3"]).is_err());
    for action in ["merge", "keep", "discard"] {
        assert!(ok(&["finish", "abc", action]).is_ok(), "{action}");
    }
    assert!(ok(&["finish", "abc", "burn"]).is_err());
    assert!(ok(&["frobnicate", "abc"]).is_err());
}

fn queue_user(fixture: &Fixture, id: &str, command: Command) -> Result<i64> {
    db::enqueue(&fixture.store()?.conn, id, Role::Coordinator, super::engine::USER_TURN, super::engine::USER_KIND, &command.to_wire(None))
}

fn inbox_status(fixture: &Fixture, id: &str, item: i64) -> Result<(String, Option<String>)> {
    db::inbox_result(&fixture.store()?.conn, id, item)
}

#[test]
fn crew_run_reports_the_stub_error_of_a_real_crew() -> Result<()> {
    let fixture = Fixture::new(Script::default())?;
    let engine = Engine::create(fixture.store()?, fixture.paths.clone(), off(), DriverSource::Real(Box::new(StubFactory)), NewCrew {
        title: "Real", goal: "Update the sample", folder: &fixture.folder, preset: "default", extra: &[], bypass_confirmation: None,
    })?;
    let id = engine.id().to_owned();
    assert_eq!(super::engine::foreground(engine, Command::Run)?, "paused");
    let paused = |fixture: &Fixture| -> Result<usize> {
        Ok(db::events(&fixture.store()?.conn, &id)?.iter().filter(|e| e.kind == "paused" && e.text.contains("not built yet")).count())
    };
    assert_eq!(paused(&fixture)?, 1);
    // `crew run` on the paused crew resumes it, hits the same error and pauses again.
    let engine = Engine::restore(fixture.store()?, fixture.paths.clone(), &id, DriverSource::Real(Box::new(StubFactory)))?;
    assert_eq!(super::engine::foreground(engine, Command::Resume)?, "paused");
    assert_eq!(paused(&fixture)?, 2);
    // Stop, then restart: the coordinator is queued again and the crew runs to the same pause.
    let engine = Engine::restore(fixture.store()?, fixture.paths.clone(), &id, DriverSource::Real(Box::new(StubFactory)))?;
    super::engine::apply_direct(engine, Command::Stop, None)?;
    assert_eq!(db::crew(&fixture.store()?.conn, &id)?.status, "stopped");
    let engine = Engine::restore(fixture.store()?, fixture.paths.clone(), &id, DriverSource::Real(Box::new(StubFactory)))?;
    assert_eq!(super::engine::foreground(engine, Command::Restart)?, "paused");
    assert_eq!(paused(&fixture)?, 3);
    Ok(())
}

#[test]
fn inbox_commands_reach_a_running_engine() -> Result<()> {
    let fixture = Fixture::new(Script::default())?;
    let mut engine = fixture.create(off())?;
    let id = engine.id().to_owned();
    let bad = queue_user(&fixture, &id, Command::Approvals(Approvals::Bypass, None))?;
    let approvals = queue_user(&fixture, &id, Command::Approvals(Approvals::Ask, None))?;
    let message = queue_user(&fixture, &id, Command::Message("@planner look at the tests".into()))?;
    let pause = queue_user(&fixture, &id, Command::Pause)?;
    engine.drain_user()?;
    let store = fixture.store()?;
    assert_eq!(db::crew(&store.conn, &id)?.approvals, "ask");
    assert_eq!(db::crew(&store.conn, &id)?.status, "paused");
    let events = db::events(&store.conn, &id)?;
    assert!(events.iter().any(|e| e.kind == "user" && e.text == "@planner look at the tests"));
    assert!(events.iter().any(|e| e.kind == "paused" && e.text == "Paused by user"));
    assert_eq!(db::current_pause(&store.conn, &id)?.unwrap().reason, "Paused by user");
    let (status, answer) = inbox_status(&fixture, &id, bad)?;
    assert_eq!(status, "rejected");
    assert!(answer.unwrap_or_default().contains("type bypass"));
    for item in [approvals, message, pause] {
        assert_eq!(inbox_status(&fixture, &id, item)?.0, "applied");
    }
    drop(engine);
    // The engine is gone: resume applies straight to the saved crew.
    let engine = fixture.restore(&id)?;
    assert_eq!(super::engine::apply_direct(engine, Command::Resume, None)?, "running");
    Ok(())
}

#[test]
fn stale_user_commands_are_cancelled_not_applied_by_the_next_engine() -> Result<()> {
    let fixture = Fixture::new(Script::default())?;
    let engine = fixture.create(off())?;
    let id = engine.id().to_owned();
    drop(engine);
    // Left by an engine that ended before it read them: a stop, and one a crash left half done.
    let stop = queue_user(&fixture, &id, Command::Stop)?;
    let half = queue_user(&fixture, &id, Command::Finish(super::changes::EndAction::Discard, Some("discard".into())))?;
    assert!(db::take_user(&fixture.store()?.conn, &id, half)?);
    let engine = fixture.restore(&id)?;
    let status = super::engine::foreground(engine, Command::Run)?;
    assert_ne!(status, "stopped");
    for item in [stop, half] {
        assert_eq!(inbox_status(&fixture, &id, item)?.0, "cancelled");
    }
    assert!(!db::events(&fixture.store()?.conn, &id)?.iter().any(|e| e.kind == "stopped" || e.kind == "branch_finished"));
    Ok(())
}

#[test]
fn a_taken_user_command_is_not_applied_twice() -> Result<()> {
    let fixture = Fixture::new(Script::default())?;
    let mut engine = fixture.create(off())?;
    let id = engine.id().to_owned();
    let item = queue_user(&fixture, &id, Command::Message("only once".into()))?;
    // An engine that took it and crashed before it resolved it.
    assert!(db::take_user(&fixture.store()?.conn, &id, item)?);
    engine.drain_user()?;
    assert!(!db::events(&fixture.store()?.conn, &id)?.iter().any(|e| e.text == "only once"));
    assert_eq!(inbox_status(&fixture, &id, item)?.0, "taken");
    Ok(())
}

#[test]
fn cli_cancels_a_command_the_engine_never_picked_up() -> Result<()> {
    let fixture = Fixture::new(Script::default())?;
    let engine = fixture.create(off())?;
    let id = engine.id().to_owned();
    let item = queue_user(&fixture, &id, Command::Stop)?;
    let store = fixture.store()?;
    let waited = super::cli::await_item(&store, &id, item, 2, std::time::Duration::from_millis(1))?;
    assert_eq!(waited, None);
    assert_eq!(inbox_status(&fixture, &id, item)?.0, "cancelled");
    // The command can no longer apply: a later drain finds nothing.
    let mut engine = engine;
    engine.drain_user()?;
    assert_eq!(db::crew(&store.conn, &id)?.status, "running");
    // An item the engine resolved is reported as it is.
    let item = queue_user(&fixture, &id, Command::Pause)?;
    engine.drain_user()?;
    assert_eq!(super::cli::await_item(&store, &id, item, 2, std::time::Duration::from_millis(1))?.as_deref(), Some("applied"));
    Ok(())
}

#[test]
fn answer_checks_the_request_it_is_meant_for() -> Result<()> {
    let fixture = Fixture::new(Script::default())?;
    let mut engine = fixture.create(off())?;
    assert!(engine.apply(Command::Answer("yes".into()), Some(99)).is_err());
    assert!(engine.apply(Command::Answer("yes".into()), None).is_err());
    Ok(())
}

struct BuildCount(SpyFactory, Arc<Mutex<usize>>);

impl DriverFactory for BuildCount {
    fn build(&self, role: Role, spec: &RoleConfig, approvals: Approvals, context: &super::driver::BuildContext<'_>) -> Result<Box<dyn Driver>> {
        *self.1.lock().unwrap() += 1;
        self.0.build(role, spec, approvals, context)
    }
}

#[test]
fn waiting_crew_keeps_its_drivers_and_takes_the_answer_from_the_inbox() -> Result<()> {
    let fixture = Fixture::new(Script::default())?;
    let outside = fixture.folder.parent().unwrap().join("late-edit");
    fs::write(&outside, "new\n")?;
    let script = Script([
        (Role::Coordinator, vec![direct(),
            vec![call("crew_ask_user", json!({"for":3,"question":"Confirm scope?"}))],
            vec![message("Accepted.")],
        ]),
        (Role::Executor, vec![
            vec![call("crew_ask", json!({"question":"Confirm scope?","scope":"sensitive"})),
                DriverEvent::ToolStart { id: "edit".into(), parent: None, name: "fileChange".into(), summary: "edit".into() },
                DriverEvent::ToolOutputDelta { id: "edit".into(), text: "streamed edit output".into() },
                DriverEvent::ToolEnd { id: "edit".into(), ok: true, summary: "completed edit".into() },
                DriverEvent::FileChange { tool_id: None, path: outside.to_string_lossy().into_owned(), added: 1, removed: 1,
                    patch: Some("@@ -1 +1 @@\n-old\n+new\n".into()), kind: Some(super::driver::PatchKind::Update) },
                DriverEvent::Usage { input: None, cache_read: Some(31), output: Some(7) },
                DriverEvent::Message("trailing words".into())],
            vec![done()],
        ]),
    ].into());
    let builds = Arc::new(Mutex::new(0));
    let factory = BuildCount(SpyFactory { script, skip: Mutex::new(BTreeMap::new()), seen: Seen::default() }, builds.clone());
    let cfg = CrewConfig { test: super::model::Check::Off, review: super::model::Check::Off,
        memory: Memory::Off, ..CrewConfig::default() };
    let engine = Engine::create(fixture.store()?, fixture.paths.clone(), cfg, DriverSource::Real(Box::new(factory)), NewCrew {
        title: "Wait", goal: "Update the sample", folder: &fixture.folder, preset: "default", extra: &[], bypass_confirmation: None,
    })?;
    let id = engine.id().to_owned();
    let runner = std::thread::spawn(move || super::engine::foreground(engine, Command::Run));
    let store = fixture.store()?;
    let mut waited = 0;
    while db::crew(&store.conn, &id)?.status != "waiting" {
        waited += 1;
        assert!(waited < 400, "crew never waited");
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let built = *builds.lock().unwrap();
    assert!(built >= 1);
    // Still waiting a moment later: the engine did not exit.
    std::thread::sleep(std::time::Duration::from_millis(600));
    assert!(!runner.is_finished());
    let item = queue_user(&fixture, &id, Command::Answer("Use sample only".into()))?;
    assert_eq!(runner.join().unwrap()?, "done");
    assert_eq!(inbox_status(&fixture, &id, item)?.0, "applied");
    assert_eq!(*builds.lock().unwrap(), built, "a driver was respawned");
    // The closed turn's trailing event was drained into its own transcript, not into the next turn.
    let store = fixture.store()?;
    let session = role_session(&store, &id, Role::Executor)?;
    let rows: Vec<(String, String)> = store.conn.prepare("SELECT COALESCE(i.text,''),i.source_ref FROM items i JOIN segments g ON g.id=i.segment_id
        WHERE g.session_id=?1 ORDER BY i.ord")?
        .query_map([&session], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    let events = db::events(&store.conn, &id)?;
    let first = events.iter().find(|e| e.kind == "turn" && e.role == Some(Role::Executor)).unwrap();
    let reports = events.iter().filter(|e| e.kind == "turn_usage" && e.parent_id == Some(first.id)).collect::<Vec<_>>();
    assert_eq!(reports.len(), 2);
    assert_eq!(reports[1].payload["reason"], "execute");
    assert_eq!(reports[1].payload["cache_read"], 31);
    assert_eq!(runtime(&fixture, &id)?["tokens"], 7);
    let trailing = rows.iter().find(|r| r.0 == "trailing words").unwrap_or_else(|| panic!("drained message missing: {rows:?}"));
    // ...and it sits before the next turn's prompt, under the turn that produced it.
    let order: Vec<(String, i64)> = store.conn.prepare("SELECT i.kind||':'||COALESCE(i.text,''),i.turn FROM items i JOIN segments g ON g.id=i.segment_id
        WHERE g.session_id=?1 AND i.kind IN ('user','assistant') ORDER BY i.ord")?
        .query_map([&session], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
    let at = order.iter().position(|r| r.0 == "assistant:trailing words").unwrap();
    assert_eq!(order[at].1, 1, "{order:?}");
    assert!(order[..at].iter().filter(|r| r.0.starts_with("user:")).count() == 1, "{order:?}");
    let later: Vec<_> = rows.iter().filter(|r| r.1.split(':').next() != trailing.1.split(':').next()).collect();
    assert!(later.iter().all(|r| r.0 != "trailing words"), "{rows:?}");
    let tool_output: String = store.conn.query_row("SELECT tool_output FROM items WHERE tool_call_id='edit'", [], |row| row.get(0))?;
    assert_eq!(tool_output, "streamed edit output\ncompleted edit");
    let row = db::crew(&store.conn, &id)?;
    let mut tracker: super::changes::Tracker = serde_json::from_str(&row.tracker)?;
    tracker.undo(1, Some(&outside), "undo")?;
    assert_eq!(fs::read_to_string(outside)?, "old\n");
    Ok(())
}

#[test]
fn lowering_approvals_respawns_a_live_write_role_with_a_seed() -> Result<()> {
    let script = standard_script();
    let fixture = Fixture::new(script.clone())?;
    let stats = Shared::default();
    let source = DriverSource::Real(Box::new(CountingFactory { script: script.clone(), stats: stats.clone() }));
    let cfg = CrewConfig { approvals: Approvals::Bypass, ..CrewConfig::default() };
    let mut engine = Engine::create(fixture.store()?, fixture.paths.clone(), cfg, source, NewCrew {
        title: "Live", goal: "Update the sample", folder: &fixture.folder, preset: "default", extra: &[], bypass_confirmation: Some("bypass"),
    })?;
    approve_plan(&mut engine, &fixture)?;
    for _ in 0..200 {
        engine.step()?;
        if count(&stats, Role::Tester) == 1 {
            break;
        }
    }
    assert_eq!(count(&stats, Role::Executor), 1);
    engine.command(Command::Approvals(Approvals::Auto, None))?;
    drive(&mut engine)?;
    assert_eq!(count(&stats, Role::Executor), 2, "the bypass process kept running");
    let stats = stats.lock().unwrap();
    let executor: Vec<_> = stats.builds.iter().zip(&stats.approvals).filter(|(b, _)| b.0 == Role::Executor).map(|(_, a)| *a).collect();
    assert_eq!(executor, [Approvals::Bypass, Approvals::Auto]);
    let sends: Vec<_> = stats.sends.iter().filter(|t| t.role == Role::Executor).collect();
    assert!(!seeded(sends[0]) && seeded(sends[1]), "{sends:?}");
    Ok(())
}

struct Idle {
    events: std::collections::VecDeque<DriverEvent>,
    log: Arc<Mutex<Vec<String>>>,
}

impl Driver for Idle {
    fn send(&mut self, _: TurnInput) -> Result<()> { Ok(()) }
    fn steer(&mut self, _: &str) -> Result<bool> { Ok(false) }
    fn interrupt(&mut self) -> Result<()> {
        self.log.lock().unwrap().push("interrupt".into());
        self.events.push_back(DriverEvent::TurnDone { text: String::new(), structured: None });
        Ok(())
    }
    fn answer(&mut self, id: RequestId, answer: Answer) -> Result<()> {
        self.log.lock().unwrap().push(format!("answer {id} {answer:?}"));
        Ok(())
    }
    fn set_model(&mut self, _: &str, _: Option<&str>) -> Result<Applied> { Ok(Applied::NextTurn) }
    fn native_id(&self) -> Option<&str> { None }
    fn poll(&mut self) -> Result<Option<DriverEvent>> { Ok(self.events.pop_front()) }
    fn shutdown(self: Box<Self>) -> Result<()> { Ok(()) }
}

#[test]
fn drain_denies_permissions_interrupts_questions_and_honors_ctrl_c() -> Result<()> {
    let fixture = Fixture::new(Script::default())?;
    let engine = fixture.create(off())?;
    let store = fixture.store()?;
    let sid = engine.id().to_owned();
    transcript::user(&store.conn, &sid, Role::Executor, "k1", "Work")?;
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut driver = Idle { log: log.clone(), events: [
        DriverEvent::Permission { id: "p1".into(), description: "write x".into(), path: Some("x".into()), edit: None, scope_unknown: false, kind: None },
        DriverEvent::Question { id: "q1".into(), text: "which?".into(), options: vec![] },
    ].into() };
    let clean = super::engine::drain_driver(&store.conn, &sid, Role::Executor, &mut driver, "k1", &|| Ok(false), &mut |_| Ok(()))?;
    assert!(clean);
    assert_eq!(*log.lock().unwrap(), ["answer p1 Permission(false)", "interrupt"]);
    // Ctrl-C ends the drain at once and the driver does not count as finished.
    let mut driver = Idle { log: log.clone(), events: [delta("never read")].into() };
    assert!(!super::engine::drain_driver(&store.conn, &sid, Role::Executor, &mut driver, "k1", &|| Ok(true), &mut |_| Ok(()))?);
    assert_eq!(driver.events.len(), 1);
    Ok(())
}

#[test]
fn inbox_stop_and_pause_end_a_closed_turn_drain() -> Result<()> {
    for command in [Command::Pause, Command::Stop] {
        let fixture = Fixture::new(Script::default())?;
        let engine = fixture.create(off())?;
        let store = fixture.store()?;
        let sid = engine.id();
        transcript::user(&store.conn, sid, Role::Executor, "k1", "Work")?;
        let mut driver = Idle { log: Default::default(), events: [delta("last words")].into() };
        let check_count = std::cell::Cell::new(0);
        let mut observed = Vec::new();
        let clean = super::engine::drain_driver(&store.conn, sid, Role::Executor, &mut driver, "k1", &|| {
            let count = check_count.get() + 1;
            check_count.set(count);
            if count == 2 {
                db::enqueue(&store.conn, sid, Role::Coordinator, super::engine::USER_TURN,
                    super::engine::USER_KIND, &command.to_wire(None))?;
            }
            db::has_drain_interrupt(&store.conn, sid)
        }, &mut |event| {
            if let DriverEvent::Message(text) = event { observed.push(text.clone()); }
            Ok(())
        })?;
        assert!(!clean);
        assert_eq!(observed, ["last words"]);
        assert_eq!(db::user_commands(&store.conn, sid)?.len(), 1);
    }
    Ok(())
}

#[test]
fn deltas_are_buffered_until_something_else_is_recorded_and_the_cap_is_exact() -> Result<()> {
    let fixture = Fixture::new(Script::default())?;
    let engine = fixture.create(off())?;
    let store = fixture.store()?;
    let sid = engine.id().to_owned();
    transcript::user(&store.conn, &sid, Role::Executor, "k1", "Work")?;
    let seg = role_session(&store, &sid, Role::Executor)?;
    let items = |kind: &str| -> Result<Vec<String>> {
        Ok(store.conn.prepare("SELECT COALESCE(i.text,'') FROM items i JOIN segments g ON g.id=i.segment_id WHERE g.session_id=?1 AND i.kind=?2 ORDER BY i.ord")?
            .query_map([&seg, kind], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    };
    let mut buffer = transcript::Deltas::default();
    for part in ["one ", "two ", "three"] {
        transcript::buffered(&store.conn, &sid, Role::Executor, "k1", &delta(part), &mut buffer)?;
    }
    assert!(items("assistant")?.is_empty(), "deltas were written one by one");
    let tool = DriverEvent::ToolStart { id: "t".into(), parent: None, name: "Bash".into(), summary: "ls".into() };
    transcript::buffered(&store.conn, &sid, Role::Executor, "k1", &tool, &mut buffer)?;
    assert_eq!(items("assistant")?, ["one two three"]);
    // A huge stream stops at the cap exactly, also with multi-byte text.
    transcript::buffered(&store.conn, &sid, Role::Executor, "k1", &delta(&"é".repeat(70_000)), &mut buffer)?;
    transcript::buffered(&store.conn, &sid, Role::Executor, "k1", &delta(&"é".repeat(70_000)), &mut buffer)?;
    transcript::flush(&store.conn, &sid, &mut buffer)?;
    let texts = items("assistant")?;
    assert_eq!(texts.len(), 2);
    assert_eq!(texts[1].len(), 100_000);
    // Flushing again, or another delta run merging into the open item, never passes the cap.
    transcript::buffered(&store.conn, &sid, Role::Executor, "k1", &delta("more"), &mut buffer)?;
    transcript::flush(&store.conn, &sid, &mut buffer)?;
    assert_eq!(items("assistant")?[1].len(), 100_000);
    Ok(())
}

#[test]
fn seed_includes_what_the_current_turn_already_did() -> Result<()> {
    let fixture = Fixture::new(Script::default())?;
    let engine = fixture.create(off())?;
    let store = fixture.store()?;
    let sid = engine.id().to_owned();
    transcript::user(&store.conn, &sid, Role::Executor, "k1", "Work")?;
    assert!(transcript::seed(&store.conn, &sid, Role::Executor, "k1", "Card", &[], transcript::SEED_BUDGET)?.is_none());
    transcript::record(&store.conn, &sid, Role::Executor, "k1", &DriverEvent::ToolStart { id: "t".into(), parent: None, name: "Edit".into(), summary: "src/a.rs".into() })?;
    transcript::record(&store.conn, &sid, Role::Executor, "k1", &DriverEvent::Message("Edited a.rs".into()))?;
    let seed = transcript::seed(&store.conn, &sid, Role::Executor, "k1", "Card", &[], transcript::SEED_BUDGET)?.unwrap();
    assert!(seed.contains("Resumed after an interruption; check the current diff before redoing work"), "{seed}");
    assert!(seed.contains("Edit src/a.rs") && seed.contains("Assistant: Edited a.rs"), "{seed}");
    assert!(seed.ends_with("=== Current assignment ===\n"));
    Ok(())
}

#[test]
fn seed_stays_under_its_budget_with_a_huge_card_and_decisions() -> Result<()> {
    let fixture = Fixture::new(Script::default())?;
    let engine = fixture.create(off())?;
    let store = fixture.store()?;
    let sid = engine.id().to_owned();
    for n in 0..80 {
        let key = format!("k{n}");
        transcript::user(&store.conn, &sid, Role::Executor, &key, &format!("Step {n}"))?;
        transcript::record(&store.conn, &sid, Role::Executor, &key, &DriverEvent::Message(format!("Outcome {n} {}", "w".repeat(2_000))))?;
    }
    transcript::user(&store.conn, &sid, Role::Executor, "now", "Current")?;
    transcript::record(&store.conn, &sid, Role::Executor, "now", &DriverEvent::Message("did x ".repeat(2_000)))?;
    let card = "C".repeat(200_000);
    let decisions: Vec<String> = (0..30).map(|n| format!("decision {n} {}", "d".repeat(500))).collect();
    for budget in [transcript::SEED_BUDGET, 6_000] {
        let seed = transcript::seed(&store.conn, &sid, Role::Executor, "now", &card, &decisions, budget)?.unwrap();
        assert!(seed.len() <= budget, "{} > {budget}", seed.len());
        assert!(seed.contains("=== Current assignment ===") && seed.contains("history_show"));
    }
    Ok(())
}

#[test]
fn hosted_loop_pauses_the_crew_when_the_inbox_cannot_be_read() -> Result<()> {
    let script = Script([
        (Role::Coordinator, vec![vec![call("crew_ask_user", json!({"question":"Which way?"}))], vec![message("Accepted.")]]),
    ].into());
    let fixture = Fixture::new(script.clone())?;
    let (source, _) = spy(&script, BTreeMap::new());
    let mut engine = Engine::create(fixture.store()?, fixture.paths.clone(), off(), source, NewCrew {
        title: "Wait", goal: "Update the sample", folder: &fixture.folder, preset: "default", extra: &[], bypass_confirmation: None,
    })?;
    let id = engine.id().to_owned();
    for _ in 0..50 {
        if !engine.step()? { break; }
    }
    drop(engine);
    let (source, _) = spy(&script, BTreeMap::from([(Role::Coordinator, 1)]));
    let engine = Engine::restore(fixture.store()?, fixture.paths.clone(), &id, source)?;
    let hosted = super::engine::host(engine, Command::Run, Default::default(), None)?;
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(!hosted.job.is_finished());
    let store = fixture.store()?;
    let bad = db::enqueue(&store.conn, &id, Role::Coordinator, super::engine::USER_TURN, super::engine::USER_KIND,
        &Command::Pause.to_wire(None))?;
    store.conn.execute("UPDATE crew_inbox SET payload_json='not json' WHERE id=?1", [bad])?;
    assert_eq!(hosted.job.join().unwrap()?, "paused");
    assert_eq!(db::crew(&store.conn, &id)?.status, "paused");
    Ok(())
}

#[test]
fn run_on_a_waiting_crew_takes_the_answer_after_a_restart() -> Result<()> {
    let script = Script([
        (Role::Coordinator, vec![vec![call("crew_ask_user", json!({"question":"Which way?"}))], vec![message("Accepted.")]]),
    ].into());
    let fixture = Fixture::new(script.clone())?;
    let (source, _) = spy(&script, BTreeMap::new());
    let mut engine = Engine::create(fixture.store()?, fixture.paths.clone(), off(), source, NewCrew {
        title: "Wait", goal: "Update the sample", folder: &fixture.folder, preset: "default", extra: &[], bypass_confirmation: None,
    })?;
    let id = engine.id().to_owned();
    for _ in 0..50 {
        if !engine.step()? {
            break;
        }
    }
    assert_eq!(db::crew(&fixture.store()?.conn, &id)?.status, "waiting");
    // Ctrl-C on a waiting crew shut the drivers down; `crew run` starts a new engine on it.
    drop(engine);
    let (source, _) = spy(&script, BTreeMap::from([(Role::Coordinator, 1)]));
    let engine = Engine::restore(fixture.store()?, fixture.paths.clone(), &id, source)?;
    let runner = std::thread::spawn(move || super::engine::foreground(engine, Command::Run));
    std::thread::sleep(std::time::Duration::from_millis(600));
    assert!(!runner.is_finished(), "the engine left a waiting crew");
    let request: i64 = fixture.store()?.conn.query_row("SELECT id FROM crew_inbox WHERE session_id=?1 AND status='waiting'", [&id], |r| r.get(0))?;
    let answer = db::enqueue(&fixture.store()?.conn, &id, Role::Coordinator, super::engine::USER_TURN, super::engine::USER_KIND,
        &Command::Answer("Left".into()).to_wire(Some(request)))?;
    assert_eq!(runner.join().unwrap()?, "done");
    assert_eq!(inbox_status(&fixture, &id, answer)?.0, "applied");
    Ok(())
}

#[test]
fn claude_hook_waits_for_durable_preimage_and_denies_protected_paths() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![direct(), vec![message("Finished.")]]),
        (Role::Executor, vec![vec![done()]]),
    ].into()))?;
    let outside = fixture.folder.parent().unwrap().join("outside");
    fs::write(&outside, b"before")?;
    let mut engine = fixture.create(CrewConfig { test: super::model::Check::Off, review: super::model::Check::Off, ..CrewConfig::default() })?;
    let store = fixture.store()?;
    let scope = loop {
        assert!(engine.step()?);
        if let Ok(scope) = tools::Scope::bind(&store.conn, engine.id(), Role::Executor, None) { break scope; }
    };
    let (id, turn) = super::hook::enqueue(&store.conn, &scope, outside.to_str().unwrap())?;
    let (protected, _) = super::hook::enqueue(&store.conn, &scope, fixture.paths.config_dir.join("config.toml").to_str().unwrap())?;
    assert_eq!(db::inbox_result(&store.conn, engine.id(), id)?.0, "pending");
    engine.before_edits()?;
    super::hook::wait(&store.conn, &scope, id, &turn, std::time::Instant::now() + std::time::Duration::from_secs(1))?;
    assert_eq!(db::inbox_result(&store.conn, engine.id(), protected)?.0, "rejected");
    fs::write(&outside, b"after")?;
    drive(&mut engine)?;
    engine.apply(Command::Undo(1, Some(outside.clone()), "undo".into()), None)?;
    assert_eq!(fs::read(outside)?, b"before");
    Ok(())
}

#[test]
fn mcp_without_driver_variable_cannot_bind_to_real_crew() -> Result<()> {
    let fixture = Fixture::new(Script::default())?;
    let mut engine = Engine::create(fixture.store()?, fixture.paths.clone(), off(),
        DriverSource::Real(Box::new(StubFactory)), NewCrew {
            title: "Real crew", goal: "Reply", folder: &fixture.folder, preset: "default",
            extra: &[], bypass_confirmation: None,
        })?;
    engine.command(Command::Run)?;
    let store = fixture.store()?;
    let sid = engine.id();
    let session = role_session(&store, sid, Role::Coordinator)?;
    for driver in [None, Some("live-one")] {
        store.conn.execute("UPDATE crews SET runtime_json=json_set(runtime_json,'$.active',?2->'$') WHERE session_id=?1",
            rusqlite::params![sid, json!({"role":"coordinator","key":"now","driver_id":driver}).to_string()])?;
        let err = crate::mcp::bind_crew(&store.conn, Some(sid.into()), Some("coordinator".into()), Some(&session)).unwrap_err();
        assert!(err.to_string().contains("FRAG_CREW_DRIVER"));
    }
    Ok(())
}

#[test]
fn mcp_process_started_between_turns_can_call_on_the_next_turn() -> Result<()> {
    let fixture = Fixture::new(Script::default())?;
    let engine = fixture.create(off())?;
    let store = fixture.store()?;
    let sid = engine.id();
    let role = Role::Coordinator;
    let session = role_session(&store, sid, role)?;
    let live = tools::Scope::bind_driver(&store.conn, sid, role, &session, "live-one")?;
    assert!(live.call(&store.conn, "crew_status", &json!({})).is_err());
    let set = |key: &str, driver: &str| store.conn.execute(
        "UPDATE crews SET status='running',runtime_json=json_set(runtime_json,'$.active',?2->'$') WHERE session_id=?1",
        rusqlite::params![sid, json!({"role":"coordinator","key":key,"driver_id":driver}).to_string()]);
    set("next-turn", "live-one")?;
    live.call(&store.conn, "crew_status", &json!({}))?;
    assert_eq!(live.current_turn(&store.conn)?, "next-turn");
    set("replacement-turn", "live-two")?;
    assert!(live.check(&store.conn, &fixture.paths).is_err());
    Ok(())
}

#[test]
fn native_permission_cancellation_clears_the_waiting_crew() -> Result<()> {
    let fixture = Fixture::new(Script::default())?;
    let script = Script([
        (Role::Coordinator, vec![direct(), vec![message("Accepted.")]]),
        (Role::Executor, vec![vec![
            DriverEvent::Permission { id: "request".into(), description: "Edit".into(), path: None, edit: None, scope_unknown: false, kind: None },
            DriverEvent::Permission { id: "next".into(), description: "Second edit".into(), path: None, edit: None, scope_unknown: false, kind: None },
            DriverEvent::PermissionCancelled { id: "request".into() },
            done(),
        ]]),
    ].into());
    let (source, _) = spy(&script, BTreeMap::new());
    let mut engine = Engine::create(fixture.store()?, fixture.paths.clone(),
        CrewConfig { approvals: Approvals::Ask, ..off() }, source, NewCrew {
            title: "Real crew", goal: "Update the sample", folder: &fixture.folder, preset: "default",
            extra: &[], bypass_confirmation: None,
        })?;
    engine.command(Command::Run)?;
    let store = fixture.store()?;
    let sid = engine.id().to_owned();
    for _ in 0..10 {
        if db::crew(&store.conn, &sid)?.status == "waiting" { break; }
        assert!(engine.step()?);
    }
    assert_eq!(db::crew(&store.conn, &sid)?.status, "waiting");
    assert!(!engine.step()?);
    assert_eq!(db::crew(&store.conn, &sid)?.status, "waiting");
    assert!(engine.step()?);
    assert_eq!(db::crew(&store.conn, &sid)?.status, "running");
    assert!(engine.command(Command::Permission(true)).is_err());
    assert!(engine.step()?);
    assert_eq!(db::crew(&store.conn, &sid)?.status, "waiting");
    engine.command(Command::Permission(false))?;
    drive(&mut engine)?;
    assert_eq!(db::crew(&store.conn, &sid)?.status, "done");
    let statuses = store.conn.prepare("SELECT status FROM crew_inbox WHERE session_id=?1 AND kind='permission' ORDER BY id")?
        .query_map([&sid], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    assert_eq!(statuses, ["cancelled", "answered"]);
    Ok(())
}

#[test]
fn remembered_permission_is_exact_revalidates_symlinks_and_stays_out_of_runtime() -> Result<()> {
    use super::driver::PermissionEdit;
    let edit = || Some(PermissionEdit { tool: "Edit".into(), patch: Some("+line".into()), kind: Some(super::driver::PatchKind::Update), text_edit: None });
    let permission = |id: &str, path: &str, edit| DriverEvent::Permission {
        id: id.into(), description: "Edit".into(), path: Some(path.into()), edit, scope_unknown: false, kind: None,
    };
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![direct()]),
        (Role::Executor, vec![vec![
            permission("first", "sample", edit()),
            permission("repeat", "sample", edit()),
            permission("shell", "sample", None),
            permission("glob", "sam*", edit()),
            permission("directory", "dir", edit()),
            permission("symlink", "sample", edit()),
            done(),
        ]]),
    ].into()))?;
    fs::create_dir(fixture.folder.join("dir"))?;
    fs::write(fixture.folder.join("sample"), "original")?;
    let mut engine = fixture.create(CrewConfig { approvals: Approvals::Ask, ..off() })?;
    let sid = engine.id().to_owned();
    let wait = |engine: &mut Engine| -> Result<i64> {
        drive(engine)?;
        Ok(runtime(&fixture, &sid)?["waiting"]["Permission"]["id"].as_i64().unwrap())
    };
    let first = wait(&mut engine)?;
    assert!(engine.apply(Command::AlwaysPermission, None).is_err());
    assert!(engine.apply(Command::AlwaysPermission, Some(first - 1)).is_err());
    let command = Command::AlwaysPermission.to_wire(Some(first));
    let (command, request) = Command::from_wire(&command)?;
    engine.apply(command, request)?;
    let shell = wait(&mut engine)?;
    assert_eq!(runtime(&fixture, &sid)?["waiting"]["Permission"]["request"], "shell");
    let events = db::events(&fixture.store()?.conn, &sid)?;
    assert_eq!(events.iter().filter(|event| event.kind == "permission_remembered").count(), 1);
    assert!(engine.apply(Command::AlwaysPermission, Some(shell)).is_err());
    engine.apply(Command::Permission(false), Some(shell))?;
    for request in ["glob", "directory"] {
        let id = wait(&mut engine)?;
        assert_eq!(runtime(&fixture, &sid)?["waiting"]["Permission"]["request"], request);
        assert!(engine.apply(Command::AlwaysPermission, Some(id)).is_err());
        engine.apply(Command::Permission(false), Some(id))?;
    }
    fs::rename(fixture.folder.join("sample"), fixture.folder.join("target"))?;
    std::os::unix::fs::symlink("target", fixture.folder.join("sample"))?;
    let symlink = wait(&mut engine)?;
    assert_eq!(runtime(&fixture, &sid)?["waiting"]["Permission"]["request"], "symlink");
    assert!(engine.apply(Command::AlwaysPermission, Some(symlink)).is_err());
    let persisted = runtime(&fixture, &sid)?;
    assert!(persisted.get("allowed_paths").is_none());
    engine.apply(Command::Permission(false), Some(symlink))?;
    drive(&mut engine)?;
    Ok(())
}

fn file_permission(id: &str, path: &str, kind: super::driver::PatchKind) -> DriverEvent {
    DriverEvent::Permission { id: id.into(), description: "File change".into(), path: Some(path.into()),
        edit: Some(super::driver::PermissionEdit { tool: "apply_patch".into(), patch: Some("+line".into()),
            kind: Some(kind), text_edit: None }), scope_unknown: false, kind: None }
}

fn wait_for_permission(fixture: &Fixture, engine: &mut Engine, request: &str) -> Result<i64> {
    let sid = engine.id().to_owned();
    for _ in 0..50 {
        let saved = runtime(fixture, &sid)?;
        if let Some(id) = saved["waiting"]["Permission"]["id"].as_i64() {
            assert_eq!(saved["waiting"]["Permission"]["request"], request);
            return Ok(id);
        }
        assert!(engine.step()?, "crew stopped before request {request}");
    }
    anyhow::bail!("missing permission request {request}")
}

fn changed_file(path: &str, tool: &str) -> DriverEvent {
    DriverEvent::FileChange { tool_id: Some(tool.into()), path: path.into(), added: 1, removed: 1, patch: None,
        kind: Some(super::driver::PatchKind::Update) }
}

fn remembered_edit_fixture(events: Vec<DriverEvent>) -> Result<(Fixture, Engine)> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![direct()]),
        (Role::Executor, vec![events]),
    ].into()))?;
    fs::write(fixture.folder.join("sample"), "original")?;
    let (source, _) = spy(&fixture.script, BTreeMap::new());
    let mut engine = Engine::create(fixture.store()?, fixture.paths.clone(),
        CrewConfig { approvals: Approvals::Ask, ..off() }, source, NewCrew {
            title: "Repeated saves", goal: "Update sample", folder: &fixture.folder, preset: "default",
            extra: &[], bypass_confirmation: None,
        })?;
    let id = wait_for_permission(&fixture, &mut engine, "first")?;
    engine.apply(Command::AlwaysPermission, Some(id))?;
    Ok((fixture, engine))
}

#[test]
fn remembered_edit_follows_two_atomic_saves_once_each() -> Result<()> {
    use super::driver::PatchKind::Update;
    let (fixture, mut engine) = remembered_edit_fixture(vec![
        file_permission("first", "sample", Update),
        DriverEvent::ToolEnd { id: "parallel".into(), ok: false, summary: "unrelated".into() },
        changed_file("sample", "edit"),
        file_permission("second", "sample", Update), changed_file("sample", "edit2"),
        changed_file("sample", "edit2"), file_permission("new request", "sample", Update),
    ])?;
    let file = fixture.folder.join("sample");
    let replace = || -> Result<()> {
        let tmp = fixture.folder.join("next");
        fs::write(&tmp, "saved")?;
        fs::rename(tmp, &file)?;
        Ok(())
    };
    replace()?;
    assert!(engine.step()?);
    assert!(engine.step()?);
    assert!(engine.step()?);
    assert!(runtime(&fixture, engine.id())?["waiting"].is_null(), "second edit should be automatic");
    replace()?;
    assert!(engine.step()?);
    replace()?;
    wait_for_permission(&fixture, &mut engine, "new request")?;
    let events = db::events(&fixture.store()?.conn, engine.id())?;
    assert_eq!(events.iter().filter(|e| e.kind == "permission_remembered").count(), 1);
    Ok(())
}

#[test]
fn remembered_edit_tracks_overlapping_approvals_independently() -> Result<()> {
    use super::driver::PatchKind::Update;
    let (fixture, mut engine) = remembered_edit_fixture(vec![
        file_permission("first", "sample", Update), file_permission("second", "sample", Update),
        changed_file("sample", "edit"), changed_file("sample", "edit2"),
        file_permission("third", "sample", Update), file_permission("stop", "other", Update),
    ])?;
    assert!(engine.step()?);
    for name in ["one", "two"] {
        let tmp = fixture.folder.join(name);
        fs::write(&tmp, name)?;
        fs::rename(tmp, fixture.folder.join("sample"))?;
        assert!(engine.step()?);
    }
    wait_for_permission(&fixture, &mut engine, "stop")?;
    Ok(())
}

#[test]
fn remembered_edit_handles_atomic_fixture_writes() -> Result<()> {
    use super::driver::PatchKind::{Add, Update};
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![direct()]),
        (Role::Executor, vec![vec![
            file_permission("create", "sample", Add), write("sample", "created"),
            file_permission("second", "sample", Update), write("sample", "edited"),
            file_permission("third", "sample", Update), write("sample", "final"),
            file_permission("stop", "other", Add),
        ]]),
    ].into()))?;
    let mut engine = fixture.create(CrewConfig { approvals: Approvals::Ask, ..off() })?;
    let id = wait_for_permission(&fixture, &mut engine, "create")?;
    engine.apply(Command::AlwaysPermission, Some(id))?;
    wait_for_permission(&fixture, &mut engine, "stop")?;
    assert_eq!(fs::read_to_string(fixture.folder.join("sample"))?, "final");
    Ok(())
}

#[test]
fn remembered_edit_cannot_adopt_a_file_after_failure() -> Result<()> {
    use super::driver::PatchKind::Update;
    let (fixture, mut engine) = remembered_edit_fixture(vec![
        file_permission("first", "sample", Update),
        DriverEvent::ToolEnd { id: "edit".into(), ok: false, summary: "failed".into() },
        changed_file("sample", "edit"), file_permission("again", "sample", Update),
    ])?;
    let file = fixture.folder.join("sample");
    fs::rename(&file, fixture.folder.join("old"))?;
    fs::write(file, "other")?;
    wait_for_permission(&fixture, &mut engine, "again")?;
    Ok(())
}

#[test]
fn remembered_edit_cannot_adopt_another_tools_save() -> Result<()> {
    use super::driver::PatchKind::Update;
    let (fixture, mut engine) = remembered_edit_fixture(vec![
        file_permission("first", "sample", Update), changed_file("sample", "unrelated"),
        file_permission("again", "sample", Update),
    ])?;
    let file = fixture.folder.join("sample");
    fs::rename(&file, fixture.folder.join("old"))?;
    fs::write(file, "other")?;
    wait_for_permission(&fixture, &mut engine, "again")?;
    Ok(())
}

#[test]
fn remembered_edit_rechecks_file_links_at_completion() -> Result<()> {
    use super::driver::PatchKind::Update;
    for symlink in [false, true] {
        let (fixture, mut engine) = remembered_edit_fixture(vec![
            file_permission("first", "sample", Update), changed_file("sample", "edit"),
            file_permission("again", "sample", Update),
        ])?;
        let file = fixture.folder.join("sample");
        let other = fixture.folder.join("other");
        fs::rename(&file, &other)?;
        if symlink { std::os::unix::fs::symlink(other, file)?; }
        else { fs::hard_link(other, file)?; }
        wait_for_permission(&fixture, &mut engine, "again")?;
    }
    Ok(())
}

#[test]
fn remembered_edit_is_not_renewed_by_another_role() -> Result<()> {
    use super::driver::PatchKind::Update;
    let path = "tests/sample";
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![direct()]),
        (Role::Executor, vec![vec![file_permission("first", path, Update), changed_file(path, "edit"), done()],
            vec![file_permission("review", path, Update)]]),
        (Role::Tester, vec![vec![file_permission("test", path, Update), changed_file(path, "test"),
            call("crew_test", json!({"result":"fail","evidence":"failed","failures":["retry"]}))]]),
    ].into()))?;
    let file = fixture.folder.join(path);
    fs::write(&file, "old")?;
    let (source, _) = spy(&fixture.script, BTreeMap::new());
    let mut engine = Engine::create(fixture.store()?, fixture.paths.clone(),
        CrewConfig { changes: Changes::Snapshots, approvals: Approvals::Ask, test: Check::Always, ..off() }, source, NewCrew {
            title: "Role grants", goal: "Test sample", folder: &fixture.folder, preset: "default",
            extra: &[], bypass_confirmation: None,
        })?;
    let executor = db::crew(&fixture.store()?.conn, engine.id())?.roles[&Role::Executor].clone();
    engine.command(Command::SetRole(Role::Tester, executor))?;
    let id = wait_for_permission(&fixture, &mut engine, "first")?;
    engine.apply(Command::AlwaysPermission, Some(id))?;
    fs::write(&file, "executor")?;
    let id = wait_for_permission(&fixture, &mut engine, "test")?;
    engine.apply(Command::Permission(true), Some(id))?;
    fs::rename(&file, fixture.folder.join("old"))?;
    fs::write(&file, "updated")?;
    wait_for_permission(&fixture, &mut engine, "review")?;
    Ok(())
}

#[test]
fn remembered_file_choice_requires_the_same_dedicated_file() -> Result<()> {
    use super::driver::PatchKind;
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![direct()]),
        (Role::Executor, vec![vec![
            file_permission("first", "sample", PatchKind::Update),
            file_permission("next", "sample", PatchKind::Update),
            done(),
        ]]),
    ].into()))?;
    let file = fixture.folder.join("sample");
    fs::write(&file, "old")?;
    let mut engine = fixture.create(CrewConfig { approvals: Approvals::Ask, ..off() })?;
    let first = wait_for_permission(&fixture, &mut engine, "first")?;
    engine.apply(Command::AlwaysPermission, Some(first))?;
    fs::rename(&file, fixture.folder.join("saved"))?;
    fs::write(&file, "other")?;
    let next = wait_for_permission(&fixture, &mut engine, "next")?;
    fs::hard_link(&file, fixture.folder.join("alias"))?;
    assert!(engine.apply(Command::AlwaysPermission, Some(next)).is_err());
    Ok(())
}

#[test]
fn remembered_permission_cannot_grant_delete_rename_or_another_role() -> Result<()> {
    use super::driver::PatchKind;
    let path = "tests/sample";
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![direct()]),
        (Role::Executor, vec![vec![
            file_permission("remember", path, PatchKind::Add),
            write(path, "new test"),
            file_permission("delete", path, PatchKind::Delete),
            file_permission("rename", path, PatchKind::Move { destination: "tests/other".into() }),
            done(),
        ]]),
        (Role::Tester, vec![vec![file_permission("tester", path, PatchKind::Update)]]),
    ].into()))?;
    let mut engine = fixture.create(CrewConfig { changes: Changes::Snapshots, approvals: Approvals::Ask, test: Check::Auto, ..off() })?;
    let executor = db::crew(&fixture.store()?.conn, engine.id())?.roles[&Role::Executor].clone();
    engine.command(Command::SetRole(Role::Tester, executor))?;
    let id = wait_for_permission(&fixture, &mut engine, "remember")?;
    engine.apply(Command::AlwaysPermission, Some(id))?;
    for request in ["delete", "rename"] {
        let id = wait_for_permission(&fixture, &mut engine, request)?;
        assert!(engine.apply(Command::AlwaysPermission, Some(id)).is_err());
        engine.apply(Command::Permission(false), Some(id))?;
    }
    wait_for_permission(&fixture, &mut engine, "tester")?;
    assert_eq!(engine.active_role_key().unwrap().0, Role::Tester);
    Ok(())
}

#[test]
fn remembered_permission_cannot_grant_an_edit_for_a_replacement_agent() -> Result<()> {
    use super::driver::PatchKind;
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![direct()]),
        (Role::Executor, vec![vec![
            file_permission("remember", "sample", PatchKind::Add),
            DriverEvent::Exited { code: Some(1), error: None },
        ], vec![file_permission("new-agent", "sample", PatchKind::Update)]]),
    ].into()))?;
    let (source, _) = spy(&fixture.script, BTreeMap::new());
    let mut engine = Engine::create(fixture.store()?, fixture.paths.clone(),
        CrewConfig { approvals: Approvals::Ask, ..off() }, source, NewCrew {
            title: "Agent changed", goal: "Update sample", folder: &fixture.folder, preset: "default",
            extra: &[], bypass_confirmation: None,
        })?;
    let id = wait_for_permission(&fixture, &mut engine, "remember")?;
    engine.apply(Command::AlwaysPermission, Some(id))?;
    drive(&mut engine)?;
    let mut spec = db::crew(&fixture.store()?.conn, engine.id())?.roles[&Role::Executor].clone().unwrap();
    spec.agent = if spec.agent == AgentKind::Codex { AgentKind::Claude } else { AgentKind::Codex };
    engine.command(Command::SetRole(Role::Executor, Some(spec)))?;
    engine.command(Command::Resume)?;
    wait_for_permission(&fixture, &mut engine, "new-agent")?;
    Ok(())
}

#[test]
fn remembered_permission_rechecks_parent_identity_and_forgets_deleted_paths() -> Result<()> {
    use super::driver::PatchKind;
    let path = "tests/sample";
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![direct()]),
        (Role::Executor, vec![vec![
            file_permission("remember", path, PatchKind::Update),
            file_permission("parent-replaced", path, PatchKind::Update),
            file_permission("delete", path, PatchKind::Delete),
            DriverEvent::FileChange { tool_id: None, path: path.into(), added: 0, removed: 1, patch: None, kind: Some(PatchKind::Delete) },
            file_permission("after-delete", path, PatchKind::Add),
        ]]),
    ].into()))?;
    fs::write(fixture.folder.join(path), "original")?;
    let (source, _) = spy(&fixture.script, BTreeMap::new());
    let mut engine = Engine::create(fixture.store()?, fixture.paths.clone(),
        CrewConfig { approvals: Approvals::Ask, ..off() }, source, NewCrew {
            title: "Parent changed", goal: "Update sample", folder: &fixture.folder, preset: "default",
            extra: &[], bypass_confirmation: None,
        })?;
    let id = wait_for_permission(&fixture, &mut engine, "remember")?;
    engine.apply(Command::AlwaysPermission, Some(id))?;
    fs::rename(fixture.folder.join("tests"), fixture.folder.join("old-tests"))?;
    fs::create_dir(fixture.folder.join("tests"))?;
    fs::write(fixture.folder.join(path), "replacement")?;
    let id = wait_for_permission(&fixture, &mut engine, "parent-replaced")?;
    engine.apply(Command::AlwaysPermission, Some(id))?;
    let id = wait_for_permission(&fixture, &mut engine, "delete")?;
    engine.apply(Command::Permission(true), Some(id))?;
    // The path can be recreated before the provider reports completion.
    fs::remove_file(fixture.folder.join(path))?;
    fs::write(fixture.folder.join(path), "recreated")?;
    wait_for_permission(&fixture, &mut engine, "after-delete")?;
    Ok(())
}

#[test]
fn unknown_permission_scope_cannot_be_approved_through_engine_commands() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![direct()]),
        (Role::Executor, vec![vec![DriverEvent::Permission { id: "unknown".into(), description: "Edit".into(),
            path: None, edit: None, scope_unknown: true, kind: None }]]),
    ].into()))?;
    let mut engine = fixture.create(CrewConfig { approvals: Approvals::Ask, ..off() })?;
    let id = wait_for_permission(&fixture, &mut engine, "unknown")?;
    assert!(engine.apply(Command::Permission(true), Some(id)).is_err());
    assert!(engine.apply(Command::Answer("allow".into()), Some(id)).is_err());
    assert!(engine.apply(Command::AlwaysPermission, Some(id)).is_err());
    engine.apply(Command::Permission(false), Some(id))?;
    Ok(())
}

#[test]
fn restoring_an_orphaned_native_permission_restarts_only_after_resume() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![direct()]),
        (Role::Executor, vec![vec![file_permission("fresh", "sample", super::driver::PatchKind::Add)]]),
    ].into()))?;
    let (source, _) = spy(&fixture.script, BTreeMap::new());
    let mut original = Engine::create(fixture.store()?, fixture.paths.clone(),
        CrewConfig { approvals: Approvals::Ask, ..off() }, source, NewCrew {
            title: "Lost process", goal: "Update sample", folder: &fixture.folder, preset: "default",
            extra: &[], bypass_confirmation: None,
        })?;
    let id = wait_for_permission(&fixture, &mut original, "fresh")?;
    let sid = original.id().to_owned();
    let (source, seen) = spy(&fixture.script, BTreeMap::new());
    let lock = crate::launch::ActiveSessionLock::try_acquire(&fixture.paths, &sid)?;
    let store = fixture.store()?;
    drop(Engine::restore(fixture.store()?, fixture.paths.clone(), &sid, source)?);
    assert_eq!(db::crew(&store.conn, &sid)?.status, "waiting");
    drop(original);
    drop(lock);

    let (source, seen_after) = spy(&fixture.script, BTreeMap::new());
    let mut engine = Engine::restore(fixture.store()?, fixture.paths.clone(), &sid, source)?;
    assert_eq!(db::crew(&store.conn, &sid)?.status, "paused");
    assert_eq!(db::inbox_result(&store.conn, &sid, id)?.0, "cancelled");
    assert!(engine.apply(Command::Permission(true), Some(id)).is_err());
    assert!(!engine.step()?);
    assert!(seen.lock().unwrap().is_empty() && seen_after.lock().unwrap().is_empty());
    let events = db::events(&store.conn, &sid)?;
    assert!(events.iter().any(|event| event.kind == "permission_cancelled" && event.text.contains("turn starts again")));
    assert!(!events.iter().any(|event| event.kind == "permission_answer"));
    engine.command(Command::Resume)?;
    let next = wait_for_permission(&fixture, &mut engine, "fresh")?;
    assert_ne!(id, next);
    assert_eq!(seen_after.lock().unwrap().len(), 1);
    Ok(())
}

#[test]
fn denying_a_file_permission_does_not_add_it_to_snapshots() -> Result<()> {
    use super::driver::PermissionEdit;
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![direct()]),
        (Role::Executor, vec![vec![DriverEvent::Permission {
            id: "denied".into(), description: "Edit".into(), path: Some("new-file".into()),
            scope_unknown: false, kind: None,
            edit: Some(PermissionEdit { tool: "Edit".into(), patch: Some("+line".into()), kind: Some(super::driver::PatchKind::Update), text_edit: None }),
        }, done()]]),
    ].into()))?;
    let mut engine = fixture.create(CrewConfig { changes: Changes::Snapshots, approvals: Approvals::Ask, ..off() })?;
    drive(&mut engine)?;
    let sid = engine.id().to_owned();
    assert_eq!(runtime(&fixture, &sid)?["waiting"]["Permission"]["remember_path"], true);
    engine.command(Command::Permission(false))?;
    drive(&mut engine)?;
    let tracker = db::crew(&fixture.store()?.conn, &sid)?.tracker;
    let tracker: serde_json::Value = serde_json::from_str(&tracker)?;
    assert_eq!(tracker["explicit"], json!([]));
    Ok(())
}

#[test]
fn picked_role_rejects_an_effort_after_a_queued_same_agent_model_change() -> Result<()> {
    let fixture = Fixture::new(Script::default())?;
    let mut engine = fixture.create(off())?;
    let sid = engine.id().to_owned();
    let original = db::crew(&fixture.store()?.conn, &sid)?.roles[&Role::Executor].clone().unwrap();
    let mut replacement = original.clone();
    replacement.model = "replacement".into();
    engine.command(Command::SetRole(Role::Executor, Some(replacement)))?;
    let mut picked = original.clone();
    picked.effort = "high".into();
    let wire = Command::PickedRole(Role::Executor, picked, Some(original)).to_wire(None);
    let (command, request) = Command::from_wire(&wire)?;
    assert!(engine.apply(command, request).is_err());
    assert_eq!(db::crew(&fixture.store()?.conn, &sid)?.roles[&Role::Executor].as_ref().unwrap().model, "replacement");
    Ok(())
}

#[test]
fn effort_pick_rejects_an_intervening_subagent_change() -> Result<()> {
    let fixture = Fixture::new(Script::default())?;
    let mut engine = fixture.create(off())?;
    let sid = engine.id().to_owned();
    let original = db::crew(&fixture.store()?.conn, &sid)?.roles[&Role::Executor].clone().unwrap();
    let mut picked = original.clone();
    picked.effort = "high".into();
    let wire = Command::PickedRole(Role::Executor, picked, Some(original.clone())).to_wire(None);
    let mut replacement = original;
    replacement.subagents = vec!["-".into()];
    engine.command(Command::SetRole(Role::Executor, Some(replacement.clone())))?;
    let (command, request) = Command::from_wire(&wire)?;
    assert!(engine.apply(command, request).is_err());
    assert_eq!(db::crew(&fixture.store()?.conn, &sid)?.roles[&Role::Executor], Some(replacement));
    Ok(())
}

// Phase 4 task 1: rate limits.

/// Reset time the tests report, in seconds; the engine keeps milliseconds.
const RESET_S: i64 = 1_000_000;
const RESET_MS: i64 = RESET_S * 1000;

fn limited_crew(fixture: &Fixture) -> Result<Engine> {
    let mut engine = fixture.create(off())?;
    engine.set_now(0);
    drive(&mut engine)?;
    assert_eq!(db::crew(&fixture.store()?.conn, engine.id())?.status, "paused");
    Ok(engine)
}

fn limit_fixture(reset: Option<i64>) -> Result<Fixture> {
    Fixture::new(Script([(Role::Coordinator, vec![vec![DriverEvent::RateLimited { resets_at: reset }], vec![message("Finished")]])].into()))
}

fn texts(fixture: &Fixture, id: &str, kind: &str) -> Result<Vec<String>> {
    Ok(db::events(&fixture.store()?.conn, id)?.into_iter().filter(|e| e.kind == kind).map(|e| e.text).collect())
}

#[test]
fn rate_limit_resumes_by_itself_at_the_reset_plus_margin() -> Result<()> {
    let fixture = limit_fixture(Some(RESET_S))?;
    let mut engine = limited_crew(&fixture)?;
    assert!(texts(&fixture, engine.id(), "rate_limit")?[0].contains("until"));
    let due = RESET_MS + super::engine::RESUME_MARGIN_MS;
    assert_eq!(engine.next_resume(), Some(due));
    engine.set_now(due - 1);
    assert!(!engine.resume_if_due()?);
    assert_eq!(db::crew(&fixture.store()?.conn, engine.id())?.status, "paused");
    engine.set_now(due);
    assert!(engine.resume_if_due()?);
    assert_eq!(engine.next_resume(), None);
    assert_eq!(texts(&fixture, engine.id(), "resumed")?, ["Rate limit reset, resuming"]);
    drive(&mut engine)?;
    assert_eq!(db::crew(&fixture.store()?.conn, engine.id())?.status, "done");
    assert_eq!(texts(&fixture, engine.id(), "rate_limit")?.len(), 1, "the turn is not replayed");
    Ok(())
}

#[test]
fn unknown_reset_time_stays_paused_with_a_note_until_the_user_resumes() -> Result<()> {
    let fixture = limit_fixture(None)?;
    let mut engine = limited_crew(&fixture)?;
    assert!(texts(&fixture, engine.id(), "rate_limit")?[0].contains("reset time unknown"));
    assert_eq!(engine.next_resume(), None);
    engine.set_now(i64::MAX / 4);
    assert!(!engine.resume_if_due()?);
    engine.command(Command::Resume)?;
    drive(&mut engine)?;
    assert_eq!(db::crew(&fixture.store()?.conn, engine.id())?.status, "done");
    Ok(())
}

#[test]
fn a_user_stop_or_resume_cancels_the_automatic_resume() -> Result<()> {
    let fixture = limit_fixture(Some(RESET_S))?;
    let mut engine = limited_crew(&fixture)?;
    engine.command(Command::Stop)?;
    engine.set_now(RESET_MS * 2);
    assert_eq!(engine.next_resume(), None);
    assert!(!engine.resume_if_due()?);
    assert_eq!(db::crew(&fixture.store()?.conn, engine.id())?.status, "stopped");
    // A manual resume before the reset runs at once and forgets the limit.
    let fixture = limit_fixture(Some(RESET_S))?;
    let mut engine = limited_crew(&fixture)?;
    engine.command(Command::Resume)?;
    assert_eq!(engine.next_resume(), None);
    drive(&mut engine)?;
    assert_eq!(db::crew(&fixture.store()?.conn, engine.id())?.status, "done");
    Ok(())
}

#[test]
fn a_restarted_engine_resumes_a_crew_whose_reset_passed() -> Result<()> {
    let fixture = limit_fixture(Some(RESET_S))?;
    let engine = limited_crew(&fixture)?;
    let id = engine.id().to_owned();
    drop(engine);
    let mut engine = fixture.restore(&id)?;
    engine.set_now(RESET_MS);
    assert_eq!(engine.next_resume(), Some(RESET_MS + super::engine::RESUME_MARGIN_MS));
    assert!(!engine.resume_if_due()?, "the margin has not passed");
    engine.set_now(RESET_MS + super::engine::RESUME_MARGIN_MS + 1);
    assert!(engine.resume_if_due()?);
    drive(&mut engine)?;
    assert_eq!(db::crew(&fixture.store()?.conn, &id)?.status, "done");
    Ok(())
}

#[test]
fn a_hosted_engine_resumes_when_due_and_a_release_keeps_the_pause() -> Result<()> {
    let fixture = limit_fixture(Some(RESET_S))?;
    let engine = limited_crew(&fixture)?;
    let id = engine.id().to_owned();
    drop(engine);
    // Not due: the hosted engine waits, and a release ends it with the crew still paused and still scheduled.
    let mut engine = fixture.restore(&id)?;
    engine.set_now(0);
    let hosted = super::engine::host(engine, Command::Run, Default::default(), Some((Command::Release, None)))?;
    assert_eq!(hosted.job.join().unwrap()?, "paused");
    let row = db::crew(&fixture.store()?.conn, &id)?;
    assert_eq!(row.status, "paused");
    assert!(row.runtime.contains("\"limit_pause\":true"), "{}", row.runtime);
    // Due: the next engine resumes it and finishes the crew.
    let mut engine = fixture.restore(&id)?;
    engine.set_now(RESET_MS + super::engine::RESUME_MARGIN_MS);
    let hosted = super::engine::host(engine, Command::Run, Default::default(), None)?;
    assert_eq!(hosted.job.join().unwrap()?, "done");
    Ok(())
}

fn runtime(fixture: &Fixture, id: &str) -> Result<Value> {
    Ok(serde_json::from_str(&db::crew(&fixture.store()?.conn, id)?.runtime)?)
}

#[test]
fn a_rate_limit_stops_only_that_roles_work() -> Result<()> {
    let script = Script([
        (Role::Coordinator, vec![direct(), vec![message("noted")]]),
        (Role::Planner, vec![vec![call("crew_submit_plan", task())]]),
        (Role::Executor, vec![vec![DriverEvent::RateLimited { resets_at: Some(RESET_S) }], vec![write("sample", "x"), done()]]),
    ].into());
    let fixture = Fixture::new(script)?;
    let mut engine = fixture.create(off())?;
    engine.set_now(0);
    for _ in 0..50 {
        engine.step()?;
        if runtime(&fixture, engine.id())?["queue"][0]["role"] == "executor" { break; }
    }
    assert_eq!(runtime(&fixture, engine.id())?["queue"][0]["role"], "executor");
    engine.command(Command::Message("@planner look at the sample".into()))?;
    drive(&mut engine)?;
    let state = runtime(&fixture, engine.id())?;
    assert_eq!(state["status"], "paused");
    assert_eq!(state["limit_pause"], true);
    assert_eq!(state["limits"]["executor"], RESET_MS);
    let events = db::events(&fixture.store()?.conn, engine.id())?;
    let limit = events.iter().position(|e| e.kind == "rate_limit").unwrap();
    assert!(events[limit..].iter().any(|e| e.kind == "turn" && e.role == Some(Role::Planner)), "the planner ran after the limit");
    assert!(!events[limit..].iter().any(|e| e.kind == "turn" && e.role == Some(Role::Executor)));
    let status: String = fixture.store()?.conn.query_row("SELECT status FROM crew_roles WHERE session_id=?1 AND role='executor'",
        [engine.id()], |r| r.get(0))?;
    assert_eq!(status, "rate limit");
    // After the reset the executor gets its assignment again.
    engine.set_now(RESET_MS + super::engine::RESUME_MARGIN_MS);
    assert!(engine.resume_if_due()?);
    drive(&mut engine)?;
    assert!(db::events(&fixture.store()?.conn, engine.id())?.iter().any(|e| e.kind == "file_change"));
    Ok(())
}

#[test]
fn switching_the_agent_of_a_limited_role_resumes_the_crew() -> Result<()> {
    let fixture = limit_fixture(Some(RESET_S))?;
    let mut engine = limited_crew(&fixture)?;
    let mut spec = db::crew(&fixture.store()?.conn, engine.id())?.roles[&Role::Coordinator].clone().unwrap();
    spec.agent = crate::model::AgentKind::Codex;
    engine.command(Command::SetRole(Role::Coordinator, Some(spec)))?;
    assert_eq!(runtime(&fixture, engine.id())?["status"], "running");
    assert_eq!(engine.next_resume(), None);
    drive(&mut engine)?;
    assert_eq!(db::crew(&fixture.store()?.conn, engine.id())?.status, "done");
    Ok(())
}

#[test]
fn switching_the_model_of_a_limited_role_resumes_the_crew() -> Result<()> {
    let fixture = limit_fixture(None)?;
    let mut engine = limited_crew(&fixture)?;
    let mut spec = db::crew(&fixture.store()?.conn, engine.id())?.roles[&Role::Coordinator].clone().unwrap();
    // The same spec again is not a switch: the crew stays paused.
    engine.command(Command::SetRole(Role::Coordinator, Some(spec.clone())))?;
    assert_eq!(runtime(&fixture, engine.id())?["status"], "paused");
    spec.model = "another-model".into();
    engine.command(Command::SetRole(Role::Coordinator, Some(spec)))?;
    assert_eq!(runtime(&fixture, engine.id())?["status"], "running");
    drive(&mut engine)?;
    assert_eq!(db::crew(&fixture.store()?.conn, engine.id())?.status, "done");
    Ok(())
}

#[test]
fn a_new_model_starts_with_no_rate_limit_strikes() -> Result<()> {
    let fixture = limit_fixture(Some(RESET_S))?;
    let mut engine = limited_crew(&fixture)?;
    assert_eq!(runtime(&fixture, engine.id())?["limit_hits"]["coordinator"], 1);
    let mut spec = db::crew(&fixture.store()?.conn, engine.id())?.roles[&Role::Coordinator].clone().unwrap();
    spec.model = "another-model".into();
    engine.command(Command::SetRole(Role::Coordinator, Some(spec)))?;
    assert!(runtime(&fixture, engine.id())?["limit_hits"].get("coordinator").is_none());
    Ok(())
}

// Phase 4 task 2: mid-session changes.

fn coordinator_spec(fixture: &Fixture, id: &str) -> Result<RoleConfig> {
    Ok(db::crew(&fixture.store()?.conn, id)?.roles[&Role::Coordinator].clone().unwrap())
}

fn run_until_two_coordinator_turns(engine: &mut Engine, fixture: &Fixture, stats: &Shared) -> Result<()> {
    for _ in 0..200 {
        engine.step()?;
        if coordinator_sends(stats).len() == 2 && runtime(fixture, engine.id())?["active"].is_null() { return approve_plan(engine, fixture); }
    }
    anyhow::bail!("two coordinator turns never finished")
}

fn standard_script() -> Script {
    loop_script(vec![vec![assign(Role::Planner)], plan_summary(), vec![assign(Role::Executor)], vec![message("Accepted.")]])
}

#[test]
fn model_and_effort_change_reach_the_live_process_without_a_respawn() -> Result<()> {
    let script = standard_script();
    let fixture = Fixture::new(script.clone())?;
    let (mut engine, stats) = counting_crew(&fixture, &script)?;
    run_until_two_coordinator_turns(&mut engine, &fixture, &stats)?;
    let mut spec = coordinator_spec(&fixture, engine.id())?;
    spec.model = "next-model".into();
    spec.effort = "low".into();
    engine.command(Command::SetRole(Role::Coordinator, Some(spec)))?;
    let saved = coordinator_spec(&fixture, engine.id())?;
    assert_eq!((saved.model.as_str(), saved.effort.as_str()), ("next-model", "low"));
    drive(&mut engine)?;
    assert_eq!(count(&stats, Role::Coordinator), 1, "no respawn");
    assert_eq!(stats.lock().unwrap().models, [("next-model".to_owned(), Some("low".to_owned()))]);
    assert!(coordinator_sends(&stats).iter().all(|t| !seeded(t)));
    assert!(texts(&fixture, engine.id(), "role_changed")?.contains(&"Updated coordinator".to_owned()));
    Ok(())
}

#[test]
fn clearing_either_agy_override_respawns_the_role_with_a_seed() -> Result<()> {
    for clear_model in [true, false] {
        let script = standard_script();
        let fixture = Fixture::new(script.clone())?;
        let (mut engine, stats) = counting_crew(&fixture, &script)?;
        let mut spec = coordinator_spec(&fixture, engine.id())?;
        spec.agent = crate::model::AgentKind::Agy;
        spec.model = "gemini-4-hydrogen".into();
        spec.effort = "high".into();
        engine.command(Command::SetRole(Role::Coordinator, Some(spec.clone())))?;
        run_until_two_coordinator_turns(&mut engine, &fixture, &stats)?;
        assert_eq!(count(&stats, Role::Coordinator), 1);
        if clear_model { spec.model.clear(); } else { spec.effort.clear(); }
        engine.command(Command::SetRole(Role::Coordinator, Some(spec)))?;
        drive(&mut engine)?;
        assert_eq!(count(&stats, Role::Coordinator), 2);
        assert!(stats.lock().unwrap().models.is_empty());
        assert!(seeded(&coordinator_sends(&stats)[2]));
    }
    Ok(())
}

#[test]
fn agent_change_command_respawns_the_live_role_with_a_seed() -> Result<()> {
    let script = standard_script();
    let fixture = Fixture::new(script.clone())?;
    let (mut engine, stats) = counting_crew(&fixture, &script)?;
    run_until_two_coordinator_turns(&mut engine, &fixture, &stats)?;
    let shutdowns = stats.lock().unwrap().shutdowns;
    let mut spec = coordinator_spec(&fixture, engine.id())?;
    spec.agent = crate::model::AgentKind::Codex;
    engine.command(Command::SetRole(Role::Coordinator, Some(spec)))?;
    assert_eq!(coordinator_spec(&fixture, engine.id())?.agent, crate::model::AgentKind::Codex);
    drive(&mut engine)?;
    assert_eq!(count(&stats, Role::Coordinator), 2);
    assert_eq!(stats.lock().unwrap().builds.iter().rfind(|b| b.0 == Role::Coordinator).unwrap().1, crate::model::AgentKind::Codex);
    assert!(stats.lock().unwrap().shutdowns > shutdowns, "the old process is shut down");
    let sends = coordinator_sends(&stats);
    assert!(!seeded(&sends[0]) && !seeded(&sends[1]) && seeded(&sends[2]), "{sends:?}");
    Ok(())
}

#[test]
fn coordinator_and_executor_cannot_be_turned_off() -> Result<()> {
    let fixture = Fixture::new(Script::default())?;
    let mut engine = fixture.create(off())?;
    for role in [Role::Coordinator, Role::Executor] {
        let error = engine.command(Command::SetRole(role, None)).unwrap_err().to_string();
        assert!(error.contains("required"), "{error}");
        assert!(db::crew(&fixture.store()?.conn, engine.id())?.roles[&role].is_some());
    }
    Ok(())
}

#[test]
fn an_optional_role_turns_off_and_on_and_its_live_process_stops() -> Result<()> {
    let script = standard_script();
    let fixture = Fixture::new(script.clone())?;
    let (mut engine, stats) = counting_crew(&fixture, &script)?;
    for _ in 0..200 {
        engine.step()?;
        if count(&stats, Role::Planner) == 1 && coordinator_sends(&stats).len() == 2 { break; }
    }
    let live = stats.lock().unwrap().shutdowns;
    engine.command(Command::SetRole(Role::Planner, None))?;
    assert_eq!(stats.lock().unwrap().shutdowns, live + 1, "the planner process is shut down");
    let row = db::crew(&fixture.store()?.conn, engine.id())?;
    assert!(row.roles[&Role::Planner].is_none());
    let status: String = fixture.store()?.conn.query_row(
        "SELECT status FROM crew_roles WHERE session_id=?1 AND role='planner'", [engine.id()], |r| r.get(0))?;
    assert_eq!(status, "off");
    assert!(engine.command(Command::Message("@planner hello".into())).unwrap_err().to_string().contains("disabled"));
    let mut spec = coordinator_spec(&fixture, engine.id())?;
    spec.model = "planner-model".into();
    engine.command(Command::SetRole(Role::Planner, Some(spec)))?;
    let row = db::crew(&fixture.store()?.conn, engine.id())?;
    assert_eq!(row.roles[&Role::Planner].as_ref().unwrap().model, "planner-model");
    engine.command(Command::Message("@planner hello".into()))?;
    Ok(())
}

#[test]
fn turning_a_role_off_hands_its_queued_work_to_the_coordinator() -> Result<()> {
    let script = loop_script(vec![vec![message("first")], vec![message("second")]]);
    let fixture = Fixture::new(script.clone())?;
    let (mut engine, stats) = counting_crew(&fixture, &script)?;
    engine.command(Command::Message("@planner look at the sample".into()))?;
    assert_eq!(runtime(&fixture, engine.id())?["queue"][1]["role"], "planner");
    engine.command(Command::SetRole(Role::Planner, None))?;
    let queue = runtime(&fixture, engine.id())?["queue"].clone();
    assert!(queue.as_array().unwrap().iter().all(|a| a["role"] == "coordinator"), "{queue}");
    assert!(queue[1]["text"].as_str().unwrap().contains("look at the sample"));
    let handback = texts(&fixture, engine.id(), "handback")?;
    assert_eq!(handback.len(), 1);
    assert!(handback[0].contains("Planner") || handback[0].contains("planner"));
    drive(&mut engine)?;
    assert_eq!(count(&stats, Role::Planner), 0, "the planner never ran");
    let sends = coordinator_sends(&stats);
    assert_eq!(sends.len(), 2);
    assert!(sends[1].text.contains("turned planner off") && sends[1].text.contains("look at the sample"), "{}", sends[1].text);
    assert!(sends[0].text.contains("Decision: planner was turned off"), "{}", sends[0].text);
    assert!(!sends[1].text.contains("Decision: planner was turned off"), "{}", sends[1].text);
    Ok(())
}

#[test]
fn a_role_cannot_be_turned_off_while_it_works() -> Result<()> {
    let script = standard_script();
    let fixture = Fixture::new(script.clone())?;
    let (mut engine, _) = counting_crew(&fixture, &script)?;
    for _ in 0..200 {
        engine.step()?;
        if runtime(&fixture, engine.id())?["active"]["role"] == "planner" { break; }
    }
    assert_eq!(runtime(&fixture, engine.id())?["active"]["role"], "planner");
    let error = engine.command(Command::SetRole(Role::Planner, None)).unwrap_err().to_string();
    assert!(error.contains("working"), "{error}");
    assert!(db::crew(&fixture.store()?.conn, engine.id())?.roles[&Role::Planner].is_some());
    Ok(())
}

// Phase 4 review fixes: limit backoff, resume on a role change, gate holding, gate hand-back.

fn rate_limited(reset: Option<i64>) -> Vec<DriverEvent> {
    vec![DriverEvent::RateLimited { resets_at: reset }]
}

#[test]
fn a_reset_in_the_past_waits_with_a_doubling_backoff_and_then_gives_up() -> Result<()> {
    let mut turns = vec![rate_limited(Some(1)); 7];
    turns.push(vec![message("Finished")]);
    let fixture = Fixture::new(Script([(Role::Coordinator, turns)].into()))?;
    let mut engine = limited_crew(&fixture)?;
    let mut now = 0;
    for hit in 1..=5i64 {
        let wait = (60_000 * (1 << (hit - 1))).min(900_000);
        assert_eq!(engine.next_resume(), Some(now + wait), "hit {hit}");
        now += wait;
        engine.set_now(now - 1);
        assert!(!engine.resume_if_due()?, "not before the backoff ends");
        engine.set_now(now);
        assert!(engine.resume_if_due()?);
        drive(&mut engine)?;
    }
    assert_eq!(texts(&fixture, engine.id(), "rate_limit")?.len(), 6);
    assert_eq!(engine.next_resume(), None, "reset unknown after repeated hits");
    assert!(texts(&fixture, engine.id(), "rate_limit")?[5].contains("reset time unknown"));
    engine.set_now(i64::MAX / 4);
    assert!(!engine.resume_if_due()?);
    Ok(())
}

#[test]
fn a_finished_turn_resets_the_limit_hit_count() -> Result<()> {
    let fixture = limit_fixture(Some(1))?;
    let mut engine = limited_crew(&fixture)?;
    assert_eq!(runtime(&fixture, engine.id())?["limit_hits"]["coordinator"], 1);
    engine.set_now(60_000);
    assert!(engine.resume_if_due()?);
    drive(&mut engine)?;
    assert!(runtime(&fixture, engine.id())?["limit_hits"].get("coordinator").is_none());
    Ok(())
}

#[test]
fn a_role_change_resumes_when_any_queued_work_can_run() -> Result<()> {
    let script = Script([
        (Role::Coordinator, vec![direct(), vec![message("ok")]]),
        (Role::Planner, vec![rate_limited(Some(RESET_S))]),
        (Role::Executor, vec![rate_limited(Some(RESET_S))]),
    ].into());
    let fixture = Fixture::new(script)?;
    let mut engine = fixture.create(off())?;
    engine.set_now(0);
    engine.command(Command::Message("@planner look".into()))?;
    drive(&mut engine)?;
    let state = runtime(&fixture, engine.id())?;
    assert_eq!(state["status"], "paused");
    assert_eq!(state["limits"].as_object().unwrap().len(), 2, "{state}");
    engine.command(Command::SetRole(Role::Planner, None))?;
    let state = runtime(&fixture, engine.id())?;
    assert_eq!(state["status"], "running", "the Coordinator can run: {state}");
    assert_eq!(state["limit_pause"], false);
    assert!(state["limits"]["executor"].is_number(), "the Executor stays limited");
    Ok(())
}

#[test]
fn a_limited_check_gate_holds_the_next_tasks_work() -> Result<()> {
    let two = json!({"tasks":[
        {"title":"One","details_md":"","verify_md":"check one"},
        {"title":"Two","details_md":"","verify_md":"check two"}]});
    let script = Script([
        (Role::Coordinator, vec![vec![call("crew_set_tasks", two), assign(Role::Executor)], vec![assign(Role::Executor)]]),
        (Role::Executor, vec![vec![write("sample", "one"), done()], vec![write("other", "two"), done()]]),
        (Role::Tester, vec![rate_limited(Some(RESET_S)), vec![test("pass")]]),
        (Role::Reviewer, vec![vec![review("pass")]]),
    ].into());
    let fixture = Fixture::new(script)?;
    let mut engine = fixture.create(CrewConfig::default())?;
    engine.set_now(0);
    for _ in 0..50 {
        engine.step()?;
        if runtime(&fixture, engine.id())?["queue"][0]["role"] == "tester" { break; }
    }
    engine.command(Command::Message("go on".into()))?;
    drive(&mut engine)?;
    let events = db::events(&fixture.store()?.conn, engine.id())?;
    let executor_turns = events.iter().filter(|e| e.kind == "turn" && e.role == Some(Role::Executor)).count();
    assert_eq!(executor_turns, 1, "task 2 waits for task 1's tester");
    let state = runtime(&fixture, engine.id())?;
    assert_eq!(state["status"], "paused");
    assert_eq!(state["limit_pause"], true);
    assert_eq!(state["queue"].as_array().unwrap().len(), 2, "{state}");
    Ok(())
}

#[test]
fn turning_a_check_off_cancels_its_gate_and_hands_back_the_full_text() -> Result<()> {
    let script = Script([
        (Role::Coordinator, vec![direct(), vec![message("replanned")]]),
        (Role::Executor, vec![vec![write("sample", "one"), done()]]),
        (Role::Tester, vec![rate_limited(Some(RESET_S))]),
    ].into());
    let fixture = Fixture::new(script)?;
    let mut engine = fixture.create(CrewConfig::default())?;
    engine.set_now(0);
    drive(&mut engine)?;
    let state = runtime(&fixture, engine.id())?;
    assert_eq!(state["queue"][0]["role"], "tester", "{state}");
    let full = state["queue"][0]["text"].as_str().unwrap().to_owned();
    let tasks = db::tasks(&fixture.store()?.conn, engine.id())?;
    assert_eq!(tasks[0].status.to_string(), "testing");
    engine.command(Command::SetRole(Role::Tester, None))?;
    let tasks = db::tasks(&fixture.store()?.conn, engine.id())?;
    assert_eq!(tasks[0].status.to_string(), "running", "the gate is cancelled, not passed");
    let state = runtime(&fixture, engine.id())?;
    let text = state["queue"][0]["text"].as_str().unwrap();
    assert_eq!(state["queue"][0]["role"], "coordinator");
    assert!(text.contains("check of task 1 is cancelled") && text.ends_with(&full), "{text}");
    assert_eq!(state["status"], "running");
    Ok(())
}

#[test]
fn crew_ls_lists_active_crews_and_log_follow_stops_when_done() -> Result<()> {
    let fixture = Fixture::new(Script([(Role::Coordinator, vec![vec![message("Use the existing fixture.")]])].into()))?;
    let mut first = fixture.create(off())?;
    drive(&mut first)?;
    let second = fixture.create(off())?;
    let store = fixture.store()?;
    db::add_tasks(&store.conn, second.id(), &serde_json::from_value::<Vec<super::model::TaskInput>>(task()["tasks"].clone())?)?;
    let tasks = db::tasks(&store.conn, second.id())?;
    db::status(&store.conn, second.id(), tasks[0].id, TaskStatus::Running)?;
    store.conn.execute("UPDATE crews SET updated_at=updated_at+60000 WHERE session_id=?1", [second.id()])?;

    let crews = db::list(&store.conn, false)?;
    assert_eq!(crews.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), [second.id(), first.id()]);
    assert_eq!((crews[0].current_task.as_deref(), crews[0].tasks_done, crews[0].tasks_total), (Some("Update sample"), 0, 1));
    assert_eq!((crews[1].status.as_str(), crews[1].changes.as_str()), ("done", "off"));
    let text = super::cli::ls_text(&crews, crews[0].last_activity_at);
    assert!(text.lines().next().unwrap().contains("Update sample"), "{text}");

    store.set_status(first.id(), "archived")?;
    assert_eq!(db::list(&store.conn, false)?.len(), 1);
    let all = db::list(&store.conn, true)?;
    assert_eq!(all.len(), 2);
    assert!(super::cli::ls_text(&all, 0).contains("[archived]"));

    // The done crew: follow prints every event once and returns without being stopped.
    let mut out = Vec::new();
    super::cli::follow_until(&store, first.id(), &mut out, std::time::Duration::ZERO, || panic!("must not wait"))?;
    assert_eq!(String::from_utf8(out)?.lines().count(), db::events(&store.conn, first.id())?.len());
    // A crew that keeps running: follow waits until the stop flag (Ctrl-C).
    let polls = std::cell::Cell::new(0);
    let mut out = Vec::new();
    super::cli::follow_until(&store, second.id(), &mut out, std::time::Duration::ZERO, || { polls.set(polls.get() + 1); polls.get() > 2 })?;
    assert_eq!(polls.get(), 3);
    Ok(())
}

#[test]
fn moved_head_pauses_and_adopting_it_resumes_the_crew() -> Result<()> {
    use super::engine::HeadChoice;
    let fixture = Fixture::new(Script([(Role::Coordinator, vec![vec![message("Done.")]])].into()))?;
    let git = |args: &[&str]| -> Result<()> {
        let result = std::process::Command::new("git").args(["-c", "user.name=F", "-c", "user.email=f@example.invalid"])
            .args(args).current_dir(&fixture.folder).output()?;
        anyhow::ensure!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        Ok(())
    };
    git(&["init", "-q"])?;
    git(&["commit", "-q", "--allow-empty", "-m", "Base"])?;
    let mut engine = fixture.create(CrewConfig { changes: Changes::Git, ..off() })?;
    let sid = engine.id().to_owned();
    git(&["commit", "-q", "--allow-empty", "-m", "Mine"])?;
    assert!(!engine.step()?);
    assert_eq!(runtime(&fixture, &sid)?["head_moved"], true);
    assert!(engine.command(Command::Resume).is_err());
    assert!(engine.command(Command::ResumeWith("continue".into())).is_err());
    assert_eq!(runtime(&fixture, &sid)?["head_moved"], true);
    let pause = db::current_pause(&fixture.store()?.conn, &sid)?.unwrap().id;
    assert!(engine.command(Command::Head(HeadChoice::SwitchBack, pause)).is_err());
    assert!(engine.command(Command::Head(HeadChoice::Stop, pause - 1)).is_err());
    let wire = Command::Head(HeadChoice::Adopt, pause).to_wire(None);
    assert_eq!(wire["args"]["choice"], "adopt");
    assert_eq!(wire["args"]["pause"], pause);
    let (command, request) = Command::from_wire(&wire)?;
    engine.apply(command, request)?;
    for choice in [HeadChoice::Adopt, HeadChoice::SwitchBack, HeadChoice::Stop] {
        assert!(engine.command(Command::Head(choice, pause)).is_err());
    }
    assert_eq!(runtime(&fixture, &sid)?["head_moved"], false);
    drive(&mut engine)?;
    assert_eq!(db::crew(&fixture.store()?.conn, &sid)?.status, "done");
    Ok(())
}

#[test]
fn a_reset_during_a_head_pause_marks_the_head_rewritten() -> Result<()> {
    let fixture = Fixture::new(Script([(Role::Coordinator, vec![vec![message("Done.")]])].into()))?;
    let git = |args: &[&str]| -> Result<()> {
        let result = std::process::Command::new("git").args(["-c", "user.name=F", "-c", "user.email=f@example.invalid"])
            .args(args).current_dir(&fixture.folder).output()?;
        anyhow::ensure!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        Ok(())
    };
    git(&["init", "-q"])?;
    git(&["commit", "-q", "--allow-empty", "-m", "Base"])?;
    git(&["commit", "-q", "--allow-empty", "-m", "Crew tip"])?;
    let mut engine = fixture.create(CrewConfig { changes: Changes::Git, ..off() })?;
    let sid = engine.id().to_owned();
    git(&["commit", "-q", "--allow-empty", "-m", "Mine"])?;
    assert!(!engine.step()?);
    assert_eq!(runtime(&fixture, &sid)?["head_rewritten"], false);
    // While paused the user resets past the crew's tip: a resume attempt shows it, so the card
    // no longer offers adopting.
    git(&["reset", "-q", "--hard", "HEAD~2"])?;
    assert!(engine.command(Command::Resume).is_err());
    assert_eq!(runtime(&fixture, &sid)?["head_moved"], true);
    assert_eq!(runtime(&fixture, &sid)?["head_rewritten"], true);
    Ok(())
}

#[test]
fn a_crew_without_driver_events_pauses_as_stalled_and_resumes() -> Result<()> {
    let script = Script([(Role::Coordinator, vec![vec![DriverEvent::SleepMs { ms: 3_600_000 }, message("Late")]])].into());
    let fixture = Fixture::new(script)?;
    let mut engine = fixture.create(off())?;
    engine.set_now(1_000);
    assert!(engine.step()?);
    engine.set_now(1_000 + 9 * 60_000);
    assert!(engine.step()?, "nine minutes is not a stall yet");
    engine.set_now(1_000 + 10 * 60_000);
    assert!(!engine.step()?);
    let store = fixture.store()?;
    assert_eq!(db::crew(&store.conn, engine.id())?.status, "paused");
    let paused = db::events(&store.conn, engine.id())?.into_iter().rfind(|e| e.kind == "paused").unwrap();
    assert!(paused.text.starts_with("Stalled: no agent events for 10 min"), "{}", paused.text);
    assert_eq!(paused.payload["cause"], "stall");
    engine.command(Command::Resume)?;
    assert_eq!(db::crew(&store.conn, engine.id())?.status, "running");
    // The clock starts again after a resume; 0 turns detection off.
    assert!(engine.step()?);
    let script = Script([(Role::Coordinator, vec![vec![DriverEvent::SleepMs { ms: 3_600_000 }, message("Late")]])].into());
    let fixture = Fixture::new(script)?;
    let mut engine = fixture.create(CrewConfig { stall_minutes: 0, ..off() })?;
    engine.set_now(1_000);
    assert!(engine.step()?);
    engine.set_now(1_000 + 600 * 60_000);
    assert!(engine.step()?);
    Ok(())
}

/// Steps until the executor's turn is active; returns its key.
fn step_to_executor(engine: &mut Engine) -> Result<String> {
    for _ in 0..50 {
        assert!(engine.step()?);
        if let Some((Role::Executor, key)) = engine.active_role_key() {
            return Ok(key);
        }
    }
    anyhow::bail!("executor turn never started")
}

#[test]
fn an_open_tool_call_or_a_crew_tool_call_is_not_a_stall() -> Result<()> {
    // A long `cargo test`: tool_start, then no event for an hour.
    let bash = DriverEvent::ToolStart { id: "t".into(), parent: None, name: "Bash".into(), summary: "cargo test".into() };
    let script = Script([
        (Role::Coordinator, vec![direct(), vec![message("Accepted.")]]),
        (Role::Executor, vec![vec![bash, DriverEvent::SleepMs { ms: 3_600_000 }, done()]]),
    ].into());
    let fixture = Fixture::new(script)?;
    let mut engine = fixture.create(off())?;
    engine.set_now(1_000);
    step_to_executor(&mut engine)?;
    for _ in 0..3 { assert!(engine.step()?); }
    engine.set_now(1_000 + 60 * 60_000);
    assert!(engine.step()?, "an open tool call is not a stall");
    assert_eq!(db::crew(&fixture.store()?.conn, engine.id())?.status, "running");

    // No tool open: a frag MCP crew tool call of the role resets the clock; silence still pauses.
    let script = Script([
        (Role::Coordinator, vec![direct(), vec![message("Accepted.")]]),
        (Role::Executor, vec![vec![DriverEvent::SleepMs { ms: 3_600_000 }, done()]]),
    ].into());
    let fixture = Fixture::new(script)?;
    let mut engine = fixture.create(off())?;
    engine.set_now(1_000);
    let key = step_to_executor(&mut engine)?;
    assert!(engine.step()?);
    engine.set_now(1_000 + 9 * 60_000);
    assert!(engine.step()?);
    db::enqueue(&fixture.store()?.conn, engine.id(), Role::Executor, &key, "crew_note", &json!({}))?;
    engine.set_now(1_000 + 15 * 60_000);
    assert!(engine.step()?, "a crew tool call six minutes ago is life");
    engine.set_now(1_000 + 25 * 60_000);
    assert!(!engine.step()?, "ten silent minutes still pause");
    let paused = db::events(&fixture.store()?.conn, engine.id())?.into_iter().rfind(|e| e.kind == "paused").unwrap();
    assert_eq!(paused.payload["cause"], "stall");
    Ok(())
}

/// Steps a crew of `source` until its memory pass waits on a silent agent, at `now` = 1000.
fn step_to_silent_memory_pass(fixture: &Fixture, engine: &mut Engine) -> Result<()> {
    engine.set_now(1_000);
    while memory_passes(fixture, engine.id())? == 0 { assert!(engine.step()?); }
    for _ in 0..3 { assert!(engine.step()?); }
    Ok(())
}

#[test]
fn a_silent_memory_pass_ends_as_stalled_and_keeps_the_crew_done() -> Result<()> {
    let silent = || vec![DriverEvent::SleepMs { ms: 3_600_000 }, message("Late")];
    let fixture = memory_fixture(vec![message("Final summary")], silent())?;
    let mut engine = fixture.create(off())?;
    step_to_silent_memory_pass(&fixture, &mut engine)?;
    engine.set_now(1_000 + 9 * 60_000);
    assert!(engine.step()?, "nine minutes is not a stall yet");
    engine.set_now(1_000 + 10 * 60_000);
    assert!(!engine.step()?);
    let sid = engine.id().to_owned();
    let store = fixture.store()?;
    assert_eq!(db::crew(&store.conn, &sid)?.status, "done");
    assert!(runtime(&fixture, &sid)?["active"].is_null());
    let events = db::events(&store.conn, &sid)?;
    let errors: Vec<_> = events.iter().filter(|e| e.kind == "memory_error").map(|e| e.text.as_str()).collect();
    assert_eq!(errors, ["Memory pass stalled: no agent events for 10 min"]);
    assert!(!events.iter().any(|e| e.kind == "paused"));
    // The crew still takes work, and the ended pass does not run again.
    engine.command(Command::Message("Summarize".into()))?;
    drive(&mut engine)?;
    assert_eq!(memory_passes(&fixture, &sid)?, 1);

    // With stall detection off nothing bounds the pass.
    let fixture = memory_fixture(vec![message("Final summary")], silent())?;
    let mut engine = fixture.create(CrewConfig { stall_minutes: 0, ..off() })?;
    step_to_silent_memory_pass(&fixture, &mut engine)?;
    engine.set_now(1_000 + 600 * 60_000);
    assert!(engine.step()?);
    Ok(())
}

#[test]
fn an_open_tool_call_keeps_a_memory_pass_alive() -> Result<()> {
    let tool = DriverEvent::ToolStart { id: "t".into(), parent: None, name: "memory_query".into(), summary: "lessons".into() };
    let fixture = memory_fixture(vec![message("Final summary")], vec![tool, DriverEvent::SleepMs { ms: 3_600_000 }, message("Late")])?;
    let (mut engine, _) = real_memory_crew(&fixture)?;
    step_to_silent_memory_pass(&fixture, &mut engine)?;
    engine.set_now(1_000 + 60 * 60_000);
    assert!(engine.step()?, "an open tool call is not a stall");
    assert_eq!(runtime(&fixture, engine.id())?["active"]["memory_pass"], true);
    Ok(())
}

fn fresh_context_run(pct: u8) -> Result<(Vec<TurnInput>, Vec<String>)> {
    let context = DriverEvent::ContextUsage(ContextUsage::from_counts(Some(750), Some(1000)));
    let mut first = vec![context];
    first.extend(direct());
    let script = Script([
        (Role::Coordinator, vec![first, vec![message("Accepted.")]]),
        (Role::Executor, vec![vec![done()]]),
    ].into());
    let fixture = Fixture::new(script.clone())?;
    let (source, seen) = spy(&script, BTreeMap::new());
    let mut engine = Engine::create(fixture.store()?, fixture.paths.clone(), CrewConfig { fresh_context_pct: pct, memory: Memory::Off, ..off() }, source, NewCrew {
        title: "Fresh", goal: "Update the sample", folder: &fixture.folder, preset: "default", extra: &[], bypass_confirmation: None,
    })?;
    drive(&mut engine)?;
    let fresh = db::events(&fixture.store()?.conn, engine.id())?.into_iter().filter(|e| e.kind == "fresh_session").map(|e| e.text).collect();
    let turns = seen.lock().unwrap().iter().filter(|t| t.role == Role::Coordinator).cloned().collect();
    Ok((turns, fresh))
}

#[test]
fn a_role_past_the_context_threshold_starts_its_next_turn_fresh_with_a_seed() -> Result<()> {
    let (turns, fresh) = fresh_context_run(70)?;
    assert_eq!(turns.len(), 2, "{:#?}", turns.iter().map(|t| &t.text).collect::<Vec<_>>());
    assert!(turns[1].text.starts_with("Context from your earlier work"), "{}", turns[1].text);
    assert_eq!(fresh.len(), 1);
    assert!(fresh[0].starts_with("Context at 75% of the window"), "{}", fresh[0]);
    let (turns, fresh) = fresh_context_run(0)?;
    assert!(fresh.is_empty() && !turns[1].text.starts_with("Context from your earlier work"), "{}", turns[1].text);
    let (_, fresh) = fresh_context_run(80)?;
    assert!(fresh.is_empty());
    Ok(())
}

#[test]
fn review_only_starts_with_a_review_and_runs_only_picked_findings() -> Result<()> {
    let finding = |title: &str| json!({"title":title,"details_md":"Fix it","verify_md":"Check it"});
    let script = Script([
        (Role::Tester, vec![vec![call("crew_test", json!({"result":"fail","evidence":"1 failing","failures":["parse"]}))]]),
        (Role::Reviewer, vec![vec![call("crew_review", json!({"verdict":"fail","findings":["off by one","missing test"]}))]]),
        (Role::Coordinator, vec![
            vec![call("crew_set_tasks", json!({"tasks":[finding("Fix off by one"), finding("Add the test")]})), message("Two findings.")],
            vec![assign(Role::Executor)],
            vec![message("Fixed.")],
        ]),
        (Role::Executor, vec![vec![done()]]),
    ].into());
    let fixture = Fixture::new(script.clone())?;
    let cfg = CrewConfig { memory: Memory::Off, ..off() };
    let roles = cfg.preset("review-only")?;
    let mut engine = Engine::create_with_roles(fixture.store()?, fixture.paths.clone(), cfg, script, NewCrew {
        title: "Review", goal: "Review my changes", folder: &fixture.folder, preset: "review-only", extra: &[], bypass_confirmation: None,
    }, roles)?;
    let store = fixture.store()?;
    let tasks = db::tasks(&store.conn, engine.id())?;
    assert_eq!((tasks.len(), tasks[0].status), (1, TaskStatus::Testing));
    assert!(tasks[0].input.details_md.contains("Not a git repository"), "{}", tasks[0].input.details_md);
    drive(&mut engine)?;
    let status = |engine: &Engine| -> Result<Vec<TaskStatus>> { Ok(db::tasks(&store.conn, engine.id())?.into_iter().map(|t| t.status).collect()) };
    assert_eq!(status(&engine)?, [TaskStatus::Accepted, TaskStatus::Proposed, TaskStatus::Proposed]);
    assert_eq!(db::crew(&store.conn, engine.id())?.status, "done");
    let proposed = db::events(&store.conn, engine.id())?.into_iter().find(|e| e.kind == "proposed").unwrap();
    assert!(proposed.text.contains("2. Fix off by one\n3. Add the test") && proposed.text.ends_with("/fix 2 3"), "{}", proposed.text);
    assert!(engine.command(Command::RunTasks(vec![1], None)).is_err());
    // A failed pick drops its note: nothing reaches the Coordinator.
    assert!(engine.command(Command::RunTasks(vec![9], Some("keep the API".into()))).is_err());
    assert!(!db::events(&store.conn, engine.id())?.iter().any(|e| e.text.contains("keep the API")));
    engine.command(Command::RunTasks(vec![3], None))?;
    drive(&mut engine)?;
    assert_eq!(status(&engine)?, [TaskStatus::Accepted, TaskStatus::Proposed, TaskStatus::Accepted],
        "{:#?}", db::events(&store.conn, engine.id())?.iter().map(|e| (&e.kind, &e.text)).collect::<Vec<_>>());
    let wire = Command::RunTasks(vec![2, 3], None).to_wire(None);
    assert_eq!(wire["cmd"], "run_tasks");
    assert_eq!(wire, json!({"cmd":"run_tasks","args":{"tasks":[2, 3]},"request":null}));
    // The old inbox form (no note) still reads; a note round-trips.
    assert!(matches!(Command::from_wire(&wire)?, (Command::RunTasks(ids, None), None) if ids == [2, 3]));
    let wire = Command::RunTasks(vec![2], Some("keep it".into())).to_wire(Some(4));
    assert!(matches!(Command::from_wire(&wire)?, (Command::RunTasks(ids, Some(note)), Some(4)) if ids == [2] && note == "keep it"));
    Ok(())
}

#[test]
fn review_only_runs_a_user_request_queued_during_the_review() -> Result<()> {
    let task = |title: &str| json!({"title":title,"details_md":"Fix it","verify_md":"Check it"});
    let script = Script([
        (Role::Tester, vec![vec![call("crew_test", json!({"result":"pass","evidence":"ok"}))]]),
        (Role::Reviewer, vec![vec![call("crew_review", json!({"verdict":"fail","findings":["a"]}))]]),
        (Role::Coordinator, vec![
            // The review-report turn: its finding stays proposed.
            vec![call("crew_set_tasks", json!({"tasks":[task("Fix a")]})), message("One finding.")],
            // The user's request, queued while the review ran, runs normally.
            vec![call("crew_set_tasks", json!({"tasks":[task("Fix the README typo")]})), assign(Role::Executor)],
            vec![message("Fixed.")],
        ]),
        (Role::Executor, vec![vec![done()]]),
    ].into());
    let fixture = Fixture::new(script.clone())?;
    let cfg = CrewConfig { memory: Memory::Off, changes: Changes::Snapshots, ..off() };
    let roles = cfg.preset("review-only")?;
    let mut engine = Engine::create_with_roles(fixture.store()?, fixture.paths.clone(), cfg, script, NewCrew {
        title: "Review", goal: "Review my changes", folder: &fixture.folder, preset: "review-only", extra: &[], bypass_confirmation: None,
    }, roles)?;
    engine.command(Command::Message("fix the README typo".into()))?;
    drive(&mut engine)?;
    let store = fixture.store()?;
    let tasks = db::tasks(&store.conn, engine.id())?;
    assert_eq!(tasks.iter().map(|t| t.status).collect::<Vec<_>>(), [TaskStatus::Accepted, TaskStatus::Proposed, TaskStatus::Accepted],
        "{:#?}", db::events(&store.conn, engine.id())?.iter().map(|e| (&e.kind, &e.text)).collect::<Vec<_>>());
    assert!(tasks[0].after_ref.is_some(), "the accepted review task records its after ref for undo");
    Ok(())
}

#[test]
fn review_only_keeps_every_batch_proposed_until_the_user_picks() -> Result<()> {
    let finding = |title: &str| json!({"title":title,"details_md":"Fix it","verify_md":"Check it"});
    let script = Script([
        (Role::Tester, vec![vec![call("crew_test", json!({"result":"pass","evidence":"ok"}))]]),
        (Role::Reviewer, vec![vec![call("crew_review", json!({"verdict":"fail","findings":["a","b"]}))]]),
        (Role::Coordinator, vec![vec![
            call("crew_set_tasks", json!({"tasks":[finding("Fix a")]})),
            call("crew_set_tasks", json!({"tasks":[finding("Fix b")]})),
            // Only the user's pick makes a finding pending.
            call("crew_task", json!({"id":2,"status":"pending","note":"go"})),
            assign(Role::Executor), message("Two findings."),
        ]]),
    ].into());
    let fixture = Fixture::new(script.clone())?;
    let cfg = CrewConfig { memory: Memory::Off, changes: Changes::Snapshots, ..off() };
    let roles = cfg.preset("review-only")?;
    let mut engine = Engine::create_with_roles(fixture.store()?, fixture.paths.clone(), cfg, script, NewCrew {
        title: "Review", goal: "Review my changes", folder: &fixture.folder, preset: "review-only", extra: &[], bypass_confirmation: None,
    }, roles)?;
    let store = fixture.store()?;
    let tasks = db::tasks(&store.conn, engine.id())?;
    assert!(tasks[0].before_ref.is_some(), "the review task has an undo baseline");
    drive(&mut engine)?;
    let status: Vec<_> = db::tasks(&store.conn, engine.id())?.into_iter().map(|t| t.status).collect();
    assert_eq!(status, [TaskStatus::Accepted, TaskStatus::Proposed, TaskStatus::Proposed]);
    assert!(engine.drop_keeps_open_tools(Role::Coordinator, Role::Planner), "an idle role's drop keeps the turn's tools");
    assert!(!engine.drop_keeps_open_tools(Role::Coordinator, Role::Coordinator));
    Ok(())
}

#[test]
fn review_only_skips_the_memory_pass_while_findings_wait_for_a_pick() -> Result<()> {
    let finding = |title: &str| json!({"title":title,"details_md":"Fix it","verify_md":"Check it"});
    let script = Script([
        (Role::Tester, vec![vec![call("crew_test", json!({"result":"fail","evidence":"1 failing","failures":["parse"]}))]]),
        (Role::Reviewer, vec![vec![call("crew_review", json!({"verdict":"fail","findings":["off by one"]}))]]),
        (Role::Coordinator, vec![
            vec![call("crew_set_tasks", json!({"tasks":[finding("Fix off by one")]})), message("One finding.")],
            vec![assign(Role::Executor)],
            vec![message("Fixed.")],
            vec![message("Saved nothing")],
        ]),
        (Role::Executor, vec![vec![done()]]),
    ].into());
    let fixture = Fixture::new(script.clone())?;
    let cfg = off();
    assert_eq!(cfg.memory, Memory::Auto);
    let roles = cfg.preset("review-only")?;
    let mut engine = Engine::create_with_roles(fixture.store()?, fixture.paths.clone(), cfg, script, NewCrew {
        title: "Review", goal: "Review my changes", folder: &fixture.folder, preset: "review-only", extra: &[], bypass_confirmation: None,
    }, roles)?;
    let sid = engine.id().to_owned();
    drive(&mut engine)?;
    assert_eq!(db::crew(&fixture.store()?.conn, &sid)?.status, "done");
    assert_eq!(memory_passes(&fixture, &sid)?, 0, "no pass while a proposed task waits");
    engine.command(Command::RunTasks(vec![2], None))?;
    drive(&mut engine)?;
    assert_eq!(memory_passes(&fixture, &sid)?, 1, "one pass once the picked work is done");
    Ok(())
}

#[test]
fn review_only_on_a_dirty_git_tree_uses_snapshots_and_other_presets_refuse() -> Result<()> {
    let fixture = Fixture::new(Script::default())?;
    let git = |args: &[&str]| -> Result<String> {
        let out = std::process::Command::new("git").args(args).current_dir(&fixture.folder).output()?;
        anyhow::ensure!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        Ok(String::from_utf8(out.stdout)?.trim().to_owned())
    };
    git(&["init", "-q", "-b", "main"])?;
    fs::write(fixture.folder.join("a.txt"), "base")?;
    git(&["add", "."])?;
    git(&["-c", "user.name=F", "-c", "user.email=f@example.invalid", "commit", "-q", "-m", "Base"])?;
    fs::write(fixture.folder.join("a.txt"), "user edit")?;
    let cfg = CrewConfig { changes: Changes::Git, memory: Memory::Off, ..CrewConfig::default() };
    let request = |preset| NewCrew { title: "Review", goal: "Review my changes", folder: &fixture.folder, preset,
        extra: &[], bypass_confirmation: None };
    let error = Engine::create_with_roles(fixture.store()?, fixture.paths.clone(), cfg.clone(), Script::default(),
        request("default"), cfg.preset("default")?).err().ok_or_else(|| anyhow::anyhow!("default preset must refuse a dirty tree"))?;
    assert!(format!("{error:#}").contains("clean working tree"), "{error:#}");
    let engine = Engine::create_with_roles(fixture.store()?, fixture.paths.clone(), cfg.clone(), Script::default(),
        request("review-only"), cfg.preset("review-only")?)?;
    assert_eq!(engine.changes(), Changes::Snapshots);
    assert_eq!(db::crew(&fixture.store()?.conn, engine.id())?.changes, "snapshots");
        assert!(db::events(&fixture.store()?.conn, engine.id())?.iter().any(|e| e.text == super::engine::REVIEW_SNAPSHOTS));
    drop(engine);
    // A New Session form passes no goal: the same fallback applies and the crew opens idle.
    let engine = Engine::create_with_roles(fixture.store()?, fixture.paths.clone(), cfg.clone(), Script::default(),
        NewCrew { goal: "", ..request("review-only") }, cfg.preset("review-only")?)?;
    assert_eq!(engine.changes(), Changes::Snapshots);
    assert_eq!(db::crew(&fixture.store()?.conn, engine.id())?.status, "idle");
    assert_eq!(git(&["symbolic-ref", "--short", "HEAD"])?, "main");
    assert_eq!(fs::read_to_string(fixture.folder.join("a.txt"))?, "user edit");
    Ok(())
}

// Phase 13 R4E: proposed tasks stay the user's, review capture follows the Tester, stale limits.

fn review_crew(fixture: &Fixture, cfg: CrewConfig, roles: super::config::Roles) -> Result<Engine> {
    Engine::create_with_roles(fixture.store()?, fixture.paths.clone(), cfg, fixture.script.clone(), NewCrew {
        title: "Review", goal: "Review my changes", folder: &fixture.folder, preset: "review-only", extra: &[], bypass_confirmation: None,
    }, roles)
}

fn finding(title: &str) -> Value { json!({"title":title,"details_md":"Fix it","verify_md":"Check it"}) }

fn statuses(fixture: &Fixture, id: &str) -> Result<Vec<TaskStatus>> {
    Ok(db::tasks(&fixture.store()?.conn, id)?.into_iter().map(|t| t.status).collect())
}

fn rejected(fixture: &Fixture, id: &str) -> Result<Vec<String>> { texts(fixture, id, "tool_rejected") }

#[test]
fn the_coordinator_cannot_skip_and_restore_a_proposed_task() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Tester, vec![vec![test("pass")]]),
        (Role::Reviewer, vec![vec![call("crew_review", json!({"verdict":"fail","findings":["a"]}))]]),
        (Role::Coordinator, vec![vec![
            call("crew_set_tasks", json!({"tasks":[finding("Fix a")]})),
            call("crew_task", json!({"id":2,"status":"skipped","note":"later"})),
            call("crew_task", json!({"id":2,"status":"pending","note":"now"})),
            message("One finding."),
        ], vec![message("One finding.")]]),
    ].into()))?;
    let cfg = CrewConfig { memory: Memory::Off, changes: Changes::Snapshots, ..off() };
    let mut engine = review_crew(&fixture, cfg.clone(), cfg.preset("review-only")?)?;
    drive(&mut engine)?;
    assert_eq!(statuses(&fixture, engine.id())?, [TaskStatus::Accepted, TaskStatus::Proposed]);
    assert_eq!(rejected(&fixture, engine.id())?.iter().filter(|t| t.contains("the user picks")).count(), 2);
    Ok(())
}

#[test]
fn a_review_report_turn_cannot_hand_findings_to_the_planner() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Tester, vec![vec![test("pass")]]),
        (Role::Reviewer, vec![vec![call("crew_review", json!({"verdict":"fail","findings":["a"]}))]]),
        (Role::Coordinator, vec![vec![assign(Role::Planner), message("Planning.")], vec![message("No plan.")]]),
        (Role::Planner, vec![vec![call("crew_submit_plan", json!({"tasks":[finding("Fix a")]}))]]),
    ].into()))?;
    let cfg = CrewConfig { memory: Memory::Off, changes: Changes::Snapshots, ..off() };
    let mut roles = cfg.preset("review-only")?;
    roles.insert(Role::Planner, cfg.preset("default")?[&Role::Planner].clone());
    let mut engine = review_crew(&fixture, cfg, roles)?;
    drive(&mut engine)?;
    assert_eq!(statuses(&fixture, engine.id())?, [TaskStatus::Accepted]);
    assert!(rejected(&fixture, engine.id())?.iter().any(|t| t.contains("not a plan")));
    Ok(())
}

#[test]
fn a_restored_pre_upgrade_review_report_still_proposes() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Tester, vec![vec![test("pass")]]),
        (Role::Reviewer, vec![vec![call("crew_review", json!({"verdict":"fail","findings":["a"]}))]]),
        (Role::Coordinator, vec![
            vec![call("crew_set_tasks", json!({"tasks":[finding("Fix a")]})), assign(Role::Executor), message("One finding.")],
            vec![message("One finding.")],
        ]),
        (Role::Executor, vec![vec![done()]]),
    ].into()))?;
    let cfg = CrewConfig { memory: Memory::Off, changes: Changes::Snapshots, ..off() };
    let mut engine = review_crew(&fixture, cfg.clone(), cfg.preset("review-only")?)?;
    let sid = engine.id().to_owned();
    for _ in 0..50 {
        if runtime(&fixture, &sid)?["review"].is_null() && runtime(&fixture, &sid)?["active"].is_null() { break; }
        engine.step()?;
    }
    drop(engine);
    // A runtime saved before `Assignment::propose` existed has no such field.
    let mut saved = runtime(&fixture, &sid)?;
    assert_eq!((saved["propose"].clone(), saved["queue"][0]["role"].clone()), (json!(true), json!("coordinator")));
    saved["queue"].as_array_mut().unwrap().iter_mut().for_each(|a| { a.as_object_mut().unwrap().remove("propose"); });
    fixture.store()?.conn.execute("UPDATE crews SET runtime_json=?2 WHERE session_id=?1", rusqlite::params![sid, saved.to_string()])?;
    let mut engine = fixture.restore(&sid)?;
    drive(&mut engine)?;
    assert_eq!(statuses(&fixture, &sid)?, [TaskStatus::Accepted, TaskStatus::Proposed]);
    assert!(rejected(&fixture, &sid)?.iter().any(|t| t.contains("the user picks")));
    Ok(())
}

#[test]
fn a_review_without_a_tester_records_no_changes() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Reviewer, vec![vec![call("crew_review", json!({"verdict":"pass","findings":[]}))]]),
        (Role::Coordinator, vec![vec![message("No findings.")]]),
    ].into()))?;
    let cfg = CrewConfig { memory: Memory::Off, changes: Changes::Snapshots, test: super::model::Check::Off, ..off() };
    let mut engine = review_crew(&fixture, cfg.clone(), cfg.preset("review-only")?)?;
    fs::write(fixture.folder.join("user.txt"), "the user's edit")?;
    drive(&mut engine)?;
    let task = db::tasks(&fixture.store()?.conn, engine.id())?.remove(0);
    assert_eq!(task.status, TaskStatus::Accepted);
    assert!(task.before_ref.is_none() && task.after_ref.is_none(), "a read-only review has nothing to undo");
    Ok(())
}

#[test]
fn a_failed_review_capture_keeps_the_review_testing_until_it_succeeds() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Tester, vec![vec![test("pass")], vec![test("pass")], vec![test("pass")]]),
        (Role::Reviewer, vec![vec![call("crew_review", json!({"verdict":"pass","findings":[]}))]]),
        (Role::Coordinator, vec![vec![message("No findings.")]]),
    ].into()))?;
    let cfg = CrewConfig { memory: Memory::Off, changes: Changes::Snapshots, snapshot_max_files: 4, ..off() };
    let mut engine = review_crew(&fixture, cfg.clone(), cfg.preset("review-only")?)?;
    let sid = engine.id().to_owned();
    // The Tester's run grows the folder past the snapshot limit.
    for n in 0..6 { fs::write(fixture.folder.join(format!("out{n}.txt")), "x")?; }
    drive(&mut engine)?;
    assert_eq!(statuses(&fixture, &sid)?, [TaskStatus::Testing]);
    assert!(!runtime(&fixture, &sid)?["review"].is_null());
    assert!(db::tasks(&fixture.store()?.conn, &sid)?[0].after_ref.is_none());
    assert!(rejected(&fixture, &sid)?.iter().any(|t| t.contains("snapshot limit")));
    for n in 0..6 { fs::remove_file(fixture.folder.join(format!("out{n}.txt")))?; }
    engine.command(Command::Resume)?;
    drive(&mut engine)?;
    let task = db::tasks(&fixture.store()?.conn, &sid)?.remove(0);
    assert_eq!((task.status, task.after_ref.is_some()), (TaskStatus::Accepted, true));
    Ok(())
}

#[test]
fn a_late_rate_limit_from_a_switched_model_leaves_the_new_model_free() -> Result<()> {
    let fixture = Fixture::new(Script([(Role::Coordinator, vec![
        vec![DriverEvent::Message("Working".into()), DriverEvent::RateLimited { resets_at: Some(RESET_S) }],
        vec![message("Finished")],
    ])].into()))?;
    let mut engine = fixture.create(off())?;
    engine.set_now(0);
    engine.step()?;
    assert!(!runtime(&fixture, engine.id())?["active"].is_null());
    let mut spec = coordinator_spec(&fixture, engine.id())?;
    spec.model = "another-model".into();
    engine.command(Command::SetRole(Role::Coordinator, Some(spec)))?;
    drive(&mut engine)?;
    let state = runtime(&fixture, engine.id())?;
    assert!(state["limit_hits"].get("coordinator").is_none() && state["limits"].get("coordinator").is_none(), "{state}");
    assert_eq!(db::crew(&fixture.store()?.conn, engine.id())?.status, "done");
    Ok(())
}

#[test]
fn same_agent_restart_records_a_new_native_driver_boundary() -> Result<()> {
    let fixture = Fixture::new(Script([(Role::Coordinator, vec![
        vec![message("First turn")], vec![message("Second turn")],
    ])].into()))?;
    let mut engine = fixture.create(off())?;
    drive(&mut engine)?;
    let sid = engine.id().to_owned();
    drop(engine);
    let mut engine = fixture.restore(&sid)?;
    engine.command(Command::Message("Resume the crew".into()))?;
    drive(&mut engine)?;
    let events = db::events(&fixture.store()?.conn, &sid)?;
    let turns = events.iter().filter(|event| event.kind == "turn" && event.role == Some(Role::Coordinator))
        .map(|event| Some(event.id)).collect::<Vec<_>>();
    let starts = events.iter().filter(|event| event.kind == "driver_start" && event.role == Some(Role::Coordinator))
        .map(|event| event.parent_id).collect::<Vec<_>>();
    assert_eq!(starts.len(), 2);
    assert_eq!(starts, turns);
    Ok(())
}

fn run_at(level: Option<&str>, instruction: &str) -> DriverEvent {
    let mut args = json!({"role":"executor","instruction":instruction});
    if let Some(level) = level { args["level"] = json!(level); }
    call("crew_run", args)
}

#[test]
fn auto_routing_checks_follow_task_level_and_defer_hard_review_to_goal_end() -> Result<()> {
    let plan = json!({"tasks":[
        {"title":"Small","level":"simple","verify_md":"Check small"},
        {"title":"Ordinary","verify_md":"Check ordinary"},
        {"title":"Complex","level":"hard","verify_md":"Check complex"},
        {"title":"Escalated","level":"normal","verify_md":"Check retry"},
        {"title":"Risky","level":"hard","verify_md":"Check risky"},
        {"title":"Last","level":"simple","verify_md":"Check last"}
    ]});
    let coordinator = vec![vec![assign(Role::Planner)], plan_summary(), vec![assign(Role::Executor)], vec![message("All done.")]];
    let files = ["small", "ordinary", "complex", "retry", "retry", "risky", "last", "fix"];
    let fixture = Fixture::new(Script([
        (Role::Coordinator, coordinator),
        (Role::Planner, vec![vec![call("crew_submit_plan", plan)]]),
        (Role::Executor, files.iter().enumerate().map(|(i, file)| vec![write(file, &format!("change {i}\n")), done()]).collect()),
        (Role::Tester, ["pass", "pass", "fail", "pass", "pass"].map(|v| vec![test(v)]).into()),
        (Role::Reviewer, vec![
            vec![call("crew_review", json!({"verdict":"fail","findings":["Missing validation",{"file":"risky","issue":"Wrong result"}]}))],
            vec![review("pass")],
        ]),
    ].into()))?;
    let mut engine = fixture.create(CrewConfig { memory: Memory::Off, ..CrewConfig::default() })?;
    let sid = engine.id().to_owned();
    approve_plan(&mut engine, &fixture)?;
    for _ in 0..150 {
        if engine.active_role_key().is_some_and(|(role, _)| role == Role::Reviewer) { break; }
        assert!(engine.step()?);
    }
    let store = fixture.store()?;
    let original = db::tasks(&store.conn, &sid)?;
    assert_eq!(original.len(), 6);
    assert!(original.iter().all(|t| t.status == TaskStatus::Accepted && t.review.is_none()));
    assert_eq!(original.iter().map(|t| t.test.is_some()).collect::<Vec<_>>(), [false, true, true, true, true, false]);
    assert_eq!(original[3].tries, 2);
    let state = runtime(&fixture, &sid)?;
    assert_eq!(state["levels"][original[3].id.to_string()], "hard");
    assert_eq!(state["goal_review"]["tasks"], json!(original.iter().map(|t| t.id).collect::<Vec<_>>()));
    assert_eq!(state["goal_review_tasks"], json!([]));
    assert_eq!(state["active"]["reason"], "final_review");
    assert!(state["active"]["task"].is_null());
    let scope = tools::Scope::bind(&store.conn, &sid, Role::Reviewer, None)?;
    let diff = scope.call(&store.conn, "crew_diff", &json!({}))?;
    for expected in ["=== Task 1: Small ===", "+change 0", "=== Task 2: Ordinary ===", "+change 1",
        "=== Task 3: Complex ===", "+change 2", "=== Task 4: Escalated ===", "+change 4",
        "=== Task 5: Risky ===", "+change 5", "=== Task 6: Last ===", "+change 6"] {
        assert!(diff.contains(expected), "{diff}");
    }
    assert_eq!(diff.matches("=== Task ").count(), 6);
    let single = scope.call(&store.conn, "crew_diff", &json!({"task":2}))?;
    assert!(single.contains("+change 1") && !single.contains("+change 2"));
    drop(engine);
    let mut engine = fixture.restore(&sid)?;
    drive(&mut engine)?;
    let tasks = db::tasks(&store.conn, &sid)?;
    assert_eq!(tasks.len(), 7);
    for (before, after) in original.iter().zip(&tasks) {
        assert_eq!(after.status, TaskStatus::Accepted);
        assert_eq!(before.before_ref, after.before_ref);
        assert_eq!(before.after_ref, after.after_ref);
    }
    let fix = &tasks[6];
    assert_eq!(fix.input.title, "Address final review findings");
    assert!(fix.input.details_md.contains("Missing validation") && fix.input.details_md.contains("Wrong result"));
    assert_eq!(fix.input.verify_md, "Verify every review finding is fixed and no regressions were introduced.");
    assert_eq!(fix.status, TaskStatus::Accepted);
    assert!(fix.test.is_none());
    assert_eq!(fix.review.as_ref().unwrap()["verdict"], "pass");
    let state = runtime(&fixture, &sid)?;
    assert_eq!(state["status"], "done");
    assert!(state["goal_review"].is_null());
    assert_eq!(state["goal_review_tasks"], json!([]));
    assert_eq!(state["levels"][fix.id.to_string()], "hard");
    assert_eq!(state["task_routing"][fix.id.to_string()], "auto");
    let events = db::events(&store.conn, &sid)?;
    let checks = |role| events.iter().filter(|e| e.kind == "turn" && e.role == Some(role))
        .map(|e| e.payload["task_ord"].as_i64()).collect::<Vec<_>>();
    assert_eq!(checks(Role::Tester), [2,3,4,4,5].map(Some));
    assert_eq!(checks(Role::Reviewer), [None, Some(7)]);
    assert_eq!(texts(&fixture, &sid, "review_start")?, ["Final review of the goal's changes"]);
    assert!(events.iter().any(|e| e.kind == "turn" && e.payload["reason"] == "final_review"
        && e.text.contains("Task 4: Escalated") && e.text.contains("crew_diff") && e.text.contains("one crew_review")));
    assert!(events.iter().any(|e| e.kind == "turn" && e.role == Some(Role::Executor)
        && e.task_id == Some(fix.id) && e.payload["reason"] == "execute" && e.text.contains("Missing validation")));
    assert!(rejected(&fixture, &sid)?.is_empty());
    for (index, file) in [(2, "complex"), (3, "retry"), (4, "risky"), (6, "fix")] {
        engine.command(Command::Undo(tasks[index].id, None, "undo".into()))?;
        assert!(!fixture.folder.join(file).exists());
    }
    assert!(fixture.folder.join("ordinary").exists());
    Ok(())
}

#[test]
fn recheck_runs_only_failing_role_with_previous_findings_and_diff_since_last_check() -> Result<()> {
    for (role, level, review_mode, finding) in [
        (Role::Reviewer, "normal", Check::Always, "fix validation"),
        (Role::Reviewer, "hard", Check::Auto, "missing edge case"),
        (Role::Tester, "normal", Check::Auto, "test_x failed"),
    ] {
        let goal_fix = level == "hard";
        let mut tests = vec![vec![test("pass")]];
        let mut reviews = vec![vec![call("crew_review", json!({
            "verdict":"pass","findings":[],"notes":"minor naming nit"
        }))]];
        if role == Role::Tester {
            tests.insert(0, vec![call("crew_test", json!({"result":"fail","evidence":"suite failed","failures":[finding]}))]);
        } else {
            reviews.insert(0, vec![call("crew_review", json!({"verdict":"fail","findings":[finding]}))]);
        }
        let fixture = Fixture::new(Script([
            (Role::Coordinator, vec![vec![run_at(Some(level), "Update sample")], vec![message("Done.")]]),
            (Role::Executor, vec![
                vec![write("a.txt", "earlier unchanged line\nValidation\n1\n2\n3\n4\nbroken\n"), done()],
                vec![write("a.txt", "earlier unchanged line\nValidation\n1\n2\n3\n4\nfixed\n"), write("b.txt", "added\n"), done()],
            ]),
            (Role::Tester, tests),
            (Role::Reviewer, reviews),
        ].into()))?;
        let (source, seen) = spy(&fixture.script, BTreeMap::new());
        let cfg = CrewConfig { review: review_mode, test: Check::Always, memory: Memory::Off, ..CrewConfig::default() };
        let mut engine = Engine::create(fixture.store()?, fixture.paths.clone(), cfg, source, NewCrew {
            title: "Re-check", goal: "Update sample", folder: &fixture.folder, preset: "default",
            extra: &[], bypass_confirmation: None,
        })?;
        engine.command(Command::SetRole(Role::Planner, None))?;
        drive(&mut engine)?;
        let sid = engine.id();
        let store = fixture.store()?;
        assert!(rejected(&fixture, sid)?.is_empty());
        let tasks = db::tasks(&store.conn, sid)?;
        assert_eq!(tasks.len(), if goal_fix { 2 } else { 1 });
        assert!(tasks.iter().all(|task| task.status == TaskStatus::Accepted));
        let task = tasks.last().unwrap();
        assert_eq!(task.tries, if goal_fix { 1 } else { 2 });
        assert_eq!(runtime(&fixture, sid)?["failed_check"], json!({}));
        let events = db::events(&store.conn, sid)?;
        let checks = events.iter().filter(|e| e.kind == "turn" && matches!(e.role, Some(Role::Tester | Role::Reviewer)))
            .map(|e| (e.role.unwrap(), e.payload["reason"].as_str().unwrap(), e.task_id)).collect::<Vec<_>>();
        let first = Some(tasks[0].id);
        let retry = (role, "recheck", Some(task.id));
        if role == Role::Tester {
            assert_eq!(checks, [(Role::Tester, "test", first), retry, (Role::Reviewer, "final_review", None)]);
        } else {
            let initial = if goal_fix { ("final_review", None) } else { ("review", first) };
            assert_eq!(checks, [(Role::Tester, "test", first), (Role::Reviewer, initial.0, initial.1), retry]);
            assert_eq!(task.review.as_ref().unwrap()["notes"], "minor naming nit");
        }
        let turns = seen.lock().unwrap();
        let prompt = &turns.iter().filter(|turn| turn.role == role).nth(1).unwrap().text;
        for expected in [finding, "-broken\n+fixed", "+++ b/b.txt", "+added"] {
            assert!(prompt.contains(expected), "missing {expected} in {prompt}");
        }
        assert!(!prompt.contains("earlier unchanged line"), "{prompt}");
        if role == Role::Tester { assert!(prompt.contains("suite failed")); }
        assert!(turns.last().unwrap().text.contains("Notes: minor naming nit"));
    }
    Ok(())
}

#[test]
fn combined_diff_without_goal_review_filters_paths_and_caps_all_accepted_changes() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![vec![run_at(None, "Small")], vec![run_at(None, "Large")],
            vec![run_at(None, "Unchanged")], vec![message("Done.")]]),
        (Role::Executor, vec![vec![write("small", "first\n"), done()],
            vec![write("large", &"ééé\n".repeat(45_000)), done()], vec![done()]]),
    ].into()))?;
    let mut engine = fixture.create(CrewConfig {
        test: Check::Off, review: Check::Off, memory: Memory::Off, ..CrewConfig::default()
    })?;
    drive(&mut engine)?;
    let store = fixture.store()?;
    let diff = |args| tools::call_active(&store.conn, engine.id(), Role::Reviewer, "diff", "crew_diff", &args);
    let combined = diff(json!({}))?;
    assert!(combined.starts_with("=== Task 1: Small ===") && combined.contains("=== Task 2: Large ==="));
    assert!(combined.len() <= super::snapshot::DIFF_LIMIT && combined.contains("Diff truncated"));
    let only = diff(json!({"path":"small"}))?;
    assert!(only.contains("+first") && !only.contains("Task 2") && !only.contains("Task 3"), "{only}");
    Ok(())
}

#[test]
fn explicit_test_or_review_request_runs_for_simple_task_but_respects_disabled_roles() -> Result<()> {
    for disabled in [None, Some(Role::Tester), Some(Role::Reviewer)] {
        let fixture = Fixture::new(Script([
            (Role::Coordinator, vec![
                vec![call("crew_run", json!({"role":"executor","instruction":"Check sample","level":"simple","test":true,"review":true}))],
                vec![message("Done.")],
            ]),
            (Role::Executor, vec![vec![done()]]),
            (Role::Tester, vec![vec![test("pass")]]),
            (Role::Reviewer, vec![vec![review("pass")]]),
        ].into()))?;
        let mut engine = fixture.create(CrewConfig { test: Check::Off, review: Check::Off, ..off() })?;
        if let Some(role) = disabled { engine.command(Command::SetRole(role, None))?; }
        drive(&mut engine)?;
        let task = db::tasks(&fixture.store()?.conn, engine.id())?.pop().unwrap();
        assert_eq!(task.status, TaskStatus::Accepted);
        assert_eq!(task.test.is_some(), disabled != Some(Role::Tester));
        assert_eq!(task.review.is_some(), disabled != Some(Role::Reviewer));
        assert!(rejected(&fixture, engine.id())?.is_empty());
    }
    for role in [Role::Tester, Role::Reviewer] {
        let request = call("crew_run", json!({"role":role,"instruction":"Check the current work","requested":true}));
        let fixture = Fixture::new(Script([
            (Role::Coordinator, vec![vec![assign(role)], vec![request.clone()], vec![message("Reported.")]]),
            (role, vec![vec![if role == Role::Tester { test("pass") } else { review("fail") }]]),
        ].into()))?;
        let cfg = CrewConfig { test: Check::Off, review: Check::Off, ..off() };
        let mut engine = fixture.create(cfg.clone())?;
        drive(&mut engine)?;
        assert_eq!(rejected(&fixture, engine.id())?, ["checks start from the task workflow"]);
        assert_eq!(db::reports(&fixture.store()?.conn, engine.id())?[0].role, role);
        assert!(statuses(&fixture, engine.id())?.is_empty());
        assert_eq!(runtime(&fixture, engine.id())?["status"], "done");
        let fixture = Fixture::new(Script([
            (Role::Coordinator, vec![vec![request], vec![message("Unavailable.")]]),
        ].into()))?;
        let mut engine = fixture.create(cfg)?;
        engine.command(Command::SetRole(role, None))?;
        drive(&mut engine)?;
        assert_eq!(rejected(&fixture, engine.id())?, [format!("{role} is unavailable")]);
    }
    Ok(())
}

#[test]
fn final_review_reuses_one_fix_through_try_limit_and_clears_on_skip() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![vec![run_at(Some("hard"), "Original")], vec![message("Skipped.")], vec![run_at(Some("hard"), "New goal")],
            vec![message("Passed.")]]),
        (Role::Executor, vec![vec![write("original", "one"), done()], vec![write("fix", "partial\n"), done()],
            vec![write("fix", "revised\n"), done()],
            vec![write("new", "two"), done()]]),
        (Role::Reviewer, vec![vec![review("fail")],
            vec![call("crew_review", json!({"verdict":"fail","findings":["Incomplete fix"]}))],
            vec![call("crew_review", json!({"verdict":"fail","findings":["Still broken"]}))], vec![review("pass")]]),
    ].into()))?;
    let mut engine = fixture.create(CrewConfig { test: Check::Off, memory: Memory::Off, max_tries: 2, ..CrewConfig::default() })?;
    engine.command(Command::SetRole(Role::Planner, None))?;
    let sid = engine.id().to_owned();
    drive(&mut engine)?;
    let store = fixture.store()?;
    let tasks = db::tasks(&store.conn, &sid)?;
    assert_eq!(tasks.len(), 2);
    let fix = &tasks[1];
    assert_eq!(fix.tries, 2);
    assert_eq!(fix.status, TaskStatus::Blocked);
    assert_eq!(fix.input.details_md, "- Still broken");
    assert_eq!(fix.review.as_ref().unwrap()["verdict"], "fail");
    let state = runtime(&fixture, &sid)?;
    assert_eq!(state["levels"][fix.id.to_string()], "hard");
    assert_eq!(state["waiting"]["Retry"]["task"], fix.id);
    assert_eq!(state["goal_review"]["fix_task"], fix.id);
    let failed = &state["failed_check"][fix.id.to_string()];
    assert_eq!(failed["findings"], "- Still broken");
    assert_eq!(failed["since_ref"].as_str(), fix.after_ref.as_deref());
    let events = db::events(&store.conn, &sid)?;
    let rechecks = events.iter().filter(|e| e.kind == "turn" && e.payload["reason"] == "recheck").collect::<Vec<_>>();
    assert_eq!(rechecks.len(), 2);
    assert!(rechecks[1].text.contains("Incomplete fix") && rechecks[1].text.contains("-partial\n+revised"));
    engine.command(Command::Answer("skip".into()))?;
    drive(&mut engine)?;
    assert_eq!(statuses(&fixture, &sid)?, [TaskStatus::Accepted, TaskStatus::Skipped]);
    assert!(runtime(&fixture, &sid)?["goal_review"].is_null());
    assert_eq!(runtime(&fixture, &sid)?["failed_check"], json!({}));
    engine.command(Command::Message("New goal".into()))?;
    drive(&mut engine)?;
    let events = db::events(&store.conn, &sid)?;
    let covered = events.iter().filter(|e| e.kind == "review_start").map(|e| &e.payload["task_ords"]).collect::<Vec<_>>();
    assert_eq!(covered, [&json!([1]), &json!([3])]);
    assert!(events.iter().any(|e| e.kind == "accepted" && e.text == "Final review passed"));
    assert!(runtime(&fixture, &sid)?["goal_review"].is_null());
    assert_eq!(texts(&fixture, &sid, "check_failed")?.len(), 3);
    assert!(rejected(&fixture, &sid)?.is_empty());
    Ok(())
}

#[test]
fn plan_and_task_list_check_requests_apply_only_to_their_own_tasks() -> Result<()> {
    for (role, tool) in [(Role::Coordinator, "crew_set_tasks"), (Role::Planner, "crew_submit_plan")] {
        let items = json!({"tasks":[
            {"title":"First","verify_md":"Check","level":"simple","test":true,"review":false},
            {"title":"Second","verify_md":"Check","level":"hard","test":false,"review":true}
        ]});
        for field in ["test", "review"] {
            assert_eq!(tools::schema(tool)["properties"]["tasks"]["items"]["properties"][field]["type"], "boolean");
            let mut invalid = items.clone();
            invalid["tasks"][0][field] = json!("true");
            assert!(tools::validate(role, tool, &invalid).is_err());
        }
        let mut coordinator = if role == Role::Planner {
            vec![vec![assign(Role::Planner)], plan_summary(), vec![assign(Role::Executor)]]
        } else {
            vec![vec![call(tool, items.clone()), assign(Role::Executor)]]
        };
        coordinator.push(vec![message("Done.")]);
        let fixture = Fixture::new(Script([
            (Role::Coordinator, coordinator),
            (Role::Planner, vec![vec![call("crew_submit_plan", items)]]),
            (Role::Executor, vec![vec![write("one", "1"), done()], vec![write("two", "2"), done()]]),
            (Role::Tester, vec![vec![test("pass")]]),
            (Role::Reviewer, vec![vec![review("pass")]]),
        ].into()))?;
        let mut engine = fixture.create(CrewConfig { test: Check::Off, memory: Memory::Off, ..off() })?;
        if role == Role::Planner { approve_plan(&mut engine, &fixture)?; }
        else { engine.command(Command::SetRole(Role::Planner, None))?; }
        drive(&mut engine)?;
        let tasks = db::tasks(&fixture.store()?.conn, engine.id())?;
        assert!(tasks[0].test.is_some() && tasks[0].review.is_none());
        assert!(tasks[1].test.is_none() && tasks[1].review.is_some());
        assert!(texts(&fixture, engine.id(), "review_start")?.is_empty());
        assert!(rejected(&fixture, engine.id())?.is_empty());
    }
    Ok(())
}

#[test]
fn fixed_routing_and_always_check_keep_per_task_tester_and_reviewer() -> Result<()> {
    for (routing, check) in [(Routing::Fixed, Check::Auto), (Routing::Auto, Check::Always)] {
        let fixture = Fixture::new(Script([
            (Role::Coordinator, vec![vec![run_at(Some("simple"), "First")], vec![run_at(Some("hard"), "Second")],
                vec![run_at(None, "No changes")], vec![message("Done.")]]),
            (Role::Executor, vec![vec![write("one", "1"), done()], vec![write("two", "2"), done()], vec![done()]]),
            (Role::Tester, vec![vec![test("pass")]; 2]),
            (Role::Reviewer, vec![vec![review("pass")]; 2]),
        ].into()))?;
        let mut engine = fixture.create(CrewConfig { test: check, review: check, memory: Memory::Off, ..off() })?;
        engine.command(Command::SetRole(Role::Planner, None))?;
        engine.command(Command::Routing(routing))?;
        drive(&mut engine)?;
        let tasks = db::tasks(&fixture.store()?.conn, engine.id())?;
        assert_eq!(tasks.len(), 3);
        assert!(tasks.iter().all(|task| task.status == TaskStatus::Accepted));
        assert!(tasks[..2].iter().all(|task| task.test.is_some() && task.review.is_some()));
        assert!(tasks[2].test.is_none() && tasks[2].review.is_none());
        assert!(texts(&fixture, engine.id(), "review_start")?.is_empty());
    }
    Ok(())
}

#[test]
fn slovak_lookup_preserves_both_questions_in_three_turns() -> Result<()> {
    let replay: Value = serde_json::from_str(include_str!("../../tests/fixtures/crew/slovak-lookup.json"))?;
    let user = replay["user"].as_str().unwrap();
    let script: Script = serde_json::from_value(replay["script"].clone())?;
    let fixture = Fixture::new(script.clone())?;
    let stats = Shared::default();
    let source = DriverSource::Real(Box::new(CountingFactory { script, stats: stats.clone() }));
    let mut engine = Engine::create(fixture.store()?, fixture.paths.clone(), off(), source, NewCrew {
        title: "Device lookup", goal: user, folder: &fixture.folder, preset: "default",
        extra: &[], bypass_confirmation: None,
    })?;
    drive(&mut engine)?;
    let store = fixture.store()?;
    let task = db::tasks(&store.conn, engine.id())?.pop().unwrap();
    assert_eq!(task.input.title, "Look up the hardware model and the available disk space in the fixture.");
    assert!(task.input.verify_md.contains("every part of the instruction"));
    assert_eq!(task.status, TaskStatus::Accepted);
    assert_eq!(memory_passes(&fixture, engine.id())?, 0);
    let stats = stats.lock().unwrap();
    assert_eq!(stats.sends.iter().map(|turn| turn.role).collect::<Vec<_>>(), [Role::Coordinator, Role::Executor, Role::Coordinator]);
    assert!(stats.sends[1].text.contains(&format!("<user_message>\n{user}\n</user_message>")));
    assert!(!stats.sends[2].text.contains(user));
    assert!(stats.sends[2].text.contains("SampleBook 14; 42 GiB available."));
    assert_eq!(stats.builds, [(Role::Coordinator, AgentKind::Claude), (Role::Executor, AgentKind::Claude)]);
    assert_eq!(texts(&fixture, engine.id(), "message")?, ["Model počítača je SampleBook 14. Na disku je 42 GiB voľného miesta."]);
    Ok(())
}

#[test]
fn routing_uses_only_the_live_effort_and_keeps_executor_access_and_approvals() -> Result<()> {
    for catalog in [None, Some("catalog-effort")] {
        let script = Script([
            (Role::Coordinator, vec![vec![run_at(Some("simple"), "Lookup")], vec![message("Found it.")]]),
            (Role::Executor, vec![vec![done()]]),
        ].into());
        let fixture = Fixture::new(script.clone())?;
        let (mut engine, stats) = counting_crew(&fixture, &script)?;
        {
            let mut stats = stats.lock().unwrap();
            stats.catalog = catalog.map(|effort| crate::live::ModelInfo { id: "haiku".into(), efforts: vec![effort.into(), "high".into()], ..Default::default() });
        }
        let executor = RoleConfig { agent: AgentKind::Codex, model: "default".into(), effort: "medium".into(), subagents: vec!["tests".into()] };
        engine.command(Command::SetRole(Role::Executor, Some(executor)))?;
        engine.command(Command::Approvals(Approvals::Ask, None))?;
        drive(&mut engine)?;
        let stats = stats.lock().unwrap();
        assert_eq!(stats.built_specs[1].agent, AgentKind::Claude);
        assert_eq!(stats.built_specs[1].model, "haiku");
        assert_eq!(stats.built_specs[1].effort, catalog.unwrap_or("low"));
        assert_eq!(stats.built_specs[1].subagents, ["tests"]);
        assert_eq!(stats.approvals[1], Approvals::Ask);
        let turn = db::events(&fixture.store()?.conn, engine.id())?.into_iter()
            .find(|event| event.kind == "turn" && event.role == Some(Role::Executor)).unwrap();
        assert_eq!(turn.payload["access"], "write");
        assert_eq!(turn.payload["approvals"], "ask");
    }
    Ok(())
}

fn check_executor_effort(routing: Routing, level: &str, effort: &str, expected: [&str; 2]) -> Result<()> {
    let script = Script([
        (Role::Coordinator, vec![vec![call("crew_run", json!({
            "role":"executor","instruction":"Update the sample","level":level,"test":true
        }))], vec![message("Done.")]]),
        (Role::Executor, vec![vec![write("sample", "first"), done()], vec![write("sample", "fixed"), done()]]),
        (Role::Tester, vec![vec![test("fail")], vec![test("pass")]]),
        (Role::Reviewer, vec![vec![review("pass")]]),
    ].into());
    let fixture = Fixture::new(script.clone())?;
    let (mut engine, stats) = counting_crew(&fixture, &script)?;
    stats.lock().unwrap().catalog = Some(crate::live::ModelInfo {
        id: "sample-model".into(), efforts: vec!["low".into(), "medium".into(), "high".into()],
        default_effort: Some("medium".into()), ..Default::default()
    });
    engine.command(Command::SetRole(Role::Planner, None))?;
    engine.command(Command::Routing(routing))?;
    engine.command(Command::SetRole(Role::Executor, Some(RoleConfig {
        agent: AgentKind::Codex, model: "sample-model".into(), effort: effort.into(), subagents: vec![],
    })))?;
    drive(&mut engine)?;
    let events = db::events(&fixture.store()?.conn, engine.id())?;
    let turns: Vec<_> = events.iter().enumerate()
        .filter(|(_, event)| event.kind == "turn" && event.role == Some(Role::Executor)).collect();
    assert_eq!(turns.len(), 2);
    let mut changes = 0;
    for (i, (at, turn)) in turns.into_iter().enumerate() {
        assert_eq!(turn.payload["try"], i + 1);
        assert_eq!(turn.payload["level"], if i == 0 { level } else if level == "simple" { "normal" } else { "hard" });
        assert_eq!(turn.payload["effort"], expected[i]);
        if expected[i] != effort {
            changes += 1;
            let event = &events[at - 1];
            let from = if effort.is_empty() { "medium" } else { effort };
            assert_eq!(event.kind, "level");
            assert_eq!(event.text, format!("Executor effort raised from {from} to {} for task 1", expected[i]));
            assert_eq!(event.payload, json!({"role":"executor","from":from,"to":expected[i],"task_ord":1}));
        }
    }
    assert_eq!(events.iter().filter(|e| e.kind == "level" && e.payload["role"] == "executor").count(), changes);
    let stats = stats.lock().unwrap();
    let first = stats.builds.iter().position(|(role, _)| *role == Role::Executor).unwrap();
    assert_eq!(stats.built_specs[first].effort, expected[0]);
    if level == "simple" {
        let retry = stats.builds.iter().position(|build| *build == (Role::Executor, AgentKind::Codex)).unwrap();
        assert_eq!(stats.built_specs[retry].effort, expected[1]);
    } else if expected[0] != expected[1] {
        assert!(stats.models.contains(&("sample-model".into(), Some(expected[1].into()))));
    }
    Ok(())
}

#[test]
fn executor_effort_steps_up_one_catalog_level_on_hard_and_failed_check_in_auto_routing() -> Result<()> {
    check_executor_effort(Routing::Auto, "normal", "low", ["low", "medium"])?;
    check_executor_effort(Routing::Auto, "simple", "low", ["low", "medium"])?;
    check_executor_effort(Routing::Auto, "hard", "", ["high", "high"])?;
    check_executor_effort(Routing::Auto, "hard", "high", ["high", "high"])?;
    check_executor_effort(Routing::Auto, "hard", "unknown", ["unknown", "unknown"])
}

#[test]
fn fixed_routing_does_not_step_up_executor_effort_on_hard_or_rework() -> Result<()> {
    check_executor_effort(Routing::Fixed, "hard", "low", ["low", "low"])
}

#[test]
fn executor_verifies_every_requirement_before_crew_done() {
    for prompt in [prompts::default_prompt(Role::Executor), prompts::executor_handoff(AgentKind::Claude),
        prompts::executor_handoff(AgentKind::Codex), prompts::executor_handoff(AgentKind::Agy)] {
        assert!(prompt.contains("Before calling crew_done, check every requirement"));
        assert!(prompt.contains("every requirement from the user's request for this task"));
        assert!(prompt.contains("In verification, state how you verified each requirement"));
        assert!(prompt.contains("concrete limitation"));
        assert!(prompt.contains("Never omit a requested feature or check"));
    }
}

#[test]
fn hard_work_plans_first_and_replays_its_pending_plan_after_restore() -> Result<()> {
    let script = Script([
        (Role::Coordinator, vec![vec![run_at(Some("hard"), "Change both components")],
            vec![message("Plan: change both components and verify each one. Approve?")], vec![assign(Role::Executor)],
            vec![message("Both done.")]]),
        (Role::Planner, vec![vec![call("crew_submit_plan", json!({"tasks":[
            {"title":"First component","details_md":"Plan details A","verify_md":"Check A"},
            {"title":"Second component","details_md":"Plan details B","verify_md":"Check B","level":"hard"}
        ]}))]]),
        (Role::Executor, vec![vec![done()], vec![done()]]),
    ].into());
    let fixture = Fixture::new(script)?;
    let mut engine = fixture.create(off())?;
    let sid = engine.id().to_owned();
    for _ in 0..10 {
        if runtime(&fixture, &sid)?["queue"][0]["role"] == "planner" { break; }
        assert!(engine.step()?);
    }
    assert_eq!(runtime(&fixture, &sid)?["queue"][0]["role"], "planner");
    drop(engine);
    let mut engine = fixture.restore(&sid)?;
    drive(&mut engine)?;
    assert_eq!(runtime(&fixture, &sid)?["status"], "done");
    approve_plan(&mut engine, &fixture)?;
    drive(&mut engine)?;
    let store = fixture.store()?;
    let turns: Vec<_> = db::events(&store.conn, &sid)?.into_iter().filter(|event| event.kind == "turn").collect();
    assert_eq!(turns[1].role, Some(Role::Planner));
    assert!(turns[1].text.starts_with("Change both components"));
    assert_eq!(turns[1].payload["level"], "hard");
    let tasks = db::tasks(&store.conn, &sid)?;
    assert_eq!(tasks.len(), 2);
    assert_eq!(tasks.iter().map(|task| task.input.details_md.as_str()).collect::<Vec<_>>(), ["Plan details A", "Plan details B"]);
    assert!(tasks.iter().all(|task| task.status == TaskStatus::Accepted));
    let state = runtime(&fixture, &sid)?;
    assert_eq!(state["levels"][tasks[0].id.to_string()], "normal");
    assert_eq!(state["levels"][tasks[1].id.to_string()], "hard");
    assert_eq!(turns.iter().filter(|event| event.role == Some(Role::Planner)).count(), 1);
    Ok(())
}

#[test]
fn failed_check_and_harder_each_raise_a_task_once_and_routing_changes_next_task() -> Result<()> {
    let script = Script([
        (Role::Coordinator, vec![vec![call("crew_set_tasks", json!({"tasks":[
            {"title":"First","verify_md":"Check it","level":"simple"},
            {"title":"Second","verify_md":"Check it","level":"simple"}
        ]})), assign(Role::Executor)], vec![message("Done.")]]),
        (Role::Executor, vec![vec![call("crew_ask", json!({"question":"Needs more work","harder":true,"scope":"ordinary"}))],
            vec![write("sample", "first"), done()], vec![write("sample", "second"), done()], vec![done()]]),
        (Role::Tester, vec![vec![call("crew_test", json!({"result":"fail","evidence":"full failure evidence","failures":["details"]}))], vec![test("pass")]]),
        (Role::Reviewer, vec![vec![review("pass")]]),
    ].into());
    let fixture = Fixture::new(script)?;
    let mut engine = fixture.create(CrewConfig { memory: Memory::Off, ..CrewConfig::default() })?;
    let sid = engine.id().to_owned();
    for _ in 0..10 {
        if engine.active_role_key().is_some_and(|(role, _)| role == Role::Executor) { break; }
        assert!(engine.step()?);
    }
    assert!(engine.active_role_key().is_some_and(|(role, _)| role == Role::Executor));
    engine.command(Command::Routing(Routing::Fixed))?;
    drive(&mut engine)?;
    let store = fixture.store()?;
    let events = db::events(&store.conn, &sid)?;
    let attempts: Vec<_> = events.iter().filter(|event| event.kind == "turn" && event.role == Some(Role::Executor))
        .map(|event| (event.payload["level"].as_str().unwrap(),event.payload["agent"].as_str().unwrap())).collect();
    assert_eq!(attempts, [("simple","claude"), ("normal","codex"), ("hard","codex"), ("simple","codex")]);
    let raised: Vec<_> = events.iter().filter(|event| event.kind == "level" && event.task_id.is_some())
        .map(|event| (&event.payload["from"], &event.payload["to"])).collect();
    assert_eq!(raised, [(&json!("simple"), &json!("normal")), (&json!("normal"), &json!("hard"))]);
    assert_eq!(runtime(&fixture, &sid)?["routing"], "fixed");
    assert_eq!(db::crew(&store.conn, &sid)?.status, "done");
    Ok(())
}

#[test]
fn harder_does_not_bypass_a_sensitive_question() -> Result<()> {
    let script = Script([
        (Role::Coordinator, vec![vec![run_at(Some("simple"), "Lookup")], vec![call("crew_ask_user", json!({"question":"May I change the scope?","for":2}))]]),
        (Role::Executor, vec![vec![call("crew_ask", json!({"question":"May I change the scope?","scope":"sensitive","harder":true}))]]),
    ].into());
    let fixture = Fixture::new(script)?;
    let mut engine = fixture.create(off())?;
    drive(&mut engine)?;
    assert_eq!(db::crew(&fixture.store()?.conn, engine.id())?.status, "waiting");
    assert!(texts(&fixture, engine.id(), "level")?.is_empty());
    Ok(())
}

#[test]
fn messages_that_arrive_during_work_reach_next_turns_once() -> Result<()> {
    let extra = "  Ešte zisti voľné miesto na disku.\nBez zaokrúhľovania.  ";
    let script = Script([
        (Role::Coordinator, vec![vec![run_at(Some("hard"), "Plan the fixture lookup")], plan_summary(),
            vec![assign(Role::Executor)],
            vec![message("Both values.")], vec![message("Both values confirmed.")]]),
        (Role::Planner, vec![vec![call("crew_submit_plan", task())]]),
        (Role::Executor, vec![vec![done()]]),
    ].into());
    let fixture = Fixture::new(script.clone())?;
    let (mut engine, stats) = counting_crew(&fixture, &script)?;
    assert!(engine.step()?);
    engine.command(Command::Message(extra.into()))?;
    approve_plan(&mut engine, &fixture)?;
    drive(&mut engine)?;
    let sends = &stats.lock().unwrap().sends;
    for role in [Role::Coordinator, Role::Planner, Role::Executor] {
        let turns: Vec<_> = sends.iter().filter(|turn| turn.role == role && turn.text.contains(extra)).collect();
        assert_eq!(turns.len(), 1, "{role}: {sends:?}");
        assert!(turns[0].text.contains(&format!("<user_message>\n{extra}\n</user_message>")));
    }
    Ok(())
}

#[test]
fn crew_status_returns_full_task_details_and_reports_after_a_handoff_cut() -> Result<()> {
    let evidence = format!("BEGIN {} END", "x".repeat(14_000));
    let script = Script([
        (Role::Coordinator, vec![vec![run_at(None, "Look up current value")], vec![message("Value verified.")]]),
        (Role::Executor, vec![vec![call("crew_done", json!({"summary":"Found the value","verification":evidence}))]]),
    ].into());
    let fixture = Fixture::new(script.clone())?;
    let other = fixture.create(off())?;
    db::add_tasks(&fixture.store()?.conn, other.id(), &[prompts::task_from("Another crew's task")])?;
    let (mut engine, stats) = counting_crew(&fixture, &script)?;
    let sid = engine.id().to_owned();
    for _ in 0..15 {
        assert!(engine.step()?);
        if coordinator_sends(&stats).len() == 2 { break; }
    }
    let store = fixture.store()?;
    let task = db::tasks(&store.conn, &sid)?.pop().unwrap();
    assert_ne!(task.id, task.ord);
    let turn = &coordinator_sends(&stats)[1].text;
    assert!(turn.contains(&format!("Section cut: call crew_status with task {}", task.ord)));
    assert!(turn.contains("BEGIN") && turn.contains("END") && !turn.contains(&evidence));
    let server = driver_server(&fixture, &sid, Role::Coordinator, &stats)?;
    let response = server.call(&json!({"name":"crew_status","arguments":{"task":task.ord}}));
    let details: Value = serde_json::from_str(response["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(details["task"]["details_md"], "Look up current value");
    assert_eq!(details["reports"][0]["report"]["verification"], evidence);
    assert_eq!(details["user_messages"], json!(["Update the sample"]));
    assert_eq!(details["level"], "normal");
    Ok(())
}

#[test]
fn completed_session_resumes_after_restore_or_falls_back_to_a_seed() -> Result<()> {
    for (can_resume, fail_resume_on_poll) in [(false, false), (true, false), (true, true)] {
        let script = Script([
            (Role::Coordinator, vec![vec![message("First answer.")], vec![message("Second answer.")]]),
        ].into());
        let fixture = Fixture::new(script.clone())?;
        let (mut engine, stats) = counting_crew(&fixture, &script)?;
        {
            let mut stats = stats.lock().unwrap();
            stats.can_resume = can_resume;
            stats.fail_resume_on_poll = fail_resume_on_poll;
        }
        drive(&mut engine)?;
        let sid = engine.id().to_owned();
        drop(engine);
        let source = DriverSource::Real(Box::new(CountingFactory { script, stats: stats.clone() }));
        let mut engine = Engine::restore(fixture.store()?, fixture.paths.clone(), &sid, source)?;
        engine.command(Command::Message("A new question".into()))?;
        drive(&mut engine)?;
        let stats = stats.lock().unwrap();
        assert_eq!(stats.resumes, [(Role::Coordinator, "mock-coordinator".into())]);
        assert_eq!(stats.instructions[0], stats.instructions[1]);
        let fallback = !can_resume || fail_resume_on_poll;
        assert_eq!(seeded(&stats.sends[1]), fallback);
        assert_eq!(stats.sends[1].text.contains("First answer."), fallback);
    }
    Ok(())
}

#[test]
fn memory_pass_uses_the_live_coordinator_after_one_changed_task() -> Result<()> {
    let script = Script([
        (Role::Coordinator, vec![vec![run_at(None, "Update the sample")], vec![message("Sample updated.")], vec![message("Saved nothing.")]]),
        (Role::Executor, vec![vec![write("sample", "changed"), done()]]),
    ].into());
    let fixture = Fixture::new(script.clone())?;
    let stats = Shared::default();
    let source = DriverSource::Real(Box::new(CountingFactory { script, stats: stats.clone() }));
    let cfg = CrewConfig { test: Check::Off, review: Check::Off, ..CrewConfig::default() };
    let mut engine = Engine::create(fixture.store()?, fixture.paths.clone(), cfg, source, NewCrew {
        title: "Test", goal: "Update the sample", folder: &fixture.folder, preset: "default",
        extra: &[], bypass_confirmation: None,
    })?;
    drive(&mut engine)?;
    assert_eq!(memory_passes(&fixture, engine.id())?, 1);
    assert_eq!(count(&stats, Role::Coordinator), 1);
    assert_eq!(coordinator_sends(&stats).len(), 3);
    assert!(coordinator_sends(&stats)[2].text.starts_with(prompts::MEMORY_PASS_RULES));
    assert!(stats.lock().unwrap().resumes.is_empty());
    assert_eq!(db::crew(&fixture.store()?.conn, engine.id())?.status, "done");
    Ok(())
}

#[test]
fn crash_after_sending_a_resumed_turn_uses_a_seed_on_restart() -> Result<()> {
    let script = Script([
        (Role::Coordinator, vec![vec![message("First answer.")], vec![message("Unfinished.")], vec![message("Recovered.")]]),
    ].into());
    let fixture = Fixture::new(script.clone())?;
    let (mut engine, stats) = counting_crew(&fixture, &script)?;
    stats.lock().unwrap().can_resume = true;
    drive(&mut engine)?;
    let sid = engine.id().to_owned();
    drop(engine);
    let restore = || Engine::restore(fixture.store()?, fixture.paths.clone(), &sid,
        DriverSource::Real(Box::new(CountingFactory { script: script.clone(), stats: stats.clone() })));
    let mut engine = restore()?;
    engine.command(Command::Message("Second question".into()))?;
    assert!(engine.step()?);
    assert_eq!(runtime(&fixture, &sid)?["native"]["coordinator"]["clean"], false);
    drop(engine);
    let mut engine = restore()?;
    drive(&mut engine)?;
    let stats = stats.lock().unwrap();
    assert_eq!(stats.resumes, [(Role::Coordinator, "mock-coordinator".into())]);
    assert!(seeded(&stats.sends[2]) && stats.sends[2].text.contains("Second question"));
    assert_eq!(db::crew(&fixture.store()?.conn, &sid)?.status, "done");
    Ok(())
}

#[test]
fn hard_without_a_planner_uses_the_configured_executor() -> Result<()> {
    let script = Script([
        (Role::Coordinator, vec![vec![run_at(Some("hard"), "Change both components")], vec![message("Done.")]]),
        (Role::Executor, vec![vec![done()]]),
    ].into());
    let fixture = Fixture::new(script.clone())?;
    let (mut engine, stats) = counting_crew(&fixture, &script)?;
    engine.command(Command::SetRole(Role::Planner, None))?;
    drive(&mut engine)?;
    assert_eq!(count(&stats, Role::Planner), 0);
    assert_eq!(stats.lock().unwrap().builds[1], (Role::Executor, AgentKind::Codex));
    Ok(())
}

#[test]
fn level_fields_and_harder_validate_on_the_shared_tool_path() -> Result<()> {
    assert!(tools::validate(Role::Coordinator, "crew_run", &json!({"role":"executor","instruction":"go","level":"answer"})).is_err());
    for (role, tool) in [(Role::Coordinator, "crew_set_tasks"), (Role::Planner, "crew_submit_plan")] {
        assert!(tools::validate(role, tool, &json!({"tasks":[{"title":"Task","verify_md":"Check","level":null}]})).is_err());
        tools::validate(role, tool, &json!({"tasks":[{"title":"Task","verify_md":"Check"}]}))?;
    }
    assert!(tools::validate(Role::Executor, "crew_ask", &json!({"question":"Why?","harder":"true"})).is_err());
    tools::validate(Role::Executor, "crew_ask", &json!({"question":"Why?","harder":true}))?;
    Ok(())
}

#[test]
fn role_changes_are_logged_only_after_the_first_user_message() -> Result<()> {
    let fixture = Fixture::new(Script::default())?;
    let cfg = off();
    let roles = cfg.preset("default")?;
    let mut engine = Engine::create_with_roles(fixture.store()?, fixture.paths.clone(), cfg, fixture.script.clone(), NewCrew {
        title: "Configure roles", goal: "", folder: &fixture.folder, preset: "default",
        extra: &[], bypass_confirmation: None,
    }, roles)?;
    engine.command(Command::SetRole(Role::Planner, None))?;
    assert!(texts(&fixture, engine.id(), "role_changed")?.is_empty());
    assert!(db::crew(&fixture.store()?.conn, engine.id())?.roles[&Role::Planner].is_none());
    engine.command(Command::Message("Ready".into()))?;
    engine.command(Command::SetRole(Role::Planner, None))?;
    assert_eq!(texts(&fixture, engine.id(), "role_changed")?, ["Updated planner"]);
    Ok(())
}

#[test]
fn changes_switch_from_the_next_task_and_keep_snapshot_undo_after_reopen() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![direct(), vec![message("First accepted")], direct(), vec![message("Second accepted")]]),
        (Role::Executor, vec![vec![write("sample", "changed"), done()], vec![write("second", "new"), done()]]),
    ].into()))?;
    fs::write(fixture.folder.join("sample"), "original")?;
    let mut engine = fixture.create(CrewConfig {
        changes: Changes::Snapshots, memory: Memory::Off, test: Check::Off, review: Check::Off, ..off()
    })?;
    step_to_executor(&mut engine)?;
    assert!(engine.command(Command::Changes(Changes::Off)).unwrap_err().to_string().contains("task is running"));
    drive(&mut engine)?;
    let sid = engine.id().to_owned();
    let (change, _) = Command::from_wire(&Command::Changes(Changes::Off).to_wire(None))?;
    engine.command(change)?;
    assert_eq!(db::crew(&fixture.store()?.conn, &sid)?.changes, "off");
    engine.command(Command::Message("Do another task".into()))?;
    drive(&mut engine)?;
    drop(engine);
    let mut engine = fixture.restore(&sid)?;
    let tasks = db::tasks(&fixture.store()?.conn, &sid)?;
    assert_eq!(tasks.len(), 2);
    assert!(tasks.iter().all(|task| task.status == TaskStatus::Accepted));
    assert!(tasks[0].before_ref.is_some());
    assert!(tasks[1].before_ref.is_none());
    let tracker: super::changes::Tracker = serde_json::from_str(&db::crew(&fixture.store()?.conn, &sid)?.tracker)?;
    assert!(tracker.diff(tasks[0].id, None)?.contains("+changed"));
    assert!(engine.command(Command::Undo(tasks[1].id, None, "undo".into())).is_err());
    engine.command(Command::Undo(tasks[0].id, None, "undo".into()))?;
    assert_eq!(fs::read_to_string(fixture.folder.join("sample"))?, "original");
    assert_eq!(fs::read_to_string(fixture.folder.join("second"))?, "new");
    engine.command(Command::Changes(Changes::Snapshots))?;
    let tracker: super::changes::Tracker = serde_json::from_str(&db::crew(&fixture.store()?.conn, &sid)?.tracker)?;
    assert!(tracker.diff(tasks[0].id, None)?.contains("+changed"));
    Ok(())
}

#[test]
fn switches_to_git_only_on_a_clean_repo_and_retains_git_undo_in_off_mode() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![direct(), vec![message("Accepted")]]),
        (Role::Executor, vec![vec![write("sample", "changed\n"), done()]]),
    ].into()))?;
    let git = |args: &[&str]| -> Result<String> {
        let out = std::process::Command::new("git").current_dir(&fixture.folder).args(args).output()?;
        anyhow::ensure!(out.status.success(), "git: {}", String::from_utf8_lossy(&out.stderr));
        Ok(String::from_utf8(out.stdout)?.trim().to_owned())
    };
    git(&["init", "-q", "-b", "base"])?;
    git(&["config", "user.name", "Fixture"])?;
    git(&["config", "user.email", "fixture@example.test"])?;
    let path = fixture.folder.join("sample");
    fs::write(&path, "original\n")?;
    git(&["add", "sample"])?;
    git(&["commit", "-qm", "Base"])?;
    let mut engine = fixture.create(CrewConfig { memory: Memory::Off, test: Check::Off, review: Check::Off, ..off() })?;
    fs::write(&path, "dirty\n")?;
    assert!(engine.command(Command::Changes(Changes::Git)).is_err());
    assert_eq!(git(&["branch", "--show-current"])?, "base");
    assert_eq!(engine.changes(), Changes::Off);
    fs::write(&path, "original\n")?;
    engine.command(Command::Changes(Changes::Git))?;
    drive(&mut engine)?;
    engine.command(Command::Changes(Changes::Off))?;
    let task = db::tasks(&fixture.store()?.conn, engine.id())?.remove(0);
    let tracker: super::changes::Tracker = serde_json::from_str(&db::crew(&fixture.store()?.conn, engine.id())?.tracker)?;
    assert!(tracker.diff(task.id, None)?.contains("+changed"));
    engine.command(Command::Undo(task.id, None, "undo".into()))?;
    assert_eq!("original\n", fs::read_to_string(path)?);
    engine.command(Command::Changes(Changes::Git))?;
    assert_eq!(engine.changes(), Changes::Git);
    Ok(())
}

#[test]
fn image_message_is_private_forwarded_once_per_role_and_purged_with_session() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let script = Script([
        (Role::Coordinator, vec![direct(), vec![message("Accepted")]]),
        (Role::Executor, vec![vec![done()]]),
    ].into());
    let fixture = Fixture::new(script.clone())?;
    let (source, seen) = spy(&script, BTreeMap::new());
    let mut engine = Engine::create_with_roles(fixture.store()?, fixture.paths.clone(),
        CrewConfig { memory: Memory::Off, ..off() }, source,
        NewCrew { title: "Image fixture", goal: "", folder: &fixture.folder, preset: "default",
            extra: &[], bypass_confirmation: None }, off().preset("default")?)?;
    let sid = engine.id().to_owned();
    let draft = super::images::store(&fixture.paths, &sid, b"GIF89a\x01\0\x01\0")?;
    let path = draft.image.path(&fixture.paths, &sid)?;
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
    let command = Command::ImageMessage("@executor Check the image".into(), vec![draft.image.clone()]);
    let (command, _) = Command::from_wire(&command.to_wire(None))?;
    engine.command(command)?;
    draft.keep();
    drive(&mut engine)?;
    assert_eq!(seen.lock().unwrap().iter().map(|turn| (turn.role, turn.images.as_slice())).collect::<Vec<_>>(),
        [(Role::Coordinator, std::slice::from_ref(&path)), (Role::Executor, std::slice::from_ref(&path)), (Role::Coordinator, &[])]);
    assert!(path.exists());
    drop(engine);
    let store = fixture.store()?;
    store.set_status(&sid, "trashed")?;
    store.conn.execute("UPDATE sessions SET trashed_at=0 WHERE id=?1", [&sid])?;
    assert_eq!(crate::trash::purge_expired(&store, &fixture.paths, &crate::config::Config::default())?, 1);
    assert!(!path.exists());
    Ok(())
}

#[test]
fn message_settings_apply_through_the_wire_in_one_crew() -> Result<()> {
    let fixture = Fixture::new(Script::default())?;
    let mut engine = Engine::create_with_roles(fixture.store()?, fixture.paths.clone(), off(), fixture.script.clone(),
        NewCrew { title: "Settings", goal: "", folder: &fixture.folder, preset: "default",
            extra: &[], bypass_confirmation: None }, off().preset("default")?)?;
    let sid = engine.id().to_owned();
    for cmd in [
        Command::Questions(Questions::Assume),
        Command::Preset("cheap".into(), off().preset("cheap")?),
        Command::Rename("Renamed crew".into()),
    ] {
        let (cmd, request) = Command::from_wire(&cmd.to_wire(None))?;
        engine.apply(cmd, request)?;
    }
    let store = fixture.store()?;
    let row = db::crew(&store.conn, &sid)?;
    assert_eq!(row.preset, "cheap");
    assert_eq!(row.roles, off().preset("cheap")?);
    assert_eq!(store.session(&sid)?.title, "Renamed crew");
    assert_eq!(runtime(&fixture, &sid)?["config"]["questions"], "assume");
    assert!(texts(&fixture, &sid, "role_changed")?.is_empty());
    Ok(())
}

#[test]
fn image_forwarding_caps_accumulated_images_at_the_latest_ten() -> Result<()> {
    let script = Script([
        (Role::Coordinator, vec![direct(), vec![message("Accepted")], vec![message("Noted")]]),
        (Role::Executor, vec![vec![done()]]),
    ].into());
    let fixture = Fixture::new(script.clone())?;
    let (source, seen) = spy(&script, BTreeMap::new());
    let mut engine = Engine::create_with_roles(fixture.store()?, fixture.paths.clone(),
        CrewConfig { memory: Memory::Off, ..off() }, source,
        NewCrew { title: "Image cap", goal: "", folder: &fixture.folder, preset: "default",
            extra: &[], bypass_confirmation: None }, off().preset("default")?)?;
    let sid = engine.id().to_owned();
    let mut images = Vec::new();
    let mut paths = Vec::new();
    for _ in 0..12 {
        let draft = super::images::store(&fixture.paths, &sid, b"GIF89a\x01\0\x01\0")?;
        paths.push(draft.image.path(&fixture.paths, &sid)?);
        images.push(draft.image.clone());
        draft.keep();
    }
    engine.command(Command::ImageMessage("First six".into(), images[..6].to_vec()))?;
    assert!(engine.step()?);
    engine.command(Command::ImageMessage("Next six".into(), images[6..].to_vec()))?;
    drive(&mut engine)?;
    let sends = seen.lock().unwrap();
    let executor: Vec<_> = sends.iter().filter(|turn| turn.role == Role::Executor).collect();
    assert_eq!(executor.len(), 1);
    assert_eq!(executor[0].images, paths[2..]);
    Ok(())
}

#[test]
fn changes_switch_is_refused_while_turn_is_active_or_task_is_blocked() -> Result<()> {
    let fixture = Fixture::new(Script([(Role::Coordinator, vec![vec![message("Done")]])].into()))?;
    let mut engine = fixture.create(off())?;
    assert!(engine.step()?);
    assert!(!runtime(&fixture, engine.id())?["active"].is_null());
    assert!(db::tasks(&fixture.store()?.conn, engine.id())?.is_empty());
    assert!(engine.command(Command::Changes(Changes::Snapshots)).unwrap_err().to_string().contains("task is running"));
    drop(engine);

    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![direct()]),
        (Role::Executor, (0..3).map(|_| vec![write("sample", "new"), done()]).collect()),
        (Role::Tester, (0..3).map(|_| vec![test("pass")]).collect()),
        (Role::Reviewer, (0..3).map(|_| vec![review("fail")]).collect()),
    ].into()))?;
    let mut engine = fixture.create(off())?;
    engine.command(Command::Routing(Routing::Fixed))?;
    drive(&mut engine)?;
    let store = fixture.store()?;
    assert_eq!(db::crew(&store.conn, engine.id())?.status, "waiting");
    assert_eq!(db::tasks(&store.conn, engine.id())?[0].status, TaskStatus::Blocked);
    assert!(!runtime(&fixture, engine.id())?["waiting"]["Retry"].is_null());
    assert!(runtime(&fixture, engine.id())?["active"].is_null());
    assert!(engine.command(Command::Changes(Changes::Snapshots)).unwrap_err().to_string().contains("task is running"));
    Ok(())
}

#[test]
fn native_resume_rejects_a_changed_effort() -> Result<()> {
    for next_effort in ["", "low"] {
        let script = Script([
            (Role::Coordinator, vec![vec![message("First answer.")], vec![message("Second answer.")]]),
        ].into());
        let fixture = Fixture::new(script.clone())?;
        let (mut engine, stats) = counting_crew(&fixture, &script)?;
        stats.lock().unwrap().can_resume = true;
        let mut spec = coordinator_spec(&fixture, engine.id())?;
        spec.effort = "high".into();
        engine.command(Command::SetRole(Role::Coordinator, Some(spec.clone())))?;
        drive(&mut engine)?;
        let sid = engine.id().to_owned();
        drop(engine);
        let source = DriverSource::Real(Box::new(CountingFactory { script, stats: stats.clone() }));
        let mut engine = Engine::restore(fixture.store()?, fixture.paths.clone(), &sid, source)?;
        spec.effort = next_effort.into();
        engine.command(Command::SetRole(Role::Coordinator, Some(spec)))?;
        engine.command(Command::Message("A new question".into()))?;
        drive(&mut engine)?;
        let stats = stats.lock().unwrap();
        assert!(stats.resumes.is_empty(), "{:?}", stats.resumes);
        assert!(seeded(&stats.sends[1]));
        assert!(stats.sends[1].text.contains("First answer."));
    }
    Ok(())
}

#[test]
fn repeated_identical_user_message_is_delivered_verbatim() -> Result<()> {
    let script = Script([
        (Role::Coordinator, vec![vec![message("Initial.")], vec![message("First reply.")], vec![message("Second reply.")]]),
    ].into());
    let fixture = Fixture::new(script.clone())?;
    let (mut engine, stats) = counting_crew(&fixture, &script)?;
    drive(&mut engine)?;
    for _ in 0..2 {
        engine.command(Command::Message("Repeat this exact message".into()))?;
        drive(&mut engine)?;
    }
    let sends = coordinator_sends(&stats);
    assert_eq!(sends.len(), 3);
    assert!(sends[2].text.contains("Repeat this exact message"), "{}", sends[2].text);
    assert!(!sends[2].text.contains("Continue with the assignment already in this session."), "{}", sends[2].text);
    Ok(())
}

#[test]
fn crew_ask_harder_ordinary_escalates_under_assume_but_sensitive_does_not() -> Result<()> {
    let escalate_script = Script([
        (Role::Coordinator, vec![vec![run_at(Some("simple"), "Lookup")], vec![message("Done.")]]),
        (Role::Executor, vec![
            vec![call("crew_ask", json!({"question":"Needs more work","harder":true,"scope":"ordinary"}))],
            vec![done()],
        ]),
    ].into());
    let fixture = Fixture::new(escalate_script)?;
    let cfg = CrewConfig { questions: Questions::Assume, memory: Memory::Off, ..off() };
    let mut engine = fixture.create(cfg.clone())?;
    drive(&mut engine)?;
    let store = fixture.store()?;
    assert_eq!(db::crew(&store.conn, engine.id())?.status, "done");
    let task = db::tasks(&store.conn, engine.id())?.pop().unwrap();
    assert_eq!(task.status, TaskStatus::Accepted);
    assert_eq!(runtime(&fixture, engine.id())?["levels"][task.id.to_string()], "normal");
    let raised: Vec<_> = db::events(&store.conn, engine.id())?.into_iter()
        .filter(|event| event.kind == "level" && event.task_id == Some(task.id))
        .map(|event| (event.payload["from"].clone(), event.payload["to"].clone())).collect();
    assert_eq!(raised, [(json!("simple"), json!("normal"))]);

    let sensitive_script = Script([
        (Role::Coordinator, vec![vec![run_at(Some("simple"), "Lookup")], vec![call("crew_ask_user", json!({"question":"May I change the scope?","for":2}))]]),
        (Role::Executor, vec![vec![call("crew_ask", json!({"question":"May I change the scope?","scope":"sensitive","harder":true}))]]),
    ].into());
    let fixture = Fixture::new(sensitive_script)?;
    let mut engine = fixture.create(cfg)?;
    drive(&mut engine)?;
    assert_eq!(db::crew(&fixture.store()?.conn, engine.id())?.status, "waiting");
    assert!(texts(&fixture, engine.id(), "level")?.is_empty());
    Ok(())
}

#[test]
fn crew_run_with_explicit_task_is_rejected_when_no_task_is_runnable() -> Result<()> {
    let script = Script([
        (Role::Coordinator, vec![
            vec![call("crew_run", json!({"role":"executor","task":1,"instruction":"Run missing task"})), message("No task.")],
            vec![message("Nothing to run.")],
        ]),
    ].into());
    let fixture = Fixture::new(script)?;
    let mut engine = fixture.create(off())?;
    drive(&mut engine)?;
    let store = fixture.store()?;
    assert!(db::tasks(&store.conn, engine.id())?.is_empty());
    assert_eq!(rejected(&fixture, engine.id())?, ["only the next task can be executed"]);
    assert_eq!(db::crew(&store.conn, engine.id())?.status, "done");
    Ok(())
}

#[test]
fn crew_status_resolves_by_task_id_when_id_differs_from_number() -> Result<()> {
    let script = Script([
        (Role::Coordinator, vec![vec![run_at(None, "Look up current value")], vec![message("Value verified.")]]),
        (Role::Executor, vec![vec![call("crew_done", json!({"summary":"Found the value","verification":"Verified value"}))]]),
    ].into());
    let fixture = Fixture::new(script.clone())?;
    let other = fixture.create(off())?;
    db::add_tasks(&fixture.store()?.conn, other.id(), &[prompts::task_from("Another crew's task")])?;
    let (mut engine, stats) = counting_crew(&fixture, &script)?;
    let sid = engine.id().to_owned();
    for _ in 0..15 {
        assert!(engine.step()?);
        if coordinator_sends(&stats).len() == 2 { break; }
    }
    let store = fixture.store()?;
    let task = db::tasks(&store.conn, &sid)?.pop().unwrap();
    assert_ne!(task.id, task.ord);
    let server = driver_server(&fixture, &sid, Role::Coordinator, &stats)?;
    let response = server.call(&json!({"name":"crew_status","arguments":{"task":task.id}}));
    let details: Value = serde_json::from_str(response["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(details["task"]["id"], task.id);
    assert_eq!(details["task"]["details_md"], "Look up current value");
    assert_eq!(details["reports"][0]["report"]["verification"], "Verified value");
    Ok(())
}

#[test]
fn assume_requires_user_confirmation_for_unclassified_harder_questions() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![vec![run_at(Some("simple"), "Lookup")],
            vec![call("crew_ask_user", json!({"question":"Delete it?","for":2}))]]),
        (Role::Executor, vec![vec![call("crew_ask", json!({"question":"Delete it?","harder":true}))]]),
    ].into()))?;
    let mut engine = fixture.create(CrewConfig { questions: Questions::Assume, ..off() })?;
    drive(&mut engine)?;
    assert_eq!(db::crew(&fixture.store()?.conn, engine.id())?.status, "waiting");
    assert!(texts(&fixture, engine.id(), "level")?.is_empty());
    assert_eq!(db::tasks(&fixture.store()?.conn, engine.id())?[0].tries, 1);
    Ok(())
}

#[test]
fn unknown_legacy_effort_does_not_match_default_on_restore() -> Result<()> {
    let script = Script([(Role::Coordinator, vec![vec![message("First")], vec![message("Second")]])].into());
    let fixture = Fixture::new(script.clone())?;
    let (mut engine, stats) = counting_crew(&fixture, &script)?;
    stats.lock().unwrap().can_resume = true;
    let sid = engine.id().to_owned();
    let mut spec = coordinator_spec(&fixture, &sid)?;
    spec.effort.clear();
    engine.command(Command::SetRole(Role::Coordinator, Some(spec)))?;
    drive(&mut engine)?;
    drop(engine);
    assert_eq!(runtime(&fixture, &sid)?["native"]["coordinator"]["effort"], "");
    fixture.store()?.conn.execute("UPDATE crews SET runtime_json=json_remove(runtime_json,'$.native.coordinator.effort')
        WHERE session_id=?1", [&sid])?;
    let source = DriverSource::Real(Box::new(CountingFactory { script, stats: stats.clone() }));
    let mut engine = Engine::restore(fixture.store()?, fixture.paths.clone(), &sid, source)?;
    engine.command(Command::Message("Next question".into()))?;
    drive(&mut engine)?;
    let stats = stats.lock().unwrap();
    assert!(stats.resumes.is_empty());
    assert!(seeded(&stats.sends[1]));
    Ok(())
}

#[test]
fn changes_waits_for_the_planners_trailing_events() -> Result<()> {
    let script = Script([
        (Role::Coordinator, vec![vec![assign(Role::Planner)]]),
        (Role::Planner, vec![vec![call("crew_ask", json!({"question":"What next?"})), delta("trailing")]]),
    ].into());
    let fixture = Fixture::new(script.clone())?;
    let (mut engine, _) = counting_crew(&fixture, &script)?;
    for _ in 0..20 {
        assert!(engine.step()?);
        if !texts(&fixture, engine.id(), "question")?.is_empty() { break; }
    }
    assert_eq!(texts(&fixture, engine.id(), "question")?, ["What next?"]);
    assert!(engine.active_role_key().is_none());
    assert!(db::tasks(&fixture.store()?.conn, engine.id())?.is_empty());
    assert!(engine.command(Command::Changes(Changes::Off)).unwrap_err().to_string().contains("task is running"));
    Ok(())
}

#[test]
fn goal_address_and_queued_steering_are_sent_once() -> Result<()> {
    let script = Script([(Role::Coordinator, vec![vec![message("First")], vec![message("Second")], vec![message("Third")]])].into());
    let fixture = Fixture::new(script.clone())?;
    let (mut engine, stats) = counting_crew(&fixture, &script)?;
    while coordinator_sends(&stats).is_empty() { assert!(engine.step()?); }
    engine.command(Command::Steer("Preserve  whitespace.".into()))?;
    drive(&mut engine)?;
    engine.command(Command::Message("@executor  Read this file.  ".into()))?;
    drive(&mut engine)?;
    let turns = coordinator_sends(&stats);
    assert_eq!(turns[0].text.matches("Update the sample").count(), 1);
    assert_eq!(turns[1].text.matches("Preserve  whitespace.").count(), 1);
    assert_eq!(turns[2].text.matches("Read this file.").count(), 1);
    assert!(turns[2].text.contains("@executor  Read this file.  "));
    Ok(())
}

#[test]
fn picks_during_a_check_reach_coordinator_before_the_first_pick_then_advance_directly() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![direct(), vec![assign(Role::Executor)], vec![message("Fixed.")]]),
        (Role::Executor, vec![vec![write("sample", "first"), done()], vec![done()], vec![done()]]),
        (Role::Tester, vec![vec![test("pass")]]),
    ].into()))?;
    let mut engine = fixture.create(CrewConfig { review: Check::Off, memory: Memory::Off, ..off() })?;
    for _ in 0..50 {
        if engine.active_role_key().is_some_and(|(role, _)| role == Role::Tester) { break; }
        assert!(engine.step()?);
    }
    assert!(engine.active_role_key().is_some_and(|(role, _)| role == Role::Tester));
    let store = fixture.store()?;
    db::add_tasks(&store.conn, engine.id(), &[prompts::task_from("Second"), prompts::task_from("Third")])?;
    for task in &db::tasks(&store.conn, engine.id())?[1..] {
        db::status(&store.conn, engine.id(), task.id, TaskStatus::Proposed)?;
    }
    engine.command(Command::RunTasks(vec![2, 3], Some("Keep the API.".into())))?;
    drive(&mut engine)?;
    let events = db::events(&store.conn, engine.id())?;
    let turns = events.iter().filter(|e| e.kind == "turn").collect::<Vec<_>>();
    assert_eq!(turns.iter().map(|t| t.role.unwrap()).collect::<Vec<_>>(), [
        Role::Coordinator, Role::Executor, Role::Tester, Role::Coordinator, Role::Executor, Role::Executor, Role::Coordinator,
    ]);
    assert_eq!(turns[3].payload["reason"], "run_tasks");
    assert_eq!(statuses(&fixture, engine.id())?, [TaskStatus::Accepted; 3]);
    Ok(())
}

#[test]
fn picked_task_note_is_sent_once() -> Result<()> {
    let script = Script([(Role::Coordinator, vec![vec![message("Ready")], vec![message("Received")]])].into());
    let fixture = Fixture::new(script.clone())?;
    let (mut engine, stats) = counting_crew(&fixture, &script)?;
    drive(&mut engine)?;
    let store = fixture.store()?;
    db::add_tasks(&store.conn, engine.id(), &[prompts::task_from("Proposal")])?;
    let task = &db::tasks(&store.conn, engine.id())?[0];
    db::status(&store.conn, engine.id(), task.id, TaskStatus::Proposed)?;
    engine.command(Command::RunTasks(vec![task.ord], Some("Keep the API.".into())))?;
    drive(&mut engine)?;
    assert_eq!(coordinator_sends(&stats)[1].text.matches("Keep the API.").count(), 1);
    Ok(())
}

#[test]
fn permission_requests_ask_in_auto_and_read_only_deny_edits_and_allow_in_bypass() -> Result<()> {
    use super::driver::{PatchKind, PermissionEdit};
    let read_perm = |id: &str| DriverEvent::Permission {
        id: id.into(), description: format!("Read external {id}"), path: None, edit: None, scope_unknown: false, kind: None,
    };
    let edit_perm = |id: &str| DriverEvent::Permission {
        id: id.into(), description: format!("Edit {id}"), path: Some("sample".into()),
        edit: Some(PermissionEdit { tool: "Edit".into(), patch: None, kind: Some(PatchKind::Update), text_edit: None }),
        scope_unknown: false, kind: None,
    };

    // 1. Auto mode: Coordinator external permission is auto-denied; Planner non-edit asks the user;
    //    Planner edit is auto-denied; Executor explicit permission asks the user.
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![
            vec![read_perm("coord-p"), assign(Role::Planner)],
            vec![message("Plan: do the work and check it. Approve?")],
            vec![assign(Role::Executor)],
            vec![message("Done.")],
        ]),
        (Role::Planner, vec![vec![
            read_perm("plan-read"),
            edit_perm("plan-edit"),
            call("crew_submit_plan", json!({"tasks":[{"title":"Work","verify_md":"ok"}]})),
        ]]),
        (Role::Executor, vec![vec![read_perm("exec-cmd"), done()]]),
        (Role::Tester, vec![vec![test("pass")]]),
    ].into()))?;
    let mut engine = fixture.create(off())?;
    let store = fixture.store()?;
    let sid = engine.id().to_owned();
    // Coordinator auto-denies coord-p, hands off to Planner, then Planner waits on plan-read.
    drive(&mut engine)?;
    assert_eq!(db::crew(&store.conn, &sid)?.status, "waiting");
    assert_eq!(texts(&fixture, &sid, "permission_denied")?, ["Read external coord-p"]);
    assert_eq!(texts(&fixture, &sid, "permission")?, ["Read external plan-read"]);
    engine.command(Command::Permission(true))?;
    // The plan must be approved separately before the Executor can ask for exec-cmd.
    approve_plan(&mut engine, &fixture)?;
    drive(&mut engine)?;
    assert_eq!(db::crew(&store.conn, &sid)?.status, "waiting");
    assert_eq!(texts(&fixture, &sid, "permission_denied")?, ["Read external coord-p", "Edit plan-edit"]);
    assert_eq!(texts(&fixture, &sid, "permission")?, ["Read external plan-read", "Read external exec-cmd"]);
    engine.command(Command::Permission(true))?;
    drive(&mut engine)?;
    assert_eq!(db::crew(&store.conn, &sid)?.status, "done");

    // 2. Bypass mode: Executor permission passes through without waiting.
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![direct(), vec![message("Done.")]]),
        (Role::Executor, vec![vec![edit_perm("bypass-edit"), done()]]),
        (Role::Tester, vec![vec![test("pass")]]),
    ].into()))?;
    let mut cfg = off();
    cfg.approvals = Approvals::Bypass;
    let mut engine = Engine::create(fixture.store()?, fixture.paths.clone(), cfg, fixture.script.clone(),
        super::engine::NewCrew { title: "Bypass", goal: "Update", folder: &fixture.folder,
            preset: "default", extra: &[], bypass_confirmation: Some("bypass") })?;
    let sid = engine.id().to_owned();
    drive(&mut engine)?;
    assert_eq!(db::crew(&fixture.store()?.conn, &sid)?.status, "done");
    assert!(texts(&fixture, &sid, "permission")?.is_empty());
    assert_eq!(texts(&fixture, &sid, "permission_bypassed")?, ["Allowed by bypass · Edit bypass-edit"]);
    Ok(())
}

#[test]
fn message_while_paused_names_slash_resume() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![vec![message("Ready")]]),
    ].into()))?;
    let mut engine = fixture.create(off())?;
    engine.command(Command::Pause)?;
    let err = engine.command(Command::Message("continue".into())).unwrap_err().to_string();
    assert_eq!(err, "crew is paused — use /resume");
    Ok(())
}

#[test]
fn coordinator_can_present_expanded_plan_and_wait_for_approval_without_starting_executor() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![
            vec![call("crew_run", json!({"role":"executor","level":"hard","instruction":"Plan first and report for approval"}))],
            vec![message("Here is the plan. Reply to approve before implementation starts.")],
        ]),
        (Role::Planner, vec![vec![call("crew_submit_plan", json!({"tasks":[
            {"title":"Verify hardware","details_md":"Check DDC/CI","verify_md":"probe ok"},
            {"title":"Build plugin","details_md":"Write QML","verify_md":"validate ok"},
        ]}))]]),
        (Role::Executor, vec![vec![done()]]),
    ].into()))?;
    let mut engine = fixture.create(off())?;
    drive(&mut engine)?;
    let store = fixture.store()?;
    let sid = engine.id();
    assert_eq!(db::crew(&store.conn, sid)?.status, "done");
    let roles: Vec<_> = db::events(&store.conn, sid)?.into_iter().filter(|e| e.kind == "turn")
        .map(|e| e.role.unwrap()).collect();
    assert_eq!(roles, [Role::Coordinator, Role::Planner, Role::Coordinator]);
    let tasks = db::tasks(&store.conn, sid)?;
    assert_eq!(tasks.len(), 2);
    assert!(tasks.iter().all(|t| t.status == TaskStatus::Pending));
    Ok(())
}

#[test]
fn plan_approval_gate_blocks_executor_until_user_replies() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![
            vec![assign(Role::Planner)], vec![assign(Role::Executor)], plan_summary(),
            vec![assign(Role::Planner)], vec![assign(Role::Executor)],
            vec![message("Revised plan: update the sample and add a check. Approve?")],
            vec![assign(Role::Executor)], vec![message("Done.")],
        ]),
        (Role::Planner, vec![vec![call("crew_submit_plan", task())],
            vec![call("crew_submit_plan", json!({"tasks":[{"title":"Add a check","verify_md":"Run it"}]}))]]),
        (Role::Executor, vec![vec![done()], vec![done()]]),
    ].into()))?;
    let mut engine = fixture.create(CrewConfig { memory: Memory::Off, ..off() })?;
    let sid = engine.id().to_owned();
    for (count, reply) in [(1, "Add a check first"), (2, "Approved")] {
        drive(&mut engine)?;
        let state = runtime(&fixture, &sid)?;
        assert_eq!(state["status"], "done");
        assert_eq!(state["plan_pending_approval"], true);
        assert_eq!(statuses(&fixture, &sid)?, vec![TaskStatus::Pending; count]);
        assert_eq!(rejected(&fixture, &sid)?, vec![
            "plan awaits user approval first — summarize the plan for the user and wait for their reply before starting the Executor"; count]);
        let events = db::events(&fixture.store()?.conn, &sid)?;
        assert!(!events.iter().any(|e| e.kind == "task_dispatched" || e.role == Some(Role::Executor)));
        assert_eq!(events.iter().filter(|e| e.kind == "message" && e.text.ends_with("Approve?")).count(), count);
        drop(engine);
        engine = fixture.restore(&sid)?;
        engine.command(Command::Message(reply.into()))?;
        assert_eq!(runtime(&fixture, &sid)?["plan_pending_approval"], false);
    }
    drive(&mut engine)?;
    assert_eq!(statuses(&fixture, &sid)?, [TaskStatus::Accepted, TaskStatus::Accepted]);
    assert_eq!(texts(&fixture, &sid, "task_dispatched")?.len(), 2);
    assert_eq!(rejected(&fixture, &sid)?.len(), 2);
    Ok(())
}

#[test]
fn resume_with_text_breaks_paused_loop_and_routes_to_coordinator() -> Result<()> {
    let wire = Command::ResumeWith("stoj".into()).to_wire(None);
    assert_eq!(wire, json!({"cmd":"resume","args":{"text":"stoj"},"request":null}));
    assert!(matches!(Command::from_wire(&wire)?, (Command::ResumeWith(text), None) if text == "stoj"));
    for command in [Command::Resume, Command::ResumeWith("  ".into())] {
        assert!(matches!(Command::from_wire(&command.to_wire(None))?, (Command::Resume, None)));
    }
    for stop in [false, true] {
        let fixture = Fixture::new(Script([(Role::Coordinator, vec![
            vec![call("crew_set_tasks", task())], vec![message("Still stuck")], vec![message("Stopped.")],
        ])].into()))?;
        let mut engine = fixture.create(off())?;
        let sid = engine.id().to_owned();
        assert!(engine.command(Command::ResumeWith("too early".into())).is_err());
        drive(&mut engine)?;
        assert_eq!(texts(&fixture, &sid, "paused")?, ["Role ended twice without a valid handoff"]);
        assert_eq!(runtime(&fixture, &sid)?["queue"].as_array().unwrap().len(), 1);
        if stop { engine.command(Command::Stop)?; }
        assert!(engine.command(Command::ResumeWith("  ".into())).is_err());
        assert_eq!(runtime(&fixture, &sid)?["status"], if stop { "stopped" } else { "paused" });
        engine.command(Command::from_wire(&wire)?.0)?;
        let state = runtime(&fixture, &sid)?;
        assert_eq!(state["status"], "running");
        assert_eq!(state["queue"].as_array().unwrap().len(), 1);
        let next = &state["queue"][0];
        assert_eq!(next["role"], "coordinator");
        assert!(next["task"].is_null());
        assert_eq!(next["text"], "stoj");
        let events = db::events(&fixture.store()?.conn, &sid)?;
        let user = events.last().unwrap();
        assert_eq!((&*user.kind, &*user.text), ("user", "stoj"));
        assert_eq!(next["message"], user.id);
        assert_eq!(texts(&fixture, &sid, "resumed")?, ["Resumed with user message"]);
        drive(&mut engine)?;
        assert_eq!(runtime(&fixture, &sid)?["status"], "done");
        assert_eq!(texts(&fixture, &sid, "followup")?.len(), 1);
        assert_eq!(texts(&fixture, &sid, "message")?.last().unwrap(), "Stopped.");
        assert!(engine.command(Command::ResumeWith("too late".into())).is_err());
    }
    Ok(())
}

#[test]
fn resume_with_text_abandons_an_active_turn_and_its_queued_tool_call() -> Result<()> {
    let fixture = Fixture::new(Script([(Role::Coordinator, vec![
        vec![assign(Role::Executor)], vec![message("Ready.")],
    ])].into()))?;
    let mut engine = fixture.create(off())?;
    assert!(engine.step()?);
    assert!(engine.step()?);
    let sid = engine.id().to_owned();
    let (_, turn) = engine.active_role_key().unwrap();
    let store = fixture.store()?;
    let call = db::inbox(&store.conn, &sid, &turn)?[0].id;
    engine.command(Command::Pause)?;
    engine.command(Command::ResumeWith("@planner what happened?".into()))?;
    assert!(engine.active_role_key().is_none());
    assert_eq!(db::inbox_result(&store.conn, &sid, call)?.0, "cancelled");
    drive(&mut engine)?;
    assert_eq!(runtime(&fixture, &sid)?["status"], "done");
    assert_eq!(texts(&fixture, &sid, "message")?, ["Ready."]);
    assert!(statuses(&fixture, &sid)?.is_empty());
    Ok(())
}

#[test]
fn message_during_coordinator_task_allows_plain_reply_with_work_remaining() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![direct(),
            vec![message("First task complete.")], vec![message("Stopping here.")]]),
        (Role::Executor, vec![vec![done()]]),
    ].into()))?;
    let mut engine = fixture.create(off())?;
    let sid = engine.id().to_owned();
    for _ in 0..20 {
        assert!(engine.step()?);
        let active = &runtime(&fixture, &sid)?["active"];
        if active["role"] == "coordinator" && active["task"].is_number() { break; }
    }
    assert_eq!(runtime(&fixture, &sid)?["active"]["task"], 1);
    // Add work during the summary so it was not already dispatched at acceptance.
    db::add_tasks(&fixture.store()?.conn, &sid, &[prompts::task_from("Another task")])?;
    engine.command(Command::Message("stoj".into()))?;
    drive(&mut engine)?;
    assert_eq!(runtime(&fixture, &sid)?["status"], "done");
    assert_eq!(statuses(&fixture, &sid)?, [TaskStatus::Accepted, TaskStatus::Pending]);
    assert_eq!(texts(&fixture, &sid, "turn")?.last().unwrap(), "stoj");
    assert!(texts(&fixture, &sid, "followup")?.is_empty());
    Ok(())
}

#[test]
fn session_read_folder_permission_auto_allows_only_inside_folder_and_stays_in_session() -> Result<()> {
    use super::driver::PermissionKind;
    let ext = tempfile::tempdir()?;
    let allowed_dir = ext.path().join("project");
    let sub_dir = allowed_dir.join("sub");
    let other_dir = ext.path().join("other");
    fs::create_dir_all(&sub_dir)?;
    fs::create_dir_all(&other_dir)?;
    let a = allowed_dir.join("a.txt");
    let b = sub_dir.join("b.txt");
    let c = other_dir.join("c.txt");
    fs::write(&a, "a")?;
    fs::write(&b, "b")?;
    fs::write(&c, "c")?;
    let escape = allowed_dir.join("escape.txt");
    std::os::unix::fs::symlink(&c, &escape)?;
    let read = |id: &str, path: &std::path::Path| DriverEvent::Permission {
        id: id.into(), description: format!("Read {}", path.display()),
        path: Some(path.display().to_string()), edit: None, scope_unknown: false,
        kind: Some(PermissionKind::Read),
    };
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![vec![assign(Role::Planner)], vec![message("Plan ready.")]]),
        (Role::Planner, vec![vec![
            read("r1", &a),
            read("r2", &b),
            read("r3", &c),
            read("r4", &escape),
            call("crew_submit_plan", json!({"tasks":[{"title":"Work","verify_md":"ok"}]})),
        ]]),
    ].into()))?;
    let mut engine = fixture.create(CrewConfig { approvals: Approvals::Auto, ..off() })?;
    let sid = engine.id().to_owned();
    let first = wait_for_permission(&fixture, &mut engine, "r1")?;
    let expected_dir = fs::canonicalize(&allowed_dir)?;
    assert_eq!(runtime(&fixture, &sid)?["waiting"]["Permission"]["remember_read_dir"], expected_dir.to_string_lossy().as_ref());
    engine.apply(Command::AlwaysPermission, Some(first))?;
    // r2 (inside allowed_dir/sub) is auto-approved; next wait must be r3 (other_dir).
    let third = wait_for_permission(&fixture, &mut engine, "r3")?;
    let events = db::events(&fixture.store()?.conn, &sid)?;
    assert!(events.iter().any(|e| e.kind == "permission_remembered" && e.text.contains("session read folder")));
    engine.apply(Command::Permission(true), Some(third))?;
    // Symlink inside allowed_dir pointing outside must STILL ask (canonicalizes to other_dir).
    let fourth = wait_for_permission(&fixture, &mut engine, "r4")?;
    engine.apply(Command::Permission(false), Some(fourth))?;
    drive(&mut engine)?;
    let persisted = runtime(&fixture, &sid)?;
    assert!(persisted.get("allowed_read_dirs").is_none());
    Ok(())
}

#[test]
fn session_command_permission_auto_allows_role_commands_and_resets_on_ask() -> Result<()> {
    use super::driver::{PatchKind, PermissionEdit, PermissionKind};
    let cmd = |id: &str, text: &str| DriverEvent::Permission {
        id: id.into(), description: text.into(), path: None, edit: None,
        scope_unknown: false, kind: Some(PermissionKind::Command),
    };
    let edit = DriverEvent::Permission {
        id: "plan-edit".into(), description: "Edit file".into(), path: Some("sample".into()),
        edit: Some(PermissionEdit { tool: "Edit".into(), patch: None, kind: Some(PatchKind::Update), text_edit: None }),
        scope_unknown: false, kind: None,
    };
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![
            vec![assign(Role::Planner)],
            vec![message("Plan ready. Approve?")],
            vec![assign(Role::Executor)],
            vec![message("Done.")],
        ]),
        (Role::Planner, vec![vec![
            edit,
            call("crew_submit_plan", json!({"tasks":[{"title":"Work","verify_md":"ok"}]})),
        ]]),
        (Role::Executor, vec![vec![
            cmd("e-cmd-1", "Run tests\ncargo test"),
            cmd("e-cmd-2", "Run lint\ncargo clippy"),
            DriverEvent::MockWrite { path: "app.txt".into(), text: "ok\n".into() },
            done(),
        ]]),
        (Role::Tester, vec![vec![
            cmd("t-cmd-1", "Run check\ncargo test"),
            cmd("t-cmd-2", "Run check 2\ncargo test --doc"),
            test("pass"),
        ]]),
    ].into()))?;
    let mut engine = fixture.create(CrewConfig {
        approvals: Approvals::Auto, changes: Changes::Snapshots, test: Check::Auto, review: Check::Off, ..off()
    })?;
    let sid = engine.id().to_owned();
    // Planner edit is still auto-denied and Planner submits plan.
    drive(&mut engine)?;
    let events = db::events(&fixture.store()?.conn, &sid)?;
    assert!(events.iter().any(|e| e.kind == "permission_denied" && e.text.contains("Edit file")));
    // Approve the plan -> Executor command offers Always for session and auto-allows e-cmd-2.
    engine.command(Command::Message("go".into()))?;
    let e1 = wait_for_permission(&fixture, &mut engine, "e-cmd-1")?;
    assert_eq!(runtime(&fixture, &sid)?["waiting"]["Permission"]["remember_commands"], true);
    engine.apply(Command::AlwaysPermission, Some(e1))?;
    // Tester still asks (per-role session grant), then lowering approvals to Ask clears it so t-cmd-2 asks again.
    let t1 = wait_for_permission(&fixture, &mut engine, "t-cmd-1")?;
    assert_eq!(runtime(&fixture, &sid)?["waiting"]["Permission"]["remember_commands"], true);
    let events = db::events(&fixture.store()?.conn, &sid)?;
    assert!(events.iter().any(|e| e.kind == "permission_remembered" && e.text.contains("Allowed by session commands · Run lint")));
    engine.apply(Command::AlwaysPermission, Some(t1))?;
    engine.command(Command::Approvals(Approvals::Ask, None))?;
    let t2 = wait_for_permission(&fixture, &mut engine, "t-cmd-2")?;
    engine.apply(Command::Permission(true), Some(t2))?;
    drive(&mut engine)?;
    assert_eq!(runtime(&fixture, &sid)?["status"], "done");
    Ok(())
}

#[test]
fn approved_edit_in_new_outside_directory_captures_preimage_for_diff_and_undo() -> Result<()> {
    use super::driver::{PatchKind, PermissionEdit};
    let outside = tempfile::tempdir()?;
    let new_dir = outside.path().join("new-plugin").join("i18n");
    let new_file = new_dir.join("en.json");
    let existing = outside.path().join("existing.txt");
    fs::write(&existing, "before\n")?;
    let add_perm = DriverEvent::Permission {
        id: "add-new".into(), description: "write_file".into(),
        path: Some(new_file.display().to_string()),
        edit: Some(PermissionEdit { tool: "write_file".into(), patch: Some("+hello".into()),
            kind: Some(PatchKind::Add), text_edit: None }),
        scope_unknown: false, kind: None,
    };
    let edit_perm = DriverEvent::Permission {
        id: "edit-existing".into(), description: "edit_file".into(),
        path: Some(existing.display().to_string()),
        edit: Some(PermissionEdit { tool: "edit_file".into(), patch: Some("-before\n+after".into()),
            kind: Some(PatchKind::Update), text_edit: None }),
        scope_unknown: false, kind: None,
    };
    // 1. Planner (read-only) structured edit permission is automatically denied.
    let readonly = Fixture::new(Script([
        (Role::Coordinator, vec![vec![assign(Role::Planner)], vec![message("Plan ready.")]]),
        (Role::Planner, vec![vec![
            edit_perm.clone(),
            call("crew_submit_plan", json!({"tasks":[{"title":"Create plugin","verify_md":"ok"}]})),
        ]]),
    ].into()))?;
    let mut ro_engine = readonly.create(CrewConfig { changes: Changes::Snapshots, approvals: Approvals::Auto, ..off() })?;
    let ro_sid = ro_engine.id().to_owned();
    drive(&mut ro_engine)?;
    let ro_events = db::events(&readonly.store()?.conn, &ro_sid)?;
    assert!(ro_events.iter().any(|e| e.kind == "permission_denied" && e.role == Some(Role::Planner)));

    // 2. Executor approved edit in a not-yet-existing outside directory captures preimage for Diff and Undo.
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![direct(), vec![message("Done.")]]),
        (Role::Executor, vec![vec![
            add_perm,
            DriverEvent::FileChange { tool_id: None, path: new_file.display().to_string(), added: 1, removed: 0, patch: None, kind: None },
            edit_perm,
            DriverEvent::FileChange { tool_id: None, path: existing.display().to_string(), added: 1, removed: 1, patch: None, kind: None },
            done(),
        ]]),
    ].into()))?;
    let (source, _) = spy(&fixture.script, BTreeMap::new());
    let mut engine = Engine::create(fixture.store()?, fixture.paths.clone(),
        CrewConfig { changes: Changes::Snapshots, approvals: Approvals::Auto, test: Check::Off, review: Check::Off, ..off() }, source, NewCrew {
            title: "Outside edit", goal: "Create plugin", folder: &fixture.folder, preset: "default",
            extra: &[], bypass_confirmation: None,
        })?;
    let sid = engine.id().to_owned();
    let first = wait_for_permission(&fixture, &mut engine, "add-new")?;
    engine.apply(Command::Permission(true), Some(first))?;
    // Simulate Agy creating the new directory and file after permission was granted.
    fs::create_dir_all(&new_dir)?;
    fs::write(&new_file, "hello\n")?;
    let second = wait_for_permission(&fixture, &mut engine, "edit-existing")?;
    assert_eq!(runtime(&fixture, &sid)?["waiting"]["Permission"]["remember_path"], true);
    engine.apply(Command::Permission(true), Some(second))?;
    fs::write(&existing, "after\n")?;
    drive(&mut engine)?;
    assert_eq!(runtime(&fixture, &sid)?["status"], "done", "{:?}", db::events(&fixture.store()?.conn, &sid)?);
    let row = db::crew(&fixture.store()?.conn, &sid)?;
    let tracker: crate::crew::changes::Tracker = serde_json::from_str(&row.tracker)?;
    let task = db::tasks(&fixture.store()?.conn, &sid)?[0].id;
    assert!(tracker.has_preimage(task, &new_file), "new file in new outside dir must have snapshot preimage");
    assert!(tracker.has_preimage(task, &existing), "existing outside file must have snapshot preimage");
    let diff = tracker.diff(task, Some(&new_file))?;
    assert!(diff.contains("+hello") && !diff.contains("untracked edit"), "{diff}");
    // Undo removes the newly created outside file.
    engine.command(Command::Undo(task, Some(new_file.clone()), "undo".into()))?;
    assert!(!new_file.exists());
    Ok(())
}

#[test]
fn unfinished_tasks_preserve_original_goal_across_messages_resume_and_restart() -> Result<()> {
    let original_goal = "Build brightness sync plugin for LG DualUp and Gigabyte M27Q using omarchy skill.";
    let followup_msg = "ano mozes pokracovat, zapol som auto brightness";
    let resume_msg = "pokracuj testom senzora";
    let second_goal = "Now add a dark theme toggle.";
    let script = Script([
        (Role::Coordinator, vec![
            vec![assign(Role::Planner)],
            vec![message("Plan summary. Confirm?")],
        ]),
        (Role::Planner, vec![vec![
            call("crew_submit_plan", json!({"tasks":[{"title":"Task one","verify_md":"ok"}]})),
        ]]),
    ].into());
    let fixture = Fixture::new(script.clone())?;
    fs::write(fixture.folder.join("plugin.txt"), "ok\n")?;
    let (source, _seen) = spy(&script, BTreeMap::new());
    let mut engine = Engine::create(fixture.store()?, fixture.paths.clone(),
        CrewConfig { test: Check::Off, review: Check::Always, ..off() }, source, NewCrew {
            title: "Goal persistence", goal: original_goal, folder: &fixture.folder, preset: "default",
            extra: &[], bypass_confirmation: None,
        })?;
    let sid = engine.id().to_owned();
    let initial_goal_event = runtime(&fixture, &sid)?["goal_event"].as_i64().unwrap();
    // Planner creates task 1 (Pending) and Coordinator summarizes -> crew is Done with plan_pending_approval.
    drive(&mut engine)?;
    assert_eq!(runtime(&fixture, &sid)?["status"], "done");
    // User asks a question (clearing plan_pending_approval); Coordinator answers without dispatching,
    // so crew reaches Done again with task 1 STILL Pending (exact event 382->383 bug).
    drop(engine);
    let script_q = Script([
        (Role::Coordinator, vec![vec![message("Od teba staci potvrdit, ci mam pokracovat.")]]),
    ].into());
    let (source_q, _) = spy(&script_q, BTreeMap::new());
    let mut engine = Engine::restore(fixture.store()?, fixture.paths.clone(), &sid, source_q)?;
    engine.command(Command::Message("co teraz potrebujes?".into()))?;
    drive(&mut engine)?;
    assert_eq!(runtime(&fixture, &sid)?["status"], "done");
    assert_eq!(statuses(&fixture, &sid)?, [TaskStatus::Pending]);
    assert_eq!(runtime(&fixture, &sid)?["plan_pending_approval"], false);
    // Simulate frag restart (Engine::restore) before the user sends a follow-up message.
    drop(engine);
    let script2 = Script([
        (Role::Coordinator, vec![
            vec![assign(Role::Executor)],
            vec![message("All done with task 1.")],
            vec![message("Starting second goal.")],
        ]),
        (Role::Executor, vec![vec![
            DriverEvent::FileChange { tool_id: None, path: "plugin.txt".into(), added: 1, removed: 0, patch: None, kind: None },
            done(),
        ]]),
        (Role::Reviewer, vec![vec![review("pass")]]),
    ].into());
    let (source2, seen2) = spy(&script2, BTreeMap::new());
    let mut engine = Engine::restore(fixture.store()?, fixture.paths.clone(), &sid, source2)?;
    engine.command(Command::Message(followup_msg.into()))?;
    // Original goal and goal_event must NOT be overwritten while task 1 is unfinished.
    assert_eq!(runtime(&fixture, &sid)?["goal"], original_goal);
    assert_eq!(runtime(&fixture, &sid)?["goal_event"], initial_goal_event);
    // Also pause and use /resume <text> while task 1 is still unfinished.
    engine.command(Command::Pause)?;
    engine.command(Command::ResumeWith(resume_msg.into()))?;
    assert_eq!(runtime(&fixture, &sid)?["goal"], original_goal);
    assert_eq!(runtime(&fixture, &sid)?["goal_event"], initial_goal_event);
    drive(&mut engine)?;
    assert_eq!(runtime(&fixture, &sid)?["status"], "done");
    let prompts = seen2.lock().unwrap();
    let exec_prompt = prompts.iter().find(|turn| turn.role == Role::Executor).expect("executor prompt");
    let rev_prompt = prompts.iter().find(|turn| turn.role == Role::Reviewer).expect("reviewer prompt");
    for turn in [exec_prompt, rev_prompt] {
        assert!(turn.text.contains(original_goal), "{:?} lost original goal:\n{}", turn.role, turn.text);
        assert!(turn.text.contains(followup_msg), "{:?} lost followup message:\n{}", turn.role, turn.text);
        assert!(turn.text.contains(resume_msg), "{:?} lost resume message:\n{}", turn.role, turn.text);
    }
    drop(prompts);
    // Once all tasks are Accepted, a new user message starts a new goal.
    engine.command(Command::Message(second_goal.into()))?;
    assert_eq!(runtime(&fixture, &sid)?["goal"], second_goal);
    assert!(runtime(&fixture, &sid)?["goal_event"].as_i64().unwrap() > initial_goal_event);
    Ok(())
}

#[test]
fn stoj_during_executor_or_tester_lets_coordinator_stop_without_crew_run_and_keeps_tasks_unfinished() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![
            vec![call("crew_set_tasks", task()), assign(Role::Executor)],
            vec![message("Zastavene. Jas monitorov sa nemenil.")],
        ]),
        (Role::Executor, vec![vec![
            DriverEvent::SleepMs { ms: 20 },
            DriverEvent::MockWrite { path: "sample.txt".into(), text: "x".into() },
            done(),
        ]]),
        (Role::Tester, vec![vec![test("fail")]]),
    ].into()))?;
    let mut engine = fixture.create(CrewConfig { test: Check::Auto, review: Check::Off, ..off() })?;
    let sid = engine.id().to_owned();
    // Advance until Executor is active, then user sends "stoj" BEFORE Tester and Coordinator run (event 329).
    for _ in 0..30 {
        assert!(engine.step()?);
        if runtime(&fixture, &sid)?["active"]["role"] == "executor" { break; }
    }
    assert_eq!(runtime(&fixture, &sid)?["active"]["role"], "executor");
    engine.command(Command::Message("stoj".into()))?;
    drive(&mut engine)?;
    assert_eq!(runtime(&fixture, &sid)?["status"], "done");
    assert!(texts(&fixture, &sid, "followup")?.is_empty(), "must not demand crew_run after user asked to stop");
    assert!(texts(&fixture, &sid, "paused")?.is_empty(), "must not pause with handoff error");
    assert_eq!(statuses(&fixture, &sid)?, [TaskStatus::Running]);
    Ok(())
}

#[test]
fn plain_resume_after_handoff_pause_does_not_repeat_failed_prompt_or_duplicate_handoff_sentence() -> Result<()> {
    let fixture = Fixture::new(Script([(Role::Coordinator, vec![
        vec![call("crew_set_tasks", task())],
        vec![message("Still stuck")],
        vec![message("Resumed cleanly, waiting for your instructions.")],
    ])].into()))?;
    let mut engine = fixture.create(off())?;
    let sid = engine.id().to_owned();
    drive(&mut engine)?;
    assert_eq!(texts(&fixture, &sid, "paused")?, ["Role ended twice without a valid handoff"]);
    // Plain /resume must NOT repeat the failed prompt or append the handoff sentence twice.
    engine.command(Command::Resume)?;
    drive(&mut engine)?;
    assert_eq!(runtime(&fixture, &sid)?["status"], "done");
    assert_eq!(texts(&fixture, &sid, "paused")?.len(), 1);
    let turns = texts(&fixture, &sid, "turn")?;
    let last_turn = turns.last().unwrap();
    assert!(!last_turn.contains("End with the crew tool required for this assignment."), "{last_turn}");
    for turn in &turns {
        assert!(turn.matches("End with the crew tool required for this assignment.").count() <= 1, "{turn}");
    }
    Ok(())
}

#[test]
fn task_numbering_uses_plan_ord_when_db_id_differs_across_crews_and_tools() -> Result<()> {
    // First crew consumes crew_tasks.id = 1 so the second crew's Plan task 1 has DB id = 2.
    let first_fixture = Fixture::new(Script([(Role::Coordinator, vec![direct(), vec![message("Done.")]]),
        (Role::Executor, vec![vec![done()]])].into()))?;
    let mut first = first_fixture.create(off())?;
    drive(&mut first)?;
    let script = Script([
        (Role::Coordinator, vec![
            vec![call("crew_set_tasks", task()), call("crew_run", json!({"role":"executor","task":1,"instruction":"Work on task 1"}))],
            vec![message("All done.")],
        ]),
        (Role::Executor, vec![vec![
            DriverEvent::MockWrite { path: "sample.txt".into(), text: "updated\n".into() },
            done(),
        ]]),
        (Role::Tester, vec![vec![test("pass")]]),
        (Role::Reviewer, vec![vec![review("pass")]]),
    ].into());
    let (source, seen) = spy(&script, BTreeMap::new());
    let mut engine = Engine::create(first_fixture.store()?, first_fixture.paths.clone(),
        CrewConfig { changes: Changes::Snapshots, test: Check::Auto, review: Check::Always, ..off() }, source, NewCrew {
            title: "Second crew", goal: "Update sample", folder: &first_fixture.folder, preset: "default",
            extra: &[], bypass_confirmation: None,
        })?;
    let sid = engine.id().to_owned();
    drive(&mut engine)?;
    assert_eq!(runtime(&first_fixture, &sid)?["status"], "done");
    let tasks = db::tasks(&first_fixture.store()?.conn, &sid)?;
    assert_eq!((tasks[0].id, tasks[0].ord), (2, 1));
    let prompts = seen.lock().unwrap();
    let tester = prompts.iter().find(|t| t.role == Role::Tester).expect("tester prompt");
    let reviewer = prompts.iter().find(|t| t.role == Role::Reviewer).expect("reviewer prompt");
    assert!(tester.text.contains("Test task 1:") && !tester.text.contains("Test task 2:"), "{}", tester.text);
    assert!(reviewer.text.contains("Review task 1:") && !reviewer.text.contains("Review task 2:"), "{}", reviewer.text);
    drop(prompts);
    let accepted = texts(&first_fixture, &sid, "accepted")?;
    assert_eq!(accepted, ["Accepted task 1"]);
    // crew_diff accepts the Plan number (1) even though DB id is 2.
    let diff = super::tools::call_active(&first_fixture.store()?.conn, &sid, Role::Reviewer, "t", "crew_diff", &json!({"task":1}))?;
    assert!(diff.contains("sample.txt"), "{diff}");
    // Undo event logs the Plan number (1), not DB id (2).
    engine.command(Command::Undo(tasks[0].id, None, "undo".into()))?;
    assert_eq!(texts(&first_fixture, &sid, "undo")?, ["Undid task 1"]);
    Ok(())
}

#[test]
fn readonly_roles_cannot_use_always_for_session_for_commands() -> Result<()> {
    let cmd = |id: &str, desc: &str| DriverEvent::Permission {
        id: id.into(), description: desc.into(), path: None, edit: None,
        scope_unknown: false, kind: Some(super::driver::PermissionKind::Command),
    };
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![
            vec![assign(Role::Planner)],
            vec![message("Plan ready.")],
            vec![assign(Role::Executor)],
            vec![message("Done.")],
        ]),
        (Role::Planner, vec![vec![
            cmd("p-cmd-1", "Check tool\nddcutil --version"),
            cmd("p-cmd-2", "Second command\necho hi"),
            call("crew_submit_plan", json!({"tasks":[{"title":"Work","verify_md":"ok"}]})),
        ]]),
        (Role::Executor, vec![vec![
            DriverEvent::MockWrite { path: "app.txt".into(), text: "ok\n".into() },
            done(),
        ]]),
        (Role::Reviewer, vec![vec![
            cmd("r-cmd-1", "Inspect git\ngit status"),
            cmd("r-cmd-2", "Second inspect\ngit diff"),
            review("pass"),
        ]]),
    ].into()))?;
    let mut engine = fixture.create(CrewConfig {
        approvals: Approvals::Auto, changes: Changes::Snapshots, test: Check::Off, review: Check::Always, ..off()
    })?;
    let sid = engine.id().to_owned();
    // Planner command must not offer Always for session and AlwaysPermission must be rejected.
    let p1 = wait_for_permission(&fixture, &mut engine, "p-cmd-1")?;
    assert_ne!(runtime(&fixture, &sid)?["waiting"]["Permission"]["remember_commands"], true);
    assert!(engine.apply(Command::AlwaysPermission, Some(p1)).is_err());
    engine.apply(Command::Permission(true), Some(p1))?;
    // Second Planner command still asks.
    let p2 = wait_for_permission(&fixture, &mut engine, "p-cmd-2")?;
    engine.apply(Command::Permission(true), Some(p2))?;
    drive(&mut engine)?;
    // Approve plan -> Executor runs -> Reviewer runs and also must not get Always for session.
    engine.command(Command::Message("go".into()))?;
    let r1 = wait_for_permission(&fixture, &mut engine, "r-cmd-1")?;
    assert_ne!(runtime(&fixture, &sid)?["waiting"]["Permission"]["remember_commands"], true);
    assert!(engine.apply(Command::AlwaysPermission, Some(r1)).is_err());
    engine.apply(Command::Permission(true), Some(r1))?;
    let r2 = wait_for_permission(&fixture, &mut engine, "r-cmd-2")?;
    engine.apply(Command::Permission(true), Some(r2))?;
    drive(&mut engine)?;
    assert_eq!(runtime(&fixture, &sid)?["status"], "done");
    Ok(())
}

#[test]
fn turn_usage_records_tokens_cache_unknowns_and_dispatch_reason() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![direct(), vec![message("Finished")]]),
        (Role::Executor, vec![vec![
            DriverEvent::Usage { input: Some(12), cache_read: None, output: None },
            DriverEvent::Usage { input: Some(3), cache_read: Some(42), output: Some(0) },
            done(),
        ]]),
    ].into()))?;
    let mut engine = fixture.create(off())?;
    drive(&mut engine)?;
    let store = fixture.store()?;
    let sid = engine.id();
    let events = db::events(&store.conn, sid)?;
    let task = db::tasks(&store.conn, sid)?[0].id;
    let reports = events.iter().filter(|e| e.kind == "turn_usage").collect::<Vec<_>>();
    assert_eq!(reports[0].payload, json!({"role":"coordinator","task":null,"task_ord":null,"try":null,
        "reason":"user_message","input":null,"cache_read":null,"output":null}));
    let report = reports[1];
    let turn = events.iter().find(|e| Some(e.id) == report.parent_id).unwrap();
    assert_eq!(turn.kind, "turn");
    assert_eq!(turn.payload["reason"], "execute");
    assert_eq!((report.role, report.task_id, report.text.as_str()), (Some(Role::Executor), Some(task), ""));
    assert_eq!(report.payload, json!({"role":"executor","task":task,"task_ord":1,"try":1,
        "reason":"execute","input":15,"cache_read":42,"output":0}));
    let counts: (i64, i64) = store.conn.query_row("SELECT tokens_in,tokens_out FROM crew_roles
        WHERE session_id=?1 AND role='executor'", [sid], |r| Ok((r.get(0)?, r.get(1)?)))?;
    assert_eq!(counts, (15, 0));
    assert_eq!(runtime(&fixture, sid)?["tokens"], 15);
    Ok(())
}

#[test]
fn memory_pass_skips_continuation_with_single_simple_task() -> Result<()> {
    let fixture = Fixture::new(Script([
        (Role::Coordinator, vec![
            direct(),
            vec![message("First done.")],
            vec![message("Saved memory once.")],
            vec![call("crew_run", json!({"role":"executor","level":"simple","instruction":"Quick follow-up"}))],
            vec![message("Simple follow-up done.")],
            vec![call("crew_run", json!({"role":"executor","level":"normal","instruction":"Real follow-up"}))],
            vec![message("Normal follow-up done.")],
            vec![message("Saved memory twice.")],
        ]),
        (Role::Executor, vec![
            vec![write("sample", "first"), done()],
            vec![write("sample", "simple"), done()],
            vec![write("sample", "normal"), done()],
        ]),
    ].into()))?;
    let mut engine = fixture.create(CrewConfig {
        changes: Changes::Snapshots, memory: Memory::Auto, test: Check::Off, review: Check::Off, ..off()
    })?;
    let sid = engine.id().to_owned();
    drive(&mut engine)?;
    assert_eq!(memory_passes(&fixture, &sid)?, 1);
    // Continuing with a single simple task must NOT trigger another memory pass.
    engine.command(Command::Message("Small tweak".into()))?;
    drive(&mut engine)?;
    assert_eq!(runtime(&fixture, &sid)?["status"], "done");
    assert_eq!(memory_passes(&fixture, &sid)?, 1);
    // Continuing with a normal task still runs the memory pass.
    engine.command(Command::Message("Bigger follow-up".into()))?;
    drive(&mut engine)?;
    assert_eq!(runtime(&fixture, &sid)?["status"], "done");
    assert_eq!(memory_passes(&fixture, &sid)?, 2);
    Ok(())
}

#[test]
fn planner_and_wrapup_prompts_cover_minimal_tasks_deployment_and_sandbox_limits() {
    let planner = prompts::default_prompt(Role::Planner).to_ascii_lowercase();
    assert!(planner.contains("few tasks"), "{planner}");
    assert!(planner.contains("deploy") || planner.contains("restart"), "{planner}");
    assert!(planner.contains("sandbox"), "{planner}");
    let coordinator = prompts::default_prompt(Role::Coordinator).to_ascii_lowercase();
    assert!(coordinator.contains("sandbox"), "{coordinator}");
    let tester = prompts::default_prompt(Role::Tester).to_ascii_lowercase();
    assert!(tester.contains("sandbox"), "{tester}");
}

fn auto_snapshot_config() -> CrewConfig {
    CrewConfig { changes: Changes::Snapshots, test: Check::Auto, review: Check::Auto,
        memory: Memory::Off, max_tries: 3, ..CrewConfig::default() }
}

fn step_to_assignment(engine: &mut Engine, fixture: &Fixture, role: Role, task: Option<i64>) -> Result<()> {
    for _ in 0..150 {
        if engine.active_role_key().is_some_and(|(active, _)| active == role)
            && (task.is_none() || runtime(fixture, engine.id())?["active"]["task"] == json!(task)) {
            return Ok(());
        }
        if !engine.step()? { break; }
    }
    anyhow::bail!("never reached {role} for task {task:?}")
}

#[test]
fn four_task_plan_scenario_finds_all_three_bugs_with_reduced_turns() -> Result<()> {
    use Role::*;
    let plan = json!({"tasks":[
        {"title":"Probe monitor capabilities","level":"normal","verify_md":"Inspect probe output"},
        {"title":"Build DDC/CI sync controller","level":"hard","verify_md":"Check off mode"},
        {"title":"Build Omarchy bar widget","level":"hard","verify_md":"Check slider"},
        {"title":"Document usage in README","level":"simple","verify_md":"Read usage instructions"}
    ]});
    let off_mode = "sync off mode writes to wrong path";
    let slider = "missing brightness slider";
    let guard = "missing error guard in sync.py";
    let fail = |bug: &str| call("crew_test", json!({"result":"fail","evidence":"Regression reproduced","failures":[bug]}));
    let fixture = Fixture::new(Script([
        (Coordinator, vec![vec![assign(Planner)], plan_summary(), vec![assign(Executor)], vec![message("Delivered.")]]),
        (Planner, vec![vec![call("crew_submit_plan", plan)]]),
        (Executor, vec![
            vec![write("probe.py", "probe"), done()],
            vec![write("sync.py", "bug1"), done()],
            vec![write("sync.py", "fixed1"), done()],
            vec![write("widget.qml", "bug2"), done()],
            vec![write("widget.qml", "fixed2"), done()],
            vec![write("README.md", "docs"), done()],
            vec![write("sync.py", "fixed3"), done()],
        ]),
        (Tester, vec![vec![test("pass")], vec![fail(off_mode)], vec![test("pass")], vec![fail(slider)], vec![test("pass")]]),
        (Reviewer, vec![
            vec![call("crew_review", json!({"verdict":"fail","findings":[guard]}))],
            vec![call("crew_review", json!({"verdict":"pass","findings":[],"notes":"minor naming nit"}))],
        ]),
    ].into()))?;
    let mut engine = fixture.create(auto_snapshot_config())?;
    let sid = engine.id().to_owned();
    let store = fixture.store()?;
    approve_plan(&mut engine, &fixture)?;
    step_to_assignment(&mut engine, &fixture, Reviewer, None)?;
    assert_eq!(statuses(&fixture, &sid)?, [TaskStatus::Accepted; 4]);
    let scope = tools::Scope::bind(&store.conn, &sid, Reviewer, None)?;
    let diff = scope.call(&store.conn, "crew_diff", &json!({}))?;
    assert_eq!(diff.matches("=== Task ").count(), 4);
    for expected in [
        "=== Task 1: Probe monitor capabilities ===", "+probe",
        "=== Task 2: Build DDC/CI sync controller ===", "+fixed1",
        "=== Task 3: Build Omarchy bar widget ===", "+fixed2",
        "=== Task 4: Document usage in README ===", "+docs",
    ] {
        assert!(diff.contains(expected), "{diff}");
    }
    drive(&mut engine)?;
    assert_eq!(runtime(&fixture, &sid)?["status"], "done");
    assert!(rejected(&fixture, &sid)?.is_empty());
    assert_eq!(statuses(&fixture, &sid)?, [TaskStatus::Accepted; 5]);
    let tasks = db::tasks(&store.conn, &sid)?;
    assert_eq!(tasks[4].input.title, "Address final review findings");
    assert_eq!(tasks[4].review.as_ref().unwrap()["notes"], "minor naming nit");
    let events = db::events(&store.conn, &sid)?;
    let turns = events.iter().filter(|e| e.kind == "turn").collect::<Vec<_>>();
    let usage = events.iter().filter(|e| e.kind == "turn_usage").collect::<Vec<_>>();
    let expected = [
        (Coordinator, "user_message", None), (Planner, "plan", None),
        (Coordinator, "plan_summary", None), (Coordinator, "user_message", None),
        (Executor, "execute", Some(1)), (Tester, "test", Some(1)),
        (Executor, "execute", Some(2)), (Tester, "test", Some(2)),
        (Executor, "rework", Some(2)), (Tester, "recheck", Some(2)),
        (Executor, "execute", Some(3)), (Tester, "test", Some(3)),
        (Executor, "rework", Some(3)), (Tester, "recheck", Some(3)),
        (Executor, "execute", Some(4)), (Reviewer, "final_review", None),
        (Executor, "execute", Some(5)), (Reviewer, "recheck", Some(5)),
        (Coordinator, "final_summary", Some(5)),
    ];
    assert_eq!((turns.len(), usage.len()), (19, 19));
    for (role, count) in [(Coordinator, 4), (Planner, 1), (Executor, 7), (Tester, 5), (Reviewer, 2)] {
        assert_eq!(turns.iter().filter(|t| t.role == Some(role)).count(), count, "{role}");
    }
    for ((turn, report), (role, reason, ord)) in turns.iter().zip(usage).zip(expected) {
        assert_eq!(report.parent_id, Some(turn.id));
        for event in [*turn, report] {
            assert_eq!(event.role, Some(role));
            assert_eq!(event.payload["reason"], reason);
            assert_eq!(event.payload["task_ord"], json!(ord));
        }
    }
    let failures = texts(&fixture, &sid, "check_failed")?;
    assert_eq!(failures.len(), 3);
    for (failure, (index, bug, before, after)) in failures.iter().zip([
        (8, off_mode, "-bug1", "+fixed1"), (12, slider, "-bug2", "+fixed2"), (16, guard, "-fixed1", "+fixed3"),
    ]) {
        assert!(failure.contains(bug));
        assert!(turns[index].text.contains(bug));
        let prompt = &turns[index + 1].text;
        assert!(prompt.contains(bug) && prompt.contains(before) && prompt.contains(after), "{prompt}");
    }
    for (file, content) in [("probe.py", "probe"), ("sync.py", "fixed3"), ("widget.qml", "fixed2"), ("README.md", "docs")] {
        assert_eq!(fs::read_to_string(fixture.folder.join(file))?, content);
    }
    Ok(())
}

#[test]
fn new_workflow_handles_pause_stoj_restart_try_limit_and_undo() -> Result<()> {
    use Role::*;
    let hard_plan = |reply: &str| -> Result<(Fixture, Engine)> {
        let plan = json!({"tasks":[
            {"title":"First","level":"hard","verify_md":"Check first"},
            {"title":"Second","level":"hard","verify_md":"Check second"}
        ]});
        let fixture = Fixture::new(Script([
            (Coordinator, vec![vec![assign(Planner)], plan_summary(), vec![assign(Executor)], vec![message(reply)]]),
            (Planner, vec![vec![call("crew_submit_plan", plan)]]),
            (Executor, vec![vec![write("one", "first"), done()], vec![write("two", "second"), done()],
                vec![write("one", "corrected"), done()]]),
            (Tester, vec![vec![test("pass")], vec![test("pass")]]),
            (Reviewer, vec![vec![call("crew_review", json!({"verdict":"fail","findings":["Correct first"]}))],
                vec![review("pass")]]),
        ].into()))?;
        fs::write(fixture.folder.join("two"), "original")?;
        let mut engine = fixture.create(auto_snapshot_config())?;
        approve_plan(&mut engine, &fixture)?;
        Ok((fixture, engine))
    };

    // Restart once while paused on task 2 and again during the combined fix.
    let (fixture, mut engine) = hard_plan("Delivered.")?;
    let sid = engine.id().to_owned();
    let store = fixture.store()?;
    let tasks = db::tasks(&store.conn, &sid)?;
    step_to_assignment(&mut engine, &fixture, Executor, Some(tasks[1].id))?;
    assert_eq!(statuses(&fixture, &sid)?, [TaskStatus::Accepted, TaskStatus::Running]);
    engine.command(Command::Pause)?;
    drop(engine);
    let mut engine = fixture.restore(&sid)?;
    assert_eq!(runtime(&fixture, &sid)?["status"], "paused");
    engine.command(Command::Resume)?;
    step_to_assignment(&mut engine, &fixture, Reviewer, None)?;
    assert_eq!(statuses(&fixture, &sid)?, [TaskStatus::Accepted; 2]);
    step_to_assignment(&mut engine, &fixture, Executor, None)?;
    let tasks = db::tasks(&store.conn, &sid)?;
    assert_eq!(tasks.len(), 3);
    let fix = &tasks[2];
    assert_eq!(fix.input.title, "Address final review findings");
    let before = runtime(&fixture, &sid)?;
    assert_eq!(before["active"]["task"], fix.id);
    assert_eq!(before["goal_review"]["tasks"], json!([tasks[0].id, tasks[1].id]));
    assert_eq!(before["goal_review"]["fix_task"], fix.id);
    let failed = &before["failed_check"][fix.id.to_string()];
    assert_eq!(failed["role"], "reviewer");
    assert_eq!(failed["findings"], "- Correct first");
    drop(engine);
    let mut engine = fixture.restore(&sid)?;
    let restored = runtime(&fixture, &sid)?;
    for key in ["goal_review", "failed_check"] {
        assert_eq!(restored[key], before[key]);
    }
    drive(&mut engine)?;
    let state = runtime(&fixture, &sid)?;
    assert_eq!(state["status"], "done");
    assert!(state["goal_review"].is_null());
    assert_eq!(state["failed_check"], json!({}));
    assert_eq!(statuses(&fixture, &sid)?, [TaskStatus::Accepted; 3]);
    let events = db::events(&store.conn, &sid)?;
    let turns = events.iter().filter(|e| e.kind == "turn").collect::<Vec<_>>();
    assert_eq!(turns.iter().map(|t| t.role.unwrap()).collect::<Vec<_>>(), [
        Coordinator, Planner, Coordinator, Coordinator, Executor, Tester, Executor, Tester,
        Reviewer, Executor, Reviewer, Coordinator,
    ]);
    assert_eq!(turns[8].payload["reason"], "final_review");
    assert_eq!(turns[10].payload["reason"], "recheck");
    assert!(turns[10].text.contains("Correct first") && turns[10].text.contains("+corrected"));

    // Undo task 2 first. Its snapshot must leave the later fix to task 1 intact.
    let one = fixture.folder.join("one");
    let two = fixture.folder.join("two");
    assert_eq!(fs::read_to_string(&two)?, "second");
    assert_eq!(fs::read_to_string(&one)?, "corrected");
    engine.command(Command::Undo(tasks[1].id, None, "undo".into()))?;
    assert_eq!(fs::read_to_string(&two)?, "original");
    assert_eq!(fs::read_to_string(&one)?, "corrected");
    engine.command(Command::Undo(fix.id, None, "undo".into()))?;
    assert_eq!(fs::read_to_string(&one)?, "first");
    assert_eq!(fs::read_to_string(&two)?, "original");

    // A user interruption during review takes priority over dispatching the fix.
    let (fixture, mut engine) = hard_plan("Stopped.")?;
    let sid = engine.id().to_owned();
    step_to_assignment(&mut engine, &fixture, Reviewer, None)?;
    engine.command(Command::Message("stoj".into()))?;
    drive(&mut engine)?;
    assert_eq!(runtime(&fixture, &sid)?["status"], "done");
    let tasks = db::tasks(&fixture.store()?.conn, &sid)?;
    assert_eq!(statuses(&fixture, &sid)?, [TaskStatus::Accepted, TaskStatus::Accepted, TaskStatus::Pending]);
    assert_eq!(tasks[2].input.title, "Address final review findings");
    assert_eq!(tasks[2].tries, 0);
    let events = db::events(&fixture.store()?.conn, &sid)?;
    let turns = events.iter().filter(|e| e.kind == "turn").collect::<Vec<_>>();
    assert_eq!(turns[turns.len() - 2].payload["reason"], "final_review");
    let stop = turns.last().unwrap();
    assert_eq!(stop.role, Some(Coordinator));
    assert!(stop.text.contains("stoj"));
    assert!(texts(&fixture, &sid, "followup")?.is_empty());
    assert!(rejected(&fixture, &sid)?.is_empty());

    // Only the user's retry decision should bring the Coordinator back.
    let fixture = Fixture::new(Script([
        (Coordinator, vec![vec![assign(Planner)], plan_summary(), vec![assign(Executor)],
            vec![assign(Executor)], vec![message("Delivered.")]]),
        (Planner, vec![vec![call("crew_submit_plan", task())]]),
        (Executor, ["first", "second", "third", "fixed"].map(|v| vec![write("sample", v), done()]).into()),
        (Tester, ["fail", "fail", "fail", "pass"].map(|v| vec![test(v)]).into()),
        (Reviewer, vec![vec![review("pass")]]),
    ].into()))?;
    let mut engine = fixture.create(auto_snapshot_config())?;
    approve_plan(&mut engine, &fixture)?;
    let sid = engine.id().to_owned();
    drive(&mut engine)?;
    let store = fixture.store()?;
    let task = &db::tasks(&store.conn, &sid)?[0];
    assert_eq!((task.status, task.tries), (TaskStatus::Blocked, 3));
    assert_eq!(runtime(&fixture, &sid)?["waiting"]["Retry"]["task"], task.id);
    let events = db::events(&store.conn, &sid)?;
    let turns = events.iter().filter(|e| e.kind == "turn").map(|e| (e.role.unwrap(), e.payload["reason"].as_str().unwrap()));
    assert_eq!(turns.collect::<Vec<_>>(), [
        (Coordinator, "user_message"), (Planner, "plan"), (Coordinator, "plan_summary"),
        (Coordinator, "user_message"), (Executor, "execute"), (Tester, "test"),
        (Executor, "rework"), (Tester, "recheck"), (Executor, "rework"), (Tester, "recheck"),
    ]);
    engine.command(Command::Answer("retry".into()))?;
    assert_eq!(db::tasks(&store.conn, &sid)?[0].tries, 0);
    step_to_assignment(&mut engine, &fixture, Coordinator, Some(task.id))?;
    let state = runtime(&fixture, &sid)?;
    assert!(state["waiting"].is_null());
    assert_eq!(state["active"]["reason"], "try_limit");
    drive(&mut engine)?;
    assert_eq!(runtime(&fixture, &sid)?["status"], "done");
    assert_eq!(statuses(&fixture, &sid)?, [TaskStatus::Accepted]);
    assert_eq!(db::tasks(&store.conn, &sid)?[0].tries, 1);
    assert!(rejected(&fixture, &sid)?.is_empty());
    Ok(())
}

#[test]
fn unplanned_task_calls_planner_only_after_second_failure_or_harder_and_dispatches_retry_directly() -> Result<()> {
    use Role::*;
    let catalog = crate::live::ModelInfo {
        id: "m1".into(), efforts: ["low", "medium", "high"].map(str::to_owned).into(),
        default_effort: Some("low".into()), ..Default::default()
    };

    // Case 1: Single failed check on an unplanned normal task -> direct Executor rework with higher effort, NO Planner.
    let script = Script([
        (Coordinator, vec![vec![call("crew_run", json!({"role":"executor","level":"normal","instruction":"Implement feature"}))],
            vec![message("Done.")]]),
        (Planner, vec![vec![call("crew_submit_plan", task())]]),
        (Executor, vec![
            vec![write("app.txt", "v1"), done()],
            vec![write("app.txt", "v2"), done()],
        ]),
        (Tester, vec![vec![test("fail")], vec![test("pass")]]),
        (Reviewer, vec![vec![review("pass")]]),
    ].into());
    let fixture = Fixture::new(script.clone())?;
    let (mut engine, stats) = counting_crew(&fixture, &script)?;
    stats.lock().unwrap().catalog = Some(catalog.clone());
    engine.command(Command::SetRole(Executor, Some(RoleConfig {
        agent: AgentKind::Codex, model: "m1".into(), effort: "low".into(), subagents: Vec::new(),
    })))?;
    drive(&mut engine)?;
    let sid = engine.id().to_owned();
    let events = db::events(&fixture.store()?.conn, &sid)?;
    let turns = events.iter().filter(|e| e.kind == "turn").collect::<Vec<_>>();
    assert_eq!(turns.iter().map(|t| t.role.unwrap()).collect::<Vec<_>>(), [
        Coordinator, Executor, Tester, Executor, Tester, Reviewer, Coordinator,
    ]);
    assert_eq!(turns[1].payload["effort"], "low");
    assert_eq!(turns[3].payload["effort"], "medium");
    assert_eq!(turns[3].payload["reason"], "rework");

    // Case 2: Two failed checks on an unplanned normal task -> 1st goes directly to Executor (higher effort),
    // 2nd calls Planner (plan_retry), then retry plan dispatches Executor directly without Coordinator!
    let script = Script([
        (Coordinator, vec![vec![call("crew_run", json!({"role":"executor","level":"normal","instruction":"Implement feature"}))],
            vec![message("Done after retry plan.")]]),
        (Planner, vec![vec![call("crew_submit_plan", task())]]),
        (Executor, vec![
            vec![write("app.txt", "v1"), done()],
            vec![write("app.txt", "v2"), done()],
            vec![write("app.txt", "v3"), done()],
        ]),
        (Tester, vec![vec![test("fail")], vec![test("fail")], vec![test("pass")]]),
        (Reviewer, vec![vec![review("pass")]]),
    ].into());
    let fixture = Fixture::new(script.clone())?;
    let (mut engine, stats) = counting_crew(&fixture, &script)?;
    stats.lock().unwrap().catalog = Some(catalog);
    engine.command(Command::SetRole(Executor, Some(RoleConfig {
        agent: AgentKind::Codex, model: "m1".into(), effort: "low".into(), subagents: Vec::new(),
    })))?;
    drive(&mut engine)?;
    let sid = engine.id().to_owned();
    let events = db::events(&fixture.store()?.conn, &sid)?;
    let turns = events.iter().filter(|e| e.kind == "turn").collect::<Vec<_>>();
    assert_eq!(turns.iter().map(|t| t.role.unwrap()).collect::<Vec<_>>(), [
        Coordinator, Executor, Tester, Executor, Tester, Planner, Executor, Tester, Reviewer, Coordinator,
    ]);
    assert_eq!(turns[5].payload["reason"], "plan_retry");
    assert_eq!(turns[6].payload["reason"], "rework");
    assert_eq!(turns[6].payload["effort"], "medium");

    // Case 3: Executor asks harder: true on normal unplanned task -> immediately calls Planner, then Executor directly (no Coordinator);
    // and user message queued during Planner still takes priority over dispatching Executor.
    let fixture = Fixture::new(Script([
        (Coordinator, vec![vec![call("crew_run", json!({"role":"executor","level":"normal","instruction":"Implement feature"}))],
            vec![message("Stopped on user request.")]]),
        (Planner, vec![vec![call("crew_submit_plan", task())]]),
        (Executor, vec![
            vec![call("crew_ask", json!({"question":"Needs architectural plan","harder":true,"scope":"ordinary"}))],
            vec![write("app.txt", "should-not-run"), done()],
        ]),
    ].into()))?;
    let mut engine = fixture.create(auto_snapshot_config())?;
    step_to_assignment(&mut engine, &fixture, Planner, None)?;
    engine.command(Command::Message("stoj".into()))?;
    drive(&mut engine)?;
    let sid = engine.id().to_owned();
    let events = db::events(&fixture.store()?.conn, &sid)?;
    let turns = events.iter().filter(|e| e.kind == "turn").collect::<Vec<_>>();
    assert_eq!(turns.iter().map(|t| t.role.unwrap()).collect::<Vec<_>>(), [
        Coordinator, Executor, Planner, Coordinator,
    ]);
    assert_eq!(turns[3].text, "stoj");
    assert!(!fixture.folder.join("app.txt").exists());
    Ok(())
}

#[test]
fn final_review_covers_all_current_goal_tasks_excludes_previous_goals_and_names_truncated_tasks() -> Result<()> {
    use Role::*;
    let plan = json!({"tasks":[
        {"title":"Check system state","level":"simple","verify_md":"Read status"},
        {"title":"Normal helper","level":"normal","verify_md":"Run helper"},
        {"title":"Hard core","level":"hard","verify_md":"Run core"},
        {"title":"Simple readme","level":"simple","verify_md":"Check readme"}
    ]});
    let big = "x".repeat(160_000);
    let fixture = Fixture::new(Script([
        (Coordinator, vec![
            // Goal 1: normal task only -> no final review.
            vec![call("crew_run", json!({"role":"executor","level":"normal","instruction":"Goal 1 work"}))],
            vec![message("Goal 1 done.")],
            // Goal 2: planned 4 tasks (simple no-change, normal, hard, simple).
            vec![assign(Planner)],
            plan_summary(),
            vec![assign(Executor)],
            vec![message("Goal 2 done.")],
        ]),
        (Planner, vec![vec![call("crew_submit_plan", plan)]]),
        (Executor, vec![
            vec![write("goal1.txt", "from-goal-1"), done()],
            vec![call("crew_done", json!({"summary":"Verified hardware state ok","verification":"Read sysfs"}))],
            vec![write("normal.txt", &big), done()],
            vec![write("hard.txt", &big), done()],
            vec![write("readme.txt", "final docs"), done()],
        ]),
        (Tester, vec![vec![test("pass")], vec![test("pass")], vec![test("pass")]]),
        (Reviewer, vec![vec![review("pass")]]),
    ].into()))?;
    let mut engine = fixture.create(auto_snapshot_config())?;
    let sid = engine.id().to_owned();
    let store = fixture.store()?;
    // Goal 1 completes with NO Reviewer turn.
    drive(&mut engine)?;
    assert_eq!(runtime(&fixture, &sid)?["status"], "done");
    assert!(!db::events(&store.conn, &sid)?.iter().any(|e| e.role == Some(Reviewer)));
    // Goal 2 starts -> plan -> approve -> runs through to final review.
    engine.command(Command::Message("Start goal 2".into()))?;
    drive(&mut engine)?;
    assert_eq!(runtime(&fixture, &sid)?["plan_pending_approval"], true);
    engine.command(Command::Message("go".into()))?;
    step_to_assignment(&mut engine, &fixture, Reviewer, None)?;
    let events = db::events(&store.conn, &sid)?;
    let review_turn = events.iter().rev().find(|e| e.kind == "turn" && e.role == Some(Reviewer)).unwrap();
    // Prompt lists all 4 tasks of Goal 2 (and NOT Task 1 from Goal 1), with outcome for the no-change task.
    assert!(!review_turn.text.contains("Goal 1 work"), "{}", review_turn.text);
    assert!(review_turn.text.contains("Task 2: Check system state"), "{}", review_turn.text);
    assert!(review_turn.text.contains("Verified hardware state ok"), "{}", review_turn.text);
    assert!(review_turn.text.contains("Task 3: Normal helper"), "{}", review_turn.text);
    assert!(review_turn.text.contains("Task 4: Hard core"), "{}", review_turn.text);
    assert!(review_turn.text.contains("Task 5: Simple readme"), "{}", review_turn.text);
    // Combined crew_diff excludes Goal 1's file and names the truncated/omitted tasks (3, 4, 5).
    let scope = tools::Scope::bind(&store.conn, &sid, Reviewer, None)?;
    let diff = scope.call(&store.conn, "crew_diff", &json!({}))?;
    assert!(!diff.contains("goal1.txt"), "{diff}");
    assert!(diff.contains("=== Task 3: Normal helper ==="), "{diff}");
    assert!(diff.contains("Diff truncated"), "{diff}");
    assert!(diff.contains("4") && diff.contains("5"), "truncation note must name tasks to open individually: {diff}");
    drive(&mut engine)?;
    assert_eq!(runtime(&fixture, &sid)?["status"], "done");
    Ok(())
}

#[test]
fn codex_tester_starts_fresh_session_per_new_task_without_old_seed_and_reuses_session_on_recheck() -> Result<()> {
    use Role::*;
    let plan = json!({"tasks":[
        {"title":"Task Alpha","level":"normal","verify_md":"Verify alpha"},
        {"title":"Task Beta","level":"normal","verify_md":"Verify beta"}
    ]});
    let script = Script([
        (Coordinator, vec![vec![assign(Planner)], plan_summary(), vec![assign(Executor)], vec![message("All done.")]]),
        (Planner, vec![vec![call("crew_submit_plan", plan)]]),
        (Executor, vec![
            vec![write("alpha.txt", "bad"), call("crew_done", json!({"summary":"Alpha v1","verification":"Ran alpha"}))],
            vec![write("alpha.txt", "good"), call("crew_done", json!({"summary":"Alpha v2","verification":"Re-ran alpha"}))],
            vec![write("beta.txt", "ok"), call("crew_done", json!({"summary":"Beta v1","verification":"Ran beta"}))],
        ]),
        (Tester, vec![
            vec![call("crew_test", json!({"result":"fail","evidence":"Alpha broke uniquely_alpha_err","failures":["uniquely_alpha_err"]}))],
            vec![test("pass")],
            vec![test("pass")],
        ]),
        (Reviewer, vec![vec![review("pass")]]),
    ].into());
    let fixture = Fixture::new(script.clone())?;
    let (mut engine, stats) = counting_crew(&fixture, &script)?;
    engine.command(Command::SetRole(Tester, Some(RoleConfig {
        agent: AgentKind::Codex, model: "m1".into(), effort: "low".into(), subagents: Vec::new(),
    })))?;
    approve_plan(&mut engine, &fixture)?;
    drive(&mut engine)?;
    let sid = engine.id().to_owned();
    assert_eq!(runtime(&fixture, &sid)?["status"], "done");
    let st = stats.lock().unwrap();
    // Tester ran 3 turns: Task 1 fail (build #1), Task 1 recheck (reuses build #1), Task 2 new task (fresh build #2).
    assert_eq!(st.builds.iter().filter(|(r, _)| *r == Tester).count(), 2, "builds={:?}", st.builds);
    let sends: Vec<_> = st.sends.iter().filter(|t| t.role == Tester).collect();
    assert_eq!(sends.len(), 3);
    // Task 2 prompt has goal, Task 2 details, Executor report for Task 2, changed file beta.txt,
    // and NO cross-task seed or Task 1 transcript.
    let task2_prompt = &sends[2].text;
    assert!(task2_prompt.contains("Task Beta"), "{task2_prompt}");
    assert!(task2_prompt.contains("Beta v1"), "{task2_prompt}");
    assert!(task2_prompt.contains("beta.txt"), "{task2_prompt}");
    assert!(task2_prompt.contains("Update the sample"), "goal missing: {task2_prompt}");
    assert!(!seeded(sends[2]), "should not seed older tasks: {task2_prompt}");
    assert!(!task2_prompt.contains("uniquely_alpha_err"), "should not carry Task 1 failure: {task2_prompt}");
    assert!(!task2_prompt.contains("Alpha v1"), "should not carry Task 1 report: {task2_prompt}");
    Ok(())
}

#[test]
fn four_task_plan_scenario_under_always_checks_verifies_thorough_turn_counts() -> Result<()> {
    use Role::*;
    let plan = json!({"tasks":[
        {"title":"Probe monitor capabilities","level":"normal","verify_md":"Inspect probe output"},
        {"title":"Build DDC/CI sync controller","level":"hard","verify_md":"Check off mode"},
        {"title":"Build Omarchy bar widget","level":"hard","verify_md":"Check slider"},
        {"title":"Document usage in README","level":"simple","verify_md":"Read usage instructions"}
    ]});
    let off_mode = "sync off mode writes to wrong path";
    let slider = "missing brightness slider";
    let guard = "missing error guard in widget.qml";
    let fail = |bug: &str| call("crew_test", json!({"result":"fail","evidence":"Regression reproduced","failures":[bug]}));
    let fixture = Fixture::new(Script([
        (Coordinator, vec![vec![assign(Planner)], plan_summary(), vec![assign(Executor)], vec![message("Delivered.")]]),
        (Planner, vec![vec![call("crew_submit_plan", plan)]]),
        (Executor, vec![
            vec![write("probe.py", "probe"), done()],
            vec![write("sync.py", "bug1"), done()],
            vec![write("sync.py", "fixed1"), done()],
            vec![write("widget.qml", "bug2"), done()],
            vec![write("widget.qml", "fixed2"), done()],
            vec![write("widget.qml", "fixed3"), done()],
            vec![write("README.md", "docs"), done()],
        ]),
        (Tester, vec![
            vec![test("pass")],               // Task 1
            vec![fail(off_mode)],             // Task 2 fail #1
            vec![test("pass")],               // Task 2 recheck
            vec![fail(slider)],               // Task 3 fail #2
            vec![test("pass")],               // Task 3 recheck (Reviewer fail skips Tester!)
            vec![test("pass")],               // Task 4 (simple still tested under Check::Always)
        ]),
        (Reviewer, vec![
            vec![review("pass")],             // Task 1
            vec![review("pass")],             // Task 2
            vec![call("crew_review", json!({"verdict":"fail","findings":[guard]}))], // Task 3 fail #3
            vec![call("crew_review", json!({"verdict":"pass","findings":[],"notes":"minor naming nit"}))], // Task 3 recheck
            vec![review("pass")],             // Task 4 (simple still reviewed under Check::Always)
        ]),
    ].into()))?;
    let mut engine = fixture.create(CrewConfig {
        test: Check::Always, review: Check::Always, ..auto_snapshot_config()
    })?;
    let sid = engine.id().to_owned();
    let store = fixture.store()?;
    approve_plan(&mut engine, &fixture)?;
    drive(&mut engine)?;
    assert_eq!(runtime(&fixture, &sid)?["status"], "done");
    assert!(rejected(&fixture, &sid)?.is_empty());
    assert_eq!(statuses(&fixture, &sid)?, [TaskStatus::Accepted; 4]);
    let events = db::events(&store.conn, &sid)?;
    let turns = events.iter().filter(|e| e.kind == "turn").collect::<Vec<_>>();
    // 23 turns total (vs 30 in legacy flow: -6 Coordinator relay turns from 2.4, -1 Tester rerun after Reviewer fail from 2.3).
    assert_eq!(turns.len(), 23);
    for (role, count) in [(Coordinator, 4), (Planner, 1), (Executor, 7), (Tester, 6), (Reviewer, 5)] {
        assert_eq!(turns.iter().filter(|t| t.role == Some(role)).count(), count, "{role}");
    }
    assert_eq!(texts(&fixture, &sid, "check_failed")?.len(), 3);
    for (file, content) in [("probe.py", "probe"), ("sync.py", "fixed1"), ("widget.qml", "fixed3"), ("README.md", "docs")] {
        assert_eq!(fs::read_to_string(fixture.folder.join(file))?, content);
    }
    Ok(())
}
