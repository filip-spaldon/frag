use super::changes::{self, DiffStat, EndAction, Tracker};
use super::config::{CrewConfig, Memory, RoleConfig, Roles};
use crate::model::AgentKind;
use super::db::{self, EventInput};
use super::driver::{BuildContext, Answer, Driver, DriverEvent, DriverSource, PatchKind, PermissionKind, TurnInput, mock::MockDriver};
use super::model::{Access, Approvals, Changes, Check, ContextUsage, InboxItem, Level, Questions, Role, Routing, Status, Task, TaskId, TaskInput, TaskStatus};
use super::{images::{self, Image}, prompts, tools, transcript};
use crate::config::Paths;
use crate::model::now_ms;
use crate::store::{Store, new_session_id};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

type RoutedSpec = (RoleConfig, Option<(String, String)>);

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Assignment {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
    role: Role,
    task: Option<TaskId>,
    text: String,
    followup: bool,
    // The Coordinator turn that carries a review report: only its crew_set_tasks batches become proposed.
    #[serde(default)]
    propose: bool,
    /// Simple work: runs on the Coordinator's agent and model at its lowest effort.
    #[serde(default)]
    light: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    step_up_effort: bool,
    #[serde(default)]
    expand_plan: bool,
    #[serde(default)]
    level: Option<Level>,
    /// The `user` event whose words are the text.
    #[serde(default)]
    message: Option<i64>,
    /// What to send instead of the text to a session that already has it.
    #[serde(default)]
    again: Option<String>,
}

