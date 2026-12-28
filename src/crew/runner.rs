//! Runs a crew: gives the agents what the flow wants next and writes down what they do. One step does what
//! is possible now and never waits for an agent's work.
//!
//! A runner that returned an error is of no use any more; `restore` goes on from what the database holds.

mod commands;
mod events;
mod later;
mod memory;
mod queue;
mod quota;
mod requests;
mod turns;
mod waits;

use super::db::{self, Entry, Kind, State};
use super::def::{COORDINATOR, CrewDef, RoleDef, RunRule};
use super::driver::{self, Driver, DriverEvent, RoleStart};
use super::flow::Flow;
use super::record::Recorder;
use super::JobId;
use crate::config::{Config, Paths};
use crate::launch::{ActiveSessionLock, PLACEHOLDER_TITLE};
use crate::memory::privacy::Scrubber;
use crate::model::{AgentKind, now_ms};
use crate::store::{Store, made_by_crew, segment_id};
use crate::{open, sync, workspace};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
pub use requests::describe;
use requests::Grants;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;
use turns::{End, Todo, Turn};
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
type Effect = Box<dyn FnOnce(&mut Runner) -> Result<()> + Send>;

/// What has to outlive frag besides the flow.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
struct Runtime {
    /// Last crew event covered by an attempted memory pass.
    memory_through: i64,
    /// The flow's running item while it has no turn.
    todo: Option<Todo>,
    /// Member turn committed before dispatch. Cleared immediately before writing to the driver.
    #[serde(skip_serializing_if = "Option::is_none")]
    unsent_job: Option<i64>,
    /// What the Coordinator was given in a turn that failed before it did anything. The next one begins with it.
    #[serde(skip_serializing_if = "Option::is_none")]
    unheard: Option<Todo>,
    /// The Coordinator waited for a job that came back undone, and has not answered the user yet.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    owes: bool,
    /// Jobs whose quota the user does not want to wait for.
    given_up: BTreeSet<JobId>,
    /// What a role's native session has to know with its next text.
    prefaces: BTreeMap<String, String>,
    /// What frag saw of the Coordinator, over all its turns.
    coordinator: db::Seen,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    job_quota: BTreeMap<JobId, quota::JobQuota>,
    /// Live commands/skills reported by the running Coordinator process; cleared when it ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    coordinator_commands: Option<Vec<driver::AgentCommand>>,
    #[serde(deserialize_with = "requests::read_grants", skip_serializing_if = "BTreeMap::is_empty")]
    grants: Grants,
    /// What the user wants of roles that still work; none turns one off.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    next_roles: BTreeMap<String, Option<RoleDef>>,
    /// What the roles that are turned off, or will be, become when they are turned on again.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    off_roles: BTreeMap<String, RoleDef>,
    /// How full the native session of each role is.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    contexts: BTreeMap<String, super::ContextUse>,
    /// The roles that still are to make room, one after another.
    #[serde(skip_serializing_if = "VecDeque::is_empty")]
    rooms: VecDeque<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    goal: Option<super::later::Goal>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    timers: Vec<super::later::Timer>,
    #[serde(skip_serializing_if = "super::queue::Queue::is_new")]
    queue: super::queue::Queue,
    /// The segments of the native sessions that the Coordinator made (`store::made_by_crew` reads this).
    #[serde(skip_serializing_if = "Option::is_none")]
    natives: Option<BTreeSet<String>>,
    /// The last event before the session became Solo or a crew: a role of the same name was another one then.
    turned: i64,
}

pub struct Runner {
    store: Store,
    paths: Paths,
    session: String,
    def: CrewDef,
    flow: Flow,
    recorder: Recorder,
    /// What the policy counts as outside also in the project.
    closed: Vec<PathBuf>,
    roles: BTreeMap<String, Live>,
    runtime: Runtime,
    /// What is to be done outside the database once the open transaction is written.
    effects: Vec<Effect>,
    /// The user's command that is carried out now. What only an agent can confirm takes it along and ends it later.
    command: Option<i64>,
    /// The recorder knows more than the database.
    recorder_dirty: bool,
    /// The transaction before which a test stops frag.
    #[cfg(test)]
    cut_after: Option<usize>,
    #[cfg(test)]
    test_quota: BTreeMap<AgentKind, crate::usage::LiveQuota>,
    /// The used up quotas: of a role and the agent that hit it, which can be that of one job.
    limits: BTreeMap<(String, AgentKind), Limit>,
    quota_check: Option<quota::QuotaCheck>,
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
    explain: super::explain::Ask,
    /// What the commands of open cards do, while the model writes it.
    explaining: Vec<super::explain::Explaining>,
    /// The messages a model finds the place of.
    judging: Vec<super::queue::Judging>,
    clock: Box<dyn Fn() -> i64 + Send>,
    /// Of the session, and of the Coordinator's agent in it.
    locks: [ActiveSessionLock; 2],
}

