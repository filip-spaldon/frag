//! The host of a crew: it runs the crew's runner, so the crew works on while no window shows it. Windows and the
//! command line talk to it through the inbox in the database (SPEC §16.5).

use super::{Host, HostInfo, HostKind, RunState, agent, proto::ClientMsg};
use crate::config::{CREWS_OFF, Paths, goes_on};
use crate::crew::db::{self, Command, Entry, Fate, Kind, State};
use crate::crew::def::COORDINATOR;
use crate::crew::notify::Notifier;
use crate::crew::runner::{Progress, Runner};
use crate::launch;
use crate::store::Store;
use anyhow::{Context, Result, bail, ensure};
use std::ffi::OsString;
use std::fs::{File, OpenOptions, TryLockError};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A crew that rests this long ends its host; the next message starts a new one.
pub const IDLE: Duration = Duration::from_secs(30 * 60);
/// Between two looks at the database.
const LOOK: Duration = Duration::from_millis(250);
/// Between two steps while an agent works, and at the latest while none does.
const SOON: Duration = Duration::from_millis(50);
const LATEST: Duration = Duration::from_secs(1);
/// How long a new host has: it first writes down what an earlier one left.
const START_WAIT: Duration = Duration::from_secs(30);
/// How long another start of the same crew has to show its host.
const OTHER_START: Duration = Duration::from_secs(5);

impl From<State> for RunState {
    fn from(state: State) -> Self {
        match state {
            State::Works | State::Waits => RunState::Works,
            State::NeedsYou | State::Asks => RunState::NeedsYou,
            State::Idle | State::Paused | State::Done => RunState::Idle,
        }
    }
}

/// Runs a crew until it is stopped or has rested for a while. This process is the host.
pub fn run(paths: &Paths, dir: &Path, id: &str, session: &str) -> Result<()> {
    let _guard = super::upgrade_guard(&paths.data_dir)?;
    let (host, info) = bind(paths, dir, id, session)?;
    // Asked when it is listed: whoever turns crews off either finds this host or is read here.
    let store = Store::open(&paths.db)?;
    let solo = db::is_solo(&store.conn, session)?;
    if !goes_on(paths, solo)? {
        host.close();
        bail!(CREWS_OFF);
    }
    // Holds the lock of the session: a second host of a crew fails here.
    let runner = Runner::restore(store, paths, session)?;
    // And again: restoring can take a while.
    if !goes_on(paths, solo)? {
        drop(runner);
        host.close();
        bail!(CREWS_OFF);
    }
    serve_on(host, info, paths, dir, runner, IDLE, Notifier::default())
}

/// Listed from here on: writing down what an earlier host left can take a while.
fn bind(paths: &Paths, dir: &Path, id: &str, session: &str) -> Result<(Host, HostInfo)> {
    let store = Store::open(&paths.db)?;
    let row = store.session(session)?;
    let host = Host::bind(dir, id)?;
    let (pid, start_ticks) = super::own_process()?;
    let agent = db::load(&store.conn, session)?.def.roles[COORDINATOR].agent;
    let info = HostInfo {
        id: id.into(), kind: HostKind::Crew, pid, start_ticks, session: Some(session.into()), link: None, agent: Some(agent),
        native: None, cwd: row.cwd.into(), title: row.title, started_at: crate::model::now_ms(), attached: false,
        schema: super::schema(&paths.db)?, state: RunState::Starting, socket: None,
    };
    host.publish(&info)?;
    Ok((host, info))
}

#[cfg(test)]
pub(crate) fn serve(paths: &Paths, dir: &Path, id: &str, runner: Runner, idle: Duration, notifier: Notifier) -> Result<()> {
    let (host, info) = bind(paths, dir, id, runner.session())?;
    serve_on(host, info, paths, dir, runner, idle, notifier)
}

