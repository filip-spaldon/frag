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
    /// What the judge of `auto` answers next, and what it was asked. Without an answer its check fails.
    pub rulings: VecDeque<String>,
    pub judged: Vec<String>,
}

#[derive(Clone)]
pub struct Agents {
    world: Arc<Mutex<World>>,
    db: PathBuf,
}

impl Agents {
    pub fn new(db: &Path) -> Self { Self { world: Arc::default(), db: db.to_owned() } }

    pub fn world(&self) -> MutexGuard<'_, World> { self.world.lock().unwrap() }

    pub fn judge(&self, prompt: &str) -> Result<String> {
        let mut world = self.world();
        world.judged.push(prompt.into());
        world.rulings.pop_front().context("no judge")
    }

    /// The next answers of the judge: a yes with the words of the user, or a no with its reason.
    pub fn rules(&self, yes: bool, words: &str) {
        let ruling = if yes { json!({"decision":"allow","why":"asked","quote":words}) } else { json!({"decision":"deny","why":words}) };
        self.world().rulings.push_back(ruling.to_string());
    }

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
        let caller = Caller { session: role.session.into(), role: role.role.into(), driver: role.driver_id.into() };
        Ok(Box::new(MockDriver { agents: self.clone(), agent: role.def.agent, caller, cwd: role.cwd.to_owned(),
            steps: [Step::Event(DriverEvent::Ready { native_id: native_id.clone() })].into(), native_id, active: false,
            pending: None, asked: 0 }))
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
    asked: usize,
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

    fn interrupt(&mut self) -> Result<()> {
        if !self.active { return Ok(()); }
        self.steps.clear();
        if let Some((id, _)) = self.pending.take() { self.steps.push_back(Step::Event(DriverEvent::PermissionCancelled { id })); }
        self.steps.push_back(cut(""));
        Ok(())
    }

    fn decide(&mut self, id: &RequestId, decision: Decision) -> Result<Decided> {
        ensure!(self.pending.as_ref().is_some_and(|(pending, _)| pending == id), "no open request {id}");
        let (agent_card, no_yes, later) = {
            let mut world = self.agents.world();
            world.decisions.push(decision.clone());
            (world.agent_card, world.no_yes, world.later)
        };
        if decision == Decision::Ask || decision == Decision::Agent && (self.agent == AgentKind::Agy || agent_card) { return Ok(Decided::Card); }
        let (_, then) = self.pending.take().context("mock request disappeared")?;
        if decision == Decision::Allow && no_yes { return Ok(Decided::Refused); }
        if let Decision::Deny { reason } = decision {
            // A refusal ends Antigravity's turn.
            if self.agent == AgentKind::Agy {
                self.steps = [Step::Event(DriverEvent::TurnDone { text: String::new(), refused: true, cut: false })].into();
            }
            self.steps.push_front(Step::Event(DriverEvent::Refused { what: id.clone(), reason }));
        } else {
            for step in then.into_iter().rev() { self.steps.push_front(step); }
            if let Some(gets) = later {
                self.steps.push_front(Step::Event(if gets { DriverEvent::Answered { id: id.clone() } } else { DriverEvent::PermissionCancelled { id: id.clone() } }));
                return Ok(Decided::Later);
            }
        }
        Ok(Decided::Answered)
    }

    fn set_mode(&mut self, _: Mode) -> Result<Applied> {
        Ok(match self.agent { AgentKind::Claude => Applied::Now, AgentKind::Codex => Applied::NextTurn, AgentKind::Agy => Applied::Restart })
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
                    let reply = calls::call(&Store::open(&self.agents.db)?, &self.caller, name, &args);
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
        let mut world = self.agents.world();
        if let Some(at) = world.alive.iter().position(|role| *role == self.caller.role) { world.alive.remove(at); }
    }
}
