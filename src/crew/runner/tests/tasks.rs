//! Background tasks and slash commands where the agent, the user and frag meet: what comes late, twice or not at all.

use super::*;
use crate::crew::calls::{self, Caller};
use crate::crew::policy;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

pub(super) fn task(id: &str, title: &str) -> BackgroundTask { BackgroundTask { id: id.into(), title: title.into(), running: true, ok: None } }

pub(super) fn starts(crew: &Crew, role: &'static str, tasks: Vec<BackgroundTask>) -> [Step; 2] {
    let agents = crew.agents.clone();
    [Step::Do(Box::new(move || { agents.world().tasks.insert(role.into(), tasks); })), Step::Event(DriverEvent::BackgroundChanged)]
}

pub(super) fn finished(id: &str, line: &str, ok: Option<bool>, exit: Option<i32>, tail: &str) -> Step {
    Step::Event(DriverEvent::TaskFinished { id: id.into(), line: line.into(), ok, exit, tail: tail.into() })
}

/// A step that holds the agent until the test says so.
pub(super) fn gate() -> (Step, impl Fn()) {
    let open = Arc::new(AtomicBool::new(false));
    let seen = open.clone();
    (Step::Until(Box::new(move || seen.load(Ordering::Relaxed))), move || open.store(true, Ordering::Relaxed))
}

pub(super) fn waits_for(id: &str) -> Step {
    Step::Call("crew_report", json!({"status":"partial","did":"Started it.","why":"It still runs.","waits_for":[id]}))
}

/// Only Claude goes on by itself when a task has ended.
pub(super) fn with_claude() -> Crew {
    let mut def = crew_without_checks(Mode::Auto);
    def.roles.get_mut("executor").unwrap().agent = AgentKind::Claude;
    Crew::with(def)
}

fn slash(name: &str) -> Command { Command::RunCommand { name: name.into(), args: String::new(), typed: Some(format!("/{name}")) } }

/// What Claude's stub needs to ask frag before a tool, as its hook and as its own check do.
const ASKS: &str = r#"
import os
def answered():
    while True:
        frame = json.loads(sys.stdin.readline())
        if frame["type"] == "control_response": return frame["response"]["response"]
def hook(id, line):
    out(type="control_request", request_id="hook-" + id, request=dict(subtype="hook_callback", callback_id="frag-permission", tool_use_id=id,
        input=dict(hook_event_name="PreToolUse", permission_mode="auto", cwd=os.getcwd(), tool_name="Bash", tool_input=dict(command=line), tool_use_id=id)))
    return answered()
def asks(id, line):
    out(type="control_request", request_id="asks-" + id, request=dict(subtype="can_use_tool", tool_name="Bash", input=dict(command=line), tool_use_id=id))
    return answered()
def ended(id, text, error=False, **rest):
    out(type="user", message=dict(content=[dict(type="tool_result", tool_use_id=id, content=text, is_error=error)]), **rest)
def ruled(id): ended(id, "denied by a rule", True, tool_result_meta=[dict(id=id, non_execution_kind="permission-rule")])
def wait():
    while not os.path.exists(os.environ["WIRE"] + ".go"): time.sleep(0.01)
"#;

impl Crew {
    /// The Coordinator is Claude in the auto mode, whose own check decides.
    fn with_check(body: &str) -> Self {
        let mut crew = Self::with_stub(COORDINATOR, AgentKind::Claude, claude(&format!("{ASKS}{body}")));
        crew.tell(Command::Mode(Mode::Auto));
        crew
    }

    /// Something the role's agent says while nobody looks.
    pub(super) fn hears(&mut self, role: &str, step: Step) {
        let Step::Event(event) = step else { panic!("no event") };
        self.runner.as_mut().unwrap().live(role).events.push_back(event);
    }

    /// The role's agent is a stub program behind the real driver. The other roles are scripted.
    fn with_stub(role: &'static str, agent: AgentKind, script: String) -> Self {
        let mut def = crew_without_checks(Mode::Bypass);
        def.roles.get_mut(role).unwrap().agent = agent;
        let mut crew = Self::with(def);
        let (mocks, paths, wire) = (crew.agents.clone(), crew.paths.clone(), crew.wire());
        crew.runner.as_mut().unwrap().start = Box::new(move |start| {
            if start.role != role { return mocks.start(start); }
            let mut stub = Program::new("python3");
            stub.current_dir(start.cwd).args(["-u", "-c", &script]).env("WIRE", &wire);
            agents::start_with(stub, &start, &paths)
        });
        crew
    }

    /// Where a stub writes the texts of its turns.
    fn wire(&self) -> PathBuf { self.paths.data_dir.join("wire") }

    /// Steps until then: a program answers when it wants.
    fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let end = Instant::now() + Duration::from_secs(15);
        while !done(self) {
            assert!(Instant::now() < end, "never came: {what}; {:?}", self.events(Kind::Error));
            self.runner.as_mut().unwrap().step().unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn fate(&self, id: i64) -> Fate { db::fate(&self.store.conn, id).unwrap() }

    fn rows(&self) -> Vec<db::Task> { db::tasks(&self.store.conn, &self.session).unwrap() }

    fn title(&self) -> String { self.store.session(&self.session).unwrap().title }

    fn alive(&self) -> Vec<String> { self.agents.world().alive.clone() }
}

/// Speaks Claude's protocol. `turn(n, text)` of the body is called for each message, `stop(id)` for a task that is to stop.
fn claude(body: &str) -> String {
    format!(r#"
import json, sys, time
sid = sys.argv[sys.argv.index("--session-id") + 1]
def out(**frame): print(json.dumps(dict(frame, session_id=sid)), flush=True)
def system(kind, **rest): out(type="system", subtype=kind, **rest)
def say(text): out(type="assistant", message=dict(content=[dict(type="text", text=text)]))
def bash(id, line): out(type="assistant", message=dict(content=[dict(type="tool_use", id=id, name="Bash", input=dict(command=line))]))
def result(text, **rest): out(type="result", subtype="success", is_error=False, result=text, **rest)
def listed(*ids): system("background_tasks_changed", tasks=[dict(task_id=id, task_type="local_bash", description="a task") for id in ids])
def started(id, tool): system("task_started", task_id=id, tool_use_id=tool, task_type="local_bash", description="a task")
OWN = dict(kind="task-notification", producer="session-task")
def stop(id): pass
{body}
n = 0
for raw in sys.stdin:
    call = json.loads(raw)
    if call["type"] == "control_request":
        request = call["request"]
        if request["subtype"] == "stop_task": stop(request["task_id"])
        out(type="control_response", response=dict(request_id=call["request_id"], subtype="success", response=dict(commands=[dict(name="review", description="", source="project")])))
    elif call["type"] == "user":
        n += 1
        system("init")
        turn(n, call["message"]["content"])
"#)
}

#[test]
fn review28_1_a_failed_command_without_a_known_task_counts_for_the_turn() {
    let mut crew = Crew::with(crew_without_checks(Mode::Bypass));
    let line = "cargo test";
    crew.agents.turn(COORDINATOR, [give("executor", "test it")]);
    crew.agents.turn("executor", [Step::Ask(command(line), vec![finished("c1", line, Some(false), Some(101), "one failed")]),
        report("done", "Tested."), done("")]);
    crew.agents.turn(COORDINATOR, [done("")]);
    crew.say("go");
    assert_eq!(crew.job(1).state, JobState::Partial);
    assert_eq!(crew.open_items().iter().filter(|item| item.contains(line) && item.contains("101")).count(), 1, "{:?}", crew.open_items());
    assert_eq!(crew.events(Kind::Command)[0].job, Some(1));
}

#[test]
fn review28_1_a_failed_command_between_turns_is_open_on_the_last_job() {
    for exit in [Some(101), None] {
        let mut crew = Crew::with(crew_without_checks(Mode::Bypass));
        crew.agents.turn(COORDINATOR, [give("executor", "test it"), give("planner", "plan it")]);
        crew.agents.turn("executor", [report("done", "Started."), done(""), finished("c1", "cargo test", Some(false), exit, "one failed")]);
        crew.agents.turn("planner", [report("done", "Planned."), done("")]);
        crew.agents.turn(COORDINATOR, [done("")]);
        crew.say("go");
        let items = db::open_items(&crew.store.conn, &crew.session).unwrap();
        assert!(matches!(&items[..], [(1, items)] if items.iter().any(|item| item.contains("cargo test"))), "{exit:?}: {items:?}");
    }
}

/// The task was given up as lost before its agent told how it ended.
#[test]
fn review28_1_a_failure_that_comes_after_the_end_is_open_on_its_job() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "test it")]);
    crew.agents.turn("executor", starts(&crew, "executor", vec![task("b1", "cargo test")]).into_iter().chain([report("done", "Started."), done(""),
        finished("b1", "cargo test", None, None, ""), finished("b1", "cargo test", Some(false), None, "")]));
    crew.agents.turn(COORDINATOR, [done("")]);
    crew.say("go");
    assert_eq!(crew.open_items(), ["executor: not done: background task 'cargo test' failed"]);
}