fn serve_on(mut host: Host, mut info: HostInfo, paths: &Paths, dir: &Path, mut runner: Runner, idle: Duration, mut notifier: Notifier) -> Result<()> {
    let session = runner.session().to_owned();
    // A connection of its own: `data_version` tells only of changes by others.
    let store = Store::open(&paths.db)?;
    info.state = runner.now().into();
    host.update(&info);
    // Uploads the crew's turns while it works. Never waited for: a host ends without it.
    let _sync = crate::sync::spawn(paths.clone(), crate::sync::Scope::Session(session.clone()));
    let ended = work(&mut host, info, &store, &mut runner, idle, &mut |state| {
        notifier.observe(&store, &session, state, || shown(dir, &session))
    });
    if let Err(error) = &ended {
        db::event(&store.conn, &session, Entry::new(Kind::Error, &format!("The process ended: {error:#}")))?;
    }
    // First the locks, then the host: who sees no host can start one.
    drop(runner);
    ended?;
    agent::sync(paths).context("indexing the session")?;
    host.close();
    Ok(())
}

fn work(host: &mut Host, mut info: HostInfo, store: &Store, runner: &mut Runner, idle: Duration,
        told: &mut dyn FnMut(State) -> Result<()>) -> Result<()> {
    let version = || store.conn.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0));
    let mut rested = Instant::now();
    let mut previous = None;
    told(runner.now())?;
    // Whoever stopped a host that was starting is heard before anything begins: the first look only lets them in.
    for _ in 0..2 {
        if host.poll(&mut [], true, 0)?.contains(&ClientMsg::Stop) { return runner.leave(); }
    }
    if agent::stop_requested() { return runner.leave(); }
    loop {
        // Read before the step, so that no command is missed.
        let seen = version()?;
        let progress = runner.step()?;
        let state = RunState::from(runner.now());
        if state != info.state {
            info.state = state;
            host.update(&info);
        }
        told(runner.now())?;
        if runner.now() == State::Done && previous != Some(State::Done) { runner.memory_pass()?; }
        previous = Some(runner.now());
        if progress == Progress::Moved || runner.busy() {
            rested = Instant::now();
        } else if rested.elapsed() >= idle {
            // Read the inbox again before leaving. A message may have arrived during the pass.
            if runner.memory_pass()? { continue; }
            // Nobody else would send what comes later. The agents are not needed until then.
            if runner.has_timers() {
                runner.leave()?;
                rested = Instant::now();
                continue;
            }
            return runner.leave();
        }
        let next = Instant::now() + match progress {
            Progress::Moved => Duration::ZERO,
            Progress::Rests(_) if runner.in_turn() => SOON,
            Progress::Rests(_) => LATEST,
        };
        loop {
            let left = next.saturating_duration_since(Instant::now());
            let wants = host.poll(&mut [], true, left.min(LOOK).as_millis() as i32)?;
            if wants.contains(&ClientMsg::Stop) || agent::stop_requested() { return runner.leave(); }
            if next <= Instant::now() || version()? != seen { break; }
        }
    }
}

fn shown_path(dir: &Path, session: &str) -> PathBuf { dir.join(format!("{session}.shown")) }

fn open_shown(dir: &Path, session: &str, create: bool) -> std::io::Result<File> {
    OpenOptions::new().read(true).write(true).create(create).mode(0o600).custom_flags(libc::O_NOFOLLOW).open(shown_path(dir, session))
}

/// Held by a window while it shows a crew: no notification is needed then.
pub fn show(dir: &Path, session: &str) -> Result<File> {
    loop {
        let file = open_shown(dir, session, true)?;
        file.lock_shared()?;
        // Else it was cleaned away meanwhile: a new one is needed.
        if launch::still_at(&file, &shown_path(dir, session)) { return Ok(file); }
    }
}

fn shown(dir: &Path, session: &str) -> bool {
    let Ok(file) = open_shown(dir, session, false) else { return false };
    match file.try_lock() {
        Ok(()) => { let _ = file.unlock(); false }
        Err(error) => matches!(error, TryLockError::WouldBlock),
    }
}

/// The host that runs a crew now. One that starts takes no command yet.
pub fn find(dir: &Path, session: &str) -> Option<HostInfo> {
    of(dir, session).find(|host| host.state != RunState::Starting)
}

fn of(dir: &Path, session: &str) -> impl Iterator<Item = HostInfo> {
    super::list(dir).into_iter().filter(move |host| host.kind == HostKind::Crew && host.session.as_deref() == Some(session))
}

/// Starts the host of a crew. Windows keep it, so that a test can put another one there.
pub type Start = Arc<dyn Fn(&Paths, &Path, &[OsString]) -> Result<HostInfo> + Send + Sync>;

