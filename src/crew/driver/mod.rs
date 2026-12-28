//! Headless role processes. The runner owns permission decisions.

mod acp;
mod agy;
mod claude;
mod codex;
mod copilot;
mod limits;
#[cfg(test)]
pub mod mock;
mod process;

#[cfg(test)]
mod tests;

use super::{Tokens, images, def::{Mode, RoleDef}, policy::{OwnedKind, OwnedRequest, Verdict}};
use crate::config::{Config, Paths};
use crate::model::AgentKind;
use anyhow::{Context, Result, ensure};
use process::{Item, JsonChild};
pub(crate) use process::{FrameTooLarge, MAX_SENT, wait_for_groups};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub type RequestId = String;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny { reason: String },
    /// Only the user can answer. The request stays open.
    Ask,
    /// Claude's own check decides. Where nothing stands behind a request the user has to answer.
    Agent,
}

impl From<Verdict> for Decision {
    fn from(verdict: Verdict) -> Self {
        match verdict {
            Verdict::Allow => Self::Allow,
            Verdict::Refuse(reason) => Self::Deny { reason: reason.into() },
            Verdict::Card => Self::Ask,
            Verdict::Agent => Self::Agent,
        }
    }
}

/// What a decision did with its request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decided {
    Answered,
    /// A yes that waits until the agent asks for it. `Answered` says that the agent has it; `PermissionCancelled` that it never gets it.
    Later,
    /// The agent's own check decides now. `Runs` says that the call runs; `PermissionCancelled`, or a request of
    /// its own for the same call, that it does not.
    Left,
    /// It waits for the user; the next decision answers it.
    Card,
    /// The agent has no way to take a yes to this request, so it got a no.
    Refused,
}

pub struct RoleStart<'a> {
    pub role: &'a str,
    pub def: &'a RoleDef,
    pub mode: Mode,
    pub cwd: &'a Path,
    pub resume: Option<&'a str>,
    pub prompt: &'a str,
    pub driver_id: &'a str,
    pub session: &'a str,
    /// It works in Solo.
    pub solo: bool,
}

impl RoleStart<'_> {
    /// Only a runner can give a role a driver id for the crew server.
    pub(crate) fn in_crew(&self) -> bool { !self.driver_id.is_empty() }

    pub(crate) fn environment(&self) -> impl Iterator<Item = (&'static str, &str)> {
        [
            ("FRAG_CREW", self.session), ("FRAG_CREW_DRIVER", self.driver_id), ("FRAG_ROLE", self.role),
            ("FRAG_SESSION_ID", self.session), ("FRAG_CWD", self.cwd.to_str().unwrap_or_default()),
            ("FRAG_AGENT", self.def.agent.as_str()), ("FRAG_SOLO", if self.solo { "1" } else { "" }),
        ].into_iter().filter(|(name, _)| self.in_crew() && (*name != "FRAG_SOLO" || self.solo))
    }

    /// The server with frag's tools for this session.
    pub(crate) fn server(&self) -> &'static str { crate::crew::calls::server(self.solo) }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackgroundTask {
    pub id: String,
    pub title: String,
    pub running: bool,
    pub ok: Option<bool>,
}

/// What the user can call in an agent by its name.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCommand {
    pub name: String,
    pub about: String,
    /// A skill of a folder or a plugin, named with `@`. All others are commands of the agent, behind `/`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skill: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnInput {
    pub text: String,
    /// Copies made by `images::keep`.
    pub images: Vec<PathBuf>,
    /// Folders outside the project where the sandbox of Codex lets it write.
    pub writable: Vec<PathBuf>,
}

impl<T: Into<String>> From<T> for TurnInput {
    fn from(text: T) -> Self { Self { text: text.into(), images: Vec::new(), writable: Vec::new() } }
}

/// A turn's text behind what frag adds to it, marked so that the history shows only the text.
fn prefaced(notes: [&str; 2], text: &str) -> String {
    let mut notes = notes.into_iter().filter(|note| !note.trim().is_empty()).collect::<Vec<_>>().join("\n\n");
    // The agents take a text that begins so for one of their commands; those go through `run_command`.
    if notes.is_empty() && text.trim_start().starts_with('/') { notes = "The user's message begins with a slash. It is a text, no command.".into(); }
    if notes.is_empty() { text.into() } else { format!("{}\n\n{text}", crate::noise::crew_note(&notes)) }
}