/// The turn of Claude comes after its notification, not with it.
#[test]
fn review28_2_a_job_waits_for_the_turn_claude_begins_itself() {
    let mut crew = with_claude();
    let (hold, open) = gate();
    crew.agents.turn(COORDINATOR, [give("executor", "build")]);
    crew.agents.turn("executor", starts(&crew, "executor", vec![task("b1", "build")]).into_iter().chain([waits_for("b1"), done(""),
        finished("b1", "build", Some(true), Some(0), "Built"), hold,
        Step::Event(DriverEvent::TurnStarted), report("done", "Built."), done("")]));
    crew.agents.turn(COORDINATOR, [done("Built.")]);
    assert_eq!(crew.say("build"), State::Works);
    crew.pass(9_000);
    assert_eq!(crew.run(), State::Works);
    assert_eq!(crew.agents.sent("executor").len(), 1, "Claude goes on by itself");
    open();
    assert_eq!(crew.run(), State::Idle);
    assert_eq!((crew.job(1).state, crew.agents.sent("executor").len()), (JobState::Done, 1));
}

#[test]
fn review28_2_a_job_is_sent_when_claude_does_not_begin() {
    let mut crew = with_claude();
    crew.agents.turn(COORDINATOR, [give("executor", "build")]);
    crew.agents.turn("executor", starts(&crew, "executor", vec![task("b1", "build")]).into_iter()
        .chain([waits_for("b1"), done(""), finished("b1", "build", Some(true), Some(0), "Built")]));
    crew.agents.turn("executor", [report("done", "Built."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Built.")]);
    crew.say("build");
    assert_eq!(crew.agents.sent("executor").len(), 1);
    crew.pass(10_000);
    assert_eq!(crew.run(), State::Idle);
    assert!(crew.agents.sent("executor")[1].contains("Built"));
}

/// The output of a task that has ended can come later than frag waits for it.
#[test]
fn review28_2_a_late_notification_makes_no_answer() {
    let mut crew = Crew::with_stub(COORDINATOR, AgentKind::Claude, claude(r#"
def turn(n, text):
    bash("t1", "cargo build")
    listed("b1")
    started("b1", "t1")
    result("Started.")
    system("task_updated", task_id="b1", patch=dict(status="completed"))
    time.sleep(1.4)
    system("task_notification", task_id="b1", status="completed", summary="Background command \"a task\" completed (exit code 0)")
    listed()
    system("init")
    say("The build passed.")
    result("The build passed.", origin=OWN)
"#));
    crew.say("build");
    crew.until("Claude's own turn", |crew| crew.texts(Kind::Said).contains(&"The build passed.".into()) || crew.answers().len() > 1);
    assert_eq!(crew.answers(), ["Started."]);
    let row = &crew.rows()[0];
    assert_eq!((row.state, row.tail.contains("exit code 0")), (db::TaskState::Done, true));
}

/// A task that ended in the user's turn can wake Claude after it.
#[test]
fn review28_2_a_turn_for_a_task_of_the_turn_before_makes_no_answer() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, starts(&crew, COORDINATOR, vec![task("b1", "cargo check")]).into_iter()
        .chain([finished("b1", "cargo check", Some(true), Some(0), ""), done("Checked."),
            Step::Event(DriverEvent::TurnStarted), done("The task has ended.")]));
    crew.say("check it");
    assert_eq!((crew.answers(), crew.texts(Kind::Said)), (vec!["Checked.".to_owned()], vec!["The task has ended.".to_owned()]));
}

/// Claude tells only at the end of its turn that a task woke it, for example one of a subagent.
#[test]
fn review28_2_a_turn_for_a_notification_is_known_by_its_origin() {
    let mut crew = Crew::with_stub(COORDINATOR, AgentKind::Claude, claude(r#"
def turn(n, text):
    result("Started.")
    system("init")
    say("The subagent is done.")
    result("The subagent is done.", origin=OWN)
"#));
    crew.say("go");
    crew.until("Claude's own turn", |crew| crew.texts(Kind::Said).len() + crew.answers().len() > 1);
    assert_eq!((crew.answers(), crew.texts(Kind::Said)), (vec!["Started.".to_owned()], vec!["The subagent is done.".to_owned()]));
}

#[test]
fn review28_2_claudes_own_turn_does_not_end_the_users() {
    let mut crew = Crew::with_stub(COORDINATOR, AgentKind::Claude, claude(r#"
def turn(n, text):
    if n == 2:
        say("The build passed.")
        result("The build passed.", origin=OWN)
        time.sleep(0.3)
        system("init")
    say("Yes." if n == 2 else "Started.")
    result("Yes." if n == 2 else "Started.")
"#));
    crew.say("build");
    crew.until("the first answer", |crew| crew.answers().len() == 1);
    crew.say("are you there?");
    crew.until("the second answer", |crew| crew.answers().len() == 2);
    assert_eq!(crew.answers(), ["Started.", "Yes."]);
    assert!(crew.texts(Kind::Error).is_empty(), "{:?}", crew.texts(Kind::Error));
}

/// Codex tells of the end while it answers that the terminal is gone.
#[test]
fn review28_3_the_end_of_a_vanished_terminal_is_read_first() {
    let mut crew = Crew::with_stub("executor", AgentKind::Codex, r#"
import json, os, sys, time
def out(**frame): print(json.dumps(frame), flush=True)
terminal = dict(itemId="item-9", processId="31770", command="cargo test")
turns = lists = 0
wire = os.environ["WIRE"]
for raw in sys.stdin:
    call = json.loads(raw)
    method, result = call["method"], {}
    if method == "config/read": result = dict(config={})
    if method == "thread/start": result = dict(thread=dict(id="codex"))
    if method == "thread/backgroundTerminals/list":
        lists += 1
        # The first two calls belong to the turn that started it.
        if lists == 2:
            out(method="item/completed", params=dict(threadId="codex", item=dict(type="commandExecution", id="item-9", command="cargo test",
                processId="31770", status="completed", exitCode=0, aggregatedOutput="x" * 20000 + "END")))
        result = dict(data=[terminal] if lists == 1 else [])
    if method == "turn/start":
        turns += 1
        with open(wire, "a") as file: file.write(json.dumps(call["params"]["input"][-1]["text"]) + "\n")
        out(id=call["id"], result=dict(turn=dict(id=f"turn-{turns}")))
        out(method="turn/started", params=dict(threadId="codex", turn=dict(id=f"turn-{turns}")))
        while turns == 1 and not os.path.exists(wire + ".go"): time.sleep(0.01)
        out(method="turn/completed", params=dict(threadId="codex", turn=dict(id=f"turn-{turns}", status="completed", items=[])))
    elif "id" in call: out(id=call["id"], result=result)
"#.into());
    crew.agents.turn(COORDINATOR, [give("executor", "test it")]);
    crew.agents.turn(COORDINATOR, [done("Tested.")]);
    crew.say("test it");
    let wire = crew.wire();
    crew.until("the turn", |_| wire.exists());
    let caller = Caller { solo: false, session: crew.session.clone(), role: "executor".into(),
        driver: crew.runner.as_ref().unwrap().roles["executor"].process.as_ref().unwrap().id.clone() };
    let waits = json!({"status":"partial","did":"Started.","why":"It runs.","waits_for":["codex/31770"]});
    calls::call(&crew.store, &caller, "crew_report", &waits, None).unwrap();
    fs::write(wire.with_extension("go"), "").unwrap();
    crew.until("the answer", |crew| crew.answers().len() == 1);
    let row = &crew.rows()[0];
    assert_eq!((row.state, row.tail.len()), (db::TaskState::Done, 16 * 1024));
    let second: String = serde_json::from_str(fs::read_to_string(&wire).unwrap().lines().nth(1).unwrap()).unwrap();
    assert!(second.contains("codex/31770: done") && second.contains("xEND"), "{second}");
}

/// frag reads ahead while it records files. The list is newer then than what it looks at.
#[test]
fn review28_3_an_end_that_is_read_already_beats_the_list() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, starts(&crew, COORDINATOR, vec![task("b1", "cargo check")]).into_iter().chain([done("It runs.")]));
    crew.say("check it");
    crew.agents.world().tasks.clear();
    let end = DriverEvent::TaskFinished { id: "b1".into(), line: "cargo check".into(), ok: Some(true), exit: None, tail: String::new() };
    crew.runner.as_mut().unwrap().live(COORDINATOR).events.extend([DriverEvent::BackgroundChanged, end]);
    crew.run();
    assert_eq!(crew.rows()[0].state, db::TaskState::Done);
}

#[test]
fn review28_5_a_refused_command_leaves_the_process_and_its_tasks() {
    let mut crew = Crew::new();
    crew.agents.world().commands = vec!["review".into()];
    crew.agents.turn(COORDINATOR, starts(&crew, COORDINATOR, vec![task("b1", "npm run dev")]).into_iter().chain([done("It runs.")]));
    crew.say("start it");
    assert!(crew.refused(slash("typo")).contains("unknown mock command"));
    assert_eq!(crew.alive(), [COORDINATOR]);
    assert_eq!(crew.rows()[0].state, db::TaskState::Works);
    assert_eq!((crew.texts(Kind::User), crew.open_items()), (vec!["start it".to_owned()], Vec::<String>::new()));
}

#[test]
fn review28_5_a_command_refused_by_a_new_process_leaves_no_trace() {
    let mut crew = Crew::with_stub(COORDINATOR, AgentKind::Claude, claude("def turn(n, text): result('Reviewed.')"));
    let title = crew.title();
    assert!(crew.refused(slash("typo")).contains("unknown command '/typo'"));
    assert_eq!((crew.title(), crew.texts(Kind::User), crew.open_items()), (title, vec![], vec![]));
    assert!(crew.runner.as_ref().unwrap().roles[COORDINATOR].process.is_some(), "it is there for the next one");
    let runtime = db::load(&crew.store.conn, &crew.session).unwrap().runtime;
    assert_eq!(runtime["coordinator_commands"][0]["name"], "review");
    let id = db::send(&crew.store.conn, &crew.session, &slash("review")).unwrap();
    crew.until("the answer", |crew| crew.answers() == ["Reviewed."]);
    assert_eq!((crew.fate(id), crew.title()), (Fate::Applied, "/review".to_owned()));
}

#[test]
fn review28_5_an_agent_that_does_not_start_refuses_the_command() {
    let mut crew = Crew::new();
    crew.runner.as_mut().unwrap().start = Box::new(|_| bail!("no such program"));
    assert!(crew.refused(slash("review")).contains("no such program"));
    assert!(crew.texts(Kind::User).is_empty() && crew.open_items().is_empty());
}

/// Antigravity reports every command as a task.
#[test]
fn review28_6_a_command_that_ends_in_its_turn_is_no_background_task() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, starts(&crew, COORDINATOR, vec![task("c1", "ls")]).into_iter()
        .chain([finished("c1", "ls", Some(true), Some(0), "lib.rs"), done("One file.")]));
    crew.agents.turn(COORDINATOR, [done("Yes.")]);
    crew.say("how many files?");
    assert_eq!((crew.texts(Kind::Notice), crew.rows().len()), (vec![], 0));
    crew.say("sure?");
    assert_eq!(crew.agents.sent(COORDINATOR)[1], "sure?");
}

#[test]
fn review28_7_a_role_that_closes_stops_its_tasks_first() {
    let mut crew = Crew::new();
    crew.agents.world().stuck.insert("b2".into());
    let tasks = vec![task("b1", "npm run dev"), task("b2", "npm run watch")];
    crew.agents.turn(COORDINATOR, starts(&crew, COORDINATOR, tasks).into_iter().chain([done("They run.")]));
    crew.say("start them");
    crew.runner.as_mut().unwrap().leave().unwrap();
    assert!(crew.alive().is_empty());
    let stopped = crew.agents.world().stopped.clone();
    assert_eq!(stopped.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), ["b1", "b2"]);
    assert!(stopped[1].1 <= stopped[0].1 && stopped[0].1 <= Duration::from_secs(5), "one limit for all: {stopped:?}");
    let items = crew.open_items();
    assert!(matches!(&items[..], [item] if item.contains("npm run watch") && item.contains("it does not stop")), "{items:?}");
}

/// What Claude runs in the background is not in the group of its process.
#[test]
fn review28_7_claude_is_told_to_stop_its_task_before_it_is_ended() {
    let mut crew = Crew::with_stub(COORDINATOR, AgentKind::Claude, claude(r#"
import os
def turn(n, text):
    bash("t1", "npm run dev")
    started("b1", "t1")
    result("It runs.")
def stop(id):
    with open(os.environ["WIRE"], "w") as file: file.write(id)
"#));
    crew.say("start it");
    crew.until("the task", |crew| !crew.rows().is_empty() && crew.answers().len() == 1);
    crew.runner.as_mut().unwrap().leave().unwrap();
    assert_eq!(fs::read_to_string(crew.wire()).unwrap(), "b1");
    assert!(crew.open_items().is_empty(), "{:?}", crew.open_items());
}

#[test]
fn review28_7_a_pause_leaves_the_tasks_and_says_so() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "add it"), give("planner", "plan it")]);
    crew.agents.turn("executor", starts(&crew, "executor", vec![task("b1", "npm run dev")]).into_iter().chain([Step::Wait]));
    crew.say("go");
    assert_eq!(crew.tell(Command::Pause(true)), State::Paused);
    assert_eq!(crew.alive(), ["executor"]);
    assert_eq!((crew.rows()[0].state, crew.agents.world().stopped.len()), (db::TaskState::Works, 0));
    assert!(crew.texts(Kind::Notice).iter().any(|text| text.contains("npm run dev") && text.contains("executor")), "{:?}", crew.texts(Kind::Notice));
    assert!(crew.runner.as_ref().unwrap().busy());

    // The role gets a new process, so it waits for its task.
    assert_eq!(crew.tell(Command::Pause(false)), State::Works);
    assert_eq!(crew.agents.sent("executor").len(), 1);
    crew.agents.turn("executor", [report("done", "Added."), done("")]);
    crew.agents.turn("planner", [report("done", "Planned."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Both.")]);
    crew.tell(Command::StopTask { role: "executor".into(), task: "b1".into() });
    assert_eq!((crew.answers(), crew.job(1).state), (vec!["Both.".to_owned()], JobState::Done));
}

/// A paused crew does not work, also when Claude begins by itself.
#[test]
fn review28_7_a_turn_that_begins_in_a_pause_is_interrupted() {
    let mut crew = Crew::new();
    let (hold, open) = gate();
    crew.agents.turn(COORDINATOR, starts(&crew, COORDINATOR, vec![task("b1", "npm test")]).into_iter()
        .chain([done("It runs."), hold, finished("b1", "npm test", Some(true), Some(0), ""),
            Step::Event(DriverEvent::TurnStarted), Step::Wait]));
    crew.say("test it");
    crew.tell(Command::Pause(true));
    open();
    assert_eq!(crew.run(), State::Paused);
    assert!(!crew.runner.as_ref().unwrap().in_turn());
}

#[test]
fn review28_8_antigravity_cannot_leave_its_command() {
    let mut def = crew_without_checks(Mode::Auto);
    def.roles.get_mut("executor").unwrap().agent = AgentKind::Agy;
    let mut crew = Crew::with(def);
    crew.agents.turn(COORDINATOR, [give("executor", "serve it")]);
    crew.agents.turn("executor", starts(&crew, "executor", vec![task("c1", "npm run dev")]).into_iter().chain([Step::Wait]));
    crew.say("go");
    let why = crew.refused(Command::StopWithTasks { stop_tasks: Some(false) });
    assert!(why.contains("npm run dev") && why.contains("--stop-tasks"), "{why}");
    assert_eq!(crew.job(1).state, JobState::Runs);
    assert_eq!(crew.tell(Command::StopWithTasks { stop_tasks: Some(true) }), State::Idle);
}

#[test]
fn review28_8_a_task_that_does_not_stop_is_told_to_the_caller() {
    let mut crew = Crew::new();
    crew.agents.world().stuck.insert("b1".into());
    crew.agents.turn(COORDINATOR, [give("executor", "serve it")]);
    crew.agents.turn("executor", starts(&crew, "executor", vec![task("b1", "npm run dev")]).into_iter().chain([Step::Wait]));
    crew.say("go");
    let why = crew.refused(Command::StopTask { role: "executor".into(), task: "b1".into() });
    assert!(why.contains("b1") && why.contains("it does not stop"), "{why}");
    let why = crew.refused(Command::StopWithTasks { stop_tasks: Some(true) });
    assert!(why.contains("npm run dev") && why.contains("it does not stop"), "{why}");
    assert_eq!((crew.job(1).state, crew.runner.as_ref().unwrap().in_turn()), (JobState::Stopped, false), "the rest is stopped");
}

/// Copilot cannot stop what it left running, so its process ends, and nobody tells of the end of its turn.
#[test]
fn a_stop_that_ends_copilot_ends_its_turn() {
    let mut def = crew_without_checks(Mode::Auto);
    def.roles.get_mut("executor").unwrap().agent = AgentKind::Copilot;
    let mut crew = Crew::with(def);
    crew.agents.world().stuck.insert("b1".into());
    crew.agents.turn(COORDINATOR, [give("executor", "serve it")]);
    crew.agents.turn("executor", starts(&crew, "executor", vec![task("b1", "npm run dev")]).into_iter().chain([Step::Wait]));
    crew.say("go");
    crew.tell(Command::StopWithTasks { stop_tasks: Some(true) });
    assert_eq!((crew.job(1).state, crew.runner.as_ref().unwrap().in_turn()), (JobState::Stopped, false));
    crew.agents.turn(COORDINATOR, [done("Here.")]);
    crew.say("still there?");
    assert_eq!(crew.answers(), ["Here."]);
}

/// In Copilot a subagent has the tools of the crew, too. `ends`: whether its call still ends before the turn does.
#[test]
fn a_subagent_reports_no_job() {
    for (agent, ends, reported) in [(Some("child"), true, false), (Some("child"), false, false), (None, true, true), (None, false, true)] {
        let mut crew = Crew::with(crew_without_checks(Mode::Auto));
        let (store, session) = (crew.paths.db.clone(), crew.session.clone());
        let named = Step::Do(Box::new(move || {
            let store = crate::store::Store::open(&store).unwrap();
            assert_eq!(store.conn.execute("UPDATE crew_inbox SET payload_json=json_set(payload_json,'$.native','call_1') WHERE session_id=?1 AND kind='call' AND role='executor'", [&session]).unwrap(), 1);
        }));
        let begin = Step::Event(DriverEvent::ToolStart { id: "call_1".into(), name: "mcp__frag-crew__crew_report".into(), summary: "report".into(), agent: agent.map(str::to_owned) });
        let end = Step::Event(DriverEvent::ToolEnd { id: "call_1".into(), ok: true, summary: "Reported.".into() });
        crew.agents.turn(COORDINATOR, [give("executor", "look")]);
        crew.agents.turn("executor", [begin, report("done", "It is all done."), named].into_iter().chain(ends.then_some(end)).chain([done("Half of it.")]));
        crew.agents.turn(COORDINATOR, [done("Ok.")]);
        crew.say("go");
        let result = crew.texts(Kind::Result).join("\n");
        assert_eq!((result.contains("It is all done."), result.contains("Half of it.")), (reported, !reported), "{agent:?} {ends}: {result}");
    }
}

/// What Copilot refuses by a rule of frag counts as one of frag.
#[test]
fn a_rule_of_frag_is_no_refusal_of_the_agent() {
    let mut crew = Crew::with(crew_without_checks(Mode::Auto));
    crew.agents.turn(COORDINATOR, [give("executor", "look")]);
    let refused = |what: &str, reason: &str| Step::Event(DriverEvent::Refused { what: what.into(), reason: reason.into() });
    crew.agents.turn("executor", [refused("Edit x", policy::READ_ONLY), refused("sudo ls", policy::NO_ROOT), refused("odd", "its own"), report("done", "Looked.")]);
    crew.agents.turn(COORDINATOR, [done("Ok.")]);
    crew.say("go");
    let by: Vec<serde_json::Value> = db::events(&crew.store.conn, &crew.session, 0).unwrap().into_iter().filter(|event| event.kind == Kind::Refused).map(|event| event.payload["by"].clone()).collect();
    assert_eq!(by, [json!("Access"), json!({"Frag": policy::NO_ROOT}), json!({"Agent": "its own"})]);
}

#[test]
fn review28_9_a_command_does_not_end_the_tasks_of_a_cut_turn() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, starts(&crew, COORDINATOR, vec![task("b1", "npm run dev")]).into_iter().chain([Step::Wait]));
    crew.say("start it");
    crew.tell(Command::Stop);
    assert!(crew.refused(slash("review")).contains("npm run dev"));
    assert_eq!((crew.alive(), crew.rows()[0].state), (vec![COORDINATOR.to_owned()], db::TaskState::Works));
}

#[test]
fn review28_9_a_command_waits_for_no_job_quota_or_other_role() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "build")]);
    crew.agents.turn("executor", starts(&crew, "executor", vec![task("b1", "build")]).into_iter().chain([waits_for("b1"), done("")]));
    crew.say("build");
    assert!(crew.refused(slash("review")).contains("wait"));
    assert_eq!(crew.agents.sent(COORDINATOR).len(), 1);

    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [Step::Event(DriverEvent::RateLimited { resets_at: None }), done("limit")]);
    crew.say("hello");
    assert!(crew.refused(slash("review")).contains("quota"));

    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "build")]);
    crew.agents.turn("executor", [report("done", "Built."), done(""), Step::Event(DriverEvent::TurnStarted), Step::Wait]);
    crew.agents.turn(COORDINATOR, [done("Built.")]);
    crew.say("build");
    assert!(crew.runner.as_ref().unwrap().in_turn(), "the executor began by itself");
    assert!(crew.refused(slash("review")).contains("executor"));
}

