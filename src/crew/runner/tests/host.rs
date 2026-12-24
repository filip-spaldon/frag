//! A crew in a process of its own.

use super::*;
use crate::crew::notify::Notifier;
use crate::host::crew::{self as hosts, Crews};
use crate::host::proto::ClientMsg;
use crate::host::{self, HostInfo, HostKind, RunState};
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::thread::JoinHandle;
use std::time::Instant;

pub const LONG: Duration = Duration::from_secs(60);

pub fn until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < end, "still waiting for: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// What a host on a thread needs of a crew.
#[derive(Clone)]
pub struct Stage {
    pub paths: Paths,
    agents: Agents,
    clock: Arc<AtomicI64>,
    pub session: String,
    pub dir: PathBuf,
    notify: PathBuf,
}

/// A host on a thread. It is stopped when a test ends or fails.
pub struct Hosted {
    dir: PathBuf,
    id: String,
    thread: Option<JoinHandle<Result<()>>>,
}

impl Stage {
    pub fn host(&self, id: &str, idle: Duration) -> Hosted {
        let (stage, name) = (self.clone(), id.to_owned());
        let thread = std::thread::spawn(move || {
            let mut runner = Runner::restore(Store::open(&stage.paths.db)?, &stage.paths, &stage.session)?;
            scripted(&mut runner, &stage.agents, &stage.clock);
            hosts::serve(&stage.paths, &stage.dir, &name, runner, idle, Notifier::with_program(&stage.notify))
        });
        let hosted = Hosted { dir: self.dir.clone(), id: id.into(), thread: Some(thread) };
        until("the host", || hosted.ended() || host::list(&self.dir).iter().any(|host| host.id == id && host.state != host::RunState::Starting));
        hosted
    }

    fn told(&self) -> Vec<String> {
        fs::read_to_string(self.notify.with_extension("log")).unwrap_or_default().lines().map(str::to_owned).collect()
    }
}

impl Hosted {
    fn ended(&self) -> bool { self.thread.as_ref().is_none_or(JoinHandle::is_finished) }

    fn stop(&self) {
        if let Ok(mut stream) = UnixStream::connect(self.dir.join(format!("{}.sock", self.id))) {
            let mut frame = Vec::new();
            ClientMsg::Stop.encode(&mut frame);
            let _ = stream.write_all(&frame);
        }
    }

    fn end(&mut self) -> Result<()> {
        until("the end of the host", || self.ended());
        self.thread.take().unwrap().join().unwrap()
    }
}

impl Drop for Hosted {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            self.stop();
            let _ = thread.join();
        }
    }
}