/// When a new mode is in force. frag's own policy uses it from the next request in any case.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Applied {
    Now,
    /// The running turn keeps the old limits.
    NextTurn,
    /// The process lacks tools the mode needs, or cannot give up what it has. Start the role again with
    /// `resume` for its next turn.
    Restart,
    /// The running turn does by itself more than the mode allows, and the agent does not give that up. It has to end now.
    Cut,
}

pub trait Driver: Send {
    fn send(&mut self, turn: TurnInput) -> Result<()>;
    /// Gives the running turn more to read. `Added` tells later what came of it. False: it takes nothing now.
    fn add(&mut self, _more: &TurnInput) -> Result<bool> { Ok(false) }
    fn interrupt(&mut self) -> Result<()>;
    fn decide(&mut self, request: &RequestId, decision: Decision) -> Result<Decided>;
    fn set_mode(&mut self, mode: Mode) -> Result<Applied>;
    fn background(&mut self) -> Result<Vec<BackgroundTask>>;
    /// Stops a task within this time. One that has ended already is stopped.
    fn stop_background(&mut self, id: &str, limit: Duration) -> Result<()>;
    /// The skills the agent knows, and those of its commands that work in a crew.
    fn commands(&mut self) -> Result<Vec<AgentCommand>>;
    /// Whether the agent takes this slash command. Nothing is sent as a turn.
    fn check_command(&mut self, name: &str) -> Result<()> { super::commands::check(name, &self.commands()?) }
    fn run_command(&mut self, name: &str, args: &str) -> Result<()>;
    /// Lets the agent sum up its session, which frees its context, as a turn of its own.
    fn make_room(&mut self) -> Result<()>;
    fn native_id(&self) -> Option<&str>;
    /// Has to be called often: Claude refuses a tool when its hook gets no answer for four seconds.
    fn poll(&mut self) -> Result<Option<DriverEvent>>;
    fn shutdown(self: Box<Self>) -> Result<()>;
}

/// A step of the plan an agent makes for its own work.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep { pub text: String, pub state: StepState }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepState { Todo, Doing, Done }

impl StepState {
    /// Claude and ACP write `in_progress`, Codex `inProgress`.
    fn read(word: &Value) -> Self {
        match word.as_str() { Some("completed") => Self::Done, Some("in_progress" | "inProgress") => Self::Doing, _ => Self::Todo }
    }
}

/// The plan in a list whose rows have their text under `name`.
fn plan(steps: &Value, name: &str) -> DriverEvent {
    DriverEvent::Plan(rows(steps).take(MAX_PENDING).map(|step| PlanStep { text: strings(&step[name]).into(), state: StepState::read(&step["status"]) })
        .filter(|step| !step.text.trim().is_empty()).collect())
}

/// What the agent said last of the context of the role's own session.
#[derive(Default)]
struct Room {
    now: Option<(u64, Option<u64>)>,
    /// When it began to make room.
    before: Option<u64>,
}

impl Room {
    /// None when it says nothing new. An empty context is that of a session it has not looked at yet.
    fn fills(&mut self, used: Option<u64>, size: Option<u64>) -> Option<DriverEvent> {
        let used = used.filter(|used| *used > 0)?;
        let now = (used, size.filter(|size| *size > 0));
        (self.now.replace(now) != Some(now)).then_some(DriverEvent::Context { used, size: now.1 })
    }

    fn begins(&mut self) { self.before = self.now.map(|(used, _)| used); }