#[test]
fn review28_9_a_command_opens_a_finished_crew_only_when_it_runs() {
    let mut crew = Crew::new();
    crew.agents.world().commands = vec!["review".into()];
    assert_eq!(crew.tell(Command::Finish), State::Done);
    crew.refused(slash("typo"));
    assert_eq!(crew.runner.as_ref().unwrap().now(), State::Done);
    crew.agents.turn(COORDINATOR, [done("Reviewed.")]);
    assert_eq!(crew.tell(slash("review")), State::Idle);
    assert_eq!(crew.answers(), ["Reviewed."]);
}

/// Claude names a task by its description first, and by its command a little later.
#[test]
fn review28_10_a_task_finds_its_command_when_its_name_comes() {
    let mut crew = Crew::with(crew_without_checks(Mode::Bypass));
    let line = "sleep 6; touch ./made.txt";
    let (hold, open) = gate();
    let mut steps = vec![Step::Ask(command("cargo check"), vec![]), Step::Ask(command(line), vec![])];
    steps.extend(starts(&crew, "executor", vec![task("b1", "makes a file")]));
    steps.extend(starts(&crew, "executor", vec![task("b1", line)]));
    steps.extend([report("done", "Started."), done(""), hold, crew.writes("made.txt", "late\n"), finished("b1", line, Some(true), Some(0), "")]);
    crew.agents.turn(COORDINATOR, [give("executor", "make it")]);
    crew.agents.turn("executor", steps);
    crew.agents.turn(COORDINATOR, [done("Made.")]);
    crew.say("go");
    open();
    crew.run();
    let changed: Vec<PathBuf> = crew.job(1).seen.facts.changed.iter().map(|file| file.path.clone()).collect();
    assert_eq!(changed, [crew.project.join("made.txt")]);
}