/// The turn and the job something was started in.
type Origin = (Option<i64>, Option<JobId>);

/// What a role has while the crew runs.
#[derive(Default)]
struct Live {
    process: Option<Process>,
    /// Read, but not looked at yet.
    events: VecDeque<DriverEvent>,
    turn: Option<Turn>,
    /// The process has to start again before its next turn. Until then no turn of it has tools of the crew.
    restart: bool,
    /// The subagents that work, with the turn and the job they were started in.
    subagents: BTreeMap<String, Origin>,
    /// The tools they run now, by the subagent.
    their_tools: BTreeMap<String, (String, Origin)>,
    /// The background tasks that run.
    tasks: BTreeMap<String, events::RunningTask>,
    /// Those that ended before their command's result came.
    finished_tasks: VecDeque<events::RunningTask>,
    /// Claude may start its own turn after a task notification.
    task_wakeup: Option<events::TaskWakeup>,
    /// The commands of the turn that may run and have not ended.
    commands: Vec<events::AllowedCommand>,
    /// How often in a row the quota of an agent was used up.
    hits: BTreeMap<AgentKind, u32>,
    /// The user knows that background tasks keep the role from its next turn.
    told_blocked: bool,
}

struct Process {
    driver: Box<dyn Driver>,
    agent: AgentKind,
    alternate_job: Option<JobId>,
    id: String,
    /// Its session is new and has got no message, so there is nothing to go on with.
    unused: bool,
}

impl Live {
    /// Reads one event from the agent. One that cannot be read has ended.
    fn read(&mut self) -> Option<DriverEvent> {
        if matches!(self.events.back(), Some(DriverEvent::Exited { .. })) { return None; }
        let read = self.process.as_mut()?.driver.poll();
        read.unwrap_or_else(|error| Some(DriverEvent::Exited { code: None, error: Some(format!("{error:#}")) }))
    }

    fn read_ahead(&mut self) {
        for _ in 0..EVENTS {
            let Some(event) = self.read() else { break };
            self.events.push_back(event);
        }
    }

    /// Reads all it has said until now, also after a long silence of frag.
    fn read_all(&mut self) {
        for _ in 0..EVENTS {
            let known = self.events.len();
            self.read_ahead();
            if self.events.len() < known + EVENTS { break; }
        }
    }

    /// Whether the agent has said something, not looked at yet, that belongs before frag's next turn: it has begun one by
    /// itself, or a command has ended.
    fn speaks_first(&self) -> bool {
        self.events.iter().any(|event| matches!(event, DriverEvent::TurnStarted | DriverEvent::CommandEnd { .. } | DriverEvent::TaskFinished { .. }))
    }

    /// Whether the agent has begun a turn that `listen` has not come to yet.
    fn begins(&self) -> bool { self.turn.is_none() && self.events.iter().any(|event| matches!(event, DriverEvent::TurnStarted)) }

    /// Whether the agent has said that this task ended, and `listen` has not come to that yet.
    fn told_the_end(&self, task: &str) -> bool {
        self.events.iter().any(|event| matches!(event, DriverEvent::TaskFinished { id, .. } if id == task))
    }
}

/// Reads what the agents have said meanwhile, for `listen` to look at.
fn read_ahead(roles: &mut BTreeMap<String, Live>) {
    for live in roles.values_mut() { live.read_ahead(); }
}

fn lock(paths: &Paths, session: &str, def: &CrewDef) -> Result<[ActiveSessionLock; 2]> {
    let agent = def.roles[COORDINATOR].agent;
    let own = ActiveSessionLock::try_acquire(paths, session)?;
    let of_agent = ActiveSessionLock::try_acquire_agent(paths, session, agent)
        .map_err(|_| match def.solo {
            true => anyhow::anyhow!("{} runs in this session already: end it there first", agent.name()),
            false => anyhow::anyhow!("{} runs in this session, and the Coordinator needs it: end it there first", agent.name()),
        })?;
    Ok([own, of_agent])
}