    /// It has made room. The agent may have said already what is left.
    fn made(&mut self) -> DriverEvent {
        let now = self.now.map(|(used, _)| used);
        let before = self.before.take().or(now);
        let after = now.filter(|now| before.is_some_and(|before| *now < before));
        if after.is_none() { self.now = None; }
        DriverEvent::Compacted { before, after }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum DriverEvent {
    Ready { native_id: String },
    TurnStarted,
    TextDelta(String),
    Message(String),
    /// A part of what the agent thinks, as far as it tells.
    Thinking(String),
    /// `agent`: the native id of the subagent that calls it.
    ToolStart { id: String, name: String, summary: String, agent: Option<String> },
    ToolEnd { id: String, ok: bool, summary: String },
    /// An edit tool wrote this file.
    FileChange { path: String },
    SubagentStarted { native_id: String, name: String },
    /// It is done with what it was started for, but can be told to go on. `ok`, `tokens`: if the agent says so.
    SubagentEnded { native_id: String, ok: Option<bool>, tokens: Option<Tokens> },
    /// `escalated`: it would run outside the sandbox of its agent, whatever it is.
    Request { id: RequestId, request: OwnedRequest, escalated: bool },
    /// Nobody waits for an answer, or the yes the request got let nothing run.
    PermissionCancelled { id: RequestId },
    /// The running turn has got what `Driver::add` gave it, or never will.
    Added(bool),
    /// The agent has now got the yes that had to wait for it (`Decided::Later`).
    Answered { id: RequestId },
    /// The agent's own check let the call run that was left to it.
    Runs { id: RequestId },
    Refused { what: String, reason: String },
    CommandEnd { line: String, exit: i32, tail: String },
    BackgroundChanged,
    TaskOutput { id: String, delta: String },
    /// The agent says that a task has ended. It names its exact command even when two tasks have the same command line.
    /// One that is only gone from the agent's list has no such event.
    TaskFinished { id: String, line: String, ok: Option<bool>, exit: Option<i32>, tail: String },
    /// The turn that ends now began with the news of a task, not with a text of frag.
    WokenByTask,
    /// Such a turn is over, and the one for frag's text comes now. All that was said so far belongs to the first.
    TaskTurnOver,
    /// What the agent runs in this folder without a request, by the settings of the user or the project.
    Unasked(Vec<String>),
    /// The turn ended because the quota is used up, until then (seconds since 1970) if the agent says so.
    RateLimited { resets_at: Option<i64> },
    Usage { new: u64, cached: u64, out: u64 },
    /// The steps of the agent's own plan, all of them each time it says something about it.
    Plan(Vec<PlanStep>),
    /// What fills the context of the role's own session, and all that fits, if the agent says so.
    Context { used: u64, size: Option<u64> },
    /// The agent has summed up its own session: what filled its context before and after that.
    Compacted { before: Option<u64>, after: Option<u64> },
    /// Separate counters from a native child, which may arrive after its parent turn.
    SubagentUsage { native_id: String, tokens: Tokens },
    /// `cut`: the turn did not end by itself but by an interrupt or an error.
    TurnDone { text: String, refused: bool, cut: bool },
    Exited { code: Option<i32>, error: Option<String> },
    ProtocolError(String),
    /// News for the user that is no failure of the turn.
    Notice(String),
}

impl From<Tokens> for DriverEvent {
    fn from(tokens: Tokens) -> Self {
        Self::Usage { new: tokens.new, cached: tokens.cached, out: tokens.out }
    }
}

const START_TIMEOUT: Duration = Duration::from_secs(30);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PENDING: usize = 128;
/// Other frames kept while a call waits for its reply.
const MAX_BACKLOG: usize = 8 << 20;
const MAX_TAIL: usize = 4096;
const SUBAGENT_CREW_TOOL: &str = "a subagent may not call this tool, only the agent that started it";

fn is_crew_tool(kind: &OwnedKind) -> bool {
    matches!(kind, OwnedKind::Tool { server, .. } if crate::crew::calls::is_server(server))
}

pub fn start(role: RoleStart<'_>) -> Result<Box<dyn Driver>> {
    let paths = Paths::from_env()?;
    let cfg = Config::load(&paths)?;
    let binary = &cfg.agent(role.def.agent).binary;
    ensure!(cfg.is_installed(&paths, role.def.agent), "{} is not installed on this computer: no program `{binary}`", role.def.agent.name());
    let (mut command, servers) = crate::adapters::role_command(binary, &role)?;
    process::supervise(&mut command, &paths, role.session)?;
    match role.def.agent {
        AgentKind::Claude => Ok(Box::new(claude::ClaudeDriver::launch(command, &role, servers, &paths)?)),
        AgentKind::Codex => Ok(Box::new(codex::CodexDriver::launch(command, &role, servers, paths.agent_root(AgentKind::Codex))?)),
        AgentKind::Agy => Ok(Box::new(agy::AgyDriver::launch(command, &role, servers, &paths)?)),
        AgentKind::Copilot => Ok(Box::new(copilot::CopilotDriver::launch(command, &role, servers, &paths)?)),
    }
}

#[cfg(test)]
pub(crate) fn start_with(mut command: std::process::Command, role: &RoleStart<'_>, paths: &Paths) -> Result<Box<dyn Driver>> {
    process::supervise(&mut command, paths, role.session)?;
    let servers = RoleServers { program: "/stub/frag".into() };
    match role.def.agent {
        AgentKind::Claude => Ok(Box::new(claude::ClaudeDriver::launch(command, role, servers, paths)?)),
        AgentKind::Codex => Ok(Box::new(codex::CodexDriver::launch(command, role, servers, paths.agent_root(AgentKind::Codex))?)),
        AgentKind::Agy => Ok(Box::new(agy::AgyDriver::launch(command, role, servers, paths)?)),
        AgentKind::Copilot => Ok(Box::new(copilot::CopilotDriver::launch(command, role, servers, paths)?)),
    }
}

/// Models are discovered by the existing live catalog, independently of any role turn.
pub fn models(agent: AgentKind) -> Result<Vec<crate::live::ModelInfo>> {
    let paths = Paths::from_env()?;
    crate::catalog::fetch(&paths, &Config::load(&paths)?, agent)
}

#[derive(Clone, Debug)]
pub(crate) struct RoleServers { pub program: PathBuf }

impl RoleServers {
    pub(crate) fn stdio(&self, role: &RoleStart<'_>) -> Value {
        // Codex starts its servers with few variables: without these frag would open another database than the crew's.
        let places: Vec<_> = ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR", "CLAUDE_CONFIG_DIR", "CODEX_HOME", "COPILOT_HOME"].into_iter()
            .filter_map(|name| Some((name, std::env::var(name).ok().filter(|value| !value.is_empty())?))).collect();
        let env: std::collections::BTreeMap<_, _> = places.iter().map(|(name, value)| (*name, value.as_str())).chain(role.environment()).collect();
        let mut servers = json!({
            "frag": {"command": self.program, "args": ["mcp"], "env": env},
        });
        if role.in_crew() { servers[role.server()] = json!({"command": self.program, "args": ["mcp", "--crew"], "env": env}); }
        servers
    }
}

fn strings(value: &Value) -> &str { value.as_str().unwrap_or_default() }

fn rows(value: &Value) -> impl Iterator<Item = &Value> { value.as_array().into_iter().flatten() }

/// The name of an MCP tool, as Claude writes it.
fn mcp_tool(server: &str, tool: &str) -> String { format!("mcp__{server}__{tool}") }

/// Whether the runner has still to hear of the end of this task. Until then it counts as running.
fn ending(events: &VecDeque<DriverEvent>, task: &str) -> bool {
    events.iter().any(|event| matches!(event, DriverEvent::TaskFinished { id, .. } if id == task))
}

fn clipped_tail(text: &str) -> &str {
    let mut start = text.len().saturating_sub(MAX_TAIL);
    while !text.is_char_boundary(start) { start += 1; }
    &text[start..]
}

fn request(kind: OwnedKind, cwd: &Path, note: Option<&str>, subagent: Option<&str>) -> OwnedRequest {
    let agent_note = match (subagent, note) {
        (Some(child), Some(note)) => Some(format!("Subagent {child}: {note}")),
        (Some(child), None) => Some(format!("Subagent {child}")),
        (None, note) => note.map(str::to_owned),
    };
    OwnedRequest { kind, cwd: cwd.to_owned(), agent_note }
}

/// Why a call can get no reply any more.
fn broken(item: &Item) -> &str {
    match item {
        Item::Fault(error) | Item::Exited { error: Some(error), .. } => error,
        _ => "the process of the agent ended",
    }
}

fn child_event(item: Item) -> Option<DriverEvent> {
    match item {
        Item::Json(_) => None,
        Item::Fault(error) => Some(DriverEvent::ProtocolError(error)),
        Item::Exited { code, error } => Some(DriverEvent::Exited { code, error }),
    }
}

/// Shared transport for Codex app-server and the ACP of Agy and Copilot. Calls keep the frames that arrive before their
/// reply. A call without a reply fails; the role goes on.
struct Rpc {
    child: JsonChild,
    next_id: u64,
    jsonrpc: bool,
    backlog: VecDeque<(Item, usize)>,
    backlog_bytes: usize,
    /// Calls that were given up. Their replies mean nothing any more.
    unanswered: BTreeSet<u64>,
}

impl Rpc {
    fn spawn(command: &mut std::process::Command, jsonrpc: bool) -> Result<Self> {
        Ok(Self { child: JsonChild::spawn(command)?, next_id: 0, jsonrpc, backlog: VecDeque::new(), backlog_bytes: 0,
            unanswered: BTreeSet::new() })
    }

    fn send(&mut self, mut value: Value) -> Result<()> {
        if self.jsonrpc { value["jsonrpc"] = json!("2.0"); }
        self.child.send(&value)
    }

    fn request(&mut self, method: &str, params: Value) -> Result<u64> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({"id":id,"method":method,"params":params}))?;
        Ok(id)
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        let message = if params.is_null() { json!({"method":method}) } else { json!({"method":method,"params":params}) };
        self.send(message)
    }