#[test]
fn review28_10_a_task_that_left_the_list_keeps_its_result() {
    let mut crew = Crew::with_stub(COORDINATOR, AgentKind::Claude, claude(r#"
def turn(n, text):
    bash("t1", "cargo test")
    started("b1", "t1")
    result("Started.")
    time.sleep(0.2)
    listed()
    time.sleep(0.2)
    system("task_updated", task_id="b1", patch=dict(status="failed"))
    system("task_notification", task_id="b1", status="failed", summary="Background command \"a task\" failed (exit code 3)")
"#));
    crew.say("test it");
    crew.until("the end", |crew| crew.rows().first().is_some_and(|row| row.state != db::TaskState::Works));
    let row = &crew.rows()[0];
    assert_eq!((row.state, row.tail.contains("exit code 3")), (db::TaskState::Failed, true));
    assert!(crew.open_items().iter().any(|item| item.contains("cargo test")), "{:?}", crew.open_items());
}

#[test]
fn review28_11_a_stopped_task_keeps_what_it_said() {
    let mut crew = Crew::with_stub(COORDINATOR, AgentKind::Claude, claude(r#"
def turn(n, text):
    bash("t1", "npm run dev")
    started("b1", "t1")
    result("It runs.")
def stop(id):
    system("task_updated", task_id=id, patch=dict(status="killed"))
    system("task_notification", task_id=id, status="stopped", summary="listening on 3000")
    listed()
"#));
    crew.say("start it");
    crew.until("the task", |crew| !crew.rows().is_empty() && crew.answers().len() == 1);
    crew.tell(Command::StopTask { role: COORDINATOR.into(), task: "b1".into() });
    crew.until("the end", |crew| crew.rows()[0].state != db::TaskState::Works);
    assert_eq!((crew.rows()[0].state, crew.rows()[0].tail.as_str()), (db::TaskState::Unknown, "listening on 3000"));
}

/// Nobody reports on a job that was stopped. What its tasks do later is open all the same.
#[test]
fn review_r2_1_a_failure_after_a_stop_is_open_and_can_be_dismissed() {
    let mut crew = Crew::new();
    let tasks = vec![task("b1", "cargo test"), task("b2", "cargo doc")];
    crew.agents.turn(COORDINATOR, [give("executor", "test it")]);
    crew.agents.turn("executor", starts(&crew, "executor", tasks).into_iter().chain([Step::Wait]));
    crew.say("go");
    crew.tell(Command::StopWithTasks { stop_tasks: Some(false) });
    assert_eq!((crew.job(1).state, crew.job(1).report.is_none()), (JobState::Stopped, true));
    crew.hears("executor", finished("b1", "cargo test", Some(false), None, ""));
    crew.run();
    let failed = |line: &str| format!("executor: not done: background task '{line}' failed");
    assert_eq!(crew.open_items(), [failed("cargo test")]);
    crew.tell(Command::Dismiss(1));
    assert!(crew.open_items().is_empty());
    // The user has not seen this one.
    crew.hears("executor", finished("b2", "cargo doc", Some(false), None, ""));
    crew.run();
    assert_eq!(crew.open_items(), [failed("cargo doc")]);
}

#[test]
fn review_r2_1_a_running_job_shows_what_is_open() {
    let mut crew = Crew::with(crew_without_checks(Mode::Bypass));
    let (hold, open) = gate();
    crew.agents.turn(COORDINATOR, [give("executor", "test it")]);
    crew.agents.turn("executor", [Step::Ask(command("cargo test"), vec![ended("cargo test", 101, "one failed")]), hold, report("done", "Tested."), done("")]);
    crew.agents.turn(COORDINATOR, [done("")]);
    assert_eq!(crew.say("go"), State::Works);
    assert!(matches!(&crew.open_items()[..], [item] if item.contains("cargo test")), "{:?}", crew.open_items());
    crew.tell(Command::Dismiss(1));
    assert!(crew.open_items().is_empty());
    open();
    assert_eq!(crew.run(), State::Idle);
    assert_eq!((crew.job(1).state, crew.open_items()), (JobState::Partial, vec![]), "it stays dismissed");
}

#[test]
fn review_r2_1_what_fails_again_after_a_success_is_open_again() {
    let mut crew = Crew::with(crew_without_checks(Mode::Bypass));
    let (hold, open) = gate();
    let test = |exit| Step::Ask(command("cargo test"), vec![ended("cargo test", exit, "")]);
    crew.agents.turn(COORDINATOR, [give("executor", "test it")]);
    crew.agents.turn("executor", [test(101), hold, test(0), test(101), report("done", "Tested."), done("")]);
    crew.agents.turn(COORDINATOR, [done("")]);
    crew.say("go");
    crew.tell(Command::Dismiss(1));
    assert!(crew.open_items().is_empty());
    open();
    crew.run();
    assert_eq!(crew.open_items().len(), 1, "{:?}", crew.open_items());
}

#[test]
fn review_r2_1_a_task_that_outlives_a_paused_job_is_open() {
    let mut crew = Crew::new();
    crew.agents.world().stuck.insert("b1".into());
    crew.agents.turn(COORDINATOR, [give("executor", "serve it")]);
    crew.agents.turn("executor", starts(&crew, "executor", vec![task("b1", "npm run dev")]).into_iter().chain([Step::Wait]));
    crew.say("go");
    crew.tell(Command::Pause(true));
    crew.runner.as_mut().unwrap().leave().unwrap();
    assert_eq!(crew.job(1).state, JobState::Runs);
    assert!(matches!(&crew.open_items()[..], [item] if item.contains("may still run")), "{:?}", crew.open_items());
}

#[test]
fn review_r2_2_a_task_that_has_ended_is_stopped() {
    let mut crew = Crew::new();
    let tasks = vec![task("b1", "cargo check"), task("b2", "cargo doc")];
    crew.agents.turn(COORDINATOR, starts(&crew, COORDINATOR, tasks).into_iter().chain([done("They run."),
        finished("b1", "cargo check", Some(true), Some(0), "")]));
    crew.say("check it");
    let stop = |id: &str| Command::StopTask { role: COORDINATOR.into(), task: id.into() };
    crew.tell(stop("b1"));
    // The agent has said it, but frag has not come to that yet.
    crew.agents.world().tasks.clear();
    crew.hears(COORDINATOR, finished("b2", "cargo doc", Some(true), Some(0), ""));
    crew.tell(stop("b2"));
    assert!(crew.agents.world().stopped.is_empty());
    assert!(crew.refused(stop("b3")).contains("no background task"));
}

#[test]
fn review_r2_2_leaving_reports_no_task_that_has_ended() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, starts(&crew, COORDINATOR, vec![task("b1", "cargo check")]).into_iter().chain([done("It runs.")]));
    crew.say("check it");
    crew.agents.world().tasks.clear();
    crew.hears(COORDINATOR, finished("b1", "cargo check", Some(true), Some(0), ""));
    crew.runner.as_mut().unwrap().leave().unwrap();
    assert_eq!((crew.open_items(), crew.rows()[0].state), (vec![], db::TaskState::Done));
}

/// frag could not stop it, and now its agent is gone too.
#[test]
fn review_r2_2_a_task_that_may_still_run_is_not_stopped() {
    let mut crew = Crew::new();
    crew.agents.world().stuck.insert("b1".into());
    crew.agents.turn(COORDINATOR, starts(&crew, COORDINATOR, vec![task("b1", "npm run dev")]).into_iter().chain([done("It runs.")]));
    crew.say("start it");
    crew.runner.as_mut().unwrap().leave().unwrap();
    crew.restore();
    assert!(crew.refused(Command::StopTask { role: COORDINATOR.into(), task: "b1".into() }).contains("may still run"));
}

/// Codex cannot terminate a terminal whose command has just ended.
#[test]
fn review_r2_2_codex_ends_a_command_before_it_can_stop_it() {
    let mut crew = Crew::with_stub(COORDINATOR, AgentKind::Codex, r#"
import json, sys
def out(**frame): print(json.dumps(frame), flush=True)
terminals = [dict(itemId="item-9", processId="7", command="cargo test")]
for raw in sys.stdin:
    call = json.loads(raw)
    method, result = call["method"], {}
    if method == "config/read": result = dict(config={})
    if method == "thread/start": result = dict(thread=dict(id="codex"))
    if method == "thread/backgroundTerminals/list": result = dict(data=terminals)
    if method == "thread/backgroundTerminals/terminate": terminals, result = [], dict(terminated=False)
    if method == "turn/start": result = dict(turn=dict(id="turn-1"))
    if "id" in call: out(id=call["id"], result=result)
    if method == "turn/start":
        out(method="turn/started", params=dict(threadId="codex", turn=dict(id="turn-1")))
        out(method="item/completed", params=dict(threadId="codex", item=dict(type="agentMessage", id="item-1", text="It runs.")))
        out(method="turn/completed", params=dict(threadId="codex", turn=dict(id="turn-1", status="completed", items=[])))
"#.into());
    crew.say("test it");
    crew.until("the task", |crew| crew.answers().len() == 1 && !crew.rows().is_empty());
    crew.tell(Command::StopTask { role: COORDINATOR.into(), task: "codex/7".into() });
}

#[test]
fn review_r2_3_a_task_that_was_left_in_its_turn_is_shown() {
    let mut crew = Crew::new();
    let begins = |crew: &Crew| starts(crew, COORDINATOR, vec![task("b1", "npm run dev")]).into_iter();
    crew.agents.turn(COORDINATOR, begins(&crew).chain([Step::Wait]));
    crew.say("start it");
    crew.runner.as_mut().unwrap().leave().unwrap();
    assert_eq!(crew.rows().iter().map(|row| row.state).collect::<Vec<_>>(), [db::TaskState::Unknown]);
    assert!(crew.texts(Kind::Notice).iter().any(|text| text.contains("npm run dev") && text.contains("unknown outcome")));

    // The agent breaks down.
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, begins(&crew).chain([Step::Event(DriverEvent::Exited { code: Some(1), error: None })]));
    crew.say("start it");
    assert_eq!(crew.rows().len(), 1);

    // It is only gone from the list.
    let mut crew = Crew::new();
    let ends = starts(&crew, COORDINATOR, vec![]);
    crew.agents.turn(COORDINATOR, begins(&crew).chain(ends).chain([done("Gone.")]));
    crew.say("start it");
    assert_eq!(crew.rows().len(), 1);
}

/// What the agent did say of it counts, also when frag had not come to that.
#[test]
fn review_r2_3_the_last_words_of_an_agent_on_its_task_count() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, starts(&crew, COORDINATOR, vec![task("b1", "cargo test")]).into_iter().chain([Step::Wait]));
    crew.say("test it");
    crew.hears(COORDINATOR, finished("b1", "cargo test", Some(false), None, ""));
    crew.runner.as_mut().unwrap().leave().unwrap();
    assert!(crew.rows().is_empty(), "it ended in its turn");
    assert!(crew.open_items().iter().any(|item| item.contains("'cargo test' failed")), "{:?}", crew.open_items());
}

