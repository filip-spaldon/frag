//! Runs a crew: gives the agents what the flow wants next and writes down what they do. One step does what
//! is possible now and never waits for an agent's work.
//!
//! A runner that returned an error is of no use any more; `restore` goes on from what the database holds.

mod commands;
mod events;
mod requests;
mod turns;
mod waits;

use super::db::{self, Entry, Kind, State};
use super::def::{COORDINATOR, CrewDef, RunRule};
use super::driver::{self, BackgroundTask, Driver, DriverEvent, RoleStart};
use super::flow::Flow;
use super::record::Recorder;
use super::JobId;
use crate::config::{Config, Paths};
use crate::launch::{ActiveSessionLock, PLACEHOLDER_TITLE};
use crate::memory::privacy::Scrubber;
use crate::model::{AgentKind, now_ms};
use crate::store::Store;
use crate::{open, sync, workspace};
use anyhow::{Result, bail, ensure};
use requests::Grant;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;
use turns::{Todo, Turn};
use waits::Limit;

#[cfg(test)]
mod tests;

/// Events read at once, so that a busy agent does not keep the others waiting.
const EVENTS: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Progress {
    /// Something happened: step again at once.
    Moved,
    /// Nothing to do until an agent or the user acts. Step again within a second: an agent does not wait
    /// long for the answer to a request.
    Rests(State),
}