pub fn start() -> Start { Arc::new(|paths, dir, args| super::spawn_within(dir, args, &paths.data_dir, START_WAIT)) }

type Spawn<'a> = Box<dyn Fn(&[OsString]) -> Result<HostInfo> + 'a>;

fn only_stops(command: &Command) -> bool {
    matches!(command, Command::Stop | Command::StopWithTasks { .. } | Command::Pause(true) | Command::StopTask { .. } | Command::DropLater { .. }
        | Command::Goal(None))
}

/// How windows and the command line reach the crews.
pub struct Crews<'a> {
    store: &'a Store,
    paths: &'a Paths,
    dir: &'a Path,
    spawn: Spawn<'a>,
}

impl<'a> Crews<'a> {
    pub fn new(store: &'a Store, paths: &'a Paths, dir: &'a Path) -> Self {
        Self::with_spawn(store, paths, dir, Box::new(|args| super::spawn_within(dir, args, &paths.data_dir, START_WAIT)))
    }

    pub(crate) fn with_spawn(store: &'a Store, paths: &'a Paths, dir: &'a Path, spawn: Spawn<'a>) -> Self {
        Self { store, paths, dir, spawn }
    }

    pub fn runs(&self, session: &str) -> bool { find(self.dir, session).is_some() }

    /// Starts the host of a crew, unless it runs. What an earlier one left goes on. Not while crews are off.
    pub fn wake(&self, session: &str) -> Result<()> {
        // Asked anew each time: the window that asks may be older than the switch.
        ensure!(goes_on(self.paths, db::is_solo(&self.store.conn, session)?)?, CREWS_OFF);
        if self.runs(session) { return Ok(()); }
        let Err(error) = (self.spawn)(&["crew".into(), session.into()]) else { return Ok(()) };
        // Another window can have started it at the same moment.
        let begun = Instant::now();
        while launch::is_session_active(self.paths, session)
            && begun.elapsed() < if of(self.dir, session).next().is_some() { super::READY_WAIT } else { OTHER_START }
        {
            if self.runs(session) { return Ok(()); }
            std::thread::sleep(LOOK);
        }
        Err(error)
    }

    /// Whether a stop of the whole crew has nothing left to do: its process is gone, and none may start.
    pub fn ended(&self, session: &str, command: &Command) -> Result<bool> {
        Ok(matches!(command, Command::Stop | Command::StopWithTasks { .. }) && !self.runs(session)
            && !goes_on(self.paths, db::is_solo(&self.store.conn, session)?)?)
    }

    /// Gives a crew a command, and first a host if it has none: a new host drops the commands from before its start.
    pub fn tell(&self, session: &str, command: &Command) -> Result<i64> {
        // What only stops goes to a process that runs, also while crews are off.
        if !(only_stops(command) && self.runs(session)) { self.wake(session)?; }
        db::send(&self.store.conn, session, command)
    }

