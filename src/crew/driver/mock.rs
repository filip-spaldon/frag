//! Agents made of scripts, for the tests of the runner: no process and no agent home.

use super::*;
use crate::crew::calls::{self, Caller};
use crate::store::Store;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

pub enum Step {
    Event(DriverEvent),
    /// A permission request, and what the agent does once it is allowed.
    Ask(OwnedKind, Vec<Step>),
    /// The same for what is to run outside the sandbox.
    Escalate(OwnedKind, Vec<Step>),
    /// A tool of `frag mcp --crew`, called as the role's process does it.
    Call(&'static str, Value),
    /// What the agent does on the disk.
    Do(Box<dyn FnOnce() + Send>),
    /// Nothing more, until the turn is interrupted.
    Wait,
    /// Nothing more, until this is true.
    Until(Box<dyn Fn() -> bool + Send>),
}

pub fn say(text: &str) -> Step { Step::Event(DriverEvent::Message(text.into())) }

pub fn done(text: &str) -> Step { ends(text, false) }

/// A turn that an interrupt or an error ended.
pub fn cut(text: &str) -> Step { ends(text, true) }

fn ends(text: &str, cut: bool) -> Step { Step::Event(DriverEvent::TurnDone { text: text.into(), refused: false, cut }) }

pub fn command(line: &str) -> OwnedKind { OwnedKind::Command(line.into()) }

pub fn ended(line: &str, exit: i32, tail: &str) -> Step {
    Step::Event(DriverEvent::CommandEnd { line: line.into(), exit, tail: tail.into() })
}

/// How the process of a role was started.
#[derive(Clone, Debug)]
pub struct Started {
    pub role: String,
    pub def: RoleDef,
    pub mode: Mode,
    pub resume: Option<String>,
    pub prompt: String,
}

#[derive(Default)]
pub struct World {
    turns: BTreeMap<String, VecDeque<Vec<Step>>>,
    pub started: Vec<Started>,
    pub sent: Vec<(String, TurnInput)>,
    pub decisions: Vec<Decision>,
    /// Nothing of the agent's own stands behind its requests, so it asks the user.
    pub agent_card: bool,
    /// The agent has no way to take a yes.
    pub no_yes: bool,
    /// A yes waits for a request that follows. Then the agent has it (true), or the call was changed and it never gets it.
    pub later: Option<bool>,
    /// The request that follows never comes, so such a yes stays on its way. A no takes it back.
    pub untaken: bool,
    /// Antigravity does not take a new mode in the middle of a turn.
    pub keeps_mode: bool,
    /// Whether an agent takes more in the middle of a turn. None: it says at once that it does not.
    pub adds: Option<bool>,
    /// The agent takes it and never says so.
    pub adds_silently: bool,
    /// What roles were given so.
    pub added: Vec<(String, TurnInput)>,
    /// How many decisions each running role had got when it was told a new mode.
    pub modes: Vec<(String, usize)>,
    /// What the tools of the crew answered.
    pub replies: Vec<Result<String, String>>,
    /// The roles whose process runs.
    pub alive: Vec<String>,
    /// Native sessions that cannot be resumed.
    pub gone: BTreeSet<String>,
    /// The roles whose agent has to sign in first, so it opens no session.
    pub signed_out: BTreeSet<String>,
    pub tasks: BTreeMap<String, Vec<BackgroundTask>>,
    /// The tasks an agent was told to stop, and those that go on all the same.
    pub stopped: Vec<(String, Duration)>,
    pub stuck: BTreeSet<String>,
    /// The slash commands of every agent. Without one it takes any.
    pub commands: Vec<String>,
    sessions: usize,
}

#[derive(Clone)]
pub struct Agents {
    world: Arc<Mutex<World>>,
    db: PathBuf,
}

impl Agents {
    pub fn new(db: &Path) -> Self { Self { world: Arc::default(), db: db.to_owned() } }

    pub fn world(&self) -> MutexGuard<'_, World> { self.world.lock().unwrap() }

    /// What a role does in its next turn that has no script yet.
    pub fn turn(&self, role: &str, steps: impl IntoIterator<Item = Step>) {
        self.world().turns.entry(role.into()).or_default().push_back(steps.into_iter().collect());
    }

    /// The texts of a role's turns.
    pub fn sent(&self, role: &str) -> Vec<String> {
        self.world().sent.iter().filter(|(name, _)| name == role).map(|(_, turn)| turn.text.clone()).collect()
    }