type Start = Box<dyn Fn(RoleStart<'_>) -> Result<Box<dyn Driver>> + Send>;

pub struct Runner {
    store: Store,
    paths: Paths,
    session: String,
    def: CrewDef,
    flow: Flow,
    recorder: Recorder,
    roles: BTreeMap<String, Live>,
    /// The flow's running item, while it has no turn.
    todo: Option<Todo>,
    /// The roles whose quota is used up.
    limits: BTreeMap<String, Limit>,
    /// Jobs whose quota the user does not want to wait for.
    given_up: BTreeSet<JobId>,
    /// Paused or done.
    halted: Option<State>,
    state: State,
    /// What the agents run without asking frag, as the user was told.
    unasked: BTreeSet<(AgentKind, String)>,
    /// When `watch` looked last, and the last tool call it saw.
    looked: i64,
    last_call: i64,
    scrubber: Scrubber,
    start: Start,
    clock: Box<dyn Fn() -> i64 + Send>,
    /// Of the session, and of the Coordinator's agent in it.
    locks: [ActiveSessionLock; 2],
}

/// What a role has while the crew runs.
#[derive(Default)]
struct Live {
    process: Option<Process>,
    /// Read, but not looked at yet.
    events: VecDeque<DriverEvent>,
    turn: Option<Turn>,
    grants: Vec<Grant>,
    /// The process has to start again before its next turn. Until then no turn of it has tools of the crew.
    restart: bool,
    /// What a new native session has to know, for its first text.
    preface: String,
    /// The background tasks that run.
    tasks: Vec<BackgroundTask>,
    /// How often in a row the quota was used up.
    hits: u32,
}

struct Process {
    driver: Box<dyn Driver>,
    id: String,
}

impl Live {
    /// Reads one event from the agent. One that cannot be read has ended.
    fn read(&mut self) -> Option<DriverEvent> {
        if matches!(self.events.back(), Some(DriverEvent::Exited { .. })) { return None; }
        let read = self.process.as_mut()?.driver.poll();
        read.unwrap_or_else(|error| Some(DriverEvent::Exited { code: None, error: Some(format!("{error:#}")) }))
    }
}

fn lock(paths: &Paths, session: &str, def: &CrewDef) -> Result<[ActiveSessionLock; 2]> {
    Ok([ActiveSessionLock::try_acquire(paths, session)?, ActiveSessionLock::try_acquire_agent(paths, session, def.roles[COORDINATOR].agent)?])
}

fn after_changes(def: &CrewDef) -> Vec<String> {
    def.roles.iter().filter(|(_, role)| role.run == RunRule::AfterChanges).map(|(name, _)| name.clone()).collect()
}

impl Runner {
    /// Makes a crew of a new session, or of an ordinary one that goes on: the Coordinator resumes the native
    /// session its agent has there, in its folder.
    pub fn create(store: Store, paths: &Paths, def: CrewDef, name: &str, session: Option<&str>, cwd: &Path) -> Result<Self> {
        def.validate()?;
        let cfg = Config::load(paths)?;
        let mut cwd = cwd.canonicalize()?;
        let tx = store.immediate_tx()?;
        let native = match session {
            Some(id) => {
                ensure!(store.session(id)?.status == "active", "session {id} is not active");
                ensure!(!store.is_crew_session(id)?, "session {id} is a crew already");
                // A native session of another account cannot be resumed here: the crew takes it over by a handoff.
                open::current(paths, &store, id, def.roles[COORDINATOR].agent)?.filter(|native| !native.foreign)
            }
            None => None,
        };
        if let Some(native) = &native && !native.cwd.is_empty() { cwd = Path::new(&native.cwd).canonicalize()?; }
        let id = match session {
            Some(id) => id.to_owned(),
            None => store.create_session(PLACEHOLDER_TITLE, &cwd.to_string_lossy(), "frag")?,
        };
        let locks = lock(paths, &id, &def)?;
        let (flow, recorder) = (Flow::new(after_changes(&def)), Recorder::open(&cwd, paths, &id)?);
        db::create(&store.conn, &id, name, &def, &flow, &recorder)?;
        if let Some(native) = native { db::set_native(&store.conn, &id, COORDINATOR, Some(&native.native_id))?; }
        if session.is_none() && let Some(team) = workspace::workspace_of_new_session(&cfg, paths, &cwd, now_ms()) {
            sync::share(&store, &id, &team)?;
        }
        tx.commit()?;
        Ok(Self::build(store, paths, &cfg, id, db::Saved { state: State::Idle, def, flow, recorder }, locks))
    }

    /// Goes on with a crew that has no runner. What ran when frag was killed has ended, with the changes it made.
    pub fn restore(store: Store, paths: &Paths, session: &str) -> Result<Self> {
        ensure!(store.session(session)?.status == "active", "session {session} is not active");
        let cfg = Config::load(paths)?;
        let def = db::load(&store.conn, session)?.def;
        let locks = lock(paths, session, &def)?;
        // Read again: another runner may have worked until the lock was free.
        let saved = db::load(&store.conn, session)?;
        db::cancel_old(&store.conn, session)?;
        let mut runner = Self::build(store, paths, &cfg, session.to_owned(), saved, locks);
        runner.recover()?;
        Ok(runner)
    }

    fn build(store: Store, paths: &Paths, cfg: &Config, session: String, saved: db::Saved, locks: [ActiveSessionLock; 2]) -> Self {
        let db::Saved { state, def, flow, recorder } = saved;
        Self { store, paths: paths.clone(), session, def, flow, recorder, roles: BTreeMap::new(), todo: None, limits: BTreeMap::new(),
            given_up: BTreeSet::new(), halted: matches!(state, State::Paused | State::Done).then_some(state), state, unasked: BTreeSet::new(), looked: 0, last_call: 0,
            scrubber: Scrubber::new(&cfg.memory.redact_patterns), start: Box::new(driver::start), clock: Box::new(now_ms), locks }
    }

    pub fn session(&self) -> &str { &self.session }

    /// Takes the user's commands, reads the agents, looks at the clock and starts what comes next.
    pub fn step(&mut self) -> Result<Progress> {
        let obeyed = self.obey()?;
        let mut moved = !obeyed.is_empty();
        moved |= self.listen()?;
        moved |= self.watch()?;
        while self.go_on()? { moved = true; }
        let state = self.save_state()?;
        // Who waits for a command finds the state that came of it.
        for (id, outcome) in obeyed { db::finish(&self.store.conn, id, &outcome)?; }
        Ok(if moved { Progress::Moved } else { Progress::Rests(state) })
    }

    fn save_state(&mut self) -> Result<State> {
        let state = self.state()?;
        if state != self.state {
            db::set_state(&self.store.conn, &self.session, state)?;
            self.state = state;
        }
        Ok(state)
    }

    /// The state after the last step.
    pub fn now(&self) -> State { self.state }

    /// Whether an agent works: it does not wait long for the next step.
    pub fn in_turn(&self) -> bool { self.roles.values().any(|live| live.turn.is_some()) }

    /// Whether something would be lost, or not go on, without this runner.
    pub fn busy(&self) -> bool {
        self.in_turn() || matches!(self.state, State::Works | State::Waits) || self.roles.values().any(|live| !live.tasks.is_empty())
    }

    /// Ends the agents, because their process ends. A crew that works is paused, so its job can go on later.
    pub fn leave(&mut self) -> Result<()> {
        if self.in_turn() || matches!(self.state, State::Works | State::Waits) { self.pause()?; }
        for role in self.roles.keys().cloned().collect::<Vec<_>>() { self.close(&role)?; }
        self.save_state()?;
        Ok(())
    }

    fn state(&self) -> Result<State> {
        if let Some(halted) = self.halted { return Ok(halted); }
        let cards = db::cards(&self.store.conn, &self.session)?;
        let any = |test: fn(&db::Card) -> bool| cards.iter().any(|(_, _, card)| test(card));
        Ok(if any(|card| matches!(card, db::Card::Permission { .. })) {
            State::NeedsYou
        } else if self.roles.values().any(|live| live.turn.is_some()) {
            State::Works
        } else if any(|card| matches!(card, db::Card::Rounds | db::Card::Quota { until: None, .. })) {
            State::NeedsYou
        } else if any(|card| matches!(card, db::Card::Quota { .. })) {
            State::Waits
        } else if !self.flow.waits().is_empty() {
            State::Works
        } else if self.flow.open().next().is_some() || db::asked(&self.store.conn, &self.session)? {
            State::NeedsYou
        } else {
            State::Idle
        })
    }

    fn live(&mut self, role: &str) -> &mut Live { self.roles.entry(role.to_owned()).or_default() }

    fn agent(&self, role: &str) -> AgentKind { self.def.roles[role].agent }

    fn event(&self, event: Entry) -> Result<i64> { db::event(&self.store.conn, &self.session, event) }

    /// Tells the user something, and the Coordinator with its next message.
    fn notice(&mut self, text: &str) -> Result<()> {
        self.event(Entry::new(Kind::Notice, text))?;
        self.flow.apply(super::flow::Input::Notice(text.to_owned()))?;
        self.save_flow()
    }

    fn save_flow(&self) -> Result<()> { db::save_flow(&self.store.conn, &self.session, &self.flow) }

    /// All of the rows of `work`, or none of them.
    fn atomic<T>(&mut self, work: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.store.conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = work(self);
        self.store.conn.execute_batch(if result.is_ok() { "COMMIT" } else { "ROLLBACK" })?;
        result
    }

    /// Lets the recorder work and goes on reading the agents: Claude refuses a tool when frag does not answer
    /// within four seconds, and a large folder can take longer.
    fn record<T: Send>(&mut self, work: impl FnOnce(&mut Recorder) -> Result<T> + Send) -> Result<T> {
        let (recorder, roles) = (&mut self.recorder, &mut self.roles);
        let result = std::thread::scope(|scope| {
            let job = scope.spawn(move || work(recorder));
            while !job.is_finished() {
                for live in roles.values_mut() {
                    for _ in 0..EVENTS {
                        let Some(event) = live.read() else { break };
                        live.events.push_back(event);
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            job.join().unwrap_or_else(|_| bail!("the recorder failed"))
        });
        db::save_recorder(&self.store.conn, &self.session, &self.recorder)?;
        result
    }

    /// Shows once which folders are too large to be recorded.
    fn tell_left_out(&mut self, known: &BTreeSet<PathBuf>) -> Result<()> {
        for folder in self.left_out().difference(known) {
            let text = format!("{} has too many files: frag can miss changes in it", folder.display());
            self.event(Entry::new(Kind::Notice, &text))?;
        }
        Ok(())
    }

    fn left_out(&self) -> BTreeSet<PathBuf> { self.recorder.left_out().into_iter().map(Path::to_path_buf).collect() }
}