/// Whether the user's refusal of the command is still open.
fn refused_by_user(crew: &Crew) -> bool { crew.open_items().iter().any(|item| item.contains("refused by you: vendor-tool")) }

#[test]
fn review_r2_4_a_call_left_to_claude_counts_when_it_runs() {
    let mut crew = Crew::with_check(r#"
def turn(n, text):
    id, line = f"t{n}", "vendor-tool ./probe.txt"
    bash(id, line)
    if n == 1:
        asks(id, line)
        ended(id, "refused", True)
    else:
        hook(id, line)
        if n == 2: ruled(id)
        if n == 3: ended(id, "fine")
    result(f"{n}.")
"#);
    let id = db::send(&crew.store.conn, &crew.session, &Command::Message("try it".into())).unwrap();
    crew.until("the card", |crew| crew.cards().len() == 1);
    assert_eq!(crew.fate(id), Fate::Applied);
    crew.deny("not now");
    crew.until("the first answer", |crew| crew.answers().len() == 1);
    assert!(refused_by_user(&crew));
    crew.say("again");
    crew.until("the second answer", |crew| crew.answers().len() == 2);
    assert!(refused_by_user(&crew), "Claude's rule stopped it: {:?}", crew.open_items());
    crew.say("again");
    crew.until("the third answer", |crew| crew.answers().len() == 3);
    assert!(!refused_by_user(&crew), "it ran: {:?}", crew.open_items());
}

/// Claude's own check gives the call back to the user.
#[test]
fn review_r2_4_a_call_that_comes_back_counts_once() {
    let mut crew = Crew::with_check(r#"
def turn(n, text):
    id, line = f"t{n}", "vendor-tool ./probe.txt"
    bash(id, line)
    hook(id, line)
    if asks(id, line)["behavior"] == "allow": wait()
    ended(id, "ended", n == 1)
    result(f"{n}.")
"#);
    crew.say("try it");
    crew.until("the card", |crew| crew.cards().len() == 1);
    let left = |crew: &mut Crew| {
        let live = crew.runner.as_mut().unwrap().live(COORDINATOR);
        (live.commands.len(), live.turn.as_ref().unwrap().named.len())
    };
    assert_eq!(left(&mut crew), (0, 0), "nobody has said yes");
    crew.deny("not now");
    crew.until("the first answer", |crew| crew.answers().len() == 1);
    crew.say("again");
    crew.until("the second card", |crew| crew.cards().len() == 1);
    assert!(refused_by_user(&crew));
    crew.allow(Scope::Once);
    assert_eq!(left(&mut crew), (1, 1));
    assert!(!refused_by_user(&crew));
    fs::write(crew.wire().with_extension("go"), "").unwrap();
    crew.until("the second answer", |crew| crew.answers().len() == 2);
}

#[test]
fn review_r2_4_a_background_task_gets_the_command_that_was_left_to_claude() {
    let mut crew = Crew::with_check(r#"
def turn(n, text):
    bash("t1", "vendor-tool ./probe.txt")
    hook("t1", "vendor-tool ./probe.txt")
    started("b1", "t1")
    listed("b1")
    result("It runs.")
"#);
    crew.say("try it");
    crew.until("the task", |crew| crew.answers().len() == 1 && !crew.rows().is_empty());
    let task = &crew.runner.as_mut().unwrap().live(COORDINATOR).tasks["b1"];
    assert_eq!(json!(task)["command"]["paths"], json!([crew.project.join("probe.txt")]));
}

/// The user's turn fails after one that Claude began for a task.
#[test]
fn review_r2_5_words_for_a_task_are_no_answer_when_the_users_turn_fails() {
    let mut crew = Crew::with_stub(COORDINATOR, AgentKind::Claude, claude(r#"
def turn(n, text):
    if n == 2:
        say("The build passed.")
        result("The build passed.", origin=OWN)
        system("init")
        out(type="result", subtype="error_during_execution", is_error=True, result="")
    else: result("Started.")
"#));
    crew.say("build");
    crew.until("the first answer", |crew| crew.answers().len() == 1);
    crew.say("are you there?");
    crew.until("the end", |crew| !crew.runner.as_ref().unwrap().in_turn());
    assert_eq!((crew.answers(), crew.texts(Kind::Said)), (vec!["Started.".to_owned()], vec!["The build passed.".to_owned()]));
    assert!(!crew.texts(Kind::Error).is_empty() && !crew.open_items().is_empty(), "the failure is shown");
    crew.say("again");
    crew.until("the replay", |crew| crew.answers().len() == 2);
    let last = crew.events(Kind::Turn).pop().unwrap();
    assert!(last.text.contains("are you there?") && last.text.contains("again"));
}

#[test]
fn review_r2_5_a_turn_of_its_own_that_breaks_down_is_no_answer() {
    let mut crew = Crew::new();
    let (hold, open) = gate();
    crew.agents.turn(COORDINATOR, [give("executor", "test it"), done(""), hold, Step::Event(DriverEvent::TurnStarted), say("Halfway."),
        Step::Event(DriverEvent::Exited { code: Some(1), error: Some("it broke down".into()) })]);
    crew.agents.turn("executor", [Step::Wait]);
    assert_eq!(crew.say("go"), State::Works);
    open();
    crew.run();
    assert_eq!((crew.answers(), crew.texts(Kind::Said)), (vec![], vec!["Halfway.".to_owned()]));
    assert_eq!(crew.texts(Kind::Error).iter().filter(|text| text.contains("it broke down")).count(), 1, "{:?}", crew.texts(Kind::Error));
}

/// Neither the task nor the command was started for a job.
#[test]
fn review_r2_6_an_unclear_failure_without_a_job_is_open_on_the_last_one() {
    let mut crew = Crew::with(crew_without_checks(Mode::Bypass));
    let line = "cargo test";
    let own = || Step::Event(DriverEvent::TurnStarted);
    let [lists, tells] = starts(&crew, "executor", vec![task("b1", line)]);
    crew.agents.turn(COORDINATOR, [give("executor", "test it")]);
    crew.agents.turn("executor", [report("done", "Tested."), done(""), own(), Step::Ask(command(line), vec![lists, tells]), done(""),
        own(), Step::Ask(command(line), vec![ended(line, 101, "failed")]), done("")]);
    crew.agents.turn(COORDINATOR, [done("")]);
    crew.say("go");
    let items = db::open_items(&crew.store.conn, &crew.session).unwrap();
    assert!(matches!(&items[..], [(1, items)] if items.iter().any(|item| item.contains("unclear") && item.contains(line))), "{items:?}");
}

#[test]
fn review_r2_6_a_refusal_without_a_job_is_open_on_the_last_one() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "test it")]);
    crew.agents.turn("executor", [report("done", "Tested."), done(""), Step::Event(DriverEvent::TurnStarted),
        Step::Ask(command("cargo install x"), vec![]), done("")]);
    crew.agents.turn(COORDINATOR, [done("")]);
    assert_eq!(crew.say("go"), State::NeedsYou);
    crew.deny("no");
    assert!(crew.open_items().iter().any(|item| item.contains("refused by you: cargo install x")), "{:?}", crew.open_items());
}

/// How many events of this kind frag has written.
fn written(path: &Path, kind: &str) -> i64 {
    Store::open(path).unwrap().conn.query_row("SELECT COUNT(*) FROM crew_events WHERE kind=?1", [kind], |row| row.get(0)).unwrap()
}

/// A step that holds the agent until frag has written down this many turns: it is about to give it the last of them.
fn turns(crew: &Crew, count: i64) -> Step {
    let path = crew.paths.db.clone();
    Step::Until(Box::new(move || written(&path, "turn") >= count))
}

/// A step that holds the agent until this many turns have ended and frag has found nothing more to read after that.
fn after_turns(crew: &Crew, count: i64) -> Step {
    let (path, looked) = (crew.paths.db.clone(), AtomicBool::new(false));
    Step::Until(Box::new(move || written(&path, "turn_end") >= count && looked.swap(true, Ordering::Relaxed)))
}

/// The end of a task wakes Claude, which then works until the test says so.
fn wakes(until: Step) -> [Step; 5] {
    [Step::Event(DriverEvent::TurnStarted), until, say("The build passed."), Step::Event(DriverEvent::WokenByTask), done("The build passed.")]
}

/// The process of the Coordinator and its task are as they were.
fn goes_on(crew: &Crew) {
    assert!(crew.texts(Kind::Error).is_empty(), "{:?}", crew.texts(Kind::Error));
    assert_eq!(crew.agents.world().started.len(), 1);
    assert_eq!((crew.rows()[0].state, crew.open_items()), (db::TaskState::Works, vec![]));
}

/// Claude begins a turn for a task while frag keeps the files for the user's.
#[test]
fn review_r4_3_a_message_waits_for_the_turn_claude_has_begun() {
    let mut crew = Crew::new();
    let (hold, open) = gate();
    crew.agents.turn(COORDINATOR, starts(&crew, COORDINATOR, vec![task("b1", "npm run dev")]).into_iter()
        .chain([done("Started."), turns(&crew, 2)]).chain(wakes(hold)));
    crew.agents.turn(COORDINATOR, [done("Yes.")]);
    crew.say("build");
    assert_eq!(crew.say("are you there?"), State::Works);
    assert_eq!(crew.agents.sent(COORDINATOR).len(), 1);
    open();
    assert_eq!(crew.run(), State::Idle);
    assert_eq!((crew.answers(), crew.texts(Kind::Said)), (vec!["Started.".to_owned(), "Yes.".into()], vec!["The build passed.".to_owned()]));
    assert_eq!(crew.agents.sent(COORDINATOR)[1], "are you there?");
    goes_on(&crew);
}

#[test]
fn review_r4_3_a_command_waits_for_the_turn_claude_has_begun() {
    let mut crew = Crew::new();
    let (hold, open) = gate();
    crew.agents.turn(COORDINATOR, starts(&crew, COORDINATOR, vec![task("b1", "npm run dev")]).into_iter()
        .chain([done("Started."), turns(&crew, 2)]).chain(wakes(hold)));
    crew.agents.turn(COORDINATOR, [done("Reviewed.")]);
    crew.say("build");
    assert_eq!(crew.tell(slash("review")), State::Works);
    open();
    assert_eq!(crew.run(), State::Idle);
    assert_eq!(crew.answers(), ["Started.", "Reviewed."]);
    goes_on(&crew);
}

/// frag has read that Claude began, but not looked at it yet.
#[test]
fn review_r4_3_a_command_is_refused_while_claude_works_by_itself() {
    // Also when it has said more before that than frag reads at once.
    for early in [0, 250] {
        let mut crew = Crew::new();
        let ((begins, begin), (hold, open)) = (gate(), gate());
        let early = (0..early).map(|_| Step::Event(DriverEvent::Thinking("…".into())));
        crew.agents.turn(COORDINATOR, starts(&crew, COORDINATOR, vec![task("b1", "npm run dev")]).into_iter()
            .chain([done("Started."), begins]).chain(early).chain(wakes(hold)));
        crew.say("build");
        begin();
        assert!(crew.refused(slash("review")).contains("the Coordinator is working"));
        open();
        assert_eq!(crew.run(), State::Idle);
        assert_eq!(crew.answers(), ["Started."]);
        goes_on(&crew);
    }
}

/// The Coordinator has not got the message yet: Stop drops it, and a pause does not lose it.
#[test]
fn review_r4_3_a_message_that_waits_for_claude_can_be_stopped_or_paused() {
    for stop in [true, false] {
        let mut crew = Crew::new();
        crew.agents.turn(COORDINATOR, [done("Started."), turns(&crew, 2)].into_iter().chain(wakes(gate().0)));
        crew.say("build");
        assert_eq!(crew.say("are you there?"), State::Works);
        let not_sent = if stop {
            crew.tell(Command::Stop);
            vec!["are you there?".to_owned()]
        } else {
            crew.agents.turn(COORDINATOR, [done("Yes.")]);
            assert_eq!(crew.tell(Command::Pause(true)), State::Paused);
            vec![]
        };
        crew.agents.turn(COORDINATOR, [done("Now too.")]);
        assert_eq!(crew.say("and now?"), State::Idle);
        assert_eq!(crew.texts(Kind::NotSent), not_sent);
        let sent = crew.agents.sent(COORDINATOR);
        let heard: Vec<_> = sent[1..].iter().map(|text| own_words(text)).collect();
        assert_eq!(heard, if stop { vec!["and now?"] } else { vec!["are you there?", "and now?"] });
        assert!(!crew.texts(Kind::Notice).iter().any(|text| text.contains("paused your last turn")));
    }
}

#[test]
fn review_r4_3_a_job_waits_for_the_turn_its_agent_has_begun() {
    let mut crew = with_claude();
    let (hold, open) = gate();
    crew.agents.turn(COORDINATOR, [give("executor", "first"), give("executor", "second")]);
    crew.agents.turn("executor", starts(&crew, "executor", vec![task("b1", "npm run dev")]).into_iter()
        .chain([report("done", "First."), done(""), turns(&crew, 3)]).chain(wakes(hold)));
    crew.agents.turn("executor", [report("done", "Second."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Both.")]);
    assert_eq!(crew.say("go"), State::Works);
    open();
    assert_eq!(crew.run(), State::Idle);
    assert_eq!([1, 2].map(|id| crew.job(id).state), [JobState::Done; 2], "{:?}", crew.open_items());
    assert!(crew.texts(Kind::Error).is_empty() && !crew.agents.sent("executor")[1].contains("interrupted"));
    assert_eq!(crew.rows()[0].state, db::TaskState::Works);
}

/// Also when its process has to start again for the next job.
#[test]
fn review_r4_6_late_words_belong_to_the_turn_before() {
    for broken in [true, false] {
        let mut crew = Crew::with(crew_without_checks(Mode::Bypass));
        let line = "cargo test ./a.rs";
        crew.agents.turn(COORDINATOR, [give("executor", "first"), give("executor", "second")]);
        crew.agents.turn("executor", [report("done", "First."), if broken { cut("") } else { done("") }, after_turns(&crew, 2), ended(line, 101, "failed")]);
        crew.agents.turn("executor", [report("done", "Second."), done("")]);
        crew.agents.turn(COORDINATOR, [done("")]);
        crew.say("go");
        assert_eq!(crew.agents.world().started.iter().filter(|start| start.role == "executor").count(), 1 + usize::from(broken));
        let items = db::open_items(&crew.store.conn, &crew.session).unwrap();
        assert!(matches!(&items[..], [(1, items)] if items.iter().any(|item| item.contains(line))), "{broken}: {items:?}");
        assert_eq!(crew.job(2).state, JobState::Done);
        assert!(crew.texts(Kind::Error).is_empty(), "{broken}: {:?}", crew.texts(Kind::Error));
    }
}