    pub fn start(&self, role: RoleStart<'_>) -> Result<Box<dyn Driver>> {
        let mut world = self.world();
        world.started.push(Started { role: role.role.into(), def: role.def.clone(), mode: role.mode,
            resume: role.resume.map(str::to_owned), prompt: role.prompt.into() });
        ensure!(!world.signed_out.contains(role.role), "session/new rejected: \"Authentication required\"");
        ensure!(!role.resume.is_some_and(|id| world.gone.contains(id)), "no such session");
        world.alive.push(role.role.into());
        world.sessions += 1;
        let native_id = role.resume.map_or_else(|| format!("mock-{}-{}", role.role, world.sessions), str::to_owned);
        let caller = Caller { solo: role.solo, session: role.session.into(), role: role.role.into(), driver: role.driver_id.into() };
        Ok(Box::new(MockDriver { agents: self.clone(), agent: role.def.agent, caller, cwd: role.cwd.to_owned(),
            steps: [Step::Event(DriverEvent::Ready { native_id: native_id.clone() })].into(), native_id, active: false,
            pending: None, yes: None, asked: 0, installs: false }))
    }
}

struct MockDriver {
    agents: Agents,
    agent: AgentKind,
    caller: Caller,
    cwd: PathBuf,
    native_id: String,
    steps: VecDeque<Step>,
    active: bool,
    pending: Option<(RequestId, Vec<Step>)>,
    /// The request whose yes is on its way.
    yes: Option<RequestId>,
    asked: usize,
    /// It asked to install something, which Claude's own check leaves to the user.
    installs: bool,
}

impl MockDriver {
    fn begin(&mut self, turn: TurnInput) -> Result<()> {
        ensure!(!self.active, "mock turn is still active");
        let mut world = self.agents.world();
        let steps = world.turns.get_mut(&self.caller.role).and_then(VecDeque::pop_front)
            .with_context(|| format!("no script for this turn of {}: {}", self.caller.role, turn.text))?;
        world.sent.push((self.caller.role.clone(), turn));
        self.active = true;
        self.steps.push_back(Step::Event(DriverEvent::TurnStarted));
        self.steps.extend(steps);
        Ok(())
    }

    fn ask(&mut self, kind: OwnedKind, then: Vec<Step>, escalated: bool) -> DriverEvent {
        self.asked += 1;
        let id = format!("request {}", self.asked);
        self.installs = matches!(&kind, OwnedKind::Command(line) if line.starts_with("cargo install"));
        self.pending = Some((id.clone(), then));
        DriverEvent::Request { id, request: OwnedRequest { kind, cwd: self.cwd.clone(), agent_note: None }, escalated }
    }

    fn event(&mut self, event: DriverEvent) -> DriverEvent {
        if matches!(event, DriverEvent::TurnStarted) { self.active = true; }
        if matches!(event, DriverEvent::TurnDone { .. } | DriverEvent::Exited { .. }) { self.active = false; }
        event
    }
}

impl Driver for MockDriver {
    fn send(&mut self, turn: TurnInput) -> Result<()> { self.begin(turn) }

    fn add(&mut self, more: &TurnInput) -> Result<bool> {
        let mut world = self.agents.world();
        let Some(takes) = world.adds.filter(|_| self.active) else { return Ok(false) };
        world.added.push((self.caller.role.clone(), more.clone()));
        if !world.adds_silently { self.steps.push_front(Step::Event(DriverEvent::Added(takes))); }
        Ok(true)
    }

    fn interrupt(&mut self) -> Result<()> {
        if !self.active { return Ok(()); }
        self.steps.clear();
        if let Some((id, _)) = self.pending.take() { self.steps.push_back(Step::Event(DriverEvent::PermissionCancelled { id })); }
        self.steps.push_back(cut(""));
        Ok(())
    }