impl Assignment {
    fn new(reason: &str, role: Role, task: Option<TaskId>, text: impl Into<String>) -> Self {
        Self { reason: Some(reason.into()), role, task, text: text.into(), followup: false, propose: false, light: false, step_up_effort: false, expand_plan: false, level: None, message: None, again: None }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub(crate) struct TurnUsage {
    pub input: Option<u64>,
    pub cache_read: Option<u64>,
    pub output: Option<u64>,
}

impl TurnUsage {
    pub fn merge(&mut self, other: Self) {
        fn add(total: &mut Option<u64>, delta: Option<u64>) {
            if let Some(n) = delta { *total = Some(total.unwrap_or(0).saturating_add(n)); }
        }
        add(&mut self.input, other.input);
        add(&mut self.cache_read, other.cache_read);
        add(&mut self.output, other.output);
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Turn {
    #[serde(default)]
    usage: TurnUsage,
    key: String,
    #[serde(flatten)]
    assignment: Assignment,
    event_id: i64,
    consumed: usize,
    approvals: Option<Approvals>,
    tools: BTreeMap<String, i64>,
    granted_path: Option<PathBuf>,
    #[serde(default)]
    driver_id: Option<String>,
    #[serde(default)]
    memory_pass: bool,
    /// What an automatically routed turn runs on instead of the role's own config.
    #[serde(default)]
    spec: Option<RoleConfig>,
}

/// What a role's native session already got.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Seen {
    /// The newest crew event when its last turn was sent.
    event: i64,
    tasks: BTreeSet<TaskId>,
    #[serde(default)]
    instruction: Option<(Option<TaskId>, String)>,
}

/// The agent's own session of a role, for its next process.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Native {
    id: String,
    agent: AgentKind,
    model: String,
    #[serde(default)]
    effort: Option<String>,
    /// Write roles only: another mode needs a new session.
    approvals: Option<Approvals>,
    prompt: String,
    #[serde(default)]
    access: Option<Access>,
    #[serde(default)]
    subagents: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    task: Option<TaskId>,
    /// Its last turn ended normally. A session cut short is never resumed.
    clean: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Question {
    id: i64,
    asking: Assignment,
    text: String,
    options: Vec<String>,
    sensitive: bool,
    at_limit: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
enum Waiting {
    Question(Question),
    User { id: i64, continuation: Assignment },
    Permission { id: i64, request: String, path: Option<PathBuf>,
        #[serde(default)] description: Option<String>,
        #[serde(default)] edit: Option<super::driver::PermissionEdit>,
        #[serde(default)] tracked: bool,
        #[serde(default)] remember_path: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")] remember_read_dir: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")] remember_commands: bool,
        #[serde(default)] scope_unknown: bool,
    },
    Retry { id: i64, task: TaskId },
}

#[derive(Deserialize, Serialize)]
struct GoalReview {
    tasks: Vec<TaskId>,
    fix_task: Option<TaskId>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct FailedCheck {
    role: Role,
    findings: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    since_ref: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Runtime {
    config: CrewConfig,
    goal: String,
    /// Background a continued crew needs again after any Coordinator restart (the goal card is short).
    #[serde(default)]
    context: String,
    status: Status,
    approvals: Approvals,
    queue: VecDeque<Assignment>,
    active: Option<Turn>,
    cursors: BTreeMap<Role, usize>,
    question_count: BTreeMap<TaskId, u32>,
    question: Option<Question>,
    waiting: Option<Waiting>,
    decisions: Vec<String>,
    tokens: u64,
    #[serde(default)]
    role_context: BTreeMap<Role, ContextUsage>,
    started_at: i64,
    /// Where the console clock starts: the last message or resume by the user, or the end of a wait
    /// (answer, rate limit), which is not work. It limits nothing.
    #[serde(default)]
    window_at: i64,
    // Some(hash) for a mock crew, None for real agents; rows from before the field are mock.
    #[serde(default)]
    fixture: Option<String>,
    pending_write: Option<PathBuf>,
    /// Roles whose agent hit a usage limit, with the reset time in ms when the agent said it.
    #[serde(default)]
    limits: BTreeMap<Role, Option<i64>>,
    /// The crew is paused by `limits` alone and resumes by itself after the last reset.
    #[serde(default)]
    limit_pause: bool,
    /// Consecutive rate-limit hits per role since its last finished turn (backoff, give-up).
    #[serde(default)]
    limit_hits: BTreeMap<Role, u32>,
    #[serde(default)]
    memory_accepted: Option<usize>,
    /// The crew paused because git HEAD moved outside frag: the console asks what to do.
    #[serde(default)]
    head_moved: bool,
    /// The moved HEAD no longer contains the crew's last commit: the console offers no adopt.
    #[serde(default)]
    head_rewritten: bool,
    /// The task of a `review-only` start while its Tester and Reviewer run.
    #[serde(default)]
    review: Option<TaskId>,
    /// The Coordinator turns review findings into tasks: `crew_set_tasks` adds them as proposed.
    #[serde(default)]
    propose: bool,
    #[serde(default)]
    routing: Routing,
    #[serde(default)]
    levels: BTreeMap<TaskId, Level>,
    #[serde(default)]
    task_routing: BTreeMap<TaskId, Routing>,
    #[serde(default)]
    requested_test: BTreeSet<TaskId>,
    #[serde(default)]
    requested_review: BTreeSet<TaskId>,
    #[serde(default)]
    goal_review_tasks: Vec<TaskId>,
    #[serde(default)]
    goal_review_needed: bool,
    #[serde(default)]
    goal_review: Option<GoalReview>,
    #[serde(default)]
    failed_check: BTreeMap<TaskId, FailedCheck>,
    #[serde(default)]
    failed_checks: BTreeMap<TaskId, u32>,
    /// The Planner submitted a plan for the current goal.
    #[serde(default)]
    planned: bool,
    /// New plans require a user reply before the Coordinator can dispatch the Executor.
    #[serde(default)]
    plan_pending_approval: bool,
    /// The `user` event that started the current goal (a message to an idle or finished crew).
    #[serde(default)]
    goal_event: i64,
    #[serde(default)]
    seen: BTreeMap<Role, Seen>,
    #[serde(default)]
    native: BTreeMap<Role, Native>,
}

impl Runtime {
    fn restart_clock(&mut self) { self.window_at = now_ms(); }

    fn clear_goal_review(&mut self) {
        self.goal_review_tasks.clear();
        self.goal_review_needed = false;
        self.goal_review = None;
    }

    fn is_goal_fix(&self, id: TaskId) -> bool {
        self.goal_review.as_ref().is_some_and(|review| review.fix_task == Some(id))
    }

    fn skip_task(&mut self, id: TaskId) {
        self.failed_check.remove(&id);
        self.failed_checks.remove(&id);
        if self.is_goal_fix(id) { self.clear_goal_review(); }
    }
}

pub struct NewCrew<'a> {
    pub title: &'a str,
    pub goal: &'a str,
    pub folder: &'a Path,
    pub preset: &'a str,
    pub extra: &'a [PathBuf],
    pub bypass_confirmation: Option<&'a str>,
}

pub struct Engine {
    store: Store,
    paths: Paths,
    sid: String,
    roles: Roles,
    tracker: Tracker,
    runtime: Runtime,
    owns_memory_pass: bool,
    memory_lease: Option<crate::launch::ActiveSessionLock>,
    source: DriverSource,
    drivers: BTreeMap<Role, Live>,
    allowed_paths: FileGrants,
    // Session-only read folder and command grants (memory only, never written to runtime_json).
    allowed_read_dirs: BTreeSet<PathBuf>,
    allowed_command_roles: BTreeSet<(Role, AgentKind)>,
    // Key of the turn already sent to its role's driver; a new key means send (and maybe spawn).
    sent: Option<String>,
    // Text deltas of the open turn, written to its transcript in one piece.
    deltas: transcript::Deltas,
    // Tests replace the clock; it only decides when a rate limit has ended.
    fixed_now: Option<i64>,
    released: bool,
    // When the active turn last showed life (sent or a driver event); stall detection counts from it.
    last_activity: Option<i64>,
    // Driver tool calls of the active turn started without a result yet (a long `cargo test` sends
    // no events while it runs); the turn never counts as stalled while one is open.
    open_tools: BTreeSet<String>,
    // Newest crew inbox row of the active turn seen by stall detection: a frag MCP crew tool call
    // of the role is life as well.
    inbox_seen: Option<i64>,
    // Models the agents offered this engine, in memory only.
    catalogs: BTreeMap<AgentKind, Vec<crate::live::ModelInfo>>,
    catalog_queries: BTreeMap<AgentKind, std::sync::mpsc::Receiver<Vec<crate::live::ModelInfo>>>,
}

/// Wait after a reported reset before the crew resumes by itself.
pub const RESUME_MARGIN_MS: i64 = 30_000;
/// Shortest wait after a rate-limit hit, whatever reset time the agent reports (a reset in the
/// past would otherwise respawn the driver in a tight loop). It doubles on every repeated hit.
const LIMIT_BACKOFF_MS: i64 = 60_000;
const LIMIT_BACKOFF_MAX_MS: i64 = 900_000;
/// Placeholder task id of a review baseline captured before its task row exists.
const REVIEW_BASELINE: TaskId = 0;
/// After this many hits in a row without a finished turn the reset counts as unknown.
const LIMIT_MAX_HITS: u32 = 5;

fn runnable(state: &Runtime, assignment: &Assignment) -> bool {
    if state.limits.contains_key(&assignment.role) { return false; }
    let (Some(task), true) = (assignment.task, assignment.role != Role::Coordinator) else { return true };
    !state.queue.iter().any(|held| held.task.is_some_and(|gate| gate < task) && state.limits.contains_key(&held.role))
}

fn limit_backoff_ms(hits: u32) -> i64 {
    LIMIT_BACKOFF_MS.saturating_mul(1 << hits.saturating_sub(1).min(10)).min(LIMIT_BACKOFF_MAX_MS)
}

/// Agents report a reset as Unix seconds; the crew keeps milliseconds.
fn reset_ms(raw: i64) -> i64 {
    if raw < 100_000_000_000 { raw.saturating_mul(1000) } else { raw }
}

/// Local time of day of an epoch in ms (with the date when it is not today).
pub fn clock_text(ms: i64) -> String {
    let Some(time) = chrono::DateTime::from_timestamp_millis(ms).map(|t| t.with_timezone(&chrono::Local)) else { return "?".into() };
    let today = chrono::Local::now().date_naive();
    if time.date_naive() == today { time.format("%H:%M").to_string() } else { time.format("%a %H:%M").to_string() }
}

/// A role's live agent process and the spec it was built from.
struct Live {
    id: Option<String>,
    driver: Box<dyn Driver>,
    agent: AgentKind,
    model: String,
    reported_model: Option<String>,
    effort: String,
    // What the process was started with: a lower approvals mode needs a new process.
    approvals: Approvals,
    access: Access,
    prompt: String,
    // Key of a turn closed before the driver's TurnDone: its trailing events are still coming.
    draining: Option<Draining>,
    // Keep serving cancellation frames while displaying one native permission at a time.
    deferred_permissions: VecDeque<DriverEvent>,
    // Continues an earlier native session and has not answered yet: a failure now means the resume failed.
    resuming: bool,
    subagents: Vec<String>,
    task: Option<TaskId>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileTarget {
    parent_device: u64,
    parent_inode: u64,
    file: Option<(u64, u64)>,
}

type FileGrants = BTreeMap<(Role, AgentKind, PathBuf), FileGrant>;

struct FileGrant {
    target: FileTarget,
    // A native tool can transfer the grant once, in the turn that requested it.
    turn: i64,
    pending: BTreeSet<Option<String>>,
}

impl FileGrant {
    fn approved(target: FileTarget, turn: &Turn, tool: Option<&str>) -> Self {
        Self { target, turn: turn.event_id, pending: [tool.map(str::to_owned)].into() }
    }

    fn complete(&mut self, turn: i64, tool: Option<&str>, current: FileTarget) -> bool {
        if self.turn != turn || !self.pending.remove(&tool.map(str::to_owned)) {
            return self.target == current;
        }
        if current.file.is_none() || self.target.parent_device != current.parent_device
            || self.target.parent_inode != current.parent_inode { return false; }
        self.target = current;
        true
    }
}

fn observe_file_grants(grants: &mut FileGrants, tracker: &Tracker, paths: &Paths, role: Role,
    agent: AgentKind, turn: i64, event: &DriverEvent)
{
    if grants.is_empty() { return; }
    let (path, tool, kind) = match event {
        DriverEvent::FileChange { path, tool_id, kind, .. } => (path, tool_id.as_deref(), kind.as_ref()),
        DriverEvent::MockWrite { path, .. } => (path, None, None),
        DriverEvent::ToolEnd { id, ok: false, .. } => {
            for ((owner, provider, _), grant) in grants.iter_mut() {
                if (*owner, *provider) == (role, agent) && grant.turn == turn {
                    grant.pending.retain(|op| op.as_ref() != Some(id));
                }
            }
            return;
        }
        _ => return,
    };
    let changed = tracker.cwd.join(path);
    match kind {
        Some(PatchKind::Delete) => grants.retain(|(_, _, granted), _| *granted != changed),
        Some(PatchKind::Move { destination }) => {
            let destination = tracker.cwd.join(destination);
            grants.retain(|(_, _, granted), _| *granted != changed && *granted != destination);
        }
        Some(PatchKind::Add | PatchKind::Update) | None => {
            let key = (role, agent, changed);
            if let Some(grant) = grants.get_mut(&key)
                && !permission_path(tracker, paths, role, &key.2)
                    .is_ok_and(|(resolved, target)| resolved == key.2 && grant.complete(turn, tool, target))
            {
                grants.remove(&key);
            }
        }
    }
}

struct Draining {
    key: String,
    task: Option<TaskId>,
    event_id: i64,
}

#[derive(Clone)]
pub enum Command {
    Run,
    Message(String),
    ImageMessage(String, Vec<Image>),
    Steer(String),
    Approvals(Approvals, Option<String>),
    Routing(Routing),
    Changes(Changes),
    Questions(Questions),
    Preset(String, Roles),
    Rename(String),
    SetRole(Role, Option<RoleConfig>),
    PickedRole(Role, RoleConfig, Option<RoleConfig>),
    Answer(String),
    Permission(bool),
    AlwaysPermission,
    Pause,
    Resume,
    ResumeWith(String),
    Stop,
    Undo(TaskId, Option<PathBuf>, String),
    Finish(EndAction, Option<String>),
    /// Continue a stopped crew: stop cleared its queue, so the coordinator picks the work up again.
    Restart,
    /// Releases an engine waiting for a rate limit or running a memory pass.
    Release,
    /// Answers a pause on a git HEAD moved outside frag, then resumes.
    Head(HeadChoice, i64),
    /// Runs proposed tasks by their number (`ord`, as the console shows them): `/fix 2 3`. The
    /// optional note (`/fix 2 keep the API`) reaches the Coordinator only when the numbers validate.
    RunTasks(Vec<i64>, Option<String>),
}

/// What to do when git HEAD moved outside frag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeadChoice {
    /// Take the new tip of the crew branch (the user committed on it).
    Adopt,
    /// Switch back to the crew branch (the user switched away; only with a clean tree).
    SwitchBack,
    Stop,
}

/// What a role gets with the answer to its question when its session has the rest.
const CONTINUE: &str = "Continue your assignment with the answer below.";

fn hash(text: &str) -> String {
    let mut hasher = std::hash::DefaultHasher::new();
    std::hash::Hasher::write(&mut hasher, text.as_bytes());
    format!("{:016x}", std::hash::Hasher::finish(&hasher))
}

const DRAIN_LIMIT: Duration = Duration::from_secs(60);
const DRAIN_EVENTS: usize = 10_000;
pub const USER_TURN: &str = "user";
pub const USER_KIND: &str = "user_cmd";

impl Command {
    /// The form a command takes in the DB inbox when another process sends it to a running engine.
    pub fn to_wire(&self, request: Option<i64>) -> Value {
        let (name, args) = match self {
            Command::Run => ("run", json!({})),
            Command::Message(text) => ("message", json!({"text":text})),
            Command::ImageMessage(text, images) => ("message", json!({"text":text,"images":images})),
            Command::Changes(mode) => ("changes", json!({"mode":mode})),
            Command::Questions(mode) => ("questions", json!({"mode":mode})),
            Command::Preset(name, roles) => ("preset", json!({"name":name,"roles":roles})),
            Command::Rename(title) => ("rename", json!({"title":title})),
            Command::Steer(text) => ("steer", json!({"text":text})),
            Command::Approvals(mode, confirm) => ("approvals", json!({"mode":mode,"confirm":confirm})),
            Command::Routing(routing) => ("routing", json!({"mode":routing})),
            Command::SetRole(role, spec) => ("set_role", json!({"role":role,"spec":spec})),
            Command::PickedRole(role, spec, previous) => ("pick_role", json!({"role":role,"spec":spec,"previous":previous})),
            Command::Answer(text) => ("answer", json!({"text":text})),
            Command::Permission(allowed) => ("permission", json!({"allowed":allowed})),
            Command::AlwaysPermission => ("permission", json!({"always":true})),
            Command::Pause => ("pause", json!({})),
            Command::Resume => ("resume", json!({})),
            Command::ResumeWith(text) => ("resume", json!({"text":text})),
            Command::Stop => ("stop", json!({})),
            Command::Undo(task, path, confirm) => ("undo", json!({"task":task,"path":path,"confirm":confirm})),
            Command::Finish(action, confirm) => ("finish", json!({"action":match action {
                EndAction::Merge => "merge", EndAction::Keep => "keep", EndAction::Discard => "discard",
            },"confirm":confirm})),
            Command::Restart => ("restart", json!({})),
            Command::Head(choice, pause) => ("head", json!({"pause":pause,"choice":match choice {
                HeadChoice::Adopt => "adopt", HeadChoice::SwitchBack => "switch_back", HeadChoice::Stop => "stop",
            }})),
            Command::Release => ("release", json!({})),
            Command::RunTasks(numbers, note) => ("run_tasks", match note {
                Some(note) => json!({"tasks":numbers,"note":note}),
                None => json!({"tasks":numbers}),
            }),
        };
        json!({"cmd":name,"args":args,"request":request})
    }

    pub(crate) fn from_wire(wire: &Value) -> Result<(Self, Option<i64>)> {
        let args = &wire["args"];
        let text = |key: &str| args[key].as_str().map(str::to_owned);
        let command = match wire["cmd"].as_str().context("inbox command has no name")? {
            "run" => Command::Run,
            "message" if args.get("images").is_some() => Command::ImageMessage(
                text("text").context("message needs text")?, serde_json::from_value(args["images"].clone())?),
            "changes" => Command::Changes(text("mode").context("changes needs a mode")?.parse()?),
            "questions" => Command::Questions(text("mode").context("questions needs a mode")?.parse()?),
            "preset" => Command::Preset(text("name").context("preset needs a name")?, serde_json::from_value(args["roles"].clone())?),
            "rename" => Command::Rename(text("title").context("rename needs a title")?),
            "message" => Command::Message(text("text").context("message needs text")?),
            "steer" => Command::Steer(text("text").context("steer needs text")?),
            "approvals" => Command::Approvals(text("mode").context("approvals needs a mode")?.parse()?, text("confirm")),
            "routing" => Command::Routing(text("mode").context("routing needs a mode")?.parse()?),
            "answer" => Command::Answer(text("text").context("answer needs text")?),
            "permission" if args["always"] == true => Command::AlwaysPermission,
            "permission" => Command::Permission(args["allowed"].as_bool().context("permission needs a decision")?),
            "pick_role" => Command::PickedRole(text("role").context("role change needs a role")?.parse()?,
                serde_json::from_value(args["spec"].clone())?,
                serde_json::from_value(args.get("previous").context("role change needs its original spec")?.clone())?),
            "set_role" => Command::SetRole(text("role").context("role change needs a role")?.parse()?,
                serde_json::from_value(args.get("spec").context("role change needs a spec")?.clone())?),
            "pause" => Command::Pause,
            "resume" => match text("text").filter(|s| !s.trim().is_empty()) {
                Some(text) => Command::ResumeWith(text),
                None => Command::Resume,
            },
            "stop" => Command::Stop,
            "undo" => Command::Undo(args["task"].as_i64().context("undo needs a task")?,
                text("path").map(PathBuf::from), text("confirm").unwrap_or_default()),
            "finish" => Command::Finish(match text("action").as_deref() {
                Some("merge") => EndAction::Merge,
                Some("keep") => EndAction::Keep,
                Some("discard") => EndAction::Discard,
                other => bail!("unknown finish action {other:?}"),
            }, text("confirm")),
            "restart" => Command::Restart,
            "release" => Command::Release,
            "head" => Command::Head(match text("choice").as_deref() {
                Some("adopt") => HeadChoice::Adopt,
                Some("switch_back") => HeadChoice::SwitchBack,
                Some("stop") => HeadChoice::Stop,
                other => bail!("unknown head choice {other:?}"),
            }, args["pause"].as_i64().filter(|id| *id > 0).context("HEAD action needs a pause event")?),
            "run_tasks" => Command::RunTasks(serde_json::from_value(args["tasks"].clone()).context("run tasks needs task numbers")?,
                text("note")),
            other => bail!("unknown crew command {other}"),
        };
        Ok((command, wire["request"].as_i64()))
    }
}

/// Shown when a review-only crew falls back from git mode to snapshots on a dirty tree.
pub const REVIEW_SNAPSHOTS: &str = "Dirty tree: review-only uses snapshots (your uncommitted files and branch stay as they are)";

impl Engine {
    pub fn create(store: Store, paths: Paths, cfg: CrewConfig, source: impl Into<DriverSource>, request: NewCrew<'_>) -> Result<Self> {
        ensure!(!request.goal.trim().is_empty(), "crew title and goal are required");
        let roles = cfg.preset(request.preset)?;
        Self::create_with_roles(store, paths, cfg, source, request, roles)
    }

    pub fn create_with_roles(store: Store, paths: Paths, cfg: CrewConfig, source: impl Into<DriverSource>,
        request: NewCrew<'_>, roles: Roles) -> Result<Self> {
        Self::create_with_routing(store, paths, cfg, source, request, roles, Routing::Auto)
    }

    pub fn create_with_routing(store: Store, paths: Paths, mut cfg: CrewConfig, source: impl Into<DriverSource>,
                               request: NewCrew<'_>, roles: Roles, routing: Routing) -> Result<Self> {
        let source = source.into();
        cfg.validate()?;
        super::config::validate_roles(&roles)?;
        check_approvals(cfg.approvals, request.bypass_confirmation)?;
        ensure!(!request.title.trim().is_empty(), "crew title is required");
        let has_goal = !request.goal.trim().is_empty();
        let sid = new_session_id();
        for (&role, config) in &roles {
            if config.is_some() {
                prompts::load(&paths.config_dir, role)?;
            }
        }
        // A review-only crew reviews uncommitted work too: on a dirty tree git mode cannot start, so
        // this crew uses private snapshots and never touches the user's files or branch.
        let review_snapshots = request.preset == "review-only" && cfg.changes == Changes::Git
            && super::changes::dirty_tree_result(request.folder)?;
        if review_snapshots { cfg.changes = Changes::Snapshots; }
        let fixture = source.fixture_id()?;
        let tracker = Tracker::new(cfg.changes, request.folder, &paths.data_dir, &sid, request.extra,
            (cfg.snapshot_max_files, cfg.snapshot_max_file_mb))?;
        let runtime = Runtime {
            approvals: cfg.approvals, config: cfg, goal: request.goal.into(), context: String::new(),
            status: if has_goal { Status::Running } else { Status::Idle },
            queue: has_goal.then(|| Assignment::new("user_message", Role::Coordinator, None, request.goal)).into_iter().collect(),
            active: None,
            cursors: BTreeMap::new(), question_count: BTreeMap::new(), question: None, waiting: None,
            decisions: Vec::new(), tokens: 0, role_context: BTreeMap::new(),
            started_at: now_ms(), window_at: 0, fixture, pending_write: None,
            limits: BTreeMap::new(), limit_pause: false, limit_hits: BTreeMap::new(), memory_accepted: Some(0), head_moved: false, head_rewritten: false,
            review: None, propose: false, routing, levels: BTreeMap::new(), task_routing: BTreeMap::new(), planned: false,
            requested_test: BTreeSet::new(), requested_review: BTreeSet::new(),
            goal_review_tasks: Vec::new(), goal_review_needed: false, goal_review: None, failed_check: BTreeMap::new(),
            failed_checks: BTreeMap::new(),
            plan_pending_approval: false, goal_event: 0,
            seen: BTreeMap::new(), native: BTreeMap::new(),
        };
        let review = (has_goal && request.preset == "review-only")
            .then(|| Self::review_start(&roles, &runtime.config, &tracker.cwd, request.goal)).flatten();
        let mut engine = Self { store, paths, sid, tracker, runtime, owns_memory_pass: false, memory_lease: None, roles, source, drivers: BTreeMap::new(), allowed_paths: BTreeMap::new(), allowed_read_dirs: BTreeSet::new(), allowed_command_roles: BTreeSet::new(), sent: None, deltas: Default::default(), fixed_now: None, released: false, last_activity: None, open_tools: BTreeSet::new(), inbox_seen: None, catalogs: BTreeMap::new(), catalog_queries: BTreeMap::new() };
        // A git-mode start switched to the crew branch: any failure before the commit goes back.
        match engine.publish(&request, has_goal, review_snapshots, review) {
            Ok(()) => Ok(engine),
            Err(error) => match engine.tracker.abort_start() {
                Ok(()) => Err(error),
                // The user must know where the folder is left: the cleanup error names the branch.
                Err(cleanup) => Err(anyhow::anyhow!("{error:#}; cleanup failed: {cleanup:#}")),
            },
        }
    }

    pub(crate) fn cancel_start(self) -> Result<()> {
        let branch = self.tracker.abort_start();
        let rows = self.store.conn.execute("DELETE FROM sessions WHERE id=?1 OR parent_id=?1", [&self.sid]);
        branch?;
        rows?;
        Ok(())
    }

    fn publish(&mut self, request: &NewCrew<'_>, has_goal: bool, review_snapshots: bool,
               review: Option<(Role, TaskStatus, &'static str, String)>) -> Result<()> {
        let engine = self;
        // The review baseline (a full snapshot scan) is captured before the write lock: other
        // crews' edit hooks must not wait on it. It moves to the task id inside the transaction.
        // Only the Tester edits during a review: without it there is nothing to undo, so no baseline.
        let tested = review.as_ref().is_some_and(|review| review.0 == Role::Tester);
        if tested { engine.tracker.begin_task(REVIEW_BASELINE, prompts::REVIEW_TITLE)?; }
        let tx = engine.store.immediate_tx()?;
        let cwd = engine.tracker.cwd.to_str().context("non-UTF-8 crew folder")?;
        tx.execute("INSERT INTO sessions(id,title,cwd,origin,created_at,updated_at,kind,named)
            VALUES(?1,?2,?3,'frag',?4,?4,'crew',1)", params![engine.sid, request.title, cwd, now_ms()])?;
        tx.execute("INSERT INTO crews(session_id,status,preset,roles_json,approvals,changes_mode,tracked_json,
            git_branch,base_ref,budget_json,runtime_json,created_at,updated_at)
            VALUES(?1,?11,?2,?3,?4,?5,?6,?7,?8,'{}',?9,?10,?10)",
            params![engine.sid, request.preset, db::encode(&engine.roles)?, engine.runtime.approvals.to_string(),
            engine.tracker.mode.to_string(), db::encode(&engine.tracker)?, engine.tracker.branch, engine.tracker.base,
            db::encode(&engine.runtime)?, now_ms(), engine.runtime.status.to_string()])?;
        db::init_roles(&tx, &engine.sid, &engine.tracker.cwd, &engine.roles)?;
        if has_goal {
            engine.runtime.goal_event = engine.log(&tx, "user", None, request.goal, Value::Null)?;
            if let Some(first) = engine.runtime.queue.front_mut() { first.message = Some(engine.runtime.goal_event); }
            engine.checkpoint(&tx)?;
        }
        if review_snapshots { engine.log(&tx, "review_start", None, REVIEW_SNAPSHOTS, Value::Null)?; }
        // The review task, its undo baseline and the first check commit with the crew: a crew
        // never shows as running before its review is ready.
        if let Some((role, status, prompt, scope)) = review {
            db::add_tasks(&tx, &engine.sid, &[TaskInput { title: prompts::REVIEW_TITLE.into(), details_md: scope.clone(),
                verify_md: "Findings reported".into() }])?;
            let id = db::tasks(&tx, &engine.sid)?.last().context("missing review task")?.id;
            // The Tester may edit dirty files while it runs the tests: the baseline makes them undoable.
            if tested {
                engine.tracker.rekey_task(REVIEW_BASELINE, id);
                tx.execute("UPDATE crew_tasks SET before_ref=?3 WHERE session_id=?1 AND id=?2",
                    params![engine.sid, id, engine.tracker.tasks[&id].before])?;
            }
            db::status(&tx, &engine.sid, id, status)?;
            engine.runtime.queue = [Assignment::new("review_only", role, Some(id), format!("{prompt}\n\n{scope}"))].into();
            engine.runtime.review = Some(id);
            engine.log(&tx, "review_start", None, "Review of the current changes: findings become proposed tasks, /fix <numbers> runs the ones you pick", Value::Null)?;
            engine.checkpoint(&tx)?;
        }
        super::changes::check_git_cancelled()?;
        tx.commit()?;
        Ok(())
    }

    /// A `review-only` crew starts with a review of the current changes instead of a plan: the
    /// Tester runs the tests, the Reviewer reports findings, and the Coordinator turns them into
    /// proposed tasks that run only when the user picks them (`Command::RunTasks`). Returns the
    /// first check (role, task status, prompt) and the review scope, prepared before the crew exists.
    fn review_start(roles: &Roles, cfg: &CrewConfig, cwd: &Path, goal: &str) -> Option<(Role, TaskStatus, &'static str, String)> {
        let enabled = |role: Role, check: Check| check != Check::Off && roles.get(&role).is_some_and(Option::is_some);
        let first = if enabled(Role::Tester, cfg.test) { (Role::Tester, TaskStatus::Testing, prompts::REVIEW_TESTER) }
            else if enabled(Role::Reviewer, cfg.review) { (Role::Reviewer, TaskStatus::Reviewing, prompts::REVIEW_REVIEWER) }
            else { return None };
        Some((first.0, first.1, first.2, prompts::review_scope(cwd, goal)))
    }

    pub fn restore(store: Store, paths: Paths, sid: &str, source: impl Into<DriverSource>) -> Result<Self> {
        ensure!(store.session(sid)?.workspace == "personal", "team workspace crew is read-only");
        let source = source.into();
        let row = db::crew(&store.conn, sid)?;
        let mut runtime = load_runtime(&store.conn, sid, &row.runtime)?;
        if let Some(turn) = runtime.active.as_mut() { turn.driver_id = None; }
        ensure!(runtime.fixture == source.fixture_id()?, "driver source does not match the saved crew");
        let mut engine = Self {
            store, paths, sid: sid.into(), roles: row.roles, runtime, owns_memory_pass: false, memory_lease: None, source,
            tracker: serde_json::from_str(&row.tracker)?, drivers: BTreeMap::new(), allowed_paths: BTreeMap::new(), allowed_read_dirs: BTreeSet::new(), allowed_command_roles: BTreeSet::new(), sent: None, deltas: Default::default(), fixed_now: None, released: false, last_activity: None, open_tools: BTreeSet::new(), inbox_seen: None, catalogs: BTreeMap::new(), catalog_queries: BTreeMap::new(),
        };
        if engine.has_orphaned_permission()
            && let Ok(_lock) = crate::launch::ActiveSessionLock::try_acquire(&engine.paths, sid)
        {
            engine.reload()?;
        }
        Ok(engine)
    }

    pub fn id(&self) -> &str { &self.sid }

    /// The changes mode this crew tracks with (a review-only crew may fall back to snapshots).
    pub fn changes(&self) -> Changes { self.tracker.mode }

    #[cfg(test)]
    pub fn active_role_key(&self) -> Option<(Role, String)> {
        self.runtime.active.as_ref().map(|turn| (turn.assignment.role, turn.key.clone()))
    }

    /// Background text that every fresh Coordinator process gets, besides its transcript seed.
    pub fn set_context(&mut self, text: &str) -> Result<()> {
        self.runtime.context = text.into();
        self.checkpoint(&self.store.conn)
    }

    #[cfg(test)]
    pub(super) fn set_role_agent(&mut self, role: Role, agent: AgentKind) {
        if let Some(Some(spec)) = self.roles.get_mut(&role) {
            spec.agent = agent;
        }
    }

    /// Drops `dropped`'s driver during a turn of `active` with one open tool call; true when the
    /// open call survives.
    #[cfg(test)]
    pub(super) fn drop_keeps_open_tools(&mut self, active: Role, dropped: Role) -> bool {
        self.runtime.active = Some(Turn { usage: TurnUsage::default(), key: "probe".into(), assignment: Assignment::new("probe", active, None, ""), event_id: 0,
            consumed: 0, approvals: None, tools: BTreeMap::new(), granted_path: None, driver_id: None, memory_pass: false, spec: None });
        self.open_tools.insert("tool".into());
        self.drop_driver(dropped);
        let kept = !self.open_tools.is_empty();
        self.runtime.active = None;
        self.open_tools.clear();
        kept
    }

    #[cfg(test)]
    pub(super) fn set_now(&mut self, now: i64) { self.fixed_now = Some(now); }

    #[cfg(test)]
    pub(super) fn set_started_at(&mut self, at: i64) { self.runtime.started_at = at; }

    fn now(&self) -> i64 { self.fixed_now.unwrap_or_else(now_ms) }

    /// Whether a queued assignment may start now: its role is not rate limited, and no earlier
    /// task's check is waiting on a limited role (a later task's edits would mix into that
    /// task's diff and review). Coordinator turns always may run.
    fn runnable(&self, assignment: &Assignment) -> bool {
        runnable(&self.runtime, assignment)
    }

    /// When the crew will resume by itself: after the last reset of a rate-limit pause whose
    /// reset times are all known. `None` when nothing is scheduled or a reset time is unknown.
    pub fn next_resume(&self) -> Option<i64> {
        if self.runtime.status != Status::Paused || !self.runtime.limit_pause { return None; }
        let mut last = None;
        for reset in self.runtime.limits.values() {
            last = last.max(Some((*reset)? + RESUME_MARGIN_MS));
        }
        last
    }

    /// Resumes a crew paused by rate limits when their resets have passed.
    pub fn resume_if_due(&mut self) -> Result<bool> {
        let now = self.now();
        if self.runtime.status != Status::Paused || !self.runtime.limit_pause { return Ok(false); }
        self.runtime.limits.retain(|_, reset| reset.is_none_or(|at| at + RESUME_MARGIN_MS > now));
        if !self.runtime.limits.is_empty() {
            self.checkpoint(&self.store.conn)?;
            return Ok(false);
        }
        let tx = self.store.immediate_tx()?;
        self.runtime.status = Status::Running;
        self.runtime.limit_pause = false;
        self.runtime.restart_clock();
        self.log(&tx, "resumed", None, "Rate limit reset, resuming", Value::Null)?;
        self.checkpoint(&tx)?;
        tx.commit()?;
        Ok(true)
    }

    fn checkpoint(&self, db: &Connection) -> Result<()> {
        db.execute("UPDATE crews SET status=?2,approvals=?3,tracked_json=?4,runtime_json=?5,updated_at=?6,changes_mode=?7,git_branch=?8,base_ref=?9 WHERE session_id=?1",
            params![self.sid, self.runtime.status.to_string(), self.runtime.approvals.to_string(),
            self.tracker_json()?, db::encode(&self.runtime)?, now_ms(), self.tracker.mode.to_string(),
            self.tracker.git_tracker().and_then(|git| git.branch.as_deref()),
            self.tracker.git_tracker().and_then(|git| git.base.as_deref())])?;
        db.execute("UPDATE sessions SET updated_at=?2 WHERE id=?1", params![self.sid, now_ms()])?;
        Ok(())
    }

    fn tracker_json(&self) -> Result<String> { db::encode(&self.tracker) }

    fn log(&self, db: &Connection, kind: &str, turn: Option<&Turn>, text: &str, payload: Value) -> Result<i64> {
        db::event(db, &self.sid, EventInput { kind, role: turn.map(|t| t.assignment.role),
            task: turn.and_then(|t| t.assignment.task), parent: turn.map(|t| t.event_id),
            // The user's words stay whole: roles get them from here.
            text: &prompts::short(text, if kind == "user" { 100_000 } else { 16_000 }), payload })
    }

    /// Applies a user command; `request` names the inbox item an answer is meant for.
    pub fn apply(&mut self, command: Command, request: Option<i64>) -> Result<()> {
        if matches!(command, Command::AlwaysPermission) { ensure!(request.is_some(), "remembering a path needs a request id"); }
        if let Some(request) = request && matches!(command, Command::Answer(_) | Command::Permission(_) | Command::AlwaysPermission) {
            ensure!(self.waiting_id() == Some(request), "crew is not waiting for request {request}");
        }
        // A permission request is answered with allow or deny through the same `answer` command.
        let command = match command {
            Command::Answer(text) if matches!(self.runtime.waiting, Some(Waiting::Permission { .. }))
                && matches!(text.as_str(), "allow" | "deny") => Command::Permission(text == "allow"),
            other => other,
        };
        self.command(command)
    }

    pub fn command(&mut self, command: Command) -> Result<()> {
        let command = match command {
            Command::PickedRole(role, spec, previous) => {
                let current = self.roles.get(&role).and_then(Option::as_ref);
                ensure!(current == previous.as_ref(),
                    "{role} changed while choosing; reopen the picker");
                Command::SetRole(role, Some(spec))
            }
            command => command,
        };
        if let Command::Head(_, pause) = &command {
            ensure!(self.runtime.status == Status::Paused && self.runtime.head_moved
                && db::current_pause(&self.store.conn, &self.sid)?.is_some_and(|event| event.id == *pause),
                "HEAD pause {pause} is no longer active");
        }
        if matches!(command, Command::Run) {
            return Ok(());
        }
        if self.runtime.status == Status::Done && matches!(command, Command::Pause | Command::Release | Command::Stop) {
            if self.memory_active() {
                self.end_memory_pass("Memory pass interrupted")?;
            }
            return Ok(());
        }
        if matches!(command, Command::Release) {
            self.released = self.runtime.status == Status::Paused;
            return Ok(());
        }
        if self.memory_active() && (!self.owns_memory_pass || matches!(command, Command::Message(_) | Command::ImageMessage(..) | Command::Finish(..))) {
            self.end_memory_pass("Memory pass interrupted")?;
        }
        let status: String = self.store.conn.query_row("SELECT status FROM sessions WHERE id=?1", [&self.sid], |row| row.get(0))?;
        ensure!(status == "active", "crew session is not active");
        // HEAD can move again during a HEAD pause (a reset after a commit): keep the flag current,
        // even when the resume below fails, so the card offers only what can work.
        if self.runtime.status == Status::Paused && self.runtime.head_moved && matches!(command,
            Command::Resume | Command::ResumeWith(_) | Command::Head(HeadChoice::Adopt | HeadChoice::SwitchBack, _)) {
            let rewritten = self.tracker.head_rewritten();
            if rewritten != self.runtime.head_rewritten {
                self.runtime.head_rewritten = rewritten;
                self.checkpoint(&self.store.conn)?;
            }
        }
        let undo_pass = self.memory_active() && matches!(command, Command::Undo(..));
        let transition = undo_pass.then(|| crate::launch::lock_memory_mutation(&self.paths, &self.sid)).transpose()?;
        let tx = self.store.immediate_tx()?;
        match command {
            Command::Run | Command::Release | Command::PickedRole(..) => unreachable!(),
            Command::Restart => {
                ensure!(self.runtime.status == Status::Stopped, "crew is not stopped");
                ensure!(self.runtime.pending_write.is_none(), "interrupted fixture write requires inspection");
                self.tracker.check_head()?;
                self.runtime.queue.push_back(Assignment::new("restart", Role::Coordinator, None,
                    "The user restarted the crew after a stop. Review the task list and continue the work."));
                self.runtime.restart_clock();
                self.runtime.status = Status::Running;
                self.runtime.limits.clear();
                self.runtime.limit_pause = false;
                self.log(&tx, "resumed", None, "Restarted by user", Value::Null)?;
            }
            command @ (Command::Message(_) | Command::ImageMessage(..)) => {
                let (text, images) = match command {
                    Command::Message(text) => (text, Vec::new()),
                    Command::ImageMessage(text, images) => (text, images),
                    _ => unreachable!(),
                };
                ensure!(!text.trim().is_empty() || !images.is_empty(), "empty crew message");
                ensure!(images.len() <= images::MAX_IMAGES, "attach at most 10 images");
                for image in &images { image.path(&self.paths, &self.sid)?; }
                require_accepts_message(self.runtime.status)?;
                let role = text.split_once(' ').and_then(|(first, _)| first.strip_prefix('@')?.parse::<Role>().ok())
                    .unwrap_or(Role::Coordinator);
                ensure!(self.roles.get(&role).is_some_and(Option::is_some), "{role} is disabled");
                let role = if matches!(role, Role::Executor | Role::Tester | Role::Reviewer) {
                    // The coordinator owns tasks and can pass the requested input into the matching assignment.
                    Role::Coordinator
                } else { role };
                let unfinished = has_unfinished_tasks(&tx, &self.sid)?;
                let start_new_goal = self.runtime.goal.is_empty()
                    || (self.runtime.status != Status::Running && !self.runtime.plan_pending_approval && !unfinished);
                self.runtime.propose = false;
                let payload = if images.is_empty() { Value::Null } else { json!({"images":images}) };
                let event = self.log(&tx, "user", None, &text, payload)?;
                // Keep the original goal while unfinished tasks or a pending plan remain.
                if start_new_goal {
                    self.runtime.clear_goal_review();
                    self.runtime.failed_check.clear();
                    self.runtime.failed_checks.clear();
                    self.runtime.goal.clone_from(&text);
                    self.runtime.goal_event = event;
                    if self.runtime.status != Status::Running { self.runtime.planned = false; }
                }
                self.runtime.plan_pending_approval = false;
                let mut next = Assignment::new("user_message", role, None, text);
                next.message = Some(event);
                self.runtime.queue.push_back(next);
                if self.runtime.status != Status::Running { self.runtime.restart_clock(); }
                self.runtime.status = Status::Running;
            }
            Command::RunTasks(numbers, note) => {
                ensure!(!numbers.is_empty(), "name the task numbers to run");
                require_accepts_message(self.runtime.status)?;
                let tasks = db::tasks(&tx, &self.sid)?;
                for number in &numbers {
                    let task = tasks.iter().find(|task| task.ord == *number).with_context(|| format!("no task {number}"))?;
                    ensure!(task.status == TaskStatus::Proposed, "task {number} is not a proposed task");
                    db::status(&tx, &self.sid, task.id, TaskStatus::Pending)?;
                }
                let list = numbers.iter().map(i64::to_string).collect::<Vec<_>>().join(", ");
                let note = note.filter(|note| !note.trim().is_empty());
                self.runtime.queue.push_back(Assignment::new("run_tasks", Role::Coordinator, None, format!(
                    "The user picked proposed tasks {list} to fix; they are pending now. Assign the Executor with crew_run, \
                    starting with the first pending task. frag advances through the rest. Leave the other proposed tasks alone.")));
                self.runtime.propose = false;
                self.runtime.plan_pending_approval = false;
                if self.runtime.status != Status::Running { self.runtime.restart_clock(); }
                self.runtime.status = Status::Running;
                self.log(&tx, "user", None, &format!("Run tasks {list}{}", note.as_ref().map_or_else(String::new, |note| format!(": {note}"))),
                    json!({"tasks":numbers,"note":note}))?;
            }
            Command::Steer(text) => {
                ensure!(!text.trim().is_empty(), "steer needs text");
                ensure!(self.runtime.status == Status::Running, "crew has no running turn");
                let target = self.runtime.active.as_ref().map(|turn| turn.assignment.role);
                let steered = if let Some(live) = target.and_then(|role| self.drivers.get_mut(&role)) {
                    live.driver.steer(&text)?
                } else { false };
                if !steered {
                    let target = target.map_or_else(|| "the crew".into(), |role| role.to_string());
                    self.runtime.queue.push_back(Assignment::new("steering", Role::Coordinator, None, format!("Apply the user's steering for {target}.")));
                }
                self.log(&tx, "user", None, &format!("/steer {text}"), json!({"live":steered,"role":target}))?;
            }
            Command::Approvals(mode, confirmation) => {
                check_approvals(mode, confirmation.as_deref())?;
                let previous = self.runtime.approvals;
                self.runtime.approvals = mode;
                if mode == Approvals::Ask { self.allowed_command_roles.clear(); }
                self.log(&tx, "approvals", None, &format!("Approvals set to {mode} for new turns"),
                    json!({"from":previous,"to":mode}))?;
            }
            Command::Routing(routing) => {
                let previous = std::mem::replace(&mut self.runtime.routing, routing);
                if previous != routing {
                    self.log(&tx, "level", None, &format!("Routing {previous} → {routing}, from the next task"),
                        json!({"from":previous,"to":routing}))?;
                }
            }
            Command::Questions(mode) => {
                self.runtime.config.questions = mode;
                self.log(&tx, "settings", None, &format!("Questions set to {mode}"), Value::Null)?;
            }
            Command::Rename(title) => {
                crate::store::rename_session(&tx, &self.sid, &title)?;
            }
            Command::Changes(mode) => {
                if self.tracker.mode == mode { return Ok(()); }
                ensure!(self.runtime.review.is_none() && self.runtime.goal_review.is_none()
                    && self.runtime.active.is_none() && self.drivers.values().all(|live| live.draining.is_none())
                    && !matches!(self.runtime.waiting, Some(Waiting::Permission { .. } | Waiting::Retry { .. }))
                    && !db::tasks(&tx, &self.sid)?.iter().any(|task|
                        matches!(task.status, TaskStatus::Running | TaskStatus::Testing | TaskStatus::Reviewing | TaskStatus::Blocked)),
                    "cannot change tracking while a task is running");
                let previous = self.tracker.clone();
                let created = self.tracker.switch_mode(mode, &self.paths.data_dir)?;
                let saved = (|| {
                    self.log(&tx, "settings", None, &format!("Changes set to {mode} from the next task"), Value::Null)?;
                    self.checkpoint(&tx)?;
                    tx.commit()?;
                    Ok(())
                })();
                if let Err(error) = saved {
                    let switched = std::mem::replace(&mut self.tracker, previous);
                    if created { switched.abort_mode_switch().context(format!("saving changes failed: {error:#}"))?; }
                    return Err(error);
                }
                return Ok(());
            }
            command @ (Command::SetRole(..) | Command::Preset(..)) => {
                let (next, edits, preset) = match command {
                    Command::SetRole(role, spec) => {
                        let mut next = self.roles.clone();
                        next.insert(role, spec.clone());
                        (next, vec![(role, spec)], None)
                    }
                    Command::Preset(name, mut next) => {
                        for role in Role::ALL { next.entry(role).or_insert(None); }
                        let edits = next.iter().filter(|(role, spec)| self.roles.get(role) != Some(*spec))
                            .map(|(role, spec)| (*role, spec.clone())).collect();
                        (next, edits, Some(name))
                    }
                    _ => unreachable!(),
                };
                super::config::validate_roles(&next)?;
                for (role, spec) in &edits {
                    if spec.is_none() {
                        ensure!(!self.runtime.active.as_ref().is_some_and(|turn| turn.assignment.role == *role)
                            && !matches!(&self.runtime.waiting, Some(Waiting::Question(question)) if question.asking.role == *role),
                            "{role} is working on an assignment now");
                    }
                }
                let started: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM crew_events WHERE session_id=?1 AND kind='user')",
                    [&self.sid], |row| row.get(0))?;
                for (role, spec) in edits.iter().cloned() {
                    let previous = self.roles.get(&role).and_then(Option::as_ref);
                    db::set_role(&tx, &self.sid, &self.tracker.cwd, role, spec.as_ref())?;
                    if started {
                        self.log(&tx, "role_changed", None, &format!("Updated {role}"), json!({"role":role,"config":spec}))?;
                    }
                    if spec.is_none() {
                        // Work queued for a role that is now off goes back to the Coordinator, who sees it as a turn and a decision.
                        self.runtime.failed_check.retain(|_, failed| failed.role != role);
                        if role == Role::Reviewer { self.runtime.clear_goal_review(); }
                        let mut handed = 0;
                        let tasks = db::tasks(&tx, &self.sid)?;
                        for assignment in self.runtime.queue.iter_mut().filter(|assignment| assignment.role == role) {
                            // A check gate is cancelled explicitly: the task goes back to running, so the
                            // Coordinator re-plans it (assigns the Executor) instead of leaving it stuck in
                            // testing or reviewing, or passing it unchecked.
                            let gate = assignment.task.filter(|_| matches!(role, Role::Tester | Role::Reviewer))
                                .and_then(|id| tasks.iter().find(|task| task.id == id))
                                .filter(|task| matches!(task.status, TaskStatus::Testing | TaskStatus::Reviewing));
                            let note = if let Some(task) = gate {
                                db::status(&tx, &self.sid, task.id, TaskStatus::Running)?;
                                format!("The {role} check of task {} is cancelled and the task is running again: re-plan it (for example assign the Executor to finish it).", task.ord)
                            } else {
                                "Do it another way or skip it.".to_owned()
                            };
                            // The full assignment text goes along: the Coordinator needs all of it.
                            *assignment = Assignment::new("handback", Role::Coordinator, assignment.task, format!(
                                "The user turned {role} off. Its assignment is handed back to you. {note}\nAssignment:\n{}", assignment.text));
                            handed += 1;
                        }
                        if handed > 0 {
                            let note = format!("{role} was turned off by the user; {handed} queued assignment(s) handed back to the Coordinator");
                            self.runtime.decisions.push(prompts::short(&note, 180));
                            self.log(&tx, "handback", None, &note, json!({"role":role,"count":handed}))?;
                        }
                        self.runtime.limits.remove(&role);
                        self.runtime.limit_hits.remove(&role);
                        self.runtime.role_context.remove(&role);
                    } else if spec.as_ref().is_some_and(|new| previous.is_none_or(|old| old.agent != new.agent || old.model != new.model)) {
                        // Another agent or model has its own quota: the old role's limit and strikes do not apply to it.
                        self.runtime.limits.remove(&role);
                        self.runtime.limit_hits.remove(&role);
                        // Simple work runs on the Coordinator's agent and waits for its limit.
                        if role == Role::Coordinator && self.runtime.queue.iter().any(|a| a.light) {
                            self.runtime.limits.remove(&Role::Executor);
                            self.runtime.limit_hits.remove(&Role::Executor);
                        }
                    }
                }
                tx.execute("UPDATE crews SET roles_json=?2,preset=COALESCE(?3,preset) WHERE session_id=?1",
                    params![self.sid, db::encode(&next)?, preset])?;
                if self.runtime.status == Status::Paused && self.runtime.limit_pause
                    && (self.runtime.limits.is_empty() || self.runtime.queue.iter().any(|a| self.runnable(a))) {
                    self.runtime.status = Status::Running;
                    self.runtime.limit_pause = false;
                    self.runtime.restart_clock();
                    let label = preset.map_or_else(|| edits.first().map_or_else(|| "Role".into(),
                        |(role, _)| role.to_string()), |name| format!("Preset {name}"));
                    self.log(&tx, "resumed", None, &format!("{label} changed, resuming"), Value::Null)?;
                }
                self.checkpoint(&tx)?;
                tx.commit()?;
                self.roles = next;
                for (role, spec) in edits {
                    if spec.is_none() { self.drop_driver(role); }
                }
                return Ok(());
            }
            Command::Pause => {
                ensure!(self.runtime.status == Status::Running, "crew is not running");
                flush_messages(&tx, &self.sid, self.runtime.active.as_ref(), &mut self.deltas)?;
                self.runtime.status = Status::Paused;
                self.runtime.limit_pause = false;
                self.log(&tx, "paused", None, "Paused by user", Value::Null)?;
            }
            command @ (Command::Resume | Command::ResumeWith(_)) => {
                if let Command::ResumeWith(text) = &command {
                    ensure!(!text.trim().is_empty(), "resume needs a message");
                    ensure!(matches!(self.runtime.status, Status::Paused | Status::Stopped), "crew is not paused or stopped");
                } else {
                    ensure!(self.runtime.status == Status::Paused, "crew is not paused");
                }
                ensure!(self.runtime.pending_write.is_none(), "interrupted fixture write requires inspection");
                self.tracker.check_head()?;
                if let Command::ResumeWith(text) = command {
                    if let Some(turn) = self.runtime.active.take() {
                        if let Some(live) = self.drivers.remove(&turn.assignment.role) { live.shutdown(); }
                        self.open_tools.clear();
                        flush_messages(&tx, &self.sid, Some(&turn), &mut self.deltas)?;
                        close_turn(&tx, &self.sid, &mut self.runtime, &turn, "idle")?;
                    }
                    self.runtime.queue.clear();
                    self.runtime.question = None;
                    self.runtime.waiting = None;
                    self.runtime.plan_pending_approval = false;
                    self.runtime.propose = false;
                    tx.execute("UPDATE crew_inbox SET status='cancelled',answered_by='you',answered_at=?2
                        WHERE session_id=?1 AND turn_id!='user' AND status IN ('pending','waiting')", params![self.sid, now_ms()])?;
                    tx.execute("UPDATE crew_roles SET status='idle' WHERE session_id=?1 AND status IN ('paused','rate limit','waiting')",
                        [&self.sid])?;
                    let unfinished = has_unfinished_tasks(&tx, &self.sid)?;
                    let start_new_goal = self.runtime.goal.is_empty()
                        || (self.runtime.status == Status::Stopped && !self.runtime.plan_pending_approval && !unfinished);
                    self.log(&tx, "resumed", None, "Resumed with user message", Value::Null)?;
                    let event = self.log(&tx, "user", None, &text, Value::Null)?;
                    if start_new_goal {
                        self.runtime.clear_goal_review();
                        self.runtime.failed_check.clear();
                        self.runtime.failed_checks.clear();
                        self.runtime.goal.clone_from(&text);
                        self.runtime.goal_event = event;
                        self.runtime.planned = false;
                    }
                    let mut next = Assignment::new("resume_message", Role::Coordinator, None, text);
                    next.message = Some(event);
                    self.runtime.queue.push_back(next);
                } else {
                    if db::current_pause(&tx, &self.sid)?.is_some_and(|pause| pause.reason == HANDOFF_PAUSE)
                        && self.runtime.queue.front().is_some_and(|item| item.role == Role::Coordinator && item.text.contains(REQUIRE_HANDOFF))
                    {
                        self.runtime.queue.pop_front();
                        self.runtime.queue.push_front(handoff_recovery_assignment(Role::Coordinator));
                    }
                    self.log(&tx, "resumed", None, "Resumed by user", Value::Null)?;
                }
                self.runtime.restart_clock();
                self.runtime.status = Status::Running;
                self.runtime.limits.clear();
                self.runtime.limit_pause = false;
                self.runtime.head_moved = false;
                self.runtime.head_rewritten = false;
            }
            Command::Head(choice @ (HeadChoice::Adopt | HeadChoice::SwitchBack), _) => {
                ensure!(self.runtime.pending_write.is_none(), "interrupted fixture write requires inspection");
                match choice {
                    HeadChoice::Adopt => self.tracker.adopt_head()?,
                    HeadChoice::SwitchBack => self.tracker.switch_back()?,
                    HeadChoice::Stop => unreachable!(),
                }
                self.tracker.check_head()?;
                self.runtime.restart_clock();
                self.runtime.status = Status::Running;
                self.runtime.head_moved = false;
                self.runtime.head_rewritten = false;
                let text = match choice { HeadChoice::Adopt => "Adopted the new git HEAD", HeadChoice::SwitchBack => "Switched back to the crew branch", HeadChoice::Stop => unreachable!() };
                self.log(&tx, "resumed", None, text, Value::Null)?;
            }
            Command::Stop | Command::Head(HeadChoice::Stop, _) => {
                self.allowed_paths.clear();
                self.allowed_read_dirs.clear();
                self.allowed_command_roles.clear();
                shutdown_drivers(&mut self.drivers);
                flush_messages(&tx, &self.sid, self.runtime.active.as_ref(), &mut self.deltas)?;
                self.runtime.queue.clear();
                if self.runtime.goal_review.is_some() { self.runtime.clear_goal_review(); }
                if let Some(turn) = self.runtime.active.take() {
                    log_turn_usage(&tx, &self.sid, turn.assignment.role, turn.assignment.task, turn.event_id, turn.usage)?;
                }
                self.runtime.question = None;
                self.runtime.waiting = None;
                self.runtime.limits.clear();
                self.runtime.limit_pause = false;
                self.runtime.head_moved = false;
                self.runtime.head_rewritten = false;
                self.runtime.status = Status::Stopped;
                tx.execute("UPDATE crew_roles SET status='stopped' WHERE session_id=?1 AND status IN ('running','waiting')",
                    [&self.sid])?;
                tx.execute("UPDATE crew_inbox SET status='cancelled',answered_by='you',answered_at=?2
                    WHERE session_id=?1 AND status IN ('pending','waiting')", params![self.sid, now_ms()])?;
                self.log(&tx, "stopped", None, "Stopped by user", Value::Null)?;
            }
            Command::Answer(text) => {
                ensure!(!text.trim().is_empty(), "empty answer");
                let waiting = self.runtime.waiting.clone().context("crew is not waiting for an answer")?;
                self.runtime.restart_clock();
                if let Waiting::Retry { id, task } = waiting {
                    match text.as_str() {
                        "retry" => {
                            db::status(&tx, &self.sid, task, TaskStatus::Running)?;
                            tx.execute("UPDATE crew_tasks SET tries=0 WHERE session_id=?1 AND id=?2", params![self.sid, task])?;
                            self.runtime.failed_checks.remove(&task);
                        }
                        "skip" => {
                            db::status(&tx, &self.sid, task, TaskStatus::Skipped)?;
                            self.runtime.skip_task(task);
                        }
                        "stop" => {
                            self.runtime.queue.clear();
                            if self.runtime.is_goal_fix(task) { self.runtime.clear_goal_review(); }
                        }
                        _ => bail!("answer retry, skip, or stop"),
                    }
                    self.runtime.waiting = None;
                    self.runtime.status = if text == "stop" { Status::Stopped } else { Status::Running };
                    if text != "stop" {
                        let ord = db::tasks(&tx, &self.sid)?.into_iter().find(|t| t.id == task).map_or(task, |t| t.ord);
                        self.runtime.queue.push_front(Assignment::new("try_limit", Role::Coordinator, Some(task), format!("User chose {text} for task {ord}.")));
                    }
                    db::resolve(&tx, &self.sid, id, "answered", &json!(text), "you")?;
                    self.log(&tx, "answer", None, &text, json!({"question_id":id,"answered_by":"you"}))?;
                    self.checkpoint(&tx)?;
                    tx.commit()?;
                    return Ok(());
                }
                let (id, mut next) = match waiting {
                    Waiting::Question(question) => {
                        self.runtime.question = None;
                        (question.id, question.asking)
                    }
                    Waiting::User { id, continuation } => (id, continuation),
                    Waiting::Permission { .. } => bail!("permission requires allow or deny"),
                    Waiting::Retry { .. } => unreachable!(),
                };
                self.runtime.waiting = None;
                db::resolve(&tx, &self.sid, id, "answered", &json!(text), "you")?;
                next.text = format!("User answer: {text}\nContinue your assignment: {}", next.text);
                next.reason = Some("answer".into());
                next.again = Some(CONTINUE.into());
                self.runtime.queue.push_front(next);
                self.runtime.status = Status::Running;
                self.log(&tx, "answer", None, &text, json!({"question_id":id,"answered_by":"you"}))?;
            }
            Command::Permission(_) | Command::AlwaysPermission => {
                let allowed = !matches!(command, Command::Permission(false));
                let Some(Waiting::Permission { id, request, path, edit, remember_path, remember_read_dir, remember_commands, scope_unknown, .. }) = self.runtime.waiting.clone() else {
                    bail!("crew is not waiting for a permission decision");
                };
                ensure!(!allowed || !scope_unknown, "the agent did not say what it wants to change");
                let active = self.runtime.active.as_mut().context("permission has no active turn")?;
                let role = active.assignment.role;
                enum SessionGrant { Path(PathBuf, FileGrant), ReadDir(PathBuf), Commands }
                let remember = if matches!(command, Command::AlwaysPermission) {
                    if remember_path {
                        let path = path.as_deref().context("no exact file edit to remember")?;
                        let (resolved, target) = permission_path(&self.tracker, &self.paths, role, path)?;
                        let tool = self.drivers.get(&role).and_then(|live| live.driver.edit_tool_id(&request));
                        Some(SessionGrant::Path(resolved, FileGrant::approved(target, active, tool)))
                    } else if let Some(dir) = remember_read_dir {
                        let canonical = std::fs::canonicalize(&dir)?;
                        let home = self.paths.home.canonicalize().unwrap_or_else(|_| self.paths.home.clone());
                        ensure!(canonical.is_dir() && canonical != Path::new("/") && canonical != home,
                            "folder cannot be remembered for reading");
                        Some(SessionGrant::ReadDir(canonical))
                    } else if remember_commands {
                        ensure!(role.access() != Access::ReadOnly, "read-only roles cannot remember shell commands");
                        Some(SessionGrant::Commands)
                    } else {
                        bail!("no exact file edit to remember");
                    }
                } else { None };
                if allowed && let Some(edit) = edit.as_ref() && self.tracker.mode == Changes::Snapshots
                    && let Some(task) = active.assignment.task
                {
                    if let Some(path) = path.as_deref().and_then(|path| edit_path(&self.tracker, &self.paths, role, path).ok()) {
                        let _ = self.tracker.before_edit(task, &path);
                    }
                    if let Some(PatchKind::Move { destination }) = &edit.kind
                        && let Ok(dest) = edit_path(&self.tracker, &self.paths, role, Path::new(destination))
                    {
                        let _ = self.tracker.before_edit(task, &dest);
                    }
                }
                let agent = if let Some(live) = self.drivers.get_mut(&role) {
                    live.driver.answer(request, Answer::Permission(allowed))?;
                    Some(live.agent)
                } else {
                    ensure!(matches!(self.source, DriverSource::Mock(_)), "permission request has no live agent");
                    None
                };
                if allowed { active.granted_path = path.map(|path| self.tracker.cwd.join(path)); }
                self.runtime.waiting = None;
                db::resolve(&tx, &self.sid, id, "answered", &json!(allowed), "you")?;
                tx.execute("UPDATE crew_roles SET status='running' WHERE session_id=?1 AND role=?2",
                    params![self.sid, role.to_string()])?;
                self.runtime.status = Status::Running;
                self.runtime.restart_clock();
                self.log(&tx, "permission_answer", None, if allowed { "Allowed" } else { "Denied" }, json!(id))?;
                if let Some(grant) = remember {
                    self.checkpoint(&tx)?;
                    tx.commit()?;
                    match grant {
                        SessionGrant::Path(path, grant) => {
                            if let Some(agent) = agent { self.allowed_paths.insert((role, agent, path), grant); }
                        }
                        SessionGrant::ReadDir(dir) => {
                            self.allowed_read_dirs.insert(dir);
                        }
                        SessionGrant::Commands => {
                            if let Some(agent) = agent { self.allowed_command_roles.insert((role, agent)); }
                        }
                    }
                    return Ok(());
                }
            }
            Command::Undo(task, path, confirmation) => {
                ensure!(matches!(self.runtime.status, Status::Done | Status::Stopped | Status::Idle), "crew is still working");
                self.tracker.undo(task, path.as_deref(), &confirmation)?;
                let ord = db::tasks(&tx, &self.sid)?.into_iter().find(|t| t.id == task).map_or(task, |t| t.ord);
                db::event(&tx, &self.sid, EventInput { kind: "undo", role: None, task: Some(task), parent: None,
                    text: &format!("Undid task {ord}"), payload: json!(path) })?;
                if undo_pass {
                    interrupt_memory_pass(&tx, &self.sid, &mut self.runtime, &mut self.deltas, "Memory pass interrupted by undo")?;
                }
            }
            Command::Finish(action, confirmation) => {
                ensure!(matches!(self.runtime.status, Status::Done | Status::Stopped | Status::Idle), "crew is still working");
                shutdown_drivers(&mut self.drivers);
                self.tracker.finish(action, confirmation.as_deref())?;
                self.log(&tx, "branch_finished", None, "Crew branch closed", Value::Null)?;
            }
        }
        self.checkpoint(&tx)?;
        tx.commit()?;
        if undo_pass {
            drop(transition);
            self.release_memory_driver();
        }
        Ok(())
    }

    pub fn step(&mut self) -> Result<bool> {
        if self.memory_active() {
            return self.step_memory_pass();
        }
        if matches!(self.runtime.status, Status::Done | Status::Stopped | Status::Idle) {
            self.shutdown_all();
        }
        if self.runtime.status == Status::Waiting && matches!(self.runtime.waiting, Some(Waiting::Permission { .. }))
            && !matches!(self.source, DriverSource::Mock(_))
            && let Some(turn) = &self.runtime.active
            && let Some(live) = self.drivers.get_mut(&turn.assignment.role)
        {
            // Waiting for the user is not a stall: the clock starts again after the answer.
            self.last_activity = None;
            let event = live.driver.poll().unwrap_or_else(|error| Some(DriverEvent::Exited {
                code: None, error: Some(format!("{error:#}")),
            }));
            if let Some(event) = event {
                match &event {
                    DriverEvent::Permission { .. } => {
                        live.deferred_permissions.push_back(event);
                        return Ok(false);
                    }
                    DriverEvent::PermissionCancelled { id } => live.deferred_permissions.retain(|pending|
                        !matches!(pending, DriverEvent::Permission { id: pending_id, .. } if pending_id == id)),
                    DriverEvent::TurnDone { .. } | DriverEvent::Exited { .. } | DriverEvent::RateLimited { .. } => {
                        live.deferred_permissions.clear();
                    }
                    _ => {}
                }
                self.process(event)?;
            }
            return Ok(self.runtime.status == Status::Running);
        }
        if self.runtime.status != Status::Running {
            self.last_activity = None;
            return Ok(false);
        }
        let session_status: String = self.store.conn.query_row("SELECT status FROM sessions WHERE id=?1", [&self.sid], |r| r.get(0))?;
        if session_status != "active" {
            return Ok(false);
        }
        let now = self.now();
        self.runtime.limits.retain(|_, reset| reset.is_none_or(|at| at + RESUME_MARGIN_MS > now));
        if self.runtime.active.is_none() && !self.runtime.queue.is_empty()
            && self.runtime.queue.iter().all(|a| !self.runnable(a)) {
            let tx = self.store.immediate_tx()?;
            self.runtime.status = Status::Paused;
            self.runtime.limit_pause = true;
            self.log(&tx, "paused", None, "Waiting for a rate limit to reset", Value::Null)?;
            self.checkpoint(&tx)?;
            tx.commit()?;
            return Ok(false);
        }
        if self.runtime.active.is_none() && self.runtime.queue.is_empty() {
            self.runtime.status = Status::Done;
            self.shutdown_all();
            self.checkpoint(&self.store.conn)?;
            return Ok(false);
        }
        if let Some(path) = &self.runtime.pending_write {
            self.pause("Fixture write interrupted, inspect the file before proceeding", json!(path))?;
            return Ok(false);
        }
        if let Err(error) = self.tracker.check_head() {
            self.runtime.head_moved = true;
            self.runtime.head_rewritten = self.tracker.head_rewritten();
            self.pause(&error.to_string(), Value::Null)?;
            return Ok(false);
        }
        if self.runtime.active.is_none() && !self.start_turn()? {
            return Ok(self.runtime.status == Status::Running);
        }
        self.before_edits()?;
        let event = match self.poll() {
            Ok(event) => event,
            Err(error) => {
                // A failed driver is not trusted again: the next turn respawns it with a seed.
                if let Some(role) = self.runtime.active.as_ref().map(|t| t.assignment.role) {
                    self.drop_driver(role);
                }
                self.pause(&format!("{}: {error:#}", self.source.label()), Value::Null)?;
                return Ok(false);
            }
        };
        let Some(event) = event else {
            if self.stalled()? {
                let minutes = self.runtime.config.stall_minutes;
                if let Some(role) = self.runtime.active.as_ref().map(|t| t.assignment.role) {
                    self.drop_driver(role);
                }
                self.pause(&format!("Stalled: no agent events for {minutes} min, /resume restarts the role"),
                    json!({"cause":"stall","minutes":minutes}))?;
                return Ok(false);
            }
            // In Phase 2b real drivers may have no event while MCP calls arrive.
            thread::sleep(Duration::from_millis(250));
            return Ok(true);
        };
        self.last_activity = Some(self.now());
        self.process(event)?;
        Ok(true)
    }

    /// Whether the active turn has had no driver event and no frag MCP crew tool call for
    /// `[crew] stall_minutes`, with no tool call open. Waits for the user and rate-limit pauses
    /// never get here: they are not running.
    fn stalled(&mut self) -> Result<bool> {
        let now = self.now();
        let key = self.runtime.active.as_ref().map(|turn| turn.key.clone()).unwrap_or_default();
        let latest: Option<i64> = self.store.conn.query_row("SELECT MAX(id) FROM crew_inbox WHERE session_id=?1 AND turn_id=?2",
            params![self.sid, key], |row| row.get(0))?;
        if latest != self.inbox_seen {
            self.inbox_seen = latest;
            self.last_activity = Some(now);
        }
        if !self.open_tools.is_empty() {
            self.last_activity = Some(now);
            return Ok(false);
        }
        let since = *self.last_activity.get_or_insert(now);
        let minutes = self.runtime.config.stall_minutes;
        Ok(minutes > 0 && now.saturating_sub(since) >= (minutes as i64).saturating_mul(60_000))
    }

    fn memory_active(&self) -> bool {
        self.runtime.active.as_ref().is_some_and(|turn| turn.memory_pass)
    }

    fn step_memory_pass(&mut self) -> Result<bool> {
        if !self.owns_memory_pass {
            self.end_memory_pass("Memory pass interrupted by restart")?;
            return Ok(false);
        }
        match self.poll() {
            Ok(Some(event)) => {
                self.last_activity = Some(self.now());
                self.process(event)?;
            }
            // The only bound on a hung pass: with `stall_minutes = 0` it runs until the agent ends
            // it, or the user pauses, stops, writes to the crew or quits.
            Ok(None) if self.stalled()? => {
                let minutes = self.runtime.config.stall_minutes;
                self.end_memory_pass(&format!("Memory pass stalled: no agent events for {minutes} min"))?;
            }
            Ok(None) => thread::sleep(Duration::from_millis(250)),
            Err(error) => self.end_memory_pass(&format!("Memory pass failed: {error:#}"))?,
        }
        Ok(self.memory_active())
    }

    fn end_memory_pass(&mut self, reason: &str) -> Result<()> {
        let transition = crate::launch::lock_memory_mutation(&self.paths, &self.sid)?;
        let tx = self.store.immediate_tx()?;
        interrupt_memory_pass(&tx, &self.sid, &mut self.runtime, &mut self.deltas, reason)?;
        self.checkpoint(&tx)?;
        tx.commit()?;
        drop(transition);
        self.release_memory_driver();
        Ok(())
    }

    fn release_memory_driver(&mut self) {
        self.owns_memory_pass = false;
        self.memory_lease = None;
        self.shutdown_all();
    }

    pub(super) fn before_edits(&mut self) -> Result<()> {
        let turn = self.runtime.active.as_ref().context("missing active turn")?;
        if !db::has_pending_edit(&self.store.conn, &self.sid, &turn.key)? { return Ok(()); }
        if let Some(live) = self.drivers.get_mut(&turn.assignment.role) { live.resuming = false; }
        let tx = self.store.immediate_tx()?;
        for item in db::inbox(&tx, &self.sid, &turn.key)?.into_iter().filter(|item| item.kind == super::hook::BEFORE_EDIT) {
            let result = (|| {
                let task = turn.assignment.task.context("edit has no task")?;
                let path = item.payload["path"].as_str().context("missing hook path")?;
                let absolute = edit_path(&self.tracker, &self.paths, turn.assignment.role, Path::new(path))?;
                self.tracker.before_edit(task, &absolute)?;
                Ok::<_, anyhow::Error>(absolute)
            })();
            match result {
                Ok(path) => {
                    db::resolve(&tx, &self.sid, item.id, "handled", &Value::Null, "engine")?;
                    db::event(&tx, &self.sid, EventInput { kind: "before_edit", role: Some(turn.assignment.role),
                        task: turn.assignment.task, parent: Some(turn.event_id), text: &path.to_string_lossy(), payload: Value::Null })?;
                }
                Err(error) => db::resolve(&tx, &self.sid, item.id, "rejected", &json!(error.to_string()), "engine")?,
            }
        }
        self.checkpoint(&tx)?;
        tx.commit()?;
        Ok(())
    }

    fn start_turn(&mut self) -> Result<bool> {
        // Trailing edits and messages belong to the closed turn. Process them before
        // another role can accept the task or a new turn starts on the same driver.
        let draining: Vec<_> = self.drivers.iter().filter_map(|(&role, live)| live.draining.is_some().then_some(role)).collect();
        for role in draining {
            let old = self.drivers.remove(&role).context("missing draining driver")?;
            if let Some(old) = self.drain(role, old)? {
                self.drivers.insert(role, old);
            }
            self.drain_user()?;
            if self.runtime.status != Status::Running { return Ok(false); }
            if INTERRUPT.load(Ordering::Relaxed) {
                self.pause("Interrupted by Ctrl-C", Value::Null)?;
                return Ok(false);
            }
        }
        let at = self.runtime.queue.iter().position(|a| self.runnable(a)).context("no turn queued")?;
        let queued = &self.runtime.queue[at];
        let role = queued.role;
        let (spec, raised) = if queued.light || queued.step_up_effort {
            let resolved = if queued.light {
                self.light_spec(role)?.map(|spec| (spec, None))
            } else {
                self.stepped_up_spec(role)?
            };
            let Some((spec, raised)) = resolved else {
                // A catalog probe must not block processing Pause, Stop or Quit.
                thread::sleep(Duration::from_millis(25));
                return Ok(false);
            };
            (Some(spec), raised)
        } else { (None, None) };
        let assignment = self.runtime.queue.remove(at).context("no turn queued")?;
        self.last_activity = None;
        self.open_tools.clear();
        let tx = self.store.immediate_tx()?;
        if let Some((from, to)) = raised {
            let mut text = format!("Executor effort raised from {from} to {to}");
            let mut payload = json!({"role":role,"from":from,"to":to});
            if let Some(id) = assignment.task {
                let ord: i64 = tx.query_row("SELECT ord FROM crew_tasks WHERE session_id=?1 AND id=?2",
                    params![self.sid, id], |row| row.get(0))?;
                text.push_str(&format!(" for task {ord}"));
                payload["task_ord"] = json!(ord);
            }
            db::event(&tx, &self.sid, EventInput {
                kind: "level", role: Some(role), task: assignment.task, parent: None, text: &text, payload,
            })?;
        }
        begin_turn(&tx, &self.sid, &mut self.runtime, assignment, spec, false)?;
        self.checkpoint(&tx)?;
        tx.commit()?;
        Ok(true)
    }

    fn poll(&mut self) -> Result<Option<DriverEvent>> {
        let active = self.runtime.active.as_ref().context("no active turn")?;
        let role = active.assignment.role;
        if self.sent.as_deref() == Some(active.key.as_str()) && let Some(live) = self.drivers.get_mut(&role) {
            if let Some(permission) = live.deferred_permissions.pop_front() { return Ok(Some(permission)); }
            return poll_driver(live);
        }
        let active = active.clone();
        let cursor = self.runtime.cursors.get(&role).copied().unwrap_or(0);
        let own = self.roles.get(&role).cloned().flatten().with_context(|| format!("role {role} is off"))?;
        let spec = active.spec.clone().map_or_else(|| own.clone(), |mut spec| {
            spec.subagents.clone_from(&own.subagents);
            spec
        });
        let mock = matches!(self.source, DriverSource::Mock(_));
        // The same for every turn of a session, the memory pass included: the agent's prompt cache holds.
        let mut prompt = prompts::load(&self.paths.config_dir, role)?;
        if role == Role::Executor {
            prompt.push_str("\n\n");
            prompt.push_str(prompts::executor_handoff(spec.agent));
        }
        // Agent and prompt changes need a fresh seeded session. Model changes can apply in place.
        let mut live = self.drivers.remove(&role);
        if let Some(old) = live.take_if(|l| l.agent != spec.agent || l.prompt != prompt || l.subagents != spec.subagents) {
            let _ = old.driver.shutdown();
        }
        // Past `fresh_context_pct` of its window the role starts this turn in a fresh native session
        // seeded from frag's transcript, as after an agent change. Only here, between turns.
        let prev_task = live.as_ref().and_then(|l| l.task)
            .or_else(|| self.runtime.native.get(&role).and_then(|n| n.task));
        let fresh_codex_tester = role == Role::Tester && spec.agent == AgentKind::Codex
            && active.assignment.task.is_some()
            && prev_task.is_some_and(|prev| Some(prev) != active.assignment.task);
        if fresh_codex_tester {
            self.runtime.native.remove(&role);
            self.runtime.role_context.remove(&role);
            if let Some(old) = live.take() {
                let _ = old.driver.shutdown();
            }
        }
        let pct = self.runtime.config.fresh_context_pct;
        let full = self.runtime.role_context.get(&role).filter(|usage| pct > 0 && !active.memory_pass
            && usage.input.saturating_mul(100) >= usage.window.get().saturating_mul(u64::from(pct)))
            .map(|usage| usage.input.saturating_mul(100) / usage.window.get());
        if full.is_some() {
            self.runtime.native.remove(&role);
        }
        if let Some(used) = full && let Some(old) = live.take() {
            let _ = old.driver.shutdown();
            let (task, parent) = (active.assignment.task, active.event_id);
            db::event(&self.store.conn, &self.sid, EventInput { kind: "fresh_session", role: Some(role), task,
                parent: Some(parent), payload: json!({"context_pct":used}),
                text: &format!("Context at {used}% of the window: this turn starts a fresh session seeded from frag's transcript") })?;
        }
        // Some live processes can apply a permission mode at a turn boundary.
        let writes = matches!(role.access(), Access::Tests | Access::Write);
        if let Some(mut old) = live.take_if(|l| l.access != role.access()) {
            let _ = old.driver.interrupt();
            let _ = old.driver.shutdown();
        }
        let approvals = active.approvals.unwrap_or(self.runtime.approvals);
        if let Some(old) = live.as_mut() && writes && old.approvals != approvals {
            if old.driver.set_approvals(approvals).is_ok() {
                old.approvals = approvals;
            } else if let Some(old) = live.take() {
                let _ = old.driver.shutdown();
            }
        }
        // Agy omits ACP options for defaults, so an existing session would keep its override.
        if spec.agent == AgentKind::Agy
            && let Some(old) = live.take_if(|old| (spec.model.is_empty() && !old.model.is_empty())
                || (spec.effort.is_empty() && !old.effort.is_empty()))
        {
            let _ = old.driver.shutdown();
        }
        if let Some(old) = live.as_mut() && (old.model != spec.model || old.effort != spec.effort) {
            match old.driver.set_model(&spec.model, Some(&spec.effort)) {
                Ok(_) => {
                    if old.model != spec.model { old.reported_model = None; }
                    (old.model, old.effort) = (spec.model.clone(), spec.effort.clone());
                }
                // The live process cannot switch: respawn with a seed.
                Err(_) => if let Some(old) = live.take() { let _ = old.driver.shutdown(); },
            }
        }
        ensure!(mock || !INTERRUPT.load(Ordering::Relaxed), "interrupted before sending a role turn");
        if active.memory_pass && self.memory_lease.is_none() {
            self.memory_lease = Some(crate::launch::lock_memory_pass(&self.paths, &self.sid)?);
        }
        let fresh = live.is_none();
        let mut resume = self.runtime.native.get(&role).filter(|native| !mock && fresh && native.clean && native.agent == spec.agent
            && native.model == spec.model && native.effort.as_ref() == Some(&spec.effort) && native.prompt == hash(&prompt)
            && native.access == Some(role.access()) && native.subagents == spec.subagents
            && native.approvals == writes.then_some(approvals)).map(|native| native.id.clone());
        // From here the session has an open turn: a crash must not resume it.
        if let Some(native) = self.runtime.native.get_mut(&role) { native.clean = false; }
        loop {
            match self.send_turn(&active, &spec, &prompt, live.take(), resume.as_deref(), cursor) {
                Ok(sent) => { live = Some(sent); break; }
                // The agent no longer has the session, or cannot continue it: start one from frag's transcript.
                Err(_) if resume.is_some() && self.sent.as_deref() != Some(&active.key) && !INTERRUPT.load(Ordering::Relaxed)
                    && !db::has_turn_calls(&self.store.conn, &self.sid, &active.key)? => resume = None,
                Err(error) => return Err(error),
            }
        }
        let mut live = live.context("no driver for the turn")?;
        // Only a script replays: a real agent keeps its own turn state.
        if mock {
            for _ in 0..active.consumed {
                ensure!(live.driver.skip_fixture_event()?, "saved mock cursor exceeds turn length");
            }
        }
        self.drivers.insert(role, live);
        poll_driver(self.drivers.get_mut(&role).context("no driver for the turn")?)
    }

    /// Sends the turn to the role's live process, or to a new one that continues the native session
    /// `resume` or starts from a seed.
    fn send_turn(&mut self, active: &Turn, spec: &RoleConfig, prompt: &str, live: Option<Live>,
                 resume: Option<&str>, cursor: usize) -> Result<Live> {
        let role = active.assignment.role;
        let mock = matches!(self.source, DriverSource::Mock(_));
        let fresh = live.is_none();
        // The session has nothing yet. Its earlier knowledge comes from frag's transcript.
        let blank = fresh && resume.is_none();
        // A mock may resume by skipping events whose effects were already checkpointed.
        let started = fresh && (!mock || active.consumed == 0);
        if blank {
            self.runtime.seen.remove(&role);
            self.runtime.native.remove(&role);
            if started { self.runtime.role_context.remove(&role); }
        }
        let driver_id = live.as_ref().and_then(|live| live.id.clone())
            .or_else(|| (!mock).then(|| uuid::Uuid::new_v4().to_string()));
        if !mock {
            // Publish the launch binding before an agent can start or reuse its MCP connection.
            self.runtime.active.as_mut().context("no active turn")?.driver_id.clone_from(&driver_id);
        }
        self.checkpoint(&self.store.conn)?;
        let native_id = resume.map(str::to_owned).or_else(||
            live.as_ref().and_then(|live| live.driver.native_id().map(str::to_owned)));
        let newest: i64 = self.store.conn.query_row("SELECT COALESCE(MAX(id),0) FROM crew_events WHERE session_id=?1",
            [&self.sid], |r| r.get(0))?;
        let text = self.turn_text(active, blank, spec.agent)?;
        let images = if active.memory_pass { Vec::new() } else {
            let since = self.runtime.seen.get(&role).map_or(0, |seen| seen.event);
            let mut query = self.store.conn.prepare_cached("SELECT json_extract(payload_json,'$.images')
                FROM crew_events WHERE session_id=?1 AND kind='user' AND id>=?2 AND id>?3
                AND json_type(payload_json,'$.images')='array' ORDER BY id")?;
            let records = query.query_map(params![self.sid, self.runtime.goal_event, since], |row| row.get::<_, String>(0))?;
            let mut paths = Vec::new();
            for record in records {
                for image in serde_json::from_str::<Vec<Image>>(&record?)? {
                    paths.push(image.path(&self.paths, &self.sid)?);
                }
            }
            if paths.len() > images::MAX_IMAGES { paths.drain(..paths.len() - images::MAX_IMAGES); }
            paths
        };
        let approvals = active.approvals.unwrap_or(self.runtime.approvals);
        let mut live = match live {
            Some(live) => live,
            None => Live {
                driver: match &self.source {
                    DriverSource::Mock(script) => Box::new(MockDriver::from_script(script, role, cursor)),
                    DriverSource::Real(factory) => {
                        let frag_session: String = self.store.conn.query_row(
                            "SELECT role_session_id FROM crew_roles WHERE session_id=?1 AND role=?2",
                            params![self.sid, role.to_string()], |r| r.get(0))?;
                        factory.build(role, spec, approvals, &BuildContext {
                            paths: &self.paths, cwd: &self.tracker.cwd, crew: &self.sid,
                            frag_session: &frag_session, instructions: prompt, resume,
                            driver_id: driver_id.as_deref().context("missing live driver ID")?,
                        })?
                    }
                },
                id: driver_id, agent: spec.agent, model: spec.model.clone(), reported_model: None, effort: spec.effort.clone(),
                approvals, access: role.access(), prompt: prompt.into(), draining: None, subagents: spec.subagents.clone(),
                deferred_permissions: VecDeque::new(), resuming: resume.is_some(), task: active.assignment.task,
            },
        };
        live.task = active.assignment.task;
        if let Err(error) = live.driver.send(TurnInput { role, text, images, output_schema: None, native_id }) {
            let _ = live.driver.shutdown();
            return Err(error);
        }
        self.sent = Some(active.key.clone());
        let seen = self.runtime.seen.entry(role).or_default();
        seen.event = newest;
        seen.tasks.extend(active.assignment.task);
        seen.instruction = Some((active.assignment.task, hash(&active.assignment.text)));
        let tx = self.store.conn.unchecked_transaction()?;
        if let Some(model) = &live.reported_model { self.log(&tx, "role_model", Some(active), "", json!({"model":model}))?; }
        if blank && started {
            self.log(&tx, "driver_start", Some(active), "", Value::Null)?;
            tx.execute("UPDATE crew_roles SET native_id=NULL WHERE session_id=?1 AND role=?2",
                params![self.sid, role.to_string()])?;
        }
        self.checkpoint(&tx)?;
        tx.commit()?;
        Ok(live)
    }

    /// What a turn says: the changing crew card, the handoff of its role and, for a blank session, a seed.
    fn turn_text(&self, active: &Turn, blank: bool, agent: AgentKind) -> Result<String> {
        let assignment = &active.assignment;
        if active.memory_pass { return Ok(assignment.text.clone()); }
        let (db, role) = (&self.store.conn, assignment.role);
        let tasks = db::tasks(db, &self.sid)?;
        let seen = self.runtime.seen.get(&role).cloned().unwrap_or_default();
        let events = db::events_after(db, &self.sid, seen.event.max(self.runtime.goal_event.saturating_sub(1)))?;
        let mut reports = db::reports(db, &self.sid)?;
        reports.retain(|report| report.event > seen.event && (blank || report.role != role));
        let known = assignment.message.is_some_and(|id| id <= seen.event);
        let context = self.runtime.context.as_str();
        let from_user = events.iter().find(|event| assignment.message == Some(event.id))
            .and_then(|event| db::user_words(event, context)) == Some(assignment.text.as_str());
        let instruction = match &assignment.again {
            Some(again) if !blank => again,
            _ if known => "Continue with the user's queued message already in this session.",
            _ if assignment.message.is_none() && seen.instruction.as_ref().is_some_and(|(task, text)|
                *task == assignment.task && *text == hash(&assignment.text)) =>
                "Continue with the assignment already in this session.",
            _ if blank && !context.is_empty() && assignment.text.starts_with("Continue the earlier session ")
                && assignment.text.ends_with(context) =>
                assignment.text[..assignment.text.len() - context.len()].trim_end(),
            _ => &assignment.text,
        };
        // A seed includes a goal on its task card. Keep the verbatim event instead
        // whenever that card would shorten it or it is the current assignment.
        let goal = self.runtime.goal.as_str();
        let in_handoff = events.iter().any(|e| e.id == self.runtime.goal_event && db::user_words(e, context) == Some(goal));
        let show_goal = blank && (!in_handoff || (assignment.message != Some(self.runtime.goal_event) && goal.len() <= 650));
        let card = prompts::card(&self.sid, show_goal.then_some(goal), &tasks, assignment.task, &self.tracker);
        let skip_seed = blank && role == Role::Tester && agent == AgentKind::Codex
            && active.assignment.task.is_some_and(|task_id| {
                !db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM crew_events WHERE session_id=?1 AND kind='turn' AND role='tester' AND task_id=?2 AND id<?3)",
                    params![self.sid, task_id, active.event_id], |row| row.get::<_, bool>(0),
                ).unwrap_or(false)
            });
        let seed = if blank && !skip_seed {
            transcript::seed(db, &self.sid, role, &active.key, &card, &self.runtime.decisions, transcript::SEED_BUDGET.min(10_000))?
        } else { None };
        let seeded_goal = show_goal && seed.as_ref().is_some_and(|text| text.contains(&format!("\nGoal: {goal}\n")));
        let card = if show_goal && in_handoff && seed.is_none() {
            prompts::card(&self.sid, None, &tasks, assignment.task, &self.tracker)
        } else { card };
        let messages = events.iter().filter_map(|event| {
            let steered = !blank && event.payload["live"] == true && event.payload["role"] == json!(role);
            if seeded_goal && event.id == self.runtime.goal_event { return None; }
            if steered || from_user && assignment.message == Some(event.id) { return None; }
            db::user_words(event, context).map(str::to_owned)
        }).collect();
        let handoff = prompts::Handoff {
            assignment: instruction, from_user, messages,
            answers: self.answers(role, &events, blank, instruction)?,
            level: assignment.task.map(|id| self.runtime.levels.get(&id).copied().unwrap_or(Level::Normal)).or(assignment.level),
            memory: if role == Role::Planner && (seen.event == 0 || seen.event < self.runtime.goal_event) { self.memory_hits(instruction) } else { Vec::new() },
            tasks: &tasks, task: assignment.task,
            new_task: assignment.task.is_some_and(|id| !seen.tasks.contains(&id)),
            reports: reports.iter().collect(),
        };
        let background = if blank && role == Role::Coordinator && !context.is_empty() {
            format!("Background from the earlier session this crew continues:\n{}\n\n",
                prompts::cut(context, 11_900, "history_show with the earlier session ID").unwrap_or_default())
        } else { String::new() };
        let card = if blank || role == Role::Coordinator { format!("{card}\n\n") } else { String::new() };
        let limit = prompts::TURN_LIMIT.saturating_sub(seed.as_ref().unwrap_or(&card).chars().count()
            + background.chars().count());
        let body = handoff.text(role, limit);
        let text = match seed {
            Some(seed) => format!("{background}{seed}{body}"),
            None if role == Role::Coordinator => format!("{background}{card}{body}"),
            None if blank => format!("{body}\n\n{}", card.trim_end()),
            None => body,
        };
        Ok(text)
    }

    /// Answers and decisions in `events`, with the question unless the role asked it itself.
    fn answers(&self, role: Role, events: &[super::model::Event], blank: bool, instruction: &str) -> Result<Vec<String>> {
        let mut answers = Vec::new();
        for event in events {
            if event.kind != "answer" {
                if matches!(event.kind.as_str(), "assumption_requested" | "handback") {
                    answers.push(format!("Decision: {}", event.text));
                }
                continue;
            }
            let question: Option<(String, Option<String>)> = self.store.conn.query_row("SELECT text,role FROM crew_events
                WHERE session_id=?1 AND kind IN ('question','ask_user')
                  AND (json_extract(payload_json,'$.question_id')=?2 OR json_extract(payload_json,'$')=?2) ORDER BY id LIMIT 1",
                params![self.sid, event.payload["question_id"].as_i64()], |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
            let by = if event.payload["answered_by"] == "coordinator" { "Coordinator" } else { "User" };
            if !blank && by == "Coordinator" && role == Role::Coordinator { continue; }
            let already_in_instruction = instruction.starts_with(&format!("{by} answer: {}\n", event.text));
            if already_in_instruction && !blank { continue; }
            answers.push(match question {
                Some((question, _)) if already_in_instruction => format!("- Question: {question}"),
                Some((question, asker)) if blank || asker.as_deref() != Some(role.to_string().as_str()) =>
                    format!("- Question: {question}\n  {by}: {}", event.text),
                _ if already_in_instruction => continue,
                _ => format!("- {by}: {}", event.text),
            });
        }
        Ok(answers)
    }

    /// Shared memory for the goal. A plan does not wait for it: an index error leaves it out.
    fn memory_hits(&self, instruction: &str) -> Vec<String> {
        use crate::memory::index::{self, QueryOpts};
        let query = format!("{}\n{instruction}", self.runtime.goal);
        crate::config::Config::load(&self.paths).and_then(|mut cfg| {
            // Words only: no embedding request for a handoff.
            cfg.memory.embeddings = Default::default();
            index::query(&self.store, &self.paths, &cfg, &QueryOpts { query: prompts::short(&query, 1_000),
                cwd: Some(self.tracker.cwd.clone()), workspace: "personal".into(), limit: 5, log_access: false, ..QueryOpts::default() })
        }).map(|hits| hits.iter().map(|hit| format!("- {} ({}): {}", hit.title, hit.id,
            prompts::short(if hit.description.is_empty() { &hit.snippet } else { &hit.description }, 400))).collect()).unwrap_or_default()
    }

    /// The agent and model a role's turn runs on now; `light` takes the Coordinator's.
    fn role_spec(&self, role: Role, light: bool) -> Option<RoleConfig> {
        let own = self.roles.get(&role).cloned().flatten()?;
        if !light { return Some(own); }
        let coordinator = self.roles.get(&Role::Coordinator).cloned().flatten()?;
        Some(RoleConfig { subagents: own.subagents, ..coordinator })
    }

    /// Outer None means the probe is pending. A missing model or unavailable catalog gives Some(None).
    fn catalog_model(&mut self, agent: AgentKind, model_id: &str) -> Option<Option<&crate::live::ModelInfo>> {
        use std::sync::mpsc::TryRecvError;
        if !self.catalogs.contains_key(&agent) && let DriverSource::Real(factory) = &self.source {
            let query = self.catalog_queries.entry(agent).or_insert_with(|| factory.models(&self.paths, agent));
            let models = match query.try_recv() {
                Ok(models) => models,
                Err(TryRecvError::Disconnected) => Vec::new(),
                Err(TryRecvError::Empty) => return None,
            };
            self.catalog_queries.remove(&agent);
            self.catalogs.insert(agent, models);
        }
        Some(self.catalogs.get(&agent).into_iter().flatten().find(|model| {
            if model_id.is_empty() || agent == AgentKind::Claude && model_id == "default" { model.default }
            else { model.id == model_id || model.resolved == model_id }
        }))
    }

    fn stepped_up_spec(&mut self, role: Role) -> Result<Option<RoutedSpec>> {
        let mut own = self.role_spec(role, false).with_context(|| format!("role {role} is off"))?;
        let Some(model) = self.catalog_model(own.agent, &own.model) else { return Ok(None) };
        let raised = model.and_then(|model| {
            let current = if own.effort.is_empty() { model.default_effort.as_deref() } else { Some(own.effort.as_str()) }?;
            let idx = model.efforts.iter().position(|effort| effort == current)?;
            let next = model.efforts.get(idx + 1)?;
            (next != current).then(|| (current.to_owned(), next.clone()))
        });
        if let Some((_, next)) = &raised { own.effort.clone_from(next); }
        Ok(Some((own, raised)))
    }

    /// `role_spec` of simple work at the lowest effort the agent offers for the model. Without a
    /// catalog the Coordinator's effort stays.
    fn light_spec(&mut self, role: Role) -> Result<Option<RoleConfig>> {
        let mut spec = self.role_spec(role, true).with_context(|| format!("role {role} is off"))?;
        let Some(model) = self.catalog_model(spec.agent, &spec.model) else { return Ok(None) };
        // Catalogs list efforts from the lowest up.
        if let Some(model) = model { spec.effort = model.efforts.first().cloned().unwrap_or_default(); }
        Ok(Some(spec))
    }

    /// Reads a driver to the end of a turn the engine closed early, recording what it still says in
    /// that turn's transcript. A driver that does not finish in time, exits or is interrupted is
    /// shut down.
    fn drain(&mut self, role: Role, mut old: Live) -> Result<Option<Live>> {
        let closed = old.draining.take().context("missing closed turn")?;
        for event in old.deferred_permissions.drain(..) {
            if let DriverEvent::Permission { id, .. } = event {
                // The native driver may already have cancelled this request.
                let _ = old.driver.answer(id, Answer::Permission(false));
            }
        }
        let db = &self.store.conn;
        let sid = &self.sid;
        let paths = &self.paths;
        let tracker = &mut self.tracker;
        let mut observe = |event: &DriverEvent| -> Result<()> {
            observe_file_grants(&mut self.allowed_paths, tracker, paths, role, old.agent, closed.event_id, event);
            if let DriverEvent::ContextUsage(usage) = event {
                update_context(&mut self.runtime.role_context, role, *usage);
            }
            if let DriverEvent::Usage { input, cache_read, output } = event {
                // Late reports are deltas with the same parent as the closing report.
                let tx = db.unchecked_transaction()?;
                add_usage(&tx, sid, &mut self.runtime, role, input.unwrap_or(0), output.unwrap_or(0))?;
                log_turn_usage(&tx, sid, role, closed.task, closed.event_id,
                    TurnUsage { input: *input, cache_read: *cache_read, output: *output })?;
                tx.commit()?;
            }
            if let (Some(task), DriverEvent::FileChange { path, kind, patch, .. }) = (closed.task, event) {
                let result = track_edit(tracker, paths, role, task, path, kind.as_ref(), patch.as_deref());
                db::event(db, sid, EventInput {
                    kind: if result.is_ok() { "file_change" } else { "untracked_edit" },
                    role: Some(role), task: Some(task), parent: Some(closed.event_id), text: path,
                    payload: result.err().map_or(Value::Null, |error| json!(error.to_string())),
                })?;
            }
            if let DriverEvent::Cost { usd } = event {
                db::event(db, sid, EventInput { kind: "cost", role: Some(role), task: closed.task,
                    parent: Some(closed.event_id), text: "", payload: json!({"usd":usd}) })?;
            }
            if let DriverEvent::Message(text) = event {
                db::event(db, sid, EventInput { kind: "message", role: Some(role), task: closed.task,
                    parent: Some(closed.event_id), text, payload: Value::Null })?;
            }
            Ok(())
        };
        let clean = drain_driver(db, sid, role, old.driver.as_mut(), &closed.key, &|| {
            Ok(INTERRUPT.load(Ordering::Relaxed) || db::has_drain_interrupt(db, sid)?)
        }, &mut observe)?;
        if clean && !matches!(self.source, DriverSource::Mock(_)) { keep_native(&mut self.runtime, role, &old, true); }
        self.checkpoint(&self.store.conn)?;
        if clean { return Ok(Some(old)); }
        let _ = old.driver.interrupt();
        let _ = old.driver.shutdown();
        Ok(None)
    }

    fn drop_driver(&mut self, role: Role) {
        // Open tool calls belong to the active turn: only dropping its driver ends them.
        if self.runtime.active.as_ref().is_some_and(|turn| turn.assignment.role == role) {
            self.open_tools.clear();
        }
        if let Some(live) = self.drivers.remove(&role) { live.shutdown(); }
    }

    fn shutdown_all(&mut self) { shutdown_drivers(&mut self.drivers); }

    fn pause(&mut self, reason: &str, payload: Value) -> Result<()> {
        if self.memory_active() {
            return self.end_memory_pass(&format!("Memory pass failed: {reason}"));
        }
        self.last_activity = None;
        let tx = self.store.immediate_tx()?;
        self.runtime.status = Status::Paused;
        self.runtime.limit_pause = false;
        flush_messages(&tx, &self.sid, self.runtime.active.as_ref(), &mut self.deltas)?;
        self.log(&tx, "paused", self.runtime.active.as_ref(), reason, payload)?;
        self.checkpoint(&tx)?;
        tx.commit()?;
        Ok(())
    }

    fn process(&mut self, event: DriverEvent) -> Result<()> {
        if let Some(turn) = self.runtime.active.as_ref()
            && let Some(live) = self.drivers.get_mut(&turn.assignment.role).filter(|live| live.resuming)
        {
            match &event {
                // The agent refused its own old session: the same turn starts again from a seed.
                DriverEvent::Exited { .. } if !INTERRUPT.load(Ordering::Relaxed)
                    && !turn.memory_pass && !db::has_turn_calls(&self.store.conn, &self.sid, &turn.key)? =>
                {
                    self.runtime.native.remove(&turn.assignment.role);
                    self.drop_driver(turn.assignment.role);
                    self.sent = None;
                    return self.checkpoint(&self.store.conn);
                }
                DriverEvent::Ready { .. } | DriverEvent::Usage { .. } | DriverEvent::ContextUsage(_) | DriverEvent::Cost { .. } => {}
                _ => live.resuming = false,
            }
        }
        let mut turn = self.runtime.active.clone().context("event without a turn")?;
        turn.consumed += 1;
        if turn.memory_pass {
            match &event {
                DriverEvent::RateLimited { .. } => return self.end_memory_pass("Memory pass rate limited"),
                DriverEvent::Exited { error, .. } => return self.end_memory_pass(&format!("Memory pass failed: {}",
                    error.as_deref().unwrap_or("Coordinator exited"))),
                DriverEvent::Question { .. } => return self.end_memory_pass("Memory pass ended on a native question"),
                DriverEvent::MockWrite { .. } => return self.end_memory_pass("Memory pass attempted a file edit"),
                _ => {}
            }
        }
        if let DriverEvent::MockWrite { path, text } = &event {
            return self.write_fixture(turn, path, text);
        }
        let transition = turn.memory_pass.then(|| crate::launch::lock_memory_mutation(&self.paths, &self.sid)).transpose()?;
        let tx = self.store.immediate_tx()?;
        let role = turn.assignment.role;
        let closed = Draining { key: turn.key.clone(), task: turn.assignment.task, event_id: turn.event_id };
        let mut terminal = false;
        let mut limited = false;
        let exited = matches!(event, DriverEvent::Exited { .. });
        let streamed = transcript::buffered(&tx, &self.sid, role, &turn.key, &event, &mut self.deltas)?;
        if let Some(text) = self.deltas.event_text(&event, streamed) {
            self.log(&tx, "message", Some(&turn), &text, Value::Null)?;
        }
        if let Some(live) = self.drivers.get(&role) {
            observe_file_grants(&mut self.allowed_paths, &self.tracker, &self.paths, role, live.agent, turn.event_id, &event);
        }
        match &event {
            DriverEvent::Ready { native_id, model } => {
                if model != "mock" && !model.is_empty() && let Some(live) = self.drivers.get_mut(&role) {
                    live.reported_model = Some(model.clone());
                    self.log(&tx, "role_model", Some(&turn), "", json!({"model":model}))?;
                }
                let native_id = self.drivers.get(&role).and_then(|live| live.driver.native_id()).unwrap_or(native_id);
                tx.execute("UPDATE crew_roles SET native_id=?3 WHERE session_id=?1 AND role=?2",
                    params![self.sid, role.to_string(), native_id])?;
                if !native_id.is_empty() && let Some(agent) = self.drivers.get(&role).map(|live| live.agent) {
                    crate::store::record_crew_native(&tx, agent, native_id, &self.sid, &role.to_string())?;
                }
            }
            DriverEvent::Usage { input, cache_read, output } => {
                let usage = TurnUsage { input: *input, cache_read: *cache_read, output: *output };
                add_usage(&tx, &self.sid, &mut self.runtime, role, input.unwrap_or(0), output.unwrap_or(0))?;
                turn.usage.merge(usage);
            }
            DriverEvent::ContextUsage(usage) => update_context(&mut self.runtime.role_context, role, *usage),
            DriverEvent::Cost { usd } => { self.log(&tx, "cost", Some(&turn), "", json!({"usd":usd}))?; }
            DriverEvent::ToolCall { name, arguments } => {
                let result = if turn.memory_pass { Err(anyhow::anyhow!("crew tools are unavailable during the memory pass")) }
                    else { tools::call_active(&tx, &self.sid, role, &turn.key, name, arguments) };
                match result {
                    Ok(_) => terminal = name == "crew_ask",
                    Err(error) => {
                        self.log(&tx, "tool_rejected", Some(&turn), &error.to_string(), json!(name))?;
                    }
                }
            }
            DriverEvent::Question { text, options, .. } => {
                let args = json!({"question":text,"options":options,"scope":"sensitive"});
                tools::validate(role, "crew_ask", &args)?;
                db::enqueue(&tx, &self.sid, role, &turn.key, "crew_ask", &args)?;
                terminal = true;
            }
            // The role switched agent or model during this turn: the old process's limit is not the new one's.
            DriverEvent::RateLimited { .. } if self.drivers.get(&role).is_some_and(|live| self.role_spec(role, turn.assignment.light)
                .is_none_or(|spec| spec.agent != live.agent || spec.model != live.model)) => {
                self.runtime.queue.push_front(turn.assignment.clone());
                limited = true;
                self.log(&tx, "rate_limit", Some(&turn), &format!("{role}'s previous agent hit its rate limit: the next turn uses the new one"),
                    json!({"role":role,"resets_at":null}))?;
            }
            DriverEvent::RateLimited { resets_at } => {
                // Only this role waits: its assignment goes back first, other roles keep their work.
                // A reset in the past (or inside the margin) still waits: backoff, then give up.
                let hits = { let hits = self.runtime.limit_hits.entry(role).or_insert(0); *hits += 1; *hits };
                let floor = self.now() + limit_backoff_ms(hits) - RESUME_MARGIN_MS;
                let reset = resets_at.map(reset_ms).filter(|_| hits <= LIMIT_MAX_HITS).map(|at| at.max(floor));
                self.runtime.limits.insert(role, reset);
                self.runtime.queue.push_front(turn.assignment.clone());
                limited = true;
                if self.runtime.queue.iter().all(|a| !runnable(&self.runtime, a)) {
                    self.runtime.status = Status::Paused;
                    self.runtime.limit_pause = true;
                }
                let text = match reset {
                    Some(at) => format!("{role} rate limited until {}", clock_text(at)),
                    None if hits > LIMIT_MAX_HITS => format!("{role} hit its rate limit {hits} times in a row, reset time unknown: resume it yourself or switch its agent (/agent)"),
                    None => format!("{role} rate limited, reset time unknown: resume it yourself or switch its agent (/agent)"),
                };
                self.log(&tx, "rate_limit", Some(&turn), &text, json!({"role":role,"resets_at":reset}))?;
            }
            DriverEvent::Exited { code, error } => {
                self.runtime.status = Status::Paused;
                self.runtime.queue.push_front(turn.assignment.clone());
                self.log(&tx, "driver_exit", Some(&turn), error.as_deref().unwrap_or("Role exited"), json!(code))?;
            }
            DriverEvent::Permission { id, description, path, edit, scope_unknown, kind } => {
                let deny = turn.memory_pass
                    || role.access() == Access::ToolsOnly
                    || (role.access() == Access::ReadOnly && edit.is_some());
                if deny {
                    if let Some(live) = self.drivers.get_mut(&role) {
                        live.driver.answer(id.clone(), Answer::Permission(false))?;
                    }
                    self.log(&tx, "permission_denied", Some(&turn), description, Value::Null)?;
                } else if turn.approvals == Some(Approvals::Bypass) {
                    if let Some(edit) = edit.as_ref() && self.tracker.mode == Changes::Snapshots
                        && let Some(task) = turn.assignment.task
                    {
                        if let Some(resolved) = path.as_deref()
                            .and_then(|path| edit_path(&self.tracker, &self.paths, role, Path::new(path)).ok())
                        {
                            let _ = self.tracker.before_edit(task, &resolved);
                        }
                        if let Some(PatchKind::Move { destination }) = &edit.kind
                            && let Ok(dest) = edit_path(&self.tracker, &self.paths, role, Path::new(destination))
                        {
                            let _ = self.tracker.before_edit(task, &dest);
                        }
                    }
                    if let Some(live) = self.drivers.get_mut(&role) {
                        live.driver.answer(id.clone(), Answer::Permission(true))?;
                    }
                    if let Some(path) = path {
                        turn.granted_path = Some(self.tracker.cwd.join(path));
                    }
                    self.log(&tx, "permission_bypassed", Some(&turn),
                        &format!("Allowed by bypass · {description}"), Value::Null)?;
                } else {
                    let exact = path.as_deref().filter(|_| edit.is_some())
                        .and_then(|path| permission_path(&self.tracker, &self.paths, role, Path::new(path)).ok());
                    let remember_path = !scope_unknown && exact.is_some() && edit.as_ref()
                        .is_some_and(|edit| matches!(edit.kind, Some(PatchKind::Add | PatchKind::Update)));
                    let read_target = (!scope_unknown && edit.is_none() && *kind == Some(PermissionKind::Read))
                        .then(|| path.as_deref().and_then(|path| read_target_and_dir(&self.tracker, &self.paths, Path::new(path)).ok()))
                        .flatten();
                    let remember_read_dir = read_target.as_ref().map(|(_, dir)| dir.clone());
                    let remember_commands = role.access() != Access::ReadOnly
                        && !scope_unknown && edit.is_none() && *kind == Some(PermissionKind::Command);
                    let tracked = exact.as_ref().zip(turn.assignment.task)
                        .is_some_and(|((path, _), task)| self.tracker.has_snapshot_baseline(task, path));
                    let mut granted = false;
                    if remember_path && let Some(live) = self.drivers.get_mut(&role)
                        && let Some((resolved, target)) = &exact && let Some(requested) = path.as_deref()
                    {
                        let key = (role, live.agent, resolved.clone());
                        if let Some(grant) = self.allowed_paths.get_mut(&key) && grant.target == *target {
                            if self.tracker.mode == Changes::Snapshots && let Some(task) = turn.assignment.task {
                                let _ = self.tracker.before_edit(task, resolved);
                            }
                            if permission_path(&self.tracker, &self.paths, role, Path::new(requested))
                                .is_ok_and(|(path, current)| path == *resolved && current == *target)
                            {
                                let tool = live.driver.edit_tool_id(id).map(str::to_owned);
                                live.driver.answer(id.clone(), Answer::Permission(true))?;
                                turn.granted_path = Some(resolved.clone());
                                if grant.turn != turn.event_id {
                                    grant.turn = turn.event_id;
                                    grant.pending.clear();
                                }
                                grant.pending.insert(tool);
                                self.log(&tx, "permission_remembered", Some(&turn),
                                    &format!("Allowed by remembered path · {}", resolved.display()), json!(resolved))?;
                                granted = true;
                            } else {
                                self.allowed_paths.remove(&key);
                            }
                        } else {
                            self.allowed_paths.remove(&key);
                        }
                    }
                    if !granted && let Some((resolved, _)) = &read_target
                        && self.allowed_read_dirs.iter().any(|dir| resolved.starts_with(dir))
                        && let Some(live) = self.drivers.get_mut(&role)
                    {
                        live.driver.answer(id.clone(), Answer::Permission(true))?;
                        self.log(&tx, "permission_remembered", Some(&turn),
                            &format!("Allowed by session read folder · {}", resolved.display()), json!(resolved))?;
                        granted = true;
                    }
                    if !granted && remember_commands
                        && let Some(live) = self.drivers.get_mut(&role)
                        && self.allowed_command_roles.contains(&(role, live.agent))
                    {
                        live.driver.answer(id.clone(), Answer::Permission(true))?;
                        let first = description.lines().next().unwrap_or(description).trim();
                        self.log(&tx, "permission_remembered", Some(&turn),
                            &format!("Allowed by session commands · {first}"), Value::Null)?;
                        granted = true;
                    }
                    if !granted {
                        let path = if matches!(self.source, DriverSource::Mock(_)) && edit.is_none() && *kind != Some(PermissionKind::Read) && path.is_some() {
                            Some(write_path(&self.tracker, &self.paths, &turn, path.as_deref().unwrap_or_default())?)
                        } else {
                            path.as_ref().map(PathBuf::from)
                        };
                        let key = db::enqueue(&tx, &self.sid, role, &turn.key, "permission", &json!({"description":description,"path":path}))?;
                        self.runtime.waiting = Some(Waiting::Permission { id: key, request: id.clone(), path,
                            description: Some(description.clone()), edit: edit.clone(), tracked, remember_path,
                            remember_read_dir, remember_commands, scope_unknown: *scope_unknown });
                        self.runtime.status = Status::Waiting;
                        tx.execute("UPDATE crew_roles SET status='waiting' WHERE session_id=?1 AND role=?2",
                            params![self.sid, role.to_string()])?;
                        self.log(&tx, "permission", Some(&turn), description, json!(key))?;
                    }
                }
            }
            DriverEvent::PermissionCancelled { .. } => {}
            DriverEvent::TurnDone { .. } => {
                self.runtime.limit_hits.remove(&role);
                terminal = true;
            }
            DriverEvent::FileChange { path, patch, kind, .. } => {
                if matches!(self.source, DriverSource::Mock(_)) {
                    // A fixture cannot claim a write that was never authorized or seen.
                    let task = turn.assignment.task.context("edit has no task")?;
                    let path = write_path(&self.tracker, &self.paths, &turn, path)?;
                    ensure!(self.tracker.tasks.get(&task).is_some_and(|t| t.edited.contains(&path)), "untracked fixture edit");
                } else if let Some(task) = turn.assignment.task {
                    let result = track_edit(&mut self.tracker, &self.paths, role, task, path, kind.as_ref(), patch.as_deref());
                    if let Err(error) = result {
                        self.log(&tx, "untracked_edit", Some(&turn), &error.to_string(), json!(path))?;
                    }
                }
                self.log(&tx, "file_change", Some(&turn), path, Value::Null)?;
            }
            DriverEvent::TextDelta(_) | DriverEvent::Message(_) => {}
            DriverEvent::Thinking(text) => {
                self.log(&tx, "thinking", Some(&turn), &prompts::short(text, 4_000), Value::Null)?;
            }
            DriverEvent::ToolStart { id, name, .. } | DriverEvent::SubagentStart { id, parent: _, name, model: _ } => {
                let (parent, summary, kind) = match &event {
                    DriverEvent::ToolStart { parent, summary, .. } => (parent.as_deref(), summary.as_str(), "tool_start"),
                    DriverEvent::SubagentStart { parent, .. } => (Some(parent.as_str()), "", "subagent_start"),
                    _ => unreachable!(),
                };
                ensure!(role != Role::Coordinator || !matches!(self.source, DriverSource::Mock(_)), "coordinator cannot run external tools or subagents");
                let mut payload = json!({"id":id,"name":name});
                if name == "fileChange" && let Ok(Value::Array(changes)) = serde_json::from_str(summary) {
                    let mut remaining = 32_000usize;
                    payload["files"] = Value::Array(changes.iter().filter_map(|change| {
                        let path = change["path"].as_str()?;
                        let diff = change["diff"].as_str().unwrap_or_default();
                        let (added, removed) = super::driver::patch_counts(diff);
                        let detail = if remaining < 3 { String::new() } else { prompts::short(diff, remaining.min(8_000)) };
                        remaining -= detail.len();
                        Some(json!({"path":path,"added":added,"removed":removed,"diff":detail}))
                    }).collect());
                }
                let event_id = db::event(&tx, &self.sid, EventInput { kind, role: Some(role), task: turn.assignment.task,
                    parent: parent.and_then(|id| turn.tools.get(id).copied()).or(Some(turn.event_id)),
                    text: &prompts::short(summary, 4_000), payload })?;
                turn.tools.insert(id.clone(), event_id);
                self.open_tools.insert(id.clone());
            }
            DriverEvent::ToolOutputDelta { id, text } => {
                db::event(&tx, &self.sid, EventInput { kind: "tool_output", role: Some(role), task: turn.assignment.task,
                    parent: turn.tools.get(id).copied().or(Some(turn.event_id)),
                    text: &prompts::short(text, 4_000), payload: json!({"id":id}) })?;
            }
            DriverEvent::ToolEnd { id, summary, .. } | DriverEvent::SubagentEnd { id, summary, .. } => {
                ensure!(role != Role::Coordinator || !matches!(self.source, DriverSource::Mock(_)), "coordinator cannot run external tools or subagents");
                self.open_tools.remove(id);
                let mut payload = json!({"id":id});
                let mut text = prompts::short(summary, 4_000);
                if let DriverEvent::ToolEnd { ok, .. } = &event {
                    payload["ok"] = json!(ok);
                    if let Ok(item) = serde_json::from_str::<Value>(summary)
                        && item["type"] == "commandExecution"
                    {
                        payload["exit_code"] = item["exitCode"].clone();
                        if let Some(output) = item["aggregatedOutput"].as_str().filter(|output| !output.is_empty()) {
                            text = output.to_owned();
                            if output.len() > 8_000 {
                                text = prompts::short(output, 6_000);
                                payload["output_tail"] = json!(&output[output.ceil_char_boundary(output.len() - 2_000)..]);
                            }
                            payload["complete_output"] = json!(true);
                        }
                    }
                }
                if let DriverEvent::SubagentEnd { tokens, .. } = &event {
                    add_usage(&tx, &self.sid, &mut self.runtime, role, 0, *tokens)?;
                    payload["tokens"] = json!(tokens);
                }
                db::event(&tx, &self.sid, EventInput { kind: "tool_result", role: Some(role), task: turn.assignment.task,
                    parent: turn.tools.get(id).copied().or(Some(turn.event_id)),
                    text: &text, payload })?;
            }
            DriverEvent::MockWrite { .. } | DriverEvent::SleepMs { .. } => unreachable!(),
        }

        // Reading the durable inbox here also picks up calls from the separate MCP process.
        let inbox = db::inbox(&tx, &self.sid, &turn.key)?;
        terminal |= inbox.iter().any(|item| item.kind == "crew_ask");
        if let Some(Waiting::Permission { id, request, .. }) = &self.runtime.waiting
            && (matches!(&event, DriverEvent::PermissionCancelled { id } if id == request)
                || matches!(event, DriverEvent::TurnDone { .. } | DriverEvent::Exited { .. } | DriverEvent::RateLimited { .. }))
        {
            db::resolve(&tx, &self.sid, *id, "cancelled", &Value::Null, "engine")?;
            let message = if matches!(event, DriverEvent::Exited { .. }) { PERMISSION_RESTART }
                else { "Native permission request ended" };
            self.log(&tx, "permission_cancelled", Some(&turn), message, json!(id))?;
            self.runtime.waiting = None;
            if self.runtime.status == Status::Waiting {
                self.runtime.status = Status::Running;
                tx.execute("UPDATE crew_roles SET status='running' WHERE session_id=?1 AND role=?2",
                    params![self.sid, role.to_string()])?;
            }
        }
        let mut finished = false;
        let mut start_memory = false;
        let finish_memory = turn.memory_pass && terminal;
        let text = if let DriverEvent::TurnDone { text, .. } = &event {
            if text.trim().is_empty() { self.deltas.last_message() } else { text }
        } else { "" }.to_owned();
        if finish_memory {
            flush_messages(&tx, &self.sid, Some(&turn), &mut self.deltas)?;
            if text.trim().is_empty() {
                self.log(&tx, "memory_error", None, "Memory pass ended without a summary", Value::Null)?;
            }
            discard_calls(&tx, &self.sid, &inbox)?;
            close_turn(&tx, &self.sid, &mut self.runtime, &turn, "idle")?;
            if !matches!(self.source, DriverSource::Mock(_)) && let Some(live) = self.drivers.get(&role) {
                keep_native(&mut self.runtime, role, live, matches!(event, DriverEvent::TurnDone { .. }));
            }
        } else if self.runtime.status == Status::Paused || limited {
            flush_messages(&tx, &self.sid, Some(&turn), &mut self.deltas)?;
            discard_calls(&tx, &self.sid, &inbox)?;
            close_turn(&tx, &self.sid, &mut self.runtime, &turn, if limited { "rate limit" } else { "paused" })?;
        } else if terminal && self.runtime.status == Status::Running {
            flush_messages(&tx, &self.sid, Some(&turn), &mut self.deltas)?;
            let summary = finish_turn(&tx, &self.sid, &mut self.runtime, &mut self.tracker, &self.roles, &turn, &inbox, &text)?;
            close_turn(&tx, &self.sid, &mut self.runtime, &turn, "idle")?;
            finished = true;
            if !matches!(self.source, DriverSource::Mock(_)) && let Some(live) = self.drivers.get(&role) {
                keep_native(&mut self.runtime, role, live, matches!(event, DriverEvent::TurnDone { .. }));
            }
            if summary && self.runtime.queue.is_empty() && self.runtime.status == Status::Running {
                self.runtime.status = Status::Done;
                // Proposed tasks wait for the user's pick: the crew is not finished, the pass runs after the picked work.
                let proposed = db::tasks(&tx, &self.sid)?.iter().any(|task| task.status == TaskStatus::Proposed);
                if self.runtime.config.memory == Memory::Auto && !proposed {
                    start_memory = schedule_memory_pass(&tx, &self.sid, &mut self.runtime, &self.tracker)?;
                }
            }
        } else {
            self.runtime.active = Some(turn);
        }
        self.checkpoint(&tx)?;
        tx.commit()?;
        drop(transition);
        if finish_memory {
            self.release_memory_driver();
            return Ok(());
        }
        if start_memory {
            self.owns_memory_pass = true;
            // The pass continues the Coordinator's live session; a mock replays its script instead.
            let coordinator = self.drivers.remove(&Role::Coordinator).filter(|_| !matches!(self.source, DriverSource::Mock(_)));
            self.shutdown_all();
            self.drivers.extend(coordinator.map(|live| (Role::Coordinator, live)));
            self.last_activity = None;
            self.open_tools.clear();
            return Ok(());
        }
        // A turn closed before the driver said TurnDone leaves that driver draining.
        if self.runtime.active.is_none() && !exited && !matches!(event, DriverEvent::TurnDone { .. } | DriverEvent::RateLimited { .. })
            && let Some(live) = self.drivers.get_mut(&role) {
            live.draining = Some(closed);
            // A native question is blocking its own turn. The crew delivers the answer as
            // the next assignment, so the current process must end this turn first.
            if matches!(event, DriverEvent::Question { .. }) {
                let _ = live.driver.interrupt();
            }
        }
        // A real driver outlives a finished turn. A mock, an exited process or a turn cut short does not.
        if self.runtime.active.is_none() && (exited || !finished || matches!(self.source, DriverSource::Mock(_))) {
            self.drop_driver(role);
        }
        Ok(())
    }

    fn write_fixture(&mut self, mut turn: Turn, path: &str, text: &str) -> Result<()> {
        let path = write_path(&self.tracker, &self.paths, &turn, path)?;
        let task = turn.assignment.task.context("fixture write has no task")?;
        ensure!(turn.approvals != Some(Approvals::Ask) || turn.granted_path.as_ref() == Some(&path), "fixture write needs permission");
        ensure!(text.len() <= 1024 * 1024, "fixture write exceeds 1 MiB");
        self.tracker.before_edit(task, &path)?;
        self.runtime.pending_write = Some(path.clone());
        self.checkpoint(&self.store.conn)?;
        changes::write_file(&path, text.as_bytes(), None)?;
        let role = turn.assignment.role;
        let event = DriverEvent::MockWrite { path: path.display().to_string(), text: String::new() };
        if let Some(live) = self.drivers.get(&role) {
            observe_file_grants(&mut self.allowed_paths, &self.tracker, &self.paths, role, live.agent, turn.event_id, &event);
        }
        turn.granted_path = None;
        self.runtime.pending_write = None;
        let tx = self.store.immediate_tx()?;
        self.log(&tx, "file_change", Some(&turn), &path.display().to_string(), Value::Null)?;
        flush_messages(&tx, &self.sid, Some(&turn), &mut self.deltas)?;
        transcript::record(&tx, &self.sid, role, &turn.key, &event)?;
        self.runtime.active = Some(turn);
        self.checkpoint(&tx)?;
        tx.commit()?;
        Ok(())
    }
}

fn poll_driver(live: &mut Live) -> Result<Option<DriverEvent>> {
    match live.driver.poll() {
        Err(error) if live.resuming => Ok(Some(DriverEvent::Exited { code: None, error: Some(format!("{error:#}")) })),
        result => result,
    }
}

/// Records the native session of a finished turn, so the role's next process can continue it.
fn keep_native(state: &mut Runtime, role: Role, live: &Live, clean: bool) {
    let Some(id) = live.driver.native_id() else { return };
    let writes = matches!(role.access(), Access::Tests | Access::Write);
    state.native.insert(role, Native { id: id.into(), agent: live.agent, model: live.model.clone(),
        effort: Some(live.effort.clone()), approvals: writes.then_some(live.approvals), prompt: hash(&live.prompt),
        access: Some(live.access), subagents: live.subagents.clone(), task: live.task, clean });
}

fn flush_messages(db: &Connection, sid: &str, turn: Option<&Turn>, buffer: &mut transcript::Deltas) -> Result<()> {
    if let Some(text) = transcript::flush(db, sid, buffer)? {
        let turn = turn.context("buffered message without a turn")?;
        db::event(db, sid, EventInput { kind: "message", role: Some(turn.assignment.role),
            task: turn.assignment.task, parent: Some(turn.event_id), text: &text, payload: Value::Null })?;
    }
    Ok(())
}

/// Polls the closed turn to completion, unless it times out, exits or is interrupted.
pub(super) fn drain_driver(db: &Connection, sid: &str, role: Role, driver: &mut dyn Driver, key: &str,
                           interrupted: &dyn Fn() -> Result<bool>, observe: &mut dyn FnMut(&DriverEvent) -> Result<()>) -> Result<bool> {
    let deadline = std::time::Instant::now() + DRAIN_LIMIT;
    let mut buffer = transcript::Deltas::default();
    let mut clean = false;
    for _ in 0..DRAIN_EVENTS {
        if interrupted()? || std::time::Instant::now() >= deadline {
            break;
        }
        let event = match driver.poll() {
            Ok(Some(event)) => event,
            Ok(None) => {
                thread::sleep(Duration::from_millis(50));
                continue;
            }
            Err(_) => break,
        };
        let streamed = transcript::buffered(db, sid, role, key, &event, &mut buffer)?;
        if let Some(text) = buffer.event_text(&event, streamed) {
            observe(&DriverEvent::Message(text))?;
        }
        match &event {
            DriverEvent::TurnDone { .. } => { clean = true; break; }
            DriverEvent::Exited { .. } => break,
            DriverEvent::Permission { id, .. } if driver.answer(id.clone(), Answer::Permission(false)).is_err() => break,
            DriverEvent::Question { .. } if driver.interrupt().is_err() => break,
            DriverEvent::Message(_) => {}
            _ => observe(&event)?,
        }
    }
    if let Some(text) = transcript::flush(db, sid, &mut buffer)? {
        observe(&DriverEvent::Message(text))?;
    }
    Ok(clean)
}

fn update_context(context: &mut BTreeMap<Role, ContextUsage>, role: Role, usage: Option<ContextUsage>) {
    if let Some(usage) = usage {
        context.insert(role, usage);
    } else {
        context.remove(&role);
    }
}

fn write_path(tracker: &Tracker, paths: &Paths, turn: &Turn, path: &str) -> Result<PathBuf> {
    let path = Path::new(path);
    ensure!(path.is_relative() && path.components().all(|c| matches!(c, std::path::Component::Normal(_))),
        "fixture path must be relative to the crew folder");
    edit_path(tracker, paths, turn.assignment.role, path)
}

fn track_edit(tracker: &mut Tracker, paths: &Paths, role: Role, task: TaskId,
              path: &str, kind: Option<&super::driver::PatchKind>, patch: Option<&str>) -> Result<()> {
    use super::driver::PatchKind;
    let absolute = edit_path(tracker, paths, role, Path::new(path))?;
    match (kind, patch) {
        (Some(PatchKind::Move { destination }), _) => {
            tracker.observe_edit(task, &absolute)?;
            let destination = edit_path(tracker, paths, role, Path::new(destination))?;
            tracker.observe_edit(task, &destination)
        }
        (Some(kind), Some(patch)) => tracker.record_patch(task, &absolute, kind, patch),
        _ => tracker.observe_edit(task, &absolute),
    }
}

fn read_target_and_dir(tracker: &Tracker, paths: &Paths, path: &Path) -> Result<(PathBuf, PathBuf)> {
    let raw = tracker.cwd.join(path);
    let resolved = std::fs::canonicalize(&raw)?;
    let dir = if resolved.is_dir() {
        resolved.clone()
    } else {
        resolved.parent().context("read path needs a parent directory")?.to_path_buf()
    };
    let home = paths.home.canonicalize().unwrap_or_else(|_| paths.home.clone());
    ensure!(dir != Path::new("/") && dir != home, "folder cannot be remembered for reading");
    Ok((resolved, dir))
}

fn permission_path(tracker: &Tracker, paths: &Paths, role: Role, path: &Path) -> Result<(PathBuf, FileTarget)> {
    ensure!(path.file_name().is_some() && !path.as_os_str().as_encoded_bytes().iter().any(|b| b"*?[]{}~".contains(b))
        && !path.as_os_str().as_encoded_bytes().ends_with(b"/"), "an exact file path is required");
    let path = edit_path(tracker, paths, role, path)?;
    let parent = path.parent().context("file path needs a parent")?;
    let resolved = parent.canonicalize()?;
    ensure!(resolved == parent, "file parent is not resolved");
    let metadata = std::fs::symlink_metadata(&resolved)?;
    ensure!(metadata.is_dir(), "file parent is not a directory");
    let file = match std::fs::symlink_metadata(&path) {
        Ok(meta) => {
            ensure!(meta.is_file() && meta.nlink() == 1, "expected a dedicated regular file");
            Some((meta.dev(), meta.ino()))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    Ok((resolved.join(path.file_name().context("missing file name")?),
        FileTarget { parent_device: metadata.dev(), parent_inode: metadata.ino(), file }))
}

fn edit_path(tracker: &Tracker, paths: &Paths, role: Role, path: &Path) -> Result<PathBuf> {
    let path = tracker.cwd.join(path);
    match role.access() {
        Access::Write => {}
        Access::Tests => {
            let relative = path.strip_prefix(&tracker.cwd).context("tester may write only in test directories")?;
            ensure!(relative.starts_with("tests") || relative.starts_with("test"), "tester may write only in test directories");
        }
        _ => bail!("this role has no write access"),
    }
    ensure!([&paths.config_dir, &paths.data_dir, &paths.state_dir].iter().all(|dir| !path.starts_with(dir)),
        "crew cannot edit Frag state");
    changes::safe_path(&path)?;
    Ok(path)
}

fn has_unfinished_tasks(db: &Connection, sid: &str) -> Result<bool> {
    Ok(!all_finished(&db::tasks(db, sid)?))
}

fn all_finished(tasks: &[Task]) -> bool {
    tasks.iter().all(|task| matches!(task.status, TaskStatus::Accepted | TaskStatus::Skipped | TaskStatus::Proposed))
}

fn require_accepts_message(status: Status) -> Result<()> {
    match status {
        Status::Idle | Status::Running | Status::Done => Ok(()),
        Status::Waiting => bail!("crew is waiting for your response"),
        Status::Paused => bail!("crew is paused — use /resume"),
        Status::Stopped => bail!("crew is stopped — use /resume"),
    }
}

fn check_approvals(mode: Approvals, confirmation: Option<&str>) -> Result<()> {
    ensure!(mode != Approvals::Bypass || confirmation == Some("bypass"), "type bypass to confirm");
    Ok(())
}

fn add_usage(db: &Connection, sid: &str, state: &mut Runtime, role: Role, input: u64, output: u64) -> Result<()> {
    state.tokens = state.tokens.saturating_add(input).saturating_add(output);
    db.execute("UPDATE crew_roles SET tokens_in=MIN(9223372036854775807,tokens_in+?3),
        tokens_out=MIN(9223372036854775807,tokens_out+?4) WHERE session_id=?1 AND role=?2",
        params![sid, role.to_string(), input.min(i64::MAX as u64) as i64, output.min(i64::MAX as u64) as i64])?;
    Ok(())
}

fn begin_turn(db: &Connection, sid: &str, state: &mut Runtime, assignment: Assignment, spec: Option<RoleConfig>, memory_pass: bool) -> Result<()> {
    let role = assignment.role;
    let approvals = matches!(role.access(), Access::Tests | Access::Write).then_some(state.approvals);
    let key = uuid::Uuid::new_v4().to_string();
    let (agent, model, effort): (Option<String>, Option<String>, Option<String>) = db.query_row(
        "SELECT agent,model,effort FROM crew_roles WHERE session_id=?1 AND role=?2",
        params![sid, role.to_string()], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
    let (agent, model, effort) = spec.as_ref().map_or((agent, model, effort), |spec|
        (Some(spec.agent.to_string()), Some(spec.model.clone()), Some(spec.effort.clone())));
    let level = assignment.task.map(|id| state.levels.get(&id).copied().unwrap_or(Level::Normal)).or(assignment.level);
    let task: Option<(i64, u32)> = assignment.task.map(|id| db.query_row(
        "SELECT ord,tries FROM crew_tasks WHERE session_id=?1 AND id=?2",
        params![sid, id], |row| Ok((row.get(0)?, row.get(1)?))).optional()).transpose()?.flatten();
    let event_id = db::event(db, sid, EventInput {
        kind: "turn", role: Some(role), task: assignment.task, parent: None,
        text: &assignment.text, payload: json!({"reason":assignment.reason,"access":role.access(),"approvals":approvals,"turn_key":key,
            "agent":agent,"model":model,"effort":effort,"task_ord":task.map(|t| t.0),"try":task.map(|t| t.1),"level":level,"memory_pass":memory_pass}),
    })?;
    db.execute("UPDATE crew_roles SET status='running' WHERE session_id=?1 AND role=?2", params![sid, role.to_string()])?;
    transcript::user(db, sid, role, &key, &assignment.text)?;
    state.active = Some(Turn { usage: TurnUsage::default(), key, assignment, event_id,
        consumed: 0, approvals, tools: BTreeMap::new(), granted_path: None, driver_id: None, memory_pass, spec });
    Ok(())
}

fn schedule_memory_pass(db: &Connection, sid: &str, state: &mut Runtime, tracker: &Tracker) -> Result<bool> {
    let tasks = db::tasks(db, sid)?;
    let accepted_tasks: Vec<&Task> = tasks.iter().filter(|task| task.status == TaskStatus::Accepted).collect();
    let accepted = accepted_tasks.len();
    let prev = state.memory_accepted.unwrap_or(accepted);
    if accepted <= prev {
        return Ok(false);
    }
    // A continuation with a single simple task does not warrant another memory pass.
    if prev > 0 && accepted - prev == 1
        && state.levels.get(&accepted_tasks[accepted - 1].id).copied() == Some(Level::Simple)
    {
        state.memory_accepted = Some(accepted);
        return Ok(false);
    }
    // One trivial task teaches nothing: no second task, no changed file, no failed check.
    let eventful: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM crew_events WHERE session_id=?1
        AND kind IN ('file_change','untracked_edit','check_failed'))", [sid], |row| row.get(0))?;
    let changed = tasks.iter().any(|task| task.diff_stat.as_deref()
        .and_then(|stat| serde_json::from_str::<DiffStat>(stat).ok()).is_some_and(|stat| !stat.files.is_empty()));
    if tasks.len() <= 1 && !eventful && !changed { return Ok(false); }
    let mut statement = db.prepare("SELECT role,role_session_id FROM crew_roles
        WHERE session_id=?1 AND role_session_id IS NOT NULL ORDER BY role")?;
    let sessions = statement.query_map([sid], |row| {
        Ok(format!("{}: {}", row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?.collect::<rusqlite::Result<Vec<_>>>()?.join("\n");
    let digest = memory_digest(db, sid, &tasks, tracker)?;
    db::event(db, sid, EventInput { kind: "memory_pass", role: None, task: None, parent: None,
        text: "Memory pass", payload: Value::Null })?;
    begin_turn(db, sid, state, Assignment::new("memory_pass", Role::Coordinator, None, prompts::memory_pass(&sessions, &digest)), None, true)?;
    // Reserve the pass before any transport or memory write. A restart can only close it.
    state.memory_accepted = Some(accepted);
    Ok(true)
}

fn load_runtime(db: &Connection, sid: &str, text: &str) -> Result<Runtime> {
    let mut runtime: Runtime = serde_json::from_str(text)?;
    if runtime.memory_accepted.is_none() {
        runtime.memory_accepted = Some(db::tasks(db, sid)?.iter().filter(|task| task.status == TaskStatus::Accepted).count());
    }
    // A runtime saved before `Assignment::propose` existed: the review-report Coordinator turns
    // (queued, active or waiting, retries and answers included) carry the findings prompt.
    if runtime.propose && runtime.review.is_none() {
        let report = |a: &mut Assignment| if a.role == Role::Coordinator && a.text.contains(prompts::REVIEW_FINDINGS) { a.propose = true; };
        runtime.queue.iter_mut().for_each(report);
        if let Some(turn) = runtime.active.as_mut() { report(&mut turn.assignment); }
        if let Some(question) = runtime.question.as_mut() { report(&mut question.asking); }
        match runtime.waiting.as_mut() {
            Some(Waiting::Question(question)) => report(&mut question.asking),
            Some(Waiting::User { continuation, .. }) => report(continuation),
            _ => {}
        }
    }
    Ok(runtime)
}

pub(super) fn memory_digest(db: &Connection, sid: &str, tasks: &[Task], tracker: &Tracker) -> Result<String> {
    const LIMIT: usize = 6_000;
    const OMITTED: &str = "Older task results omitted. See role history.\n";
    let mut summary = db.prepare_cached("SELECT json_extract(i.payload_json,'$.summary')
        FROM crew_events e JOIN crew_inbox i ON i.id=json_extract(e.payload_json,'$') AND i.session_id=e.session_id
        WHERE e.session_id=?1 AND e.task_id=?2 AND e.kind='handoff' AND e.text='crew_done' AND i.status='handled'
        ORDER BY e.id DESC LIMIT 1")?;
    let mut git_undo = db.prepare_cached("SELECT EXISTS(SELECT 1
        FROM crew_events WHERE session_id=?1 AND kind='undo'
        AND (task_id=?2 OR (task_id IS NULL AND text='Undid task ' || ?2)))")?;
    let snapshot_undo = tracker.modes().find(|mode| mode.mode == Changes::Snapshots)
        .map_or_else(|| Ok(BTreeMap::new()), Tracker::snapshot_undo_statuses);
    let mut digest = String::new();
    for task in tasks.iter().rev() {
        let test = task.test.as_ref().and_then(|v| v["result"].as_str()).unwrap_or("none");
        let review = task.review.as_ref().and_then(|v| v["verdict"].as_str()).unwrap_or("none");
        if !matches!(task.status, TaskStatus::Accepted | TaskStatus::Blocked)
            && !(task.status == TaskStatus::Skipped && (test == "fail" || review == "fail")) {
            continue;
        }
        let result: Option<String> = summary.query_row(params![sid, task.id], |row| row.get(0)).optional()?;
        let undo_status = match tracker.task_tracker(task.id).mode {
            Changes::Snapshots => snapshot_undo.as_ref().map_or("; undo status unavailable",
                |statuses| statuses.get(&task.id).copied().unwrap_or("")),
            Changes::Git if git_undo.query_row(params![sid, task.id], |row| row.get::<_, bool>(0))? => "; fully undone",
            _ => "",
        };
        let line = format!("#{} {} [{}{}; tries {}] Executor: {} | Tester: {} | Reviewer: {}\n",
            task.id, prompts::short(&task.input.title, 140), task.status, undo_status, task.tries,
            prompts::short(result.as_deref().unwrap_or("none"), 320), prompts::short(test, 24), prompts::short(review, 24));
        if digest.len() + line.len() + OMITTED.len() > LIMIT {
            digest.push_str(OMITTED);
            break;
        }
        digest.push_str(&line);
    }
    Ok(digest)
}

fn log_turn_usage(db: &Connection, sid: &str, role: Role, task: Option<TaskId>, parent: i64, usage: TurnUsage) -> Result<()> {
    // The task may have advanced since dispatch, especially while draining a driver.
    let payload: String = db.query_row("SELECT payload_json FROM crew_events WHERE session_id=?1 AND id=?2",
        params![sid, parent], |row| row.get(0))?;
    let dispatch: Value = serde_json::from_str(&payload)?;
    db::event(db, sid, EventInput { kind: "turn_usage", role: Some(role), task, parent: Some(parent), text: "",
        payload: json!({"role":role,"task":task,"task_ord":dispatch["task_ord"],"try":dispatch["try"],
            "reason":dispatch["reason"],"input":usage.input,"cache_read":usage.cache_read,"output":usage.output}) })?;
    Ok(())
}

fn close_turn(db: &Connection, sid: &str, state: &mut Runtime, turn: &Turn, status: &str) -> Result<()> {
    log_turn_usage(db, sid, turn.assignment.role, turn.assignment.task, turn.event_id, turn.usage)?;
    *state.cursors.entry(turn.assignment.role).or_default() += 1;
    state.active = None;
    db.execute("UPDATE crew_roles SET status=?3 WHERE session_id=?1 AND role=?2",
        params![sid, turn.assignment.role.to_string(), status])?;
    Ok(())
}

fn interrupt_memory_pass(db: &Connection, sid: &str, state: &mut Runtime, deltas: &mut transcript::Deltas, reason: &str) -> Result<()> {
    let turn = state.active.clone().context("missing memory pass")?;
    flush_messages(db, sid, Some(&turn), deltas)?;
    db::event(db, sid, EventInput { kind: "memory_error", role: None, task: None, parent: None,
        text: &prompts::short(reason, 16_000), payload: Value::Null })?;
    close_turn(db, sid, state, &turn, "idle")
}

fn discard_calls(db: &Connection, sid: &str, items: &[InboxItem]) -> Result<()> {
    for item in items {
        db::resolve(db, sid, item.id, "rejected", &json!("turn ended"), "engine")?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn finish_turn(db: &Connection, sid: &str, state: &mut Runtime, tracker: &mut Tracker, roles: &Roles,
               turn: &Turn, inbox: &[InboxItem], text: &str) -> Result<bool> {
    let mut workflow = Workflow { db, sid, state, tracker, roles, turn };
    if let Some(question) = inbox.iter().find(|item| item.kind == "crew_ask") {
        for item in inbox.iter().filter(|item| item.id != question.id) {
            db::resolve(db, sid, item.id, "rejected", &json!("role asked a question"), "engine")?;
        }
        workflow.ask(question)?;
        return Ok(false);
    }
    let mut handed_off = false;
    let mut handled = false;
    let mut rejected = Vec::new();
    for item in inbox {
        if handed_off {
            db::resolve(db, sid, item.id, "rejected", &json!("turn already handed off"), "engine")?;
            continue;
        }
        let result = workflow.action(item);
        match result {
            Ok(outcome) => {
                handed_off = matches!(outcome, Outcome::Handoff | Outcome::Waiting);
                handled = true;
                if outcome != Outcome::Waiting {
                    db::resolve(db, sid, item.id, "handled", &Value::Null, "engine")?;
                }
                workflow.event("handoff", &item.kind, json!(item.id))?;
            }
            Err(error) => {
                db::resolve(db, sid, item.id, "rejected", &json!(error.to_string()), "engine")?;
                workflow.event("tool_rejected", &error.to_string(), json!(item.id))?;
                rejected.push(format!("{} rejected: {error}", item.kind));
            }
        }
    }

    let role = turn.assignment.role;
    if role == Role::Coordinator {
        if handed_off {
            return Ok(false);
        }
        // Skipping the last pending task can also finish a goal with deferred checks.
        if !workflow.state.goal_review_tasks.is_empty() && workflow.start_goal_review(&db::tasks(db, sid)?)? {
            return Ok(false);
        }
        // A rejected action gets a follow-up with its error, even when nothing else is queued.
        if rejected.is_empty() && workflow.state.question.is_none()
            && (!turn.assignment.followup || !text.trim().is_empty())
            && !db::tasks(db, sid)?.iter().any(|t| matches!(t.status, TaskStatus::Pending | TaskStatus::Running)) {
            return Ok(!text.trim().is_empty());
        }
        // A plan summary (including a corrected dispatch) or a new user message (queued or
        // received since the Coordinator's previous turn) can interrupt the task loop so the
        // Coordinator can stop work and wait for the user without calling `crew_run`.
        let prev_turn: i64 = db.query_row(
            "SELECT COALESCE(MAX(id), 0) FROM crew_events WHERE session_id=?1 AND kind='turn' AND role='coordinator' AND id<?2",
            params![sid, turn.event_id], |row| row.get(0))?;
        let user_intervened = workflow.has_user_message()
            || db.query_row(
                "SELECT EXISTS(SELECT 1 FROM crew_events WHERE session_id=?1 AND kind='user' AND id>?2 AND id!=?3)",
                params![sid, prev_turn, workflow.state.goal_event], |row| row.get::<_, bool>(0))?;
        if rejected.is_empty() && !handled && !text.trim().is_empty() && workflow.state.question.is_none()
            && (workflow.state.plan_pending_approval
                || !turn.assignment.followup && turn.assignment.task.is_none()
                || user_intervened) {
            return Ok(false);
        }
    } else if handled {
        return Ok(false);
    }

    if turn.assignment.followup {
        workflow.state.status = Status::Paused;
        let next = if role == Role::Coordinator {
            handoff_recovery_assignment(role)
        } else {
            let mut retry = turn.assignment.clone();
            retry.reason = Some("handoff_recovery".into());
            retry.followup = false;
            retry.again = None;
            retry.text = retry.text.trim_end_matches(&format!("\n{REQUIRE_HANDOFF}")).to_owned();
            retry
        };
        workflow.state.queue.push_front(next);
        workflow.event("paused", HANDOFF_PAUSE, Value::Null)?;
    } else {
        let mut retry = turn.assignment.clone();
        retry.reason = Some("handoff_retry".into());
        retry.followup = true;
        let sent = retry.text.len();
        for error in &rejected {
            if !retry.text.contains(error) { retry.text.push_str(&format!("\n{error}")); }
        }
        if role == Role::Coordinator && !rejected.is_empty() {
            let note = "Correct the rejected action. If the goal is already complete, \
                end with a short summary for the user and no crew tool.";
            if !retry.text.contains(note) { retry.text.push_str(&format!("\n{note}")); }
        } else if !retry.text.contains(REQUIRE_HANDOFF) {
            retry.text.push_str(&format!("\n{REQUIRE_HANDOFF}"));
        }
        let suffix = retry.text[sent..].trim_start();
        retry.again = Some(if suffix.is_empty() { REQUIRE_HANDOFF.to_owned() } else { suffix.to_owned() });
        workflow.state.queue.push_front(retry);
        workflow.event("followup", "Role ended without its crew tool", Value::Null)?;
    }
    Ok(false)
}

const REQUIRE_HANDOFF: &str = "End with the crew tool required for this assignment.";
const HANDOFF_PAUSE: &str = "Role ended twice without a valid handoff";

fn handoff_recovery_assignment(role: Role) -> Assignment {
    Assignment::new("handoff_recovery", Role::Coordinator, None, format!(
        "The crew paused because {role} ended twice without a valid crew tool. \
         Review the current task status and recent messages, then either continue with crew_run \
         or reply to the user explaining what is needed."
    ))
}

/// Routing and check requests live in the runtime, separate from the task card.
fn task_inputs(tasks: &[Value]) -> Result<Vec<TaskInput>> {
    let mut cards = tasks.to_vec();
    for fields in cards.iter_mut().filter_map(Value::as_object_mut) {
        for key in ["level", "test", "review"] { fields.remove(key); }
    }
    let inputs: Vec<TaskInput> = serde_json::from_value(Value::Array(cards))?;
    db::validate_tasks(&inputs)?;
    Ok(inputs)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome { Handled, Handoff, Waiting }

struct Workflow<'a> {
    db: &'a Connection,
    sid: &'a str,
    state: &'a mut Runtime,
    tracker: &'a mut Tracker,
    roles: &'a Roles,
    turn: &'a Turn,
}

impl Workflow<'_> {
    fn event(&self, kind: &str, text: &str, payload: Value) -> Result<()> {
        db::event(self.db, self.sid, EventInput {
            kind, role: Some(self.turn.assignment.role), task: self.turn.assignment.task,
            parent: Some(self.turn.event_id), text, payload,
        })?;
        Ok(())
    }

    fn task(&self, id: TaskId) -> Result<Task> {
        db::tasks(self.db, self.sid)?.into_iter().find(|task| task.id == id).context("task does not belong to this crew")
    }

    fn has_user_message(&self) -> bool {
        self.state.queue.iter().any(|item| item.message.is_some())
    }

    fn user_turn_queued(&self) -> bool {
        // These commands carry instructions in the assignment and the user's words in a separate event.
        self.has_user_message() || self.state.queue.iter().any(|item| matches!(item.reason.as_deref(), Some("run_tasks" | "steering")))
    }

    fn queue(&mut self, reason: &str, role: Role, task: Option<TaskId>, text: impl Into<String>) {
        self.state.queue.push_front(Assignment::new(reason, role, task, text));
    }

    fn coordinator(&mut self, reason: &str, task: Option<TaskId>, text: &str) {
        self.queue(reason, Role::Coordinator, task, format!("{}: {text}", self.turn.assignment.role));
    }

    fn action(&mut self, item: &InboxItem) -> Result<Outcome> {
        let args = &item.payload;
        let name = item.kind.as_str();
        tools::validate(self.turn.assignment.role, name, args)?;
        let task = self.turn.assignment.task;
        if self.turn.assignment.role == Role::Coordinator && self.state.question.is_some() {
            ensure!(matches!(name, "crew_answer" | "crew_ask_user"), "answer or forward the pending role question first");
        }
        match name {
            "crew_run" => self.run(args),
            "crew_set_tasks" | "crew_submit_plan" => {
                let items = args["tasks"].as_array().context("missing tasks")?;
                let inputs = task_inputs(items)?;
                if name == "crew_submit_plan" && let Some(id) = task {
                    if self.turn.assignment.expand_plan {
                        let first = &inputs[0];
                        self.db.execute("UPDATE crew_tasks SET title=?3,details_md=?4,verify_md=?5 WHERE session_id=?1 AND id=?2",
                            params![self.sid, id, first.title, first.details_md, first.verify_md])?;
                        self.plan_task(id, &items[0])?;
                        if inputs.len() > 1 { self.add_tasks(&inputs[1..], &items[1..])?; }
                        self.present_plan(self.task(id)?.ord, &inputs)?;
                    } else {
                        for item in items { self.request_checks(id, item); }
                        self.state.planned = true;
                        self.plan_retry(id, &args["tasks"])?;
                    }
                    self.state.planned = true;
                    return Ok(Outcome::Handoff);
                }
                let first: i64 = self.db.query_row("SELECT COALESCE(MAX(ord),0)+1 FROM crew_tasks WHERE session_id=?1", [self.sid], |row| row.get(0))?;
                self.add_tasks(&inputs, items)?;
                // Proposal mode lasts until the user picks tasks or writes: every batch stays proposed.
                if name == "crew_set_tasks" && self.proposing() {
                    self.db.execute("UPDATE crew_tasks SET status='proposed' WHERE session_id=?1 AND ord>=?2", params![self.sid, first])?;
                    let list = inputs.iter().zip(first..).map(|(task, ord)| format!("{ord}. {}", task.title)).collect::<Vec<_>>().join("\n");
                    let numbers = (first..first + inputs.len() as i64).map(|ord| ord.to_string()).collect::<Vec<_>>().join(" ");
                    self.event("proposed", &format!("{list}\nPick the ones to fix: /fix {numbers}"), json!({"first":first,"count":inputs.len()}))?;
                }
                if name == "crew_submit_plan" {
                    self.present_plan(first, &inputs)?;
                    self.state.planned = true;
                    Ok(Outcome::Handoff)
                } else {
                    Ok(Outcome::Handled)
                }
            }
            "crew_task" => {
                let number = args["id"].as_i64().unwrap();
                let tasks = db::tasks(self.db, self.sid)?;
                let task = tasks.iter().find(|t| t.ord == number)
                    .or_else(|| tasks.iter().find(|t| t.id == number))
                    .context("task does not belong to this crew")?.clone();
                let status = args["status"].as_str().unwrap().parse::<TaskStatus>()?;
                // Proposed tasks belong to the user: only the user's pick (RunTasks) changes them.
                ensure!(task.status != TaskStatus::Proposed,
                    "review findings are proposed: the user picks the tasks to fix (/fix <numbers>)");
                ensure!(matches!((task.status, status),
                    (TaskStatus::Pending, TaskStatus::Skipped) | (TaskStatus::Skipped, TaskStatus::Pending)),
                    "only pending or skipped tasks may be changed manually");
                db::status(self.db, self.sid, task.id, status)?;
                if status == TaskStatus::Skipped { self.state.skip_task(task.id); }
                self.event("task", args["note"].as_str().unwrap(), json!({"task":task.id,"status":status}))?;
                Ok(Outcome::Handled)
            }
            "crew_answer" => {
                let question = self.state.question.as_ref().context("no pending role question")?;
                ensure!(args["question_id"].as_i64() == Some(question.id), "question id does not match");
                ensure!(!question.sensitive && !question.at_limit, "the user must answer this question");
                let text = args["text"].as_str().unwrap();
                db::resolve(self.db, self.sid, question.id, "answered", &json!(text), "coordinator")?;
                self.event("answer", text, json!({"question_id":question.id,"answered_by":"coordinator","source":args["source"],"reason":args["reason"]}))?;
                let question = self.state.question.take().unwrap();
                let mut next = question.asking;
                next.text = format!("Coordinator answer: {text}\nContinue your assignment: {}", next.text);
                next.reason = Some("answer".into());
                next.again = Some(CONTINUE.into());
                self.state.queue.push_front(next);
                Ok(Outcome::Handoff)
            }
            "crew_ask_user" => {
                let text = args["question"].as_str().unwrap();
                if let Some(question) = self.state.question.take() {
                    if args["for"].as_i64() != Some(question.id) {
                        self.state.question = Some(question);
                        bail!("forward the matching question id");
                    }
                    let reason = args["reason"].as_str().unwrap_or(text);
                    self.event("ask_user", &question.text, json!({"question_id":question.id,"options":question.options,"reason":reason}))?;
                    self.state.waiting = Some(Waiting::Question(question));
                    self.state.status = Status::Waiting;
                    Ok(Outcome::Handoff)
                } else {
                    ensure!(args.get("for").is_none(), "no role question to forward");
                    db::resolve(self.db, self.sid, item.id, "waiting", &Value::Null, "engine")?;
                    self.state.waiting = Some(Waiting::User { id: item.id, continuation: self.turn.assignment.clone() });
                    self.state.status = Status::Waiting;
                    self.event("ask_user", text, json!({"question_id":item.id,"options":args["options"]}))?;
                    Ok(Outcome::Waiting)
                }
            }
            "crew_done" => {
                let task = self.task(task.context("executor has no task")?)?;
                ensure!(task.status == TaskStatus::Running, "task is not executing");
                let stat = self.capture(task.id, false)?;
                if let Some(failed) = self.state.failed_check.get(&task.id).cloned() && self.enabled(failed.role) {
                    self.recheck(&task, &failed)?;
                } else if self.needs_test(&task, &stat) {
                    db::status(self.db, self.sid, task.id, TaskStatus::Testing)?;
                    self.queue("test", Role::Tester, Some(task.id), format!("Test task {}: {}", task.ord, task.input.title));
                } else {
                    self.review_or_accept(&task, &stat)?;
                }
                Ok(Outcome::Handoff)
            }
            "crew_test" | "crew_review" if task.is_some() && task == self.state.review => self.review_report(name, args),
            // Once a fix exists, only a review of that task can close the goal review.
            "crew_review" if task.is_none() && self.state.goal_review.as_ref().is_some_and(|r| r.fix_task.is_none()) => {
                if args["verdict"] == "fail" {
                    self.goal_review_failed(args)?;
                } else {
                    self.state.goal_review = None;
                    self.event("accepted", "Final review passed", Value::Null)?;
                    self.coordinator("final_summary", None, "Final review passed. Summarize the result for the user.");
                }
                Ok(Outcome::Handoff)
            }
            "crew_test" | "crew_review" if task.is_none() => {
                self.coordinator("final_summary", None, "Report the requested check and its findings to the user.");
                Ok(Outcome::Handoff)
            }
            "crew_test" | "crew_review" => {
                let task = self.task(task.context("check has no task")?)?;
                let (status, column, result) = if name == "crew_test" {
                    (TaskStatus::Testing, "test_json", "result")
                } else {
                    (TaskStatus::Reviewing, "review_json", "verdict")
                };
                ensure!(task.status == status, "check does not match task state");
                let failed = args[result] == "fail";
                if !failed && self.tracker.captured_on_old_head(task.id) {
                    self.capture(task.id, false)?;
                    self.event("review_start", "Git HEAD changed after capture. Checking the new tree.", Value::Null)?;
                    const AGAIN: &str = "Git HEAD changed after capture. Check the new tree.";
                    self.queue("recheck", self.turn.assignment.role, Some(task.id), format!("{}\n{AGAIN}", self.turn.assignment.text));
                    self.state.queue[0].again = Some(AGAIN.into());
                    return Ok(Outcome::Handoff);
                }
                // Save a pass only after successful capture, and a failure before dispatch resets it.
                if !failed {
                    if name == "crew_test" && (self.tracker.mode != Changes::Git || self.review_after_test(&task)) {
                        let stat = self.capture(task.id, false)?;
                        self.state.failed_check.remove(&task.id);
                        self.review_or_accept(&task, &stat)?;
                    } else {
                        self.accept(task.id)?;
                    }
                }
                self.db.execute(&format!("UPDATE crew_tasks SET {column}=?3 WHERE session_id=?1 AND id=?2"),
                    params![self.sid, task.id, args.to_string()])?;
                if failed { self.check_failed(&task, args)?; }
                Ok(Outcome::Handoff)
            }
            _ => bail!("unknown queued action {name}"),
        }
    }

    /// A report on the review of a `review-only` start: the Tester's goes on to the Reviewer, the
    /// last one hands all findings to the Coordinator, which adds them as proposed tasks.
    fn review_report(&mut self, name: &str, args: &Value) -> Result<Outcome> {
        let task = self.task(self.state.review.context("no review running")?)?;
        let (status, column) = if name == "crew_test" { (TaskStatus::Testing, "test_json") } else { (TaskStatus::Reviewing, "review_json") };
        ensure!(task.status == status, "check does not match task state");
        // Only the Tester may edit: its report closes the review's changes (the after ref makes
        // them undoable). A capture error goes back to the Tester and leaves the task testing.
        if name == "crew_test" { self.capture(task.id, true)?; }
        self.db.execute(&format!("UPDATE crew_tasks SET {column}=?3 WHERE session_id=?1 AND id=?2"),
            params![self.sid, task.id, args.to_string()])?;
        if name == "crew_test" && self.state.config.review != Check::Off && self.enabled(Role::Reviewer) {
            db::status(self.db, self.sid, task.id, TaskStatus::Reviewing)?;
            self.queue("review_only", Role::Reviewer, Some(task.id), prompts::REVIEW_REVIEWER);
            return Ok(Outcome::Handoff);
        }
        db::status(self.db, self.sid, task.id, TaskStatus::Accepted)?;
        self.state.failed_check.remove(&task.id);
        self.state.review = None;
        self.state.propose = true;
        self.event("accepted", "Review finished", Value::Null)?;
        self.queue("review_summary", Role::Coordinator, None, prompts::REVIEW_FINDINGS);
        self.state.queue[0].propose = true;
        Ok(Outcome::Handoff)
    }

    /// Proposal mode applies to the review-report turn (and its continuations) until the user
    /// picks tasks or writes; a user request queued during the review runs normally.
    fn proposing(&self) -> bool { self.state.propose && self.turn.assignment.propose }

    fn enabled(&self, role: Role) -> bool {
        self.roles.get(&role).is_some_and(Option::is_some)
    }

    fn run(&mut self, args: &Value) -> Result<Outcome> {
        let role = args["role"].as_str().unwrap().parse::<Role>()?;
        ensure!(role != Role::Coordinator && self.enabled(role), "{role} is unavailable");
        let text = args["instruction"].as_str().unwrap();
        let id = args["task"].as_i64();
        let level = args["level"].as_str().map(str::parse).transpose()?;
        match role {
            Role::Executor => {
                ensure!(!self.state.plan_pending_approval,
                    "plan awaits user approval first — summarize the plan for the user and wait for their reply before starting the Executor");
                ensure!(!self.proposing(), "review findings are proposed: the user picks the tasks to fix (/fix <numbers>)");
                let tasks = db::tasks(self.db, self.sid)?;
                let next = tasks.iter().find(|t| t.status == TaskStatus::Running)
                    .or_else(|| tasks.iter().find(|t| t.status == TaskStatus::Pending));
                ensure!(id.is_none_or(|id| next.is_some_and(|next| next.ord == id || next.id == id)), "only the next task can be executed");
                let task = self.dispatch(next, text, level)?;
                self.request_checks(task, args);
            }
            Role::Planner => {
                // A plan would add pending tasks: the review report proposes findings itself.
                ensure!(!self.proposing(), "review findings are proposed: add them with crew_set_tasks, not a plan");
                ensure!(id.is_none(), "planner assignments describe the crew goal");
                self.queue("plan", role, None, text);
                self.state.queue[0].level = Some(level.unwrap_or(Level::Normal));
            }
            Role::Tester | Role::Reviewer => {
                ensure!(args["requested"] == true, "checks start from the task workflow");
                let mut instruction = text.to_owned();
                if let Some(number) = id {
                    let tasks = db::tasks(self.db, self.sid)?;
                    let task = tasks.iter().find(|t| t.ord == number).or_else(|| tasks.iter().find(|t| t.id == number))
                        .context("task does not belong to this crew")?;
                    instruction = format!("Task {}: {}\n{text}", task.ord, task.input.title);
                    self.request_checks(task.id, args);
                }
                self.queue("requested_check", role, None, format!("{instruction}\nReport the requested check without changing files."));
            }
            Role::Coordinator => unreachable!(),
        }
        Ok(Outcome::Handoff)
    }

    /// Sends `next`, or a task made from the instruction, to the Executor. With automatic routing
    /// hard work without a plan goes to the Planner first and simple work runs light.
    fn dispatch(&mut self, next: Option<&Task>, text: &str, level: Option<Level>) -> Result<TaskId> {
        self.dispatch_with_plan(next, text, level, false)
    }

    fn dispatch_with_plan(&mut self, next: Option<&Task>, text: &str, level: Option<Level>, force_plan_retry: bool) -> Result<TaskId> {
        let known = next.and_then(|task| self.state.levels.get(&task.id).copied());
        let level = match (known, level) {
            _ if next.is_some_and(|task| self.state.is_goal_fix(task.id)) => Level::Hard,
            // A tried task never goes back to a lower level.
            (Some(known), Some(level)) if next.is_some_and(|task| task.tries > 0) => known.max(level),
            (known, level) => level.or(known).unwrap_or(Level::Normal),
        };
        let task = match next {
            Some(task) => task.clone(),
            None => {
                db::add_tasks(self.db, self.sid, &[prompts::task_from(text)])?;
                db::tasks(self.db, self.sid)?.pop().context("missing new task")?
            }
        };
        ensure!(task.tries < self.state.config.max_tries, "task try limit reached");
        let auto = *self.state.task_routing.entry(task.id).or_insert(self.state.routing) == Routing::Auto;
        self.state.levels.insert(task.id, level);
        let failed = self.state.failed_checks.get(&task.id).copied().unwrap_or(0);
        if auto && level == Level::Hard && !self.state.planned && !self.state.is_goal_fix(task.id)
            && self.enabled(Role::Planner)
            && (next.is_none() || task.tries == 0 || force_plan_retry || failed >= 2)
        {
            let mut planner = Assignment::new(if next.is_none() { "plan" } else { "plan_retry" }, Role::Planner, Some(task.id), prompts::plan_first(text));
            planner.expand_plan = next.is_none();
            self.event("planner_first", "Hard work: the Planner goes first", json!({"level":level,"task":task.id}))?;
            self.state.queue.push_front(planner);
            return Ok(task.id);
        }
        self.tracker.begin_task(task.id, &task.input.title)?;
        self.db.execute("UPDATE crew_tasks SET status='running',tries=tries+1,before_ref=?3,test_json=NULL,review_json=NULL
            WHERE session_id=?1 AND id=?2",
            params![self.sid, task.id, self.tracker.tasks[&task.id].before])?;
        self.event("task_dispatched", &format!("Task {} to Executor", task.ord),
            json!({"task_ord":task.ord,"try":task.tries + 1,"level":level,
            "instruction":text,"task":task.id,"snapshot":self.tracker.mode == Changes::Snapshots && task.tries == 0}))?;
        self.queue(if task.tries == 0 { "execute" } else { "rework" }, Role::Executor, Some(task.id), text);
        let assignment = &mut self.state.queue[0];
        assignment.light = auto && level == Level::Simple;
        assignment.step_up_effort = auto && !assignment.light && (level == Level::Hard || task.tries > 0);
        Ok(task.id)
    }

    fn request_checks(&mut self, id: TaskId, args: &Value) {
        if args["test"] == true { self.state.requested_test.insert(id); }
        if args["review"] == true { self.state.requested_review.insert(id); }
    }

    fn plan_task(&mut self, id: TaskId, args: &Value) -> Result<()> {
        let level = args["level"].as_str().unwrap_or("normal").parse()?;
        self.state.levels.insert(id, level);
        self.request_checks(id, args);
        Ok(())
    }

    fn add_tasks(&mut self, inputs: &[TaskInput], items: &[Value]) -> Result<()> {
        db::add_tasks(self.db, self.sid, inputs)?;
        let tasks = db::tasks(self.db, self.sid)?;
        let new = &tasks[tasks.len() - inputs.len()..];
        for (task, item) in new.iter().zip(items) { self.plan_task(task.id, item)?; }
        Ok(())
    }

    fn present_plan(&mut self, first: i64, inputs: &[TaskInput]) -> Result<()> {
        let last: i64 = self.db.query_row("SELECT MAX(ord) FROM crew_tasks WHERE session_id=?1", [self.sid], |row| row.get(0))?;
        self.event("plan", "Planner submitted a plan", json!({"first":first,"last":last,
            "test": self.state.config.test != Check::Off && self.enabled(Role::Tester),
            "review": self.state.config.review != Check::Off && self.enabled(Role::Reviewer)}))?;
        self.state.plan_pending_approval = true;
        let titles = inputs.iter().take(6).map(|t| t.title.as_str()).collect::<Vec<_>>().join(", ");
        self.coordinator("plan_summary", None, &format!(
            "Plan submitted: {titles}. Summarize the plan clearly in Chat and mention the full plan in the Plan tab. \
             End your turn without calling crew_run. Wait for the user to approve, revise or reject the plan."));
        Ok(())
    }

    /// A plan for a task that already ran: its changes stay one task, so the steps join its details.
    fn plan_retry(&mut self, id: TaskId, steps: &Value) -> Result<()> {
        let task = self.task(id)?;
        let plan_steps = prompts::plan_steps(steps);
        let details = prompts::short(&format!("{}\n\nPlan:\n{plan_steps}", task.input.details_md), 16_000);
        self.db.execute("UPDATE crew_tasks SET details_md=?3 WHERE session_id=?1 AND id=?2", params![self.sid, id, details])?;
        self.event("plan", "Planner submitted a plan", json!({"first":task.ord,"last":task.ord,
            "test": self.state.config.test != Check::Off && self.enabled(Role::Tester),
            "review": self.state.config.review != Check::Off && self.enabled(Role::Reviewer)}))?;
        if self.user_turn_queued() { return Ok(()); }
        let task = self.task(id)?;
        let instruction = format!("Follow the retry plan for task {} ({}):\n{plan_steps}\n\nRun the task verification before calling crew_done.",
            task.ord, task.input.title);
        self.dispatch(Some(&task), &instruction, Some(Level::Hard))?;
        Ok(())
    }

    /// Raises a task one level for its next try. False when it is already hard.
    fn escalate(&mut self, task: &Task, why: &str) -> Result<bool> {
        let level = self.task_level(task.id);
        let Some(next) = level.next() else { return Ok(false) };
        self.state.levels.insert(task.id, next);
        self.event("level", &format!("Task {} goes up from {level} to {next}: {why}", task.ord), json!({"from":level,"to":next}))?;
        Ok(true)
    }

    fn capture(&mut self, id: TaskId, accepted: bool) -> Result<DiffStat> {
        let stat = self.tracker.end_task(id, accepted)?;
        let entry = &self.tracker.tasks[&id];
        let (stat, encoded) = match db::encode(&stat) {
            Ok(encoded) => (stat, Some(encoded)),
            Err(_) if accepted => (DiffStat::default(), None),
            Err(error) => return Err(error),
        };
        self.db.execute("UPDATE crew_tasks SET before_ref=?3,after_ref=?4,diff_stat=?5 WHERE session_id=?1 AND id=?2",
            params![self.sid, id, entry.before, entry.after, encoded])?;
        Ok(stat)
    }

    fn task_is_auto(&self, id: TaskId) -> bool {
        *self.state.task_routing.get(&id).unwrap_or(&self.state.routing) == Routing::Auto
    }

    fn task_level(&self, id: TaskId) -> Level {
        self.state.levels.get(&id).copied().unwrap_or(Level::Normal)
    }

    fn recheck(&mut self, task: &Task, failed: &FailedCheck) -> Result<()> {
        let changes_since = match &failed.since_ref {
            Some(since) => self.tracker.diff_since(task.id, since).or_else(|_| {
                self.tracker.diff(task.id, None).map(|diff| format!("[Incremental diff unavailable. Full task diff follows.]\n{diff}"))
            }),
            None => self.tracker.diff(task.id, None),
        }.unwrap_or_else(|_| format!("[Diff unavailable. Try crew_diff with task {}.]", task.ord));
        let text = prompts::recheck(failed.role, task.ord, &task.input.title, &failed.findings, &changes_since);
        let status = match failed.role {
            Role::Tester => TaskStatus::Testing,
            Role::Reviewer => TaskStatus::Reviewing,
            _ => bail!("invalid check role"),
        };
        db::status(self.db, self.sid, task.id, status)?;
        self.queue("recheck", failed.role, Some(task.id), text);
        Ok(())
    }

    fn needs_test(&self, task: &Task, stat: &DiffStat) -> bool {
        if !self.enabled(Role::Tester) { return false; }
        if self.state.requested_test.contains(&task.id) { return true; }
        if stat.files.is_empty() { return false; }
        match self.state.config.test {
            Check::Off => false,
            Check::Always => true,
            Check::Auto => !self.task_is_auto(task.id) || self.task_level(task.id) != Level::Simple,
        }
    }

    fn review_each_change(&self, id: TaskId) -> bool {
        match self.state.config.review {
            Check::Off => false,
            Check::Always => true,
            Check::Auto => !self.task_is_auto(id),
        }
    }

    fn needs_per_task_review(&self, task: &Task, stat: &DiffStat) -> bool {
        self.enabled(Role::Reviewer) && (self.state.requested_review.contains(&task.id)
            || !stat.files.is_empty() && self.review_each_change(task.id))
    }

    // In Git mode keep the pre-test capture unless a Reviewer will check a new capture.
    fn review_after_test(&self, task: &Task) -> bool {
        self.enabled(Role::Reviewer) && (self.state.is_goal_fix(task.id)
            || self.state.requested_review.contains(&task.id) || self.review_each_change(task.id))
    }

    fn review_or_accept(&mut self, task: &Task, stat: &DiffStat) -> Result<()> {
        let fix = self.state.is_goal_fix(task.id) && self.enabled(Role::Reviewer);
        if fix || self.needs_per_task_review(task, stat) {
            db::status(self.db, self.sid, task.id, TaskStatus::Reviewing)?;
            let mut text = format!("Review task {}: {}", task.ord, task.input.title);
            if fix {
                text.push_str(&format!("\nUse crew_diff with task {} to verify every final review finding is fixed. \
                    Check for regressions and report in one crew_review call.", task.ord));
            }
            self.queue("review", Role::Reviewer, Some(task.id), text);
        } else {
            self.accept(task.id)?;
        }
        Ok(())
    }

    fn accept(&mut self, id: TaskId) -> Result<()> {
        let stat = self.capture(id, true)?;
        let changed = &self.tracker.tasks[&id].post_review;
        if !changed.is_empty() {
            let names = changed.iter().map(|path| path.display().to_string()).collect::<Vec<_>>();
            self.event("post_review", &format!("Changed after the captured review and left uncommitted: {}", names.join(", ")), json!(names))?;
        }
        db::status(self.db, self.sid, id, TaskStatus::Accepted)?;
        self.state.failed_check.remove(&id);
        self.state.failed_checks.remove(&id);
        let tasks = db::tasks(self.db, self.sid)?;
        let task = tasks.iter().find(|task| task.id == id).context("task does not belong to this crew")?;
        let fix = self.state.is_goal_fix(id);
        if !fix {
            if !self.state.goal_review_tasks.contains(&id) {
                self.state.goal_review_tasks.push(id);
            }
            if self.task_is_auto(id) && self.task_level(id) == Level::Hard
                && self.state.config.review == Check::Auto && self.enabled(Role::Reviewer)
                && !self.state.requested_review.contains(&id)
            {
                self.state.goal_review_needed = true;
            }
        }
        self.event("accepted", &format!("Accepted task {}", task.ord), json!({"task_ord":task.ord,
            "files":stat.files.len(),"stat":stat.stat.lines().last(),"snapshot":self.tracker.mode == Changes::Snapshots,
            "all_done":all_finished(&tasks)}))?;
        if fix {
            self.state.goal_review = None;
        } else if self.start_goal_review(&tasks)? {
            return Ok(());
        }
        if self.user_turn_queued() { return Ok(()); }
        if !self.state.plan_pending_approval && let Some(next) = tasks.iter().find(|t| t.status == TaskStatus::Pending) {
            self.dispatch(Some(next), &format!("Work on task {}: {}", next.ord, next.input.title), None)?;
            return Ok(());
        }
        let summary = if stat.files.is_empty() { "Task accepted.".into() }
            else { format!("Task accepted, {} changed files.", stat.files.len()) };
        self.coordinator("final_summary", Some(id), &summary);
        Ok(())
    }

    fn start_goal_review(&mut self, tasks: &[Task]) -> Result<bool> {
        if self.state.goal_review_tasks.is_empty() || self.state.goal_review.is_some() || self.state.review.is_some()
            || self.state.config.review != Check::Auto || !self.enabled(Role::Reviewer) || !all_finished(tasks) {
            return Ok(false);
        }
        let covered: Vec<_> = tasks.iter().filter(|task| self.state.goal_review_tasks.contains(&task.id)).collect();
        let has_hard = self.state.goal_review_needed || covered.iter().any(|task|
            self.task_is_auto(task.id) && self.task_level(task.id) == Level::Hard
                && !self.state.requested_review.contains(&task.id));
        let has_changes = covered.iter().any(|task| task.diff_stat.as_deref()
            .and_then(|stat| serde_json::from_str::<DiffStat>(stat).ok())
            .is_some_and(|stat| !stat.files.is_empty()));
        if !has_hard || !has_changes { return Ok(false); }
        let numbers: Vec<_> = covered.iter().map(|task| task.ord).collect();
        let reports = db::reports(self.db, self.sid)?;
        self.event("review_start", "Final review of the goal's changes",
            json!({"tasks":self.state.goal_review_tasks,"task_ords":numbers}))?;
        self.state.goal_review_needed = false;
        self.state.goal_review = Some(GoalReview {
            tasks: std::mem::take(&mut self.state.goal_review_tasks), fix_task: None,
        });
        self.queue("final_review", Role::Reviewer, None, prompts::final_review(&covered, &reports));
        Ok(true)
    }

    fn goal_review_failed(&mut self, args: &Value) -> Result<()> {
        self.event("check_failed", &args.to_string(), Value::Null)?;
        let findings = prompts::findings(args);
        let input = TaskInput {
            title: "Address final review findings".into(),
            details_md: findings.clone(),
            verify_md: "Verify every review finding is fixed and no regressions were introduced.".into(),
        };
        db::add_tasks(self.db, self.sid, &[input])?;
        let id = self.db.last_insert_rowid();
        self.state.levels.insert(id, Level::Hard);
        self.state.task_routing.insert(id, Routing::Auto);
        self.state.goal_review.as_mut().context("no goal review running")?.fix_task = Some(id);
        self.state.failed_check.insert(id, FailedCheck { role: Role::Reviewer, findings, since_ref: None });
        if !self.user_turn_queued() {
            let fix_task = self.task(id)?;
            let fix_instruction = format!("Fix all final review findings:\n{}\n\nRun the task verification before calling crew_done.",
                fix_task.input.details_md);
            self.dispatch(Some(&fix_task), &fix_instruction, Some(Level::Hard))?;
        }
        Ok(())
    }

    fn check_failed(&mut self, task: &Task, args: &Value) -> Result<()> {
        let role = self.turn.assignment.role;
        let findings = prompts::check_findings(role, args);
        if role == Role::Reviewer && self.state.is_goal_fix(task.id) {
            self.db.execute("UPDATE crew_tasks SET details_md=?3 WHERE session_id=?1 AND id=?2",
                params![self.sid, task.id, findings])?;
        }
        let since_ref = self.tracker.tasks.get(&task.id).and_then(|entry| entry.after.clone());
        self.state.failed_check.insert(task.id, FailedCheck { role, findings: findings.clone(), since_ref });
        *self.state.failed_checks.entry(task.id).or_default() += 1;
        self.event("check_failed", &args.to_string(), json!(task.tries))?;
        self.escalate(task, "its check failed")?;
        if task.tries < self.state.config.max_tries {
            db::status(self.db, self.sid, task.id, TaskStatus::Running)?;
            if !self.user_turn_queued() {
                let fix = format!(
                    "Fix the {role} findings for task {} ({}):\n{findings}\n\nAddress every finding and run the task verification before calling crew_done.",
                    task.ord, task.input.title
                );
                self.dispatch(Some(task), &fix, None)?;
            }
        } else {
            db::status(self.db, self.sid, task.id, TaskStatus::Blocked)?;
            let text = format!("Task {} reached the try limit. Retry, skip, or stop?", task.ord);
            let id = db::enqueue(self.db, self.sid, Role::Coordinator, &self.turn.key, "try_limit",
                &json!({"task":task.id,"question":text,"options":["retry","skip","stop"]}))?;
            db::resolve(self.db, self.sid, id, "waiting", &Value::Null, "engine")?;
            self.state.waiting = Some(Waiting::Retry { id, task: task.id });
            self.state.status = Status::Waiting;
            self.event("ask_user", &text, json!(id))?;
        }
        Ok(())
    }

    fn ask(&mut self, item: &InboxItem) -> Result<()> {
        let task = self.turn.assignment.task;
        let scope = item.payload["scope"].as_str();
        let sensitive = scope == Some("sensitive") || self.state.config.questions == Questions::Assume && scope != Some("ordinary");
        if !sensitive && item.payload["harder"] == true && self.turn.assignment.role == Role::Executor && let Some(id) = task {
            let task = self.task(id)?;
            if task.tries < self.state.config.max_tries && self.escalate(&task, "the Executor found it harder")? {
                if self.user_turn_queued() {
                    db::resolve(self.db, self.sid, item.id, "answered", &json!("Retry deferred for user input."), "engine")?;
                    return Ok(());
                }
                db::resolve(self.db, self.sid, item.id, "answered", &json!("The task runs again one level up."), "engine")?;
                let reason = item.payload["question"].as_str().unwrap_or_default();
                let note = format!("The last try stopped: {reason}");
                self.dispatch_with_plan(Some(&task), &format!("{}\n{note}", self.turn.assignment.text), None, true)?;
                if self.state.queue[0].role == Role::Executor { self.state.queue[0].again = Some(note); }
                return Ok(());
            }
        }
        let count = self.state.question_count.entry(task.unwrap_or(0)).or_default();
        let at_limit = *count == self.state.config.max_questions_per_task;
        if *count > self.state.config.max_questions_per_task {
            db::resolve(self.db, self.sid, item.id, "rejected", &json!("task question limit reached"), "engine")?;
            self.state.status = Status::Paused;
            self.event("paused", "Task question limit reached", json!(item.id))?;
            return Ok(());
        }
        *count = count.saturating_add(1);
        let text = item.payload["question"].as_str().context("question missing text")?;
        if self.state.config.questions == Questions::Assume && !sensitive && !at_limit {
            let note = format!("Use an ordinary, reversible assumption for: {text}. State the assumption in your outcome.");
            db::resolve(self.db, self.sid, item.id, "answered", &json!(note), "coordinator")?;
            self.event("assumption_requested", &note, json!(item.id))?;
            self.state.decisions.push(prompts::short(&note, 180));
            let mut next = self.turn.assignment.clone();
            next.text = format!("{note}\n{}", next.text);
            next.reason = Some("answer".into());
            next.again = Some(CONTINUE.into());
            self.state.queue.push_front(next);
            return Ok(());
        }
        let options: Vec<String> = item.payload.get("options").cloned().map(serde_json::from_value).transpose()?.unwrap_or_default();
        let options_text = options.join(" | ");
        let question = Question { id: item.id, asking: self.turn.assignment.clone(), text: text.into(),
            options, sensitive, at_limit };
        db::resolve(self.db, self.sid, item.id, "waiting", &Value::Null, "engine")?;
        self.event("question", text, json!({"question_id":item.id,"sensitive":sensitive,"at_limit":at_limit}))?;
        let direction = if sensitive || at_limit { "Forward to the user using crew_ask_user and give the reason." } else { "Answer from known context or forward to the user with a reason." };
        self.coordinator("question", task, &format!("Question {}: {text}{}\n{direction}", item.id,
            if options_text.is_empty() { String::new() } else { format!("\nOptions: {options_text}") }));
        self.state.question = Some(question);
        Ok(())
    }
}

pub fn enqueue_user(store: &Store, sid: &str, command: Command, request: Option<i64>) -> Result<i64> {
    ensure!(store.session(sid)?.workspace == "personal", "team workspace crew is read-only");
    db::enqueue(&store.conn, sid, Role::Coordinator, USER_TURN, USER_KIND, &command.to_wire(request))
}

/// Returns None when the worker has released ownership and the caller should apply or host the command.
pub fn enqueue_running_user(store: &Store, paths: &Paths, sid: &str, command: &Command, request: Option<i64>) -> Result<Option<i64>> {
    let _transition = crate::launch::lock_crew_inbox(paths, sid)?;
    if crate::launch::is_session_active(paths, sid) {
        return enqueue_user(store, sid, command.clone(), request).map(Some);
    }
    Ok(None)
}

pub fn worker(engine: Engine, command: Command) -> Result<String> {
    drive(engine, command, false)
}

/// Runs a crew in the terminal: prints one line per event, takes commands other terminals leave
/// in the DB inbox, and pauses cleanly on Ctrl-C.
pub fn foreground(engine: Engine, command: Command) -> Result<String> {
    interruptible(|| drive(engine, command, true))
}

pub(super) fn interruptible<T>(work: impl FnOnce() -> Result<T>) -> Result<T> {
    extern "C" fn on_signal(_: libc::c_int) {
        INTERRUPT.store(true, Ordering::Relaxed);
    }
    INTERRUPT.store(false, Ordering::Relaxed);
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // SAFETY: the handler only stores to an atomic flag.
    let previous = unsafe { (libc::signal(libc::SIGINT, handler), libc::signal(libc::SIGTERM, handler)) };
    let result = work();
    INTERRUPT.store(false, Ordering::Relaxed);
    // SAFETY: restores the handlers saved above.
    unsafe {
        libc::signal(libc::SIGINT, previous.0);
        libc::signal(libc::SIGTERM, previous.1);
    }
    result
}

/// Applies one command to a crew nobody is running, then leaves it as it is.
pub fn apply_direct(mut engine: Engine, command: Command, request: Option<i64>) -> Result<String> {
    let _lock = crate::launch::ActiveSessionLock::try_acquire(&engine.paths, &engine.sid)?;
    engine.reload()?;
    engine.apply(command, request)?;
    Ok(engine.runtime.status.to_string())
}

const PERMISSION_RESTART: &str = "Agent process ended while waiting for permission. The turn starts again when you resume.";

pub(super) static INTERRUPT: AtomicBool = AtomicBool::new(false);

impl Engine {
    fn waiting_id(&self) -> Option<i64> {
        self.runtime.waiting.as_ref().map(|w| match w {
            Waiting::Question(q) => q.id,
            Waiting::User { id, .. } | Waiting::Permission { id, .. } | Waiting::Retry { id, .. } => *id,
        })
    }

    fn has_orphaned_permission(&self) -> bool {
        !matches!(self.source, DriverSource::Mock(_))
            && matches!(self.runtime.waiting, Some(Waiting::Permission { .. }))
            && self.runtime.active.as_ref().is_some_and(|turn| !self.drivers.contains_key(&turn.assignment.role))
    }

    fn reload(&mut self) -> Result<()> {
        let row = db::crew(&self.store.conn, &self.sid)?;
        self.runtime = load_runtime(&self.store.conn, &self.sid, &row.runtime)?;
        self.roles = row.roles;
        self.tracker = serde_json::from_str(&row.tracker)?;
        if self.has_orphaned_permission() {
            let tx = self.store.immediate_tx()?;
            let Some(Waiting::Permission { id, .. }) = self.runtime.waiting.take() else { unreachable!() };
            let turn = self.runtime.active.clone().context("permission has no active turn")?;
            self.runtime.status = Status::Paused;
            self.runtime.limit_pause = false;
            self.runtime.queue.push_front(turn.assignment.clone());
            db::resolve(&tx, &self.sid, id, "cancelled", &Value::Null, "engine")?;
            discard_calls(&tx, &self.sid, &db::inbox(&tx, &self.sid, &turn.key)?)?;
            close_turn(&tx, &self.sid, &mut self.runtime, &turn, "paused")?;
            self.log(&tx, "permission_cancelled", Some(&turn), PERMISSION_RESTART, json!(id))?;
            self.checkpoint(&tx)?;
            tx.commit()?;
        }
        if let Some(active) = self.runtime.active.as_mut()
            && !self.drivers.contains_key(&active.assignment.role)
            && active.driver_id.take().is_some()
        {
            self.checkpoint(&self.store.conn)?;
        }
        Ok(())
    }

    /// Applies the commands other terminals queued; a failing one is rejected with its error.
    pub(super) fn drain_user(&mut self) -> Result<()> {
        for item in db::user_commands(&self.store.conn, &self.sid)? {
            // Claim it first: a crash after apply must not make the next engine apply it again.
            if !db::take_user(&self.store.conn, &self.sid, item.id)? {
                continue;
            }
            let result = Command::from_wire(&item.payload).and_then(|(command, request)| self.apply(command, request));
            let (status, answer) = match result {
                Ok(()) => ("applied", Value::Null),
                Err(error) => ("rejected", json!(format!("{error:#}"))),
            };
            db::finish_user(&self.store.conn, &self.sid, item.id, status, &answer)?;
        }
        Ok(())
    }

    fn print_new(&self, last: &mut i64) -> Result<()> {
        for event in db::events_after(&self.store.conn, &self.sid, *last)? {
            *last = event.id;
            let time = chrono::DateTime::from_timestamp_millis(event.ts).map(|t| t.with_timezone(&chrono::Local).format("%H:%M:%S").to_string()).unwrap_or_default();
            let who = event.role.map(|r| format!(" {r}")).unwrap_or_default();
            let task = event.task_id.map(|t| format!("#{t}")).unwrap_or_default();
            println!("{time} {}{who}{task} {}", event.kind, prompts::short(&event.text.replace('\n', " "), 120));
        }
        Ok(())
    }
}

enum RunMode {
    Worker,
    Foreground,
    Hosted(Arc<AtomicU64>),
}

pub struct Hosted {
    pub job: JoinHandle<Result<String>>,
    pub request: Option<i64>,
    pub(crate) git: Arc<super::changes::GitCancellation>,
}

pub fn host(mut engine: Engine, command: Command, changes: Arc<AtomicU64>,
    queued: Option<(Command, Option<i64>)>) -> Result<Hosted> {
    let (lock, request) = prepare(&mut engine, queued)?;
    spawn_host(engine, command, changes, lock, request)
}

pub(crate) fn host_new(mut engine: Engine, changes: Arc<AtomicU64>) -> Result<Hosted> {
    let (lock, request) = match prepare(&mut engine, None) {
        Ok(prepared) => prepared,
        Err(error) => {
            engine.cancel_start()?;
            return Err(error);
        }
    };
    spawn_host(engine, Command::Run, changes, lock, request)
}

fn spawn_host(engine: Engine, command: Command, changes: Arc<AtomicU64>,
    lock: crate::launch::ActiveSessionLock, request: Option<i64>) -> Result<Hosted> {
    let git = Arc::new(super::changes::GitCancellation::default());
    let cancel = Arc::clone(&git);
    let job = thread::Builder::new().name("frag-crew".into()).spawn(move || {
        super::changes::with_git_cancellation(cancel, || run_loop(engine, command, RunMode::Hosted(changes), lock))
    })?;
    Ok(Hosted { job, request, git })
}

fn prepare(engine: &mut Engine, queued: Option<(Command, Option<i64>)>) -> Result<(crate::launch::ActiveSessionLock, Option<i64>)> {
    let _transition = crate::launch::lock_crew_inbox(&engine.paths, &engine.sid)?;
    let lock = crate::launch::ActiveSessionLock::try_acquire(&engine.paths, &engine.sid)?;
    engine.reload()?;
    // Commands left from an earlier engine would apply silently now (a stale stop, a discard).
    db::cancel_stale_user(&engine.store.conn, &engine.sid, "engine restarted before it was applied")?;
    let request = queued.map(|(command, request)| enqueue_user(&engine.store, &engine.sid, command, request)).transpose()?;
    Ok((lock, request))
}

fn drive(mut engine: Engine, command: Command, live: bool) -> Result<String> {
    thread::Builder::new().name("frag-crew".into()).spawn(move || {
        let (lock, _) = prepare(&mut engine, None)?;
        run_loop(engine, command, if live { RunMode::Foreground } else { RunMode::Worker }, lock)
    })?.join().map_err(|_| anyhow::anyhow!("crew worker panicked"))?
}

fn run_loop(mut engine: Engine, command: Command, mode: RunMode, lock: crate::launch::ActiveSessionLock) -> Result<String> {
    let mut lock = Some(lock);
    let live = !matches!(mode, RunMode::Worker);
    let foreground = matches!(mode, RunMode::Foreground);
    let mut last = if foreground { db::events(&engine.store.conn, &engine.sid)?.last().map_or(0, |e| e.id) } else { 0 };
    engine.command(command)?;
    if live { engine.resume_if_due()?; }
    let mut announced = None;
    loop {
        let before = engine.store.conn.total_changes();
        if foreground && INTERRUPT.load(Ordering::Relaxed) {
            if engine.runtime.status == Status::Running || engine.memory_active() {
                engine.pause("Interrupted by Ctrl-C", Value::Null)?;
            }
            engine.shutdown_all();
            break;
        }
        if live && let Err(error) = engine.drain_user() {
            if !matches!(mode, RunMode::Hosted(_)) { return Err(error); }
            // A hosted loop must not end as `running` with no engine: pause like a failed step.
            engine.reload()?;
            engine.pause(&format!("{error:#}"), Value::Null)?;
            break;
        }
        if engine.released { break; }
        if foreground {
            engine.print_new(&mut last)?;
        }
        // total_changes is connection-local and cheap even for a long transcript.
        let step = engine.step();
        if let RunMode::Hosted(changes) = &mode
            && engine.store.conn.total_changes() != before
        {
            changes.fetch_add(1, Ordering::Relaxed);
        }
        match step {
            Ok(true) => {}
            // Keep the driver alive because a pending permission belongs to its process.
            Ok(false) if live && engine.runtime.status == Status::Waiting => {
                let id = engine.waiting_id();
                if foreground && announced != id {
                    announced = id;
                    engine.print_new(&mut last)?;
                    if let Some(id) = id {
                        println!("waiting for you: frag crew answer {} {id} <text>{}", engine.sid,
                            if matches!(engine.runtime.waiting, Some(Waiting::Permission { .. })) { " (allow or deny)" } else { "" });
                    }
                }
                thread::sleep(Duration::from_millis(250));
            }
            // Paused by a rate limit with a known reset: wait here and resume by itself.
            Ok(false) if live && engine.next_resume().is_some() => {
                if !engine.resume_if_due()? {
                    thread::sleep(Duration::from_millis(250));
                }
            }
            Ok(false) if live && engine.runtime.status == Status::Done => {
                let _transition = crate::launch::lock_crew_inbox(&engine.paths, &engine.sid)?;
                if !db::user_commands(&engine.store.conn, &engine.sid)?.is_empty() {
                    continue;
                }
                // A sender either queued before this check or can take ownership itself.
                drop(lock.take());
                break;
            }
            Ok(false) => break,
            Err(error) => {
                // Recover the durable checkpoint before recording an error. Never persist an
                // in-memory transition from a failed transaction.
                engine.reload()?;
                engine.pause(&format!("{error:#}"), Value::Null)?;
                break;
            }
        }
    }
    if lock.is_some() {
        engine.release_memory_driver();
        let _transition = crate::launch::lock_crew_inbox(&engine.paths, &engine.sid)?;
        let _ = db::cancel_stale_user(&engine.store.conn, &engine.sid, "engine ended before it was applied");
        drop(lock.take());
    }
    if foreground {
        engine.print_new(&mut last)?;
    }
    Ok(engine.runtime.status.to_string())
}

impl Drop for Engine {
    fn drop(&mut self) { self.release_memory_driver(); }
}

impl Live {
    fn shutdown(mut self) {
        let _ = self.driver.interrupt();
        let _ = self.driver.shutdown();
    }
}

fn shutdown_drivers(drivers: &mut BTreeMap<Role, Live>) {
    for live in std::mem::take(drivers).into_values() { live.shutdown(); }
}