/// The database failed, so the runner no longer knows what is written. Nobody may go on from there.
fn is_lost(error: &anyhow::Error) -> bool { error.downcast_ref::<rusqlite::Error>().is_some() }

fn after_changes(def: &CrewDef) -> Vec<String> {
    def.roles.iter().filter(|(_, role)| role.run == RunRule::AfterChanges).map(|(name, _)| name.clone()).collect()
}

impl Runner {
    /// Makes a crew of a new session, or of an ordinary one that goes on: the Coordinator resumes the native
    /// session its agent has there, in its folder.
    pub fn create(store: Store, paths: &Paths, def: CrewDef, name: &str, session: Option<&str>, cwd: &Path) -> Result<Self> {
        Self::create_with_privacy(store, paths, def, name, session, cwd, false)
    }

    /// Like `create`; when `private` is true, a new crew in a team folder is never queued in `outbox`, and a shared
    /// session is withdrawn from its team, both before the crew's process starts.
    pub fn create_with_privacy(store: Store, paths: &Paths, def: CrewDef, name: &str, session: Option<&str>, cwd: &Path, private: bool) -> Result<Self> {
        def.validate()?;
        let cfg = Config::load(paths)?;
        // Asked here: another frag can have turned crews off since the caller looked.
        ensure!(cfg.frag.crew || def.solo, crate::config::CREWS_OFF);
        sync::refresh_here(&store, paths, &cfg)?;
        let tx = store.immediate_tx()?;
        let (native, directory) = match session {
            Some(id) => {
                let row = store.session(id)?;
                ensure!(row.status == "active", "session {id} is not active");
                ensure!(!store.is_crew_session(id)?, "session {id} belongs to a window of frag already");
                // A native session of another account cannot be resumed here: the crew takes it over by a handoff.
                let native = open::current(paths, &store, id, def.roles[COORDINATOR].agent)?.filter(|native| !native.foreign);
                let directory = native.as_ref().filter(|native| !native.cwd.is_empty()).map_or(row.cwd, |native| native.cwd.clone());
                (native, PathBuf::from(directory))
            }
            None => (None, cwd.to_owned()),
        };
        let cwd = directory.canonicalize().with_context(|| format!("cannot open the folder {}", directory.display()))?;
        ensure!(cwd.is_dir(), "{} is not a directory", cwd.display());
        let id = match session {
            Some(id) => id.to_owned(),
            None => store.create_session(PLACEHOLDER_TITLE, &cwd.to_string_lossy(), "frag")?,
        };
        let locks = lock(paths, &id, &def)?;
        let (flow, recorder) = (Flow::new(after_changes(&def)), Recorder::open(&cwd, paths, &id)?);
        db::create(&store.conn, &id, name, &def, &flow, &recorder)?;
        if let Some(native) = native { db::set_native(&store.conn, &id, COORDINATOR, Some(&native.native_id))?; }
        if session.is_none() && let Some(team) = workspace::workspace_of_new_session(&cfg, paths, &cwd, now_ms()) {
            if private {
                store.set_session_workspace(&id, &team, "private")?;
            } else {
                sync::share(&store, &id, &team)?;
            }
        }
        if session.is_some() && private { sync::keep_private(&store, &id)?; }
        tx.commit()?;
        Self::build(store, paths, &cfg, id, db::Saved { state: State::Idle, def, flow, recorder, runtime: serde_json::json!({}) }, locks)
    }

    /// Goes on with a crew that has no runner. What ran when frag was killed has ended, with the changes it made.
    pub fn restore(store: Store, paths: &Paths, session: &str) -> Result<Self> {
        ensure!(store.session(session)?.status == "active", "session {session} is not active");
        let cfg = Config::load(paths)?;
        let def = db::load(&store.conn, session)?.def;
        let locks = lock(paths, session, &def)?;
        driver::wait_for_groups(paths, session)?;
        // Read again: another runner may have worked until the lock was free.
        let saved = db::load(&store.conn, session)?;
        let mut runner = Self::build(store, paths, &cfg, session.to_owned(), saved, locks)?;
        runner.recover()?;
        runner.atomic(|runner| runner.take_helpers(&cfg))?;
        Ok(runner)
    }