    fn decide(&mut self, id: &RequestId, decision: Decision) -> Result<Decided> {
        if let Decision::Deny { reason } = &decision && self.yes.take_if(|yes| yes == id).is_some() {
            self.steps.push_front(Step::Event(DriverEvent::Refused { what: id.clone(), reason: reason.clone() }));
            self.agents.world().decisions.push(decision);
            return Ok(Decided::Answered);
        }
        ensure!(self.pending.as_ref().is_some_and(|(pending, _)| pending == id), "no open request {id}");
        let (agent_card, no_yes, later, untaken) = {
            let mut world = self.agents.world();
            world.decisions.push(decision.clone());
            (world.agent_card, world.no_yes, world.later, world.untaken)
        };
        if decision == Decision::Ask || decision == Decision::Agent && (agent_card || self.installs) { return Ok(Decided::Card); }
        let (_, then) = self.pending.take().context("mock request disappeared")?;
        if decision == Decision::Allow && no_yes { return Ok(Decided::Refused); }
        if let Decision::Deny { reason } = decision {
            // A refusal ends the turn of Antigravity and Copilot.
            if matches!(self.agent, AgentKind::Agy | AgentKind::Copilot) {
                self.steps = [Step::Event(DriverEvent::TurnDone { text: String::new(), refused: true, cut: false })].into();
            }
            self.steps.push_front(Step::Event(DriverEvent::Refused { what: id.clone(), reason }));
        } else {
            for step in then.into_iter().rev() { self.steps.push_front(step); }
            if later.is_some() && untaken {
                self.yes = Some(id.clone());
                return Ok(Decided::Later);
            }
            if let Some(gets) = later {
                self.steps.push_front(Step::Event(if gets { DriverEvent::Answered { id: id.clone() } } else { DriverEvent::PermissionCancelled { id: id.clone() } }));
                return Ok(Decided::Later);
            }
        }
        Ok(Decided::Answered)
    }

    fn set_mode(&mut self, _: Mode) -> Result<Applied> {
        {
            let mut world = self.agents.world();
            let decided = world.decisions.len();
            world.modes.push((self.caller.role.clone(), decided));
        }
        if self.agent == AgentKind::Agy && self.active && self.agents.world().keeps_mode { return Ok(Applied::Cut); }
        Ok(match self.agent { AgentKind::Claude => Applied::Now, AgentKind::Codex | AgentKind::Copilot => Applied::NextTurn, AgentKind::Agy => Applied::Restart })
    }

    fn background(&mut self) -> Result<Vec<BackgroundTask>> {
        Ok(self.agents.world().tasks.get(&self.caller.role).cloned().unwrap_or_default())
    }

    fn stop_background(&mut self, id: &str, limit: Duration) -> Result<()> {
        let mut world = self.agents.world();
        world.stopped.push((id.into(), limit));
        ensure!(!world.stuck.contains(id), "it does not stop");
        let task = world.tasks.get_mut(&self.caller.role).and_then(|tasks| tasks.iter_mut().find(|task| task.id == id));
        task.context("unknown mock task")?.running = false;
        self.steps.push_back(Step::Event(DriverEvent::BackgroundChanged));
        Ok(())
    }

    fn commands(&mut self) -> Result<Vec<AgentCommand>> {
        Ok(self.agents.world().commands.iter().map(|name| AgentCommand { name: name.clone(), ..AgentCommand::default() }).collect())
    }

    fn check_command(&mut self, name: &str) -> Result<()> {
        let world = self.agents.world();
        ensure!(world.commands.is_empty() || world.commands.iter().any(|known| known == name), "unknown mock command");
        Ok(())
    }

    fn run_command(&mut self, name: &str, args: &str) -> Result<()> {
        self.check_command(name)?;
        self.begin(format!("/{name} {args}").into())
    }

    fn make_room(&mut self) -> Result<()> {
        self.begin("(make room)".into())
    }

    fn native_id(&self) -> Option<&str> { Some(&self.native_id) }

    fn poll(&mut self) -> Result<Option<DriverEvent>> {
        while self.pending.is_none() {
            match self.steps.pop_front() {
                Some(Step::Event(event)) => return Ok(Some(self.event(event))),
                Some(Step::Ask(kind, then)) => return Ok(Some(self.ask(kind, then, false))),
                Some(Step::Escalate(kind, then)) => return Ok(Some(self.ask(kind, then, true))),
                Some(Step::Call(name, args)) => {
                    let reply = calls::call(&Store::open(&self.agents.db)?, &self.caller, name, &args, None);
                    self.agents.world().replies.push(reply.map_err(|error| format!("{error:#}")));
                }
                Some(Step::Do(act)) => act(),
                Some(Step::Wait) => {
                    self.steps.push_front(Step::Wait);
                    return Ok(None);
                }
                Some(Step::Until(ready)) => if !ready() {
                    self.steps.push_front(Step::Until(ready));
                    return Ok(None);
                },
                None if self.active => return Ok(Some(self.event(DriverEvent::TurnDone { text: String::new(), refused: false, cut: false }))),
                None => return Ok(None),
            }
        }
        Ok(None)
    }

    fn shutdown(self: Box<Self>) -> Result<()> { Ok(()) }
}

impl Drop for MockDriver {
    fn drop(&mut self) {
        // A test that fails while it holds the world must not fail twice.
        let Ok(mut world) = self.agents.world.lock() else { return };
        if let Some(at) = world.alive.iter().position(|role| *role == self.caller.role) { world.alive.remove(at); }
    }
}