    fn reply(&mut self, id: &Value, result: Value) -> Result<()> {
        self.send(json!({"id":id,"result":result}))
    }

    fn reject(&mut self, id: &Value, code: i32, message: &str) -> Result<()> {
        self.send(json!({"id":id,"error":{"code":code,"message":message}}))
    }

    fn call(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        self.call_filter(method, params, timeout, |_| true)
    }

    fn call_filter(&mut self, method: &str, params: Value, timeout: Duration, keep: impl Fn(&Value) -> bool) -> Result<Value> {
        let id = self.request(method, params)?;
        let deadline = Instant::now() + timeout;
        while self.backlog_bytes < MAX_BACKLOG && let Some(item) = self.child.read_until(deadline) {
            let bytes = match &item {
                Item::Json(frame) if frame["id"] == id && frame.get("method").is_none() => {
                    ensure!(frame["error"].is_null(), "{method} rejected: {}", frame["error"]["message"]);
                    return frame.get("result").cloned().with_context(|| format!("{method} returned no result"));
                }
                Item::Json(frame) if frame.get("id").is_none() && !keep(frame) => continue,
                Item::Json(frame) => frame.to_string().len(),
                Item::Fault(_) | Item::Exited { .. } => {
                    let error = format!("{method}: {}", broken(&item));
                    self.backlog.push_back((item, 0));
                    anyhow::bail!("{error}");
                }
            };
            self.backlog_bytes += bytes;
            self.backlog.push_back((item, bytes));
        }
        self.unanswered.insert(id);
        anyhow::bail!("{method} got no reply in time")
    }

    fn poll(&mut self) -> Option<Item> { self.next(JsonChild::poll) }

    fn read_until(&mut self, end: Instant) -> Option<Item> { self.next(|child| child.read_until(end)) }

    fn next(&mut self, read: impl Fn(&mut JsonChild) -> Option<Item>) -> Option<Item> {
        loop {
            let item = match self.backlog.pop_front() {
                Some((item, bytes)) => {
                    self.backlog_bytes -= bytes;
                    item
                }
                None => read(&mut self.child)?,
            };
            match &item {
                Item::Json(frame) if frame.get("method").is_none()
                    && frame["id"].as_u64().is_some_and(|id| self.unanswered.remove(&id)) => {}
                _ => return Some(item),
            }
        }
    }
}