impl Crew {
    /// The crew without a runner of the test's own.
    pub fn stage(&mut self) -> Stage {
        self.kill();
        let root = &self.paths.home;
        let (dir, notify) = (root.join("run"), root.join("notify"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(&notify, format!("#!/bin/sh\nshift 2\necho \"$*\" >> '{}'\n", notify.with_extension("log").display())).unwrap();
        fs::set_permissions(&notify, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        Stage { paths: self.paths.clone(), agents: self.agents.clone(), clock: self.clock.clone(), session: self.session.clone(), dir, notify }
    }

    fn state(&self) -> State { db::state(&self.store.conn, &self.session).unwrap() }

    fn sends(&self, command: Command) -> i64 { db::send(&self.store.conn, &self.session, &command).unwrap() }

    fn writes_to(&self, text: &str) { self.sends(Command::Message(text.into())); }
}

pub fn only_host(dir: &Path) -> HostInfo {
    let mut hosts = host::list(dir);
    assert_eq!(hosts.len(), 1, "{hosts:?}");
    hosts.remove(0)
}

/// The window is one process, the crew's host another: the window goes first.
#[test]
fn crew_survives_quit() {
    const ROLE: &str = "FRAG_TEST_CREW_ROLE";
    let mut crew = match std::env::var_os("FRAG_TEST_CREW_HOME") {
        Some(root) => Crew::at(Path::new(&root), None),
        None => Crew::new(),
    };
    let name = std::thread::current().name().unwrap().to_owned();
    let program = |role: &str| {
        let mut program = Program::new(std::env::current_exe().unwrap());
        program.args(["--exact", &name, "--nocapture"]).env(ROLE, role);
        program
    };
    let role = std::env::var(ROLE).unwrap_or_default();
    if !role.is_empty() { crew.session = std::env::var("FRAG_TEST_CREW").unwrap(); }
    let stage = crew.stage();
    let go = crew.paths.home.join("go");
    match role.as_str() {
        "window" => {
            host::start(program("host"), &stage.dir, "h1", &crew.project, Duration::from_secs(20)).unwrap();
            crew.writes_to("add it");
            return;
        }
        "host" => {
            let end = Instant::now() + LONG;
            crew.agents.turn(COORDINATOR, [Step::Do(Box::new(move || {
                while !go.exists() && Instant::now() < end { std::thread::sleep(Duration::from_millis(10)); }
            })), done("Added.")]);
            crew.agents.turn(COORDINATOR, [Step::Wait]);
            host::agent::handle_stop_signal().unwrap();
            let mut runner = Runner::restore(Store::open(&stage.paths.db).unwrap(), &stage.paths, &stage.session).unwrap();
            scripted(&mut runner, &stage.agents, &stage.clock);
            return hosts::serve(&stage.paths, &stage.dir, "h1", runner, LONG, Notifier::with_program(&stage.notify)).unwrap();
        }
        _ => {}
    }
    let out = program("window").env("FRAG_TEST_CREW_HOME", &crew.paths.home).env("FRAG_TEST_CREW", &crew.session).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let info = only_host(&stage.dir);
    assert_eq!((info.kind, info.session.as_deref(), info.cwd.as_path()), (HostKind::Crew, Some(crew.session.as_str()), crew.project.as_path()));
    assert!(crew.answers().is_empty());
    fs::write(go, "").unwrap();
    until("the answer", || crew.answers() == ["Added."]);

    // A stop in the middle of a turn: the work can go on later.
    crew.writes_to("and test it");
    until("the second turn", || crew.state() == State::Works);
    // SAFETY: plain syscall for a process this test started.
    unsafe { libc::kill(info.pid, libc::SIGTERM) };
    until("the end of the host", || !info.alive());
    assert_eq!((crew.state(), host::list(&stage.dir)), (State::Paused, Vec::new()));
    assert!(!crate::launch::is_session_active(&crew.paths, &crew.session));
}

#[test]
fn idle_host_exits_and_the_next_message_resumes() {
    let mut crew = Crew::new();
    let stage = crew.stage();
    let mut first = stage.host("h1", Duration::from_millis(300));
    crew.agents.turn(COORDINATOR, [done("One.")]);
    crew.writes_to("one");
    until("the answer", || crew.answers() == ["One."]);
    first.end().unwrap();
    assert_eq!((crew.state(), host::list(&stage.dir)), (State::Idle, Vec::new()));
    assert!(crew.agents.world().alive.is_empty());

    crew.agents.turn(COORDINATOR, [done("Two.")]);
    let second = std::cell::RefCell::new(Vec::new());
    let crews = Crews::with_spawn(&crew.store, &crew.paths, &stage.dir, Box::new(|args| {
        assert_eq!(args, ["crew", crew.session.as_str()]);
        second.borrow_mut().push(stage.host("h2", LONG));
        Ok(only_host(&stage.dir))
    }));
    // This one was meant for the first host, which did not take it any more.
    let command = Command::Message("two".into());
    let lost = crew.sends(command.clone());
    let id = crews.again(&crew.session, lost, &command).unwrap();
    assert_eq!(db::fate(&crew.store.conn, lost).unwrap(), Fate::Cancelled);
    until("the second answer", || crew.answers() == ["One.", "Two."]);
    until("the end of the command", || db::fate(&crew.store.conn, id).unwrap() == Fate::Applied);
    assert!(crew.agents.world().started[1].resume.is_some());
    // The host that runs gets the next one.
    crew.agents.turn(COORDINATOR, [done("Three.")]);
    let id = crews.tell(&crew.session, &Command::Message("three".into())).unwrap();
    assert_eq!(crews.again(&crew.session, id, &command).unwrap(), id);
    until("the third answer", || crew.answers().len() == 3);
    assert_eq!(second.borrow().len(), 1);
}

#[test]
fn two_hosts_cannot_run_one_crew() {
    let mut crew = Crew::new();
    let stage = crew.stage();
    let _first = stage.host("h1", LONG);
    let error = stage.host("h2", LONG).end().unwrap_err();
    assert!(format!("{error:#}").contains("open"), "{error:#}");
    assert_eq!(only_host(&stage.dir).id, "h1");
}

#[test]
fn a_background_task_keeps_the_host() {
    let mut crew = Crew::new();
    let task = BackgroundTask { id: "b1".into(), title: "npm run dev".into(), running: true, ok: None };
    crew.agents.world().tasks.insert(COORDINATOR.into(), vec![task]);
    crew.agents.turn(COORDINATOR, [Step::Event(DriverEvent::BackgroundChanged), done("It runs.")]);
    let stage = crew.stage();
    let mut host = stage.host("h1", Duration::from_millis(200));
    crew.writes_to("start it");
    until("the answer", || crew.answers() == ["It runs."]);
    std::thread::sleep(Duration::from_millis(800));
    assert!(!host.ended());
    crew.sends(Command::StopTask { role: COORDINATOR.into(), task: "b1".into() });
    host.end().unwrap();
}

#[test]
fn a_stopped_host_leaves_the_job_for_the_next_one() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [give("executor", "add the function")]);
    crew.agents.turn("executor", [Step::Wait]);
    let stage = crew.stage();
    let mut host = stage.host("h1", LONG);
    crew.writes_to("add it");
    until("the job", || crew.jobs() == 1 && crew.job(1).state == JobState::Runs);
    assert_eq!(only_host(&stage.dir).state, RunState::Works);
    host.stop();
    host.end().unwrap();
    assert_eq!(crew.state(), State::Paused);
    assert!(crew.agents.world().alive.is_empty());

    crew.agents.turn("executor", [report("done", "Added."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Added.")]);
    let _host = stage.host("h2", LONG);
    crew.sends(Command::Pause(false));
    until("the answer", || crew.answers() == ["Added."]);
    assert_eq!((crew.jobs(), crew.job(1).state), (1, JobState::Done));
}

#[test]
fn a_stopped_host_of_a_crew_that_rests_pauses_nothing() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [Step::Call("crew_ask", json!({"question": "Which one?"})), done("")]);
    assert_eq!(crew.say("choose"), State::NeedsYou);
    let mut host = crew.stage().host("h1", LONG);
    host.stop();
    host.end().unwrap();
    assert_eq!(crew.state(), State::NeedsYou);
}

#[test]
fn needs_you_notifies_once() {
    let mut crew = Crew::new();
    let ask = || Step::Ask(command("cargo install x"), vec![done("Installed.")]);
    crew.agents.turn(COORDINATOR, [ask()]);
    crew.agents.turn(COORDINATOR, [ask()]);
    let stage = crew.stage();
    let _host = stage.host("h1", LONG);
    crew.writes_to("install it");
    until("the notification", || stage.told() == ["frag crew needs you install it"]);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(stage.told().len(), 1);
    let allow = |crew: &Crew| {
        let (request, ..) = crew.card();
        crew.sends(Command::Decide { request, decision: Decision::Allow, scope: Scope::Once });
    };
    allow(&crew);
    until("the second notification", || stage.told().len() == 2);
    assert_eq!(stage.told()[1], "frag crew has answered install it");

    // Two windows show it, then one: nobody has to be told.
    let (window, other) = (hosts::show(&stage.dir, &crew.session).unwrap(), hosts::show(&stage.dir, &crew.session).unwrap());
    drop(other);
    crew.writes_to("once more");
    until("the second card", || crew.state() == State::Asks);
    allow(&crew);
    until("the second answer", || crew.state() == State::Idle);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(stage.told().len(), 2);
    drop(window);
    crew.agents.turn(COORDINATOR, [done("Three.")]);
    crew.writes_to("three");
    until("the third notification", || stage.told().len() == 3);
}

#[test]
fn a_stop_and_a_missing_program_notify_nobody() {
    let mut crew = Crew::new();
    crew.agents.turn(COORDINATOR, [Step::Wait]);
    let mut stage = crew.stage();
    let host = stage.host("h1", LONG);
    crew.writes_to("go");
    until("the turn", || crew.state() == State::Works);
    crew.sends(Command::Stop);
    until("the stop", || crew.state() == State::Idle);
    std::thread::sleep(Duration::from_millis(200));
    assert!(stage.told().is_empty(), "{:?}", stage.told());
    drop(host);
    stage.notify = "/nonexistent/notify-send".into();
    let _host = stage.host("h2", LONG);
    crew.agents.turn(COORDINATOR, [done("Yes.")]);
    crew.writes_to("still there?");
    until("the answer", || crew.answers() == ["Yes."]);
}

#[test]
fn memory_pass_runs_once() {
    let mut crew = Crew::new();
    let calls = crew.paths.home.join("memory-calls");
    let prompt = crew.paths.home.join("memory-prompt");
    let script = format!(r#"echo call >> '{calls}'; cat > '{prompt}'
        n=$(wc -l < '{calls}')
        printf '[{{"action":"create","kind":"decision","title":"Crew memory %s","body":"Keep source and test paths distinct."}}]\n' "$n""#,
        calls = calls.display(), prompt = prompt.display());
    fs::create_dir_all(&crew.paths.config_dir).unwrap();
    fs::write(crew.paths.config_dir.join("config.toml"), format!(
        "[memory]\nllm_command = ['sh', '-c', {}]\nllm_fallback_command = []\n",
        serde_json::to_string(&script).unwrap())).unwrap();

    crew.agents.turn(COORDINATOR, [give("executor", "Change the source.")]);
    crew.agents.turn("executor", [crew.writes("lib.rs", "fn two() {}\n"), changed(&crew.project.join("lib.rs")),
        report("done", "Changed lib.rs."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Changed source.")]);
    assert_eq!(crew.say("Make a change"), State::Idle);
    assert_eq!(crew.answers(), ["Changed source."]);
    let gate = crew.paths.home.join("allow-job");
    let ready = gate.clone();
    crew.agents.turn(COORDINATOR, [give("executor", "Review it.")]);
    crew.agents.turn("executor", [Step::Until(Box::new(move || ready.exists())), report("done", "Reviewed."), done("")]);
    crew.agents.turn(COORDINATOR, [done("Reviewed source.")]);
    let stage = crew.stage();
    let mut first = stage.host("h1", Duration::from_secs(1));
    crew.writes_to("Review the change");
    until("the review job", || crew.jobs() == 2 && crew.job(2).state == JobState::Runs);
    std::thread::sleep(Duration::from_millis(1100));
    assert!(!calls.exists(), "memory ran while a job was active");
    fs::write(gate, "").unwrap();
    first.end().unwrap();
    assert_eq!(fs::read_to_string(&calls).unwrap_or_default(), "call\n", "expected one pass at idle");
    assert!(fs::read_to_string(&prompt).unwrap().contains("Changed lib.rs."));

    let mut second = stage.host("h2", Duration::from_millis(100));
    second.end().unwrap();
    assert_eq!(fs::read_to_string(&calls).unwrap(), "call\n");

    crew.store.set_session_workspace(&crew.session, "team", "private").unwrap();
    crew.agents.turn(COORDINATOR, [crew.writes("lib.rs", "fn three() {}\n"), changed(&crew.project.join("lib.rs")), done("Changed again.")]);
    let mut third = stage.host("h3", LONG);
    crew.writes_to("Change it again");
    until("the last answer", || crew.answers().last().is_some_and(|answer| answer == "Changed again."));
    assert_eq!(fs::read_to_string(&calls).unwrap(), "call\n");
    crew.sends(Command::Finish);
    until("the finish pass", || fs::read_to_string(&calls).unwrap() == "call\ncall\n");
    third.stop();
    third.end().unwrap();
    assert_eq!(fs::read_to_string(&calls).unwrap(), "call\ncall\n");
    let notes: i64 = crew.store.conn.query_row(
        "SELECT COUNT(*) FROM memory_pages WHERE title LIKE 'Crew memory %' AND workspace='personal'", [], |row| row.get(0)).unwrap();
    assert_eq!(notes, 2, "personal and private team passes both wrote local memory");
}

#[test]
fn no_memory_pass_when_capture_is_off() {
    for off in ["auto_capture = false", "llm_extract = 'off'", "llm_extract = 'manual'"] {
        let mut crew = Crew::new();
        let calls = crew.paths.home.join("memory-calls");
        fs::create_dir_all(&crew.paths.config_dir).unwrap();
        fs::write(crew.paths.config_dir.join("config.toml"), format!(
            "[memory]\n{off}\nllm_command = ['sh', '-c', \"echo call >> '{}'; echo '[]'\"]\nllm_fallback_command = []\n", calls.display())).unwrap();
        crew.agents.turn(COORDINATOR, [crew.writes("lib.rs", "fn two() {}\n"), changed(&crew.project.join("lib.rs")), done("Changed source.")]);
        assert_eq!(crew.say("Make a change"), State::Idle);
        let stage = crew.stage();
        stage.host("h1", Duration::from_millis(100)).end().unwrap();
        assert!(!calls.exists(), "{off}: a model was called");
    }
}