    fn build(store: Store, paths: &Paths, cfg: &Config, session: String, saved: db::Saved, locks: [ActiveSessionLock; 2]) -> Result<Self> {
        let db::Saved { state, def, flow, recorder, runtime } = saved;
        let closed = crate::fs_safe::closed_places(paths, recorder.project());
        let mut runtime: Runtime = serde_json::from_value(runtime)?;
        if runtime.natives.is_none() {
            let sql = format!("SELECT g.id FROM segments g WHERE g.session_id=?1 AND {}", made_by_crew("g"));
            runtime.natives = Some(store.conn.prepare(&sql)?.query_map([&session], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?);
        }
        Ok(Self { store, paths: paths.clone(), session, def, flow, recorder, closed, roles: BTreeMap::new(),
            runtime, effects: Vec::new(), command: None, recorder_dirty: false,
            #[cfg(test)]
            cut_after: None,
            #[cfg(test)]
            test_quota: BTreeMap::new(),
            quota_check: None,
            limits: BTreeMap::new(), halted: matches!(state, State::Paused | State::Done).then_some(state), state, unasked: BTreeSet::new(), looked: 0, last_call: 0,
            scrubber: Scrubber::new(&cfg.memory.redact_patterns), start: Box::new(driver::start),
            explain: super::explain::asks_claude(paths), explaining: Vec::new(), judging: Vec::new(), clock: Box::new(now_ms), locks })
    }

    pub fn session(&self) -> &str { &self.session }

    /// Takes the user's commands, reads the agents, looks at the clock and starts what comes next.
    pub fn step(&mut self) -> Result<Progress> {
        let mut moved = self.obey()?;
        moved |= self.atomic(Self::take_summaries)?;
        while self.atomic(Self::sort_arrived)? { moved = true; }
        moved |= self.listen()?;
        moved |= self.atomic(Self::watch)?;
        // All of them before the next turn starts.
        while self.atomic(Self::change_roles)? { moved = true; }
        moved |= self.atomic(Self::go_on)?;
        Ok(if moved { Progress::Moved } else { Progress::Rests(self.state) })
    }

    /// The state after the last step.
    pub fn now(&self) -> State { self.state }

    /// Live skills of the Coordinator's agent: from its protocol when running, else from its skill folders.
    pub fn coordinator_skills(&mut self) -> super::commands::Skills {
        if let Some(process) = self.roles.get_mut(COORDINATOR).and_then(|live| live.process.as_mut()) {
            return super::commands::Skills::from_result(process.driver.commands());
        }
        super::commands::discover_skills(&self.paths, self.agent(COORDINATOR), self.recorder.cwd())
    }

    /// Whether an agent works: it does not wait long for the next step.
    pub fn in_turn(&self) -> bool { self.roles.values().any(|live| live.turn.is_some()) }

    /// Whether something would be lost, or not go on, without this runner.
    pub fn busy(&self) -> bool {
        self.in_turn() || matches!(self.state, State::Works | State::Waits) || self.roles.values().any(|live| !live.tasks.is_empty())
    }

    /// Ends the agents, because their process ends. A crew that works is paused, so its job can go on later.
    pub fn leave(&mut self) -> Result<()> {
        self.atomic(|this| {
            if this.in_turn() || matches!(this.state, State::Works | State::Waits) { return this.leave_all(); }
            this.after_commit(|this| this.close_all(|| End::Later("frag ended.".into())))
        })
    }

    fn state(&self) -> Result<State> {
        if let Some(halted) = self.halted { return Ok(halted); }
        let cards = db::cards(&self.store.conn, &self.session)?;
        let any = |test: fn(&db::Card) -> bool| cards.iter().any(|(_, _, card)| test(card));
        Ok(if any(|card| matches!(card, db::Card::Permission { .. })) {
            State::NeedsYou
        } else if self.roles.values().any(|live| live.turn.is_some()) {
            State::Works
        } else if any(|card| matches!(card, db::Card::Rounds | db::Card::Goal { .. } | db::Card::QuotaWarning { .. } | db::Card::Quota { until: None, .. })) {
            State::NeedsYou
        } else if any(|card| matches!(card, db::Card::Quota { .. })) || self.runtime.todo.as_ref().and_then(|todo| todo.job)
            .and_then(|job| self.runtime.job_quota.get(&job)).is_some_and(|choice| choice.until.is_some()) {
            State::Waits
        } else if !self.flow.waits().is_empty() || self.runtime.todo.is_some() || self.flow.goes_on() || !self.runtime.rooms.is_empty() {
            State::Works
        } else if db::asked(&self.store.conn, &self.session)? {
            State::NeedsYou
        } else if self.goal_goes_on() {
            State::Works
        } else if self.flow.open().next().is_some() || self.runtime.goal.is_some() {
            State::NeedsYou
        } else if !self.runtime.queue.arrived.is_empty() || self.next_is_due()? {
            State::Works
        } else {
            State::Idle
        })
    }

    fn live(&mut self, role: &str) -> &mut Live { self.roles.entry(role.to_owned()).or_default() }

    fn agent(&self, role: &str) -> AgentKind {
        self.roles.get(role).and_then(|live| live.process.as_ref()).map_or_else(
            // One that is gone can still have a last word.
            || self.def.roles.get(role).unwrap_or(&self.def.roles[COORDINATOR]).agent, |process| process.agent)
    }

    /// `Executor (Codex)`.
    fn speaker(&self, role: &str) -> String {
        let (title, agent) = (self.def.title(role), self.agent(role).name());
        if title == agent { title } else { format!("{title} ({agent})") }
    }

    fn event(&self, event: Entry) -> Result<i64> { db::event(&self.store.conn, &self.session, event) }

    /// Tells the user something, and the Coordinator with its next message.
    fn notice(&mut self, text: &str) -> Result<()> {
        self.event(Entry::new(Kind::Notice, text))?;
        self.flow.apply(super::flow::Input::Notice(text.to_owned()))?;
        Ok(())
    }

    /// Writes all of a step in one transaction. What it does outside the database comes after that.
    fn atomic<T>(&mut self, work: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if !self.store.conn.is_autocommit() { return work(self); }
        self.store.conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = work(self).and_then(|value| {
            debug_assert!(self.runtime.job_quota.keys().all(|job| self.flow.job(*job).is_some()), "a job ended without its quota choice");
            self.state = self.state()?;
            db::checkpoint(&self.store.conn, &self.session, &db::SavedState {
                state: self.state, def: &self.def, flow: &self.flow, runtime: serde_json::to_value(&self.runtime)?,
                recorder: self.recorder_dirty.then_some(&self.recorder),
            })?;
            #[cfg(test)]
            if let Some(steps) = &mut self.cut_after {
                *steps -= 1;
                if *steps == 0 { return Err(anyhow::Error::from(rusqlite::Error::InvalidQuery).context("test cut")); }
            }
            self.store.conn.execute_batch("COMMIT")?;
            Ok(value)
        });
        if result.is_err() {
            self.store.conn.execute_batch("ROLLBACK")?;
            self.effects.clear();
        }
        let value = result?;
        self.recorder_dirty = false;
        for effect in std::mem::take(&mut self.effects) { effect(self)?; }
        Ok(value)
    }

    /// Does something outside the database once the open transaction is written, or now if there is none.
    fn after_commit(&mut self, effect: impl FnOnce(&mut Self) -> Result<()> + Send + 'static) -> Result<()> {
        if self.store.conn.is_autocommit() { return effect(self); }
        self.effects.push(Box::new(effect));
        Ok(())
    }

    /// Lets the recorder work outside a transaction, which would shut out the agents' tools meanwhile. `then`
    /// writes down what it did.
    fn with_record<T: Send + 'static>(&mut self, work: impl FnOnce(&mut Recorder) -> Result<T> + Send + 'static,
        then: impl FnOnce(&mut Self, Result<T>) -> Result<()> + Send + 'static) -> Result<()> {
        self.after_commit(move |this| {
            let done = this.record(work);
            this.atomic(|this| then(this, done))
        })
    }

    /// Lets the recorder work and goes on reading the agents: Claude refuses a tool when frag does not answer
    /// within four seconds, and a large folder can take longer.
    fn record<T: Send>(&mut self, work: impl FnOnce(&mut Recorder) -> Result<T> + Send) -> Result<T> {
        debug_assert!(self.store.conn.is_autocommit(), "an agent's tool would wait for the recorder");
        self.recorder_dirty = true;
        let (recorder, roles) = (&mut self.recorder, &mut self.roles);
        std::thread::scope(|scope| {
            let job = scope.spawn(move || work(recorder));
            while !job.is_finished() {
                read_ahead(roles);
                std::thread::sleep(Duration::from_millis(5));
            }
            job.join().unwrap_or_else(|_| bail!("the recorder failed"))
        })
    }
}