    /// The number of a command that waits. When its host ended before it took it, a new host gets it.
    pub fn again(&self, session: &str, id: i64, command: &Command) -> Result<i64> {
        let lost = db::fate(&self.store.conn, id)? == Fate::Waits && !self.runs(session) && db::cancel(&self.store.conn, id)?;
        if lost { self.tell(session, command) } else { Ok(id) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{CREWS_OFF, set_crew};
    use crate::crew::def::CrewDef;
    use crate::model::AgentKind;

    /// A crew without a process, in a home of its own.
    fn a_crew() -> (tempfile::TempDir, Paths, PathBuf, Store, String) {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(root.path());
        paths.ensure().unwrap();
        let open = || Store::open(&paths.db).unwrap();
        let sid = Runner::create(open(), &paths, CrewDef::built_in(), "default", None, root.path()).unwrap().session().to_owned();
        let (dir, store) = (root.path().join("hosts"), open());
        std::fs::create_dir_all(&dir).unwrap();
        (root, paths, dir, store, sid)
    }

    #[test]
    fn no_process_starts_while_crews_are_off() {
        let (_root, paths, dir, store, sid) = a_crew();
        set_crew(&paths, false).unwrap();
        assert_eq!(run(&paths, &dir, "c1", &sid).unwrap_err().to_string(), CREWS_OFF);
        assert!(crate::host::list(&dir).is_empty());
        let crews = Crews::with_spawn(&store, &paths, &dir, Box::new(|_| panic!("no process")));
        assert_eq!(crews.wake(&sid).unwrap_err().to_string(), CREWS_OFF);
        for command in [Command::Message("go".into()), Command::Pause(false), Command::Wake, Command::Stop] {
            assert_eq!(crews.tell(&sid, &command).unwrap_err().to_string(), CREWS_OFF, "{command:?}");
        }
    }

    #[test]
    fn crews_turned_off_while_the_crew_is_read_start_nothing() {
        let (_root, paths, dir, _store, sid) = a_crew();
        // As the watcher of an earlier agent does: restoring the crew waits for it.
        std::fs::create_dir_all(paths.active_sessions_dir()).unwrap();
        let group = File::create(paths.active_sessions_dir().join(format!("{sid}.roles"))).unwrap();
        group.lock_shared().unwrap();
        let host = {
            let (paths, dir, sid) = (paths.clone(), dir.clone(), sid.clone());
            std::thread::spawn(move || run(&paths, &dir, "c1", &sid))
        };
        let wait = |done: &dyn Fn() -> bool| {
            let end = Instant::now() + Duration::from_secs(5);
            while !done() {
                assert!(Instant::now() < end, "the host went on");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        wait(&|| !crate::host::list(&dir).is_empty());
        std::thread::sleep(Duration::from_millis(300));
        set_crew(&paths, false).unwrap();
        group.unlock().unwrap();
        wait(&|| host.is_finished());
        assert_eq!(host.join().unwrap().unwrap_err().to_string(), CREWS_OFF);
        assert!(crate::host::list(&dir).is_empty());
    }

    #[test]
    fn a_stop_that_came_while_the_crew_was_read_comes_before_its_first_step() {
        let (_root, paths, dir, store, sid) = a_crew();
        let (host, info) = bind(&paths, &dir, "c1", &sid).unwrap();
        let mut stream = crate::host::connect(&dir, &info).unwrap();
        let mut frame = Vec::new();
        ClientMsg::Stop.encode(&mut frame);
        std::io::Write::write_all(&mut stream, &frame).unwrap();
        let runner = Runner::restore(Store::open(&paths.db).unwrap(), &paths, &sid).unwrap();
        let waiting = db::send(&store.conn, &sid, &Command::Pause(true)).unwrap();
        serve_on(host, info, &paths, &dir, runner, IDLE, Notifier::default()).unwrap();
        assert_eq!(db::fate(&store.conn, waiting).unwrap(), Fate::Waits);
    }

    #[test]
    fn no_crew_is_made_while_crews_are_off() {
        let (root, paths, _dir, store, _sid) = a_crew();
        set_crew(&paths, false).unwrap();
        let made = Runner::create(Store::open(&paths.db).unwrap(), &paths, CrewDef::built_in(), "default", None, root.path());
        assert_eq!(made.err().unwrap().to_string(), CREWS_OFF);
        assert_eq!(db::crews(&store.conn).unwrap().len(), 1);
    }

    #[test]
    fn a_process_that_still_runs_takes_only_what_stops_it() {
        let (root, paths, dir, store, sid) = a_crew();
        let info = HostInfo { kind: HostKind::Crew, ..crate::running::tests::info("c1", Some(&sid), AgentKind::Claude, root.path()) };
        crate::running::tests::put(&dir, &info);
        set_crew(&paths, false).unwrap();
        let crews = Crews::with_spawn(&store, &paths, &dir, Box::new(|_| panic!("no process")));
        for command in [Command::Stop, Command::StopWithTasks { stop_tasks: None }, Command::Pause(true), Command::Goal(None)] {
            crews.tell(&sid, &command).unwrap();
        }
        for command in [Command::Message("go".into()), Command::Pause(false), Command::Wake, Command::Goal(Some("done".into()))] {
            assert_eq!(crews.tell(&sid, &command).unwrap_err().to_string(), CREWS_OFF, "{command:?}");
        }
        assert_eq!(crews.wake(&sid).unwrap_err().to_string(), CREWS_OFF);
    }
}
