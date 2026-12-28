//! Claude's SDK stream. A PreToolUse hook inside the connection asks frag before every tool. The hook
//! cannot wait for a person: it says "ask", and Claude sends a permission request that can.

use super::*;
use crate::adapters::claude::role_mode;
use crate::crew::def::Access;
use std::collections::{BTreeMap, BTreeSet};
use std::process::Command;

#[cfg(test)]
mod tests;

/// How long the hook may take. Claude refuses the call after `HOOK_TIMEOUT`, so frag asks before that.
const HOOK_TIMEOUT: Duration = Duration::from_secs(4);
const HOOK_LIMIT: Duration = Duration::from_secs(3);
const STOPPED: &str = "The user stopped this turn.";
/// How long the notification of a task may come after the news that it has ended.
const OUTPUT_WAIT: Duration = Duration::from_secs(1);
/// How long Claude may take to begin the turn it was given after one it had begun itself.
const OWN_TURN: Duration = Duration::from_secs(10);

struct Pending {
    call: ToolCall,
    kind: OwnedKind,
    what: String,
    reply: Reply,
}

/// What a decision is about. It holds for nothing else.
#[derive(PartialEq)]
struct ToolCall {
    /// "" for a request that belongs to no tool.
    id: String,
    name: String,
    input: Value,
    /// The subagent that calls.
    agent: Option<String>,
}

/// Where the decision goes.
enum Reply {
    /// To the hook. `auto`: Claude checks a call that gets no decision.
    Hook { until: Instant, auto: bool },
    /// The hook said "ask": to the permission request that follows.
    Following,
    /// The decision came before that request. A refusal has its reason.
    Decided(Option<String>),
    Permission(RequestId),
    /// A request frag does not know.
    Unsupported,
}

/// Claude's task notification points to its per-session scratch output.
fn task_output(frame: &Value, session: &str) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    use std::os::unix::fs::OpenOptionsExt;
    let path = Path::new(frame["output_file"].as_str()?);
    let name = format!("{}.output", frame["task_id"].as_str()?);
    let root = std::env::temp_dir().join(format!("claude-{}", unsafe { libc::geteuid() }));
    let relative = path.strip_prefix(&root).ok()?;
    let parts: Vec<_> = relative.components().collect();
    use std::path::Component::Normal;
    if !matches!(parts.as_slice(), [Normal(_), Normal(native), Normal(dir), Normal(file)]
        if *native == session && *dir == "tasks" && *file == name.as_str())
    {
        return None;
    }
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    let mut file = std::fs::OpenOptions::new().read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY).open(root).ok()?;
    for (at, component) in parts.iter().enumerate() {
        let name = CString::new(component.as_os_str().as_bytes()).ok()?;
        let flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK
            | if at + 1 == parts.len() { 0 } else { libc::O_DIRECTORY };
        let fd = unsafe { libc::openat(file.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 { return None; }
        file = unsafe { std::fs::File::from_raw_fd(fd) };
    }
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.nlink() != 1 { return None; }
    const LIMIT: u64 = 16 * 1024;
    file.seek(SeekFrom::Start(meta.len().saturating_sub(LIMIT))).ok()?;
    let mut bytes = Vec::new();
    file.take(LIMIT).read_to_end(&mut bytes).ok()?;
    Some(crate::crew::db::task_tail(&String::from_utf8_lossy(&bytes)).into())
}

/// A call that may run, until it runs or ends. `left`: only Claude's own check can still let it.
struct Passed { request: RequestId, left: bool }

struct Task {
    info: BackgroundTask,
    command: Option<String>,
    notified: bool,
    /// The runner knows that it has ended, but its notification has not come.
    told: bool,
    wait_for_output: Option<Instant>,
}

pub(super) struct ClaudeDriver {
    child: JsonChild,
    /// Removed with the driver.
    _files: Vec<crate::launch::PrivateFile>,
    cwd: PathBuf,
    access: Access,
    /// Claude's own permission mode, and whether the process started without edit tools.
    native_mode: &'static str,
    planned: bool,
    native_id: String,
    resume_prompt: Option<String>,
    active: bool,
    /// The turn belongs to a text of frag, whose result is still to come.
    asked: bool,
    /// What the running turn got besides, by the ids Claude repeats once it has read it.
    added: VecDeque<String>,
    /// The answer of a turn that ended before it had read all of that.
    first: String,
    /// A turn Claude had begun itself came first. Until then the one for frag's text has to begin.
    begins: Option<Instant>,
    interrupting: bool,
    /// Claude's totals at the end of the last turn. None: the session was resumed, and they go on from before.
    usage: Option<Tokens>,
    /// What each message of a subagent used until then, by its id.
    helpers: BTreeMap<String, Tokens>,
    /// The same for each subagent that runs, by its id.
    spent: BTreeMap<String, BTreeMap<String, Tokens>>,
    /// Those of them that have ended.
    ended: BTreeSet<String>,
    /// The quota Claude refused last, with its reset.
    limit: Option<Option<i64>>,
    events: VecDeque<DriverEvent>,
    pending: BTreeMap<RequestId, Pending>,
    seen_requests: VecDeque<RequestId>,
    seen_responses: VecDeque<RequestId>,
    /// Calls that were given up. Their replies mean nothing any more.
    unanswered: VecDeque<RequestId>,
    hooks: BTreeMap<String, Option<PathBuf>>,
    tools: BTreeMap<String, OwnedKind>,
    /// By the ids of the calls.
    passed: BTreeMap<String, Passed>,
    refused: VecDeque<String>,
    agents: BTreeMap<String, String>,
    tasks: BTreeMap<String, Task>,
    /// What it takes behind `/`, each with whether the user or a plugin made it.
    commands: Vec<(AgentCommand, bool)>,
    /// Those of them that are skills: by the folders and the names, until its first turn tells.
    skills: BTreeSet<String>,
    skills_seen: bool,
    /// Skills of the user's account. Only in the first turn they have a name in front.
    synced: BTreeSet<String>,
    /// Claude's own list of tasks by their ids, and the calls that make a new one. It stays for the whole session: only
    /// those the present turn made or changed (true) are its plan.
    plan: Vec<(String, PlanStep, bool)>,
    new_steps: BTreeMap<String, String>,
    room: Room,
    /// The model of the role's last message, and what fits in its context. Claude says that only at the end of a turn.
    model: String,
    window: Option<u64>,
}

impl ClaudeDriver {
    pub fn launch(mut command: Command, role: &RoleStart<'_>, servers: RoleServers, paths: &Paths) -> Result<Self> {
        let files = crate::adapters::claude::role_files(&mut command, role, &servers, paths)?;
        // Claude would name a new session only in its first turn.
        let native_id = role.resume.map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_owned);
        if role.resume.is_none() { command.args(["--session-id", &native_id]); }
        let mut driver = Self::new(JsonChild::spawn(&mut command)?, role, native_id);
        driver._files = files;
        let init = driver.control(json!({"subtype":"initialize","hooks":{"PreToolUse":[
            {"matcher":null,"hookCallbackIds":["frag-permission"],"timeout":HOOK_TIMEOUT.as_secs()}
        ]}}), START_TIMEOUT)?;
        for entry in rows(&init["commands"]).take(MAX_PENDING) {
            let (name, source) = (strings(&entry["name"]), strings(&entry["source"]));
            // Those of a plugin have its name in front, and no source.
            let plugin = name.contains(':');
            driver.add_command(name, strings(&entry["description"]), entry["builtin"] != true && (plugin || !source.is_empty()));
            if plugin { driver.skills.insert(name.into()); }
            if source == "synced" { driver.synced.insert(name.into()); }
        }
        driver.skills.extend(crate::crew::commands::skill_files(paths, AgentKind::Claude, role.cwd).into_keys());
        driver.events.push_front(DriverEvent::Ready { native_id: driver.native_id.clone() });
        Ok(driver)
    }

    fn new(child: JsonChild, role: &RoleStart<'_>, native_id: String) -> Self {
        Self {
            child, _files: Vec::new(), cwd: role.cwd.to_owned(), native_id,
            access: role.def.access, native_mode: role_mode(role.mode, role.def.access), planned: role.mode == Mode::Plan,
            resume_prompt: role.resume.filter(|_| !role.prompt.is_empty()).map(|_| role.prompt.to_owned()),
            active: false, asked: false, added: VecDeque::new(), first: String::new(), begins: None, interrupting: false, usage: role.resume.is_none().then(Tokens::default), helpers: BTreeMap::new(), spent: BTreeMap::new(), ended: BTreeSet::new(), limit: None, events: VecDeque::new(),
            pending: BTreeMap::new(), seen_requests: VecDeque::new(), seen_responses: VecDeque::new(),
            unanswered: VecDeque::new(),
            hooks: BTreeMap::new(), tools: BTreeMap::new(), passed: BTreeMap::new(), refused: VecDeque::new(),
            agents: BTreeMap::new(), tasks: BTreeMap::new(), commands: Vec::new(), skills: BTreeSet::new(), skills_seen: false, synced: BTreeSet::new(),
            plan: Vec::new(), new_steps: BTreeMap::new(), room: Room::default(), model: String::new(), window: None,
        }
    }

    fn control(&mut self, request: Value, timeout: Duration) -> Result<Value> {
        let id = uuid::Uuid::new_v4().to_string();
        self.child.send(&json!({"type":"control_request","request_id":id,"request":request}))?;
        let deadline = Instant::now() + timeout;
        let mut bytes = 0;
        while bytes < MAX_BACKLOG {
            // A hook does not wait for this reply.
            self.late_hooks()?;
            let hooks = self.pending.values().filter_map(|pending| match pending.reply { Reply::Hook { until, .. } => Some(until), _ => None });
            let until = hooks.fold(deadline, Instant::min);
            let Some(item) = self.child.read_until(until) else {
                if until < deadline && until <= Instant::now() { continue; }
                break;
            };
            match item {
                Item::Json(frame) if frame["type"] == "control_response" && frame["response"]["request_id"] == id => {
                    remember(&mut self.seen_responses, &id);
                    ensure!(frame["response"]["subtype"] == "success", "Claude rejected {}", request["subtype"]);
                    return Ok(frame["response"]["response"].clone());
                }
                Item::Json(frame) => {
                    bytes += frame.to_string().len();
                    self.frame(&frame)?;
                }
                other => {
                    let error = format!("Claude {}: {}", request["subtype"], broken(&other));
                    self.events.extend(child_event(other));
                    anyhow::bail!("{error}");
                }
            }
        }
        remember(&mut self.unanswered, &id);
        anyhow::bail!("Claude {} got no reply in time", request["subtype"])
    }

    fn response(&mut self, id: &str, body: Value) -> Result<()> {
        self.child.send(&json!({"type":"control_response","response":{
            "subtype":"success","request_id":id,"response":body
        }}))
    }

    /// Answers the hook. Claude runs the tool after an error reply, so this is the only form.
    fn hook_reply(&mut self, id: &str, decision: &str, reason: &str) -> Result<()> {
        self.response(id, json!({"hookSpecificOutput":{"hookEventName":"PreToolUse",
            "permissionDecision":decision,"permissionDecisionReason":reason}}))
    }

    fn ask(&mut self, id: &str) -> Result<()> { self.hook_reply(id, "ask", "frag asks the user") }

    /// Sends the decision of the request `id` to where Claude waits for it.
    fn answer(&mut self, id: &str, pending: &Pending, refusal: Option<&str>) -> Result<()> {
        if refusal.is_some() && !pending.call.id.is_empty() { remember(&mut self.refused, &pending.call.id); }
        match (&pending.reply, refusal) {
            (Reply::Hook { .. }, None) => self.hook_reply(id, "allow", "allowed by frag"),
            (Reply::Hook { .. }, Some(reason)) => self.hook_reply(id, "deny", reason),
            (Reply::Permission(id), None) => self.response(id, json!({"behavior":"allow","updatedInput":pending.call.input})),
            (Reply::Permission(id), Some(reason)) => self.response(id, json!({"behavior":"deny","message":reason})),
            (Reply::Following | Reply::Decided(_), _) => Ok(()),
            (Reply::Unsupported, reason) => self.child.send(&json!({"type":"control_response","response":{
                "subtype":"error","request_id":id,"error":reason
            }})),
        }
    }

    /// Drops a request that Claude no longer waits for.
    fn withdraw(&mut self, id: &str) {
        let Some(pending) = self.pending.remove(id) else { return };
        if !matches!(pending.reply, Reply::Decided(Some(_))) {
            self.events.push_back(DriverEvent::PermissionCancelled { id: id.into() });
        }
    }

    fn pending_of(&self, matches: impl Fn(&RequestId, &Pending) -> bool) -> Option<RequestId> {
        self.pending.iter().find(|(id, pending)| matches(id, pending)).map(|(id, _)| id.clone())
    }

    /// The runner has not decided in time, or its policy failed.
    fn late_hooks(&mut self) -> Result<()> {
        let now = Instant::now();
        while let Some(id) = self.pending_of(|_, pending| matches!(pending.reply, Reply::Hook { until, .. } if until <= now)) {
            self.ask(&id)?;
            if let Some(pending) = self.pending.get_mut(&id) { pending.reply = Reply::Following; }
        }
        Ok(())
    }

    fn frame(&mut self, frame: &Value) -> Result<()> {
        match frame["type"].as_str() {
            Some("system") => self.system(frame),
            Some("control_request") => self.incoming(frame)?,
            Some("control_cancel_request") => {
                let id = strings(&frame["request_id"]);
                let waiting = self.pending_of(|key, pending| match &pending.reply {
                    Reply::Hook { .. } | Reply::Unsupported => key == id,
                    Reply::Permission(request) => request == id,
                    Reply::Following | Reply::Decided(_) => false,
                });
                if let Some(id) = waiting { self.withdraw(&id); }
            }
            Some("control_response") => {
                let id = strings(&frame["response"]["request_id"]);
                // Its replies that came too late, and those of frag, which it repeats like the user's messages.
                if self.unanswered.iter().chain(&self.seen_requests).any(|known| known == id) { return Ok(()); }
                let why = if self.seen_responses.iter().any(|previous| previous == id) { "duplicate" } else { "unexpected" };
                self.protocol(format!("{why} Claude control response"));
            }
            Some("user") if frame["isReplay"] == true => {
                let Some(at) = self.added.iter().position(|id| frame["uuid"] == id.as_str()) else { return Ok(()) };
                self.added.remove(at);
                // Also the turn for one that came late has begun with it.
                self.begins = None;
                self.events.push_back(DriverEvent::Added(true));
            }
            Some("assistant" | "user") => self.message(frame),
            Some("rate_limit_event") => {
                let info = &frame["rate_limit_info"];
                self.limit = (info["status"] == "rejected").then(|| info["resetsAt"].as_i64());
            }
            Some("result") => self.result(frame),
            _ => {}
        }
        Ok(())
    }

    fn protocol(&mut self, message: impl Into<String>) {
        self.child.fail(message.into());
    }

    fn write_turn(&mut self, content: Value) -> Result<()> {
        ensure!(!self.active, "Claude turn is already active");
        self.child.send(&json!({"type":"user","message":{"role":"user","content":content},
            "session_id":"","parent_tool_use_id":null}))?;
        self.asked = true;
        self.begin_turn();
        Ok(())
    }

    fn begin_turn(&mut self) {
        self.begins = None;
        if self.active { return; }
        self.active = true;
        self.new_steps.clear();
        self.plan.retain(|(_, step, _)| step.state != StepState::Done);
        for (.., present) in &mut self.plan { *present = false; }
        self.events.push_back(DriverEvent::TurnStarted);
    }

    fn system(&mut self, frame: &Value) {
        match frame["subtype"].as_str() {
            Some("init") => {
                if frame["session_id"] != self.native_id.as_str() {
                    self.protocol("Claude opened another session");
                    return;
                }
                self.begin_turn();
                if frame["skills"].is_array() {
                    self.skills = rows(&frame["skills"]).filter_map(Value::as_str).map(str::to_owned).collect();
                    self.skills_seen = true;
                }
            }
            Some("task_started") if frame["task_type"] == "local_agent" => {
                let id = strings(&frame["task_id"]);
                self.register_agent(id, Some(strings(&frame["description"])));
                if let Some(name) = self.agents.get(id) && !self.spent.contains_key(id) {
                    // One that had ended goes on.
                    if self.ended.remove(id) { self.events.push_back(DriverEvent::SubagentStarted { native_id: id.into(), name: name.clone() }); }
                    self.spent.insert(id.into(), BTreeMap::new());
                }
            }
            Some("task_started") if frame["task_type"] == "local_bash" => {
                let command = self.tools.get(strings(&frame["tool_use_id"])).and_then(|kind| match kind {
                    OwnedKind::Command(line) => Some(line.clone()), _ => None,
                });
                self.task_started(frame, command);
                self.runs(strings(&frame["tool_use_id"]));
                self.events.push_back(DriverEvent::BackgroundChanged);
            }
            Some("background_tasks_changed") => {
                let listed = |id: &str| rows(&frame["tasks"]).any(|task|
                    task["task_type"] == "local_bash" && task["task_id"] == id);
                // Its end can come after the list. The notification has the exit code and the output.
                for (id, task) in self.tasks.iter_mut().filter(|(_, task)| task.info.running) {
                    if listed(id) { task.wait_for_output = None; }
                    else { task.wait_for_output.get_or_insert_with(|| Instant::now() + OUTPUT_WAIT); }
                }
                for task in rows(&frame["tasks"]).filter(|task| task["task_type"] == "local_bash") {
                    self.task_started(task, None);
                    if self.tasks.len() >= MAX_PENDING { break; }
                }
                self.events.push_back(DriverEvent::BackgroundChanged);
            }
            Some("task_updated" | "task_notification") => {
                self.agent_done(frame);
                self.task_done(frame);
            }
            Some("compact_boundary") if is_own(frame) => {
                let size = |name| frame["compact_metadata"][name].as_u64();
                let mut made = self.room.made();
                if let DriverEvent::Compacted { before, after } = &mut made {
                    *before = size("pre_tokens").or(*before);
                    *after = size("post_tokens");
                }
                self.room.now = None;
                self.events.push_back(made);
            }
            _ => {}
        }
    }

    fn register_agent(&mut self, id: &str, name: Option<&str>) {
        if id.is_empty() { return; }
        if let Some(previous) = self.agents.get_mut(id) {
            if previous == id && let Some(name) = name.filter(|name| !name.is_empty()) {
                name.clone_into(previous);
            }
            return;
        }
        if self.agents.len() >= MAX_PENDING {
            self.protocol("too many Claude subagent ids");
            return;
        }
        let name = name.filter(|name| !name.is_empty()).unwrap_or(id).to_owned();
        self.events.push_back(DriverEvent::SubagentStarted { native_id: id.into(), name: name.clone() });
        self.agents.insert(id.into(), name);
    }

    /// Claude says it twice: the first counts.
    fn agent_done(&mut self, frame: &Value) {
        let id = strings(&frame["task_id"]);
        let ok = match frame["status"].as_str().unwrap_or_else(|| strings(&frame["patch"]["status"])) {
            "completed" => Some(true),
            "failed" => Some(false),
            "killed" | "stopped" => None,
            _ => return,
        };
        let Some(spent) = self.spent.remove(id) else { return };
        self.ended.insert(id.into());
        let tokens = spent.into_values().fold(Tokens::default(), |mut all, message| { all += message; all });
        self.events.push_back(DriverEvent::SubagentEnded { native_id: id.into(), ok, tokens: (tokens != Tokens::default()).then_some(tokens) });
    }

    fn task_started(&mut self, frame: &Value, command: Option<String>) {
        let id = strings(&frame["task_id"]);
        if id.is_empty() { return; }
        if let Some(task) = self.tasks.get_mut(id) {
            if let Some(line) = command {
                task.info.title.clone_from(&line);
                task.command = Some(line);
            }
            return;
        }
        if self.tasks.len() >= MAX_PENDING {
            if let Some(done) = self.tasks.values().find(|task| !task.info.running && task.wait_for_output.is_none()).map(|task| task.info.id.clone()) {
                self.tasks.remove(&done);
            } else {
                self.protocol("too many Claude background tasks");
                return;
            }
        }
        let title = command.clone().unwrap_or_else(|| clipped_tail(strings(&frame["description"])).into());
        let info = BackgroundTask { id: id.into(), title, running: true, ok: None };
        self.tasks.insert(id.into(), Task { info, command, notified: false, told: false, wait_for_output: None });
    }

    fn task_done(&mut self, frame: &Value) {
        let Some(task) = self.tasks.get_mut(strings(&frame["task_id"])) else { return };
        let status = frame["status"].as_str().unwrap_or_else(|| strings(&frame["patch"]["status"]));
        let ok = match status {
            "completed" => Some(true),
            "failed" => Some(false),
            "killed" | "stopped" => None,
            _ => return,
        };
        let notification = frame["subtype"] == "task_notification";
        // The notification follows the status patch and carries the output.
        if task.notified || task.told && !notification { return; }
        task.info.running = false;
        task.info.ok = ok;
        if !notification {
            task.wait_for_output.get_or_insert_with(|| Instant::now() + OUTPUT_WAIT);
            return;
        }
        task.wait_for_output = None;
        task.notified = true;
        let summary = strings(&frame["summary"]);
        let tail = if notification { task_output(frame, &self.native_id).unwrap_or_else(|| summary.into()) } else { String::new() };
        self.events.push_back(DriverEvent::TaskFinished { id: task.info.id.clone(),
            line: task.command.clone().unwrap_or_else(|| task.info.title.clone()), ok,
            exit: ok.and_then(|_| exit_code(summary)), tail });
        self.events.push_back(DriverEvent::BackgroundChanged);
    }

    /// Claude forgets no task that runs.
    fn has_ended(&self, id: &str) -> bool {
        self.tasks.get(id).is_none_or(|task| !task.info.running || task.wait_for_output.is_some())
    }

    fn pass(&mut self, call: &str, request: &str, left: bool) {
        if call.is_empty() { return; }
        if self.passed.len() >= MAX_PENDING && !self.passed.contains_key(call) {
            self.protocol("too many Claude tool calls");
            return;
        }
        self.passed.insert(call.into(), Passed { request: request.into(), left });
    }

    /// The runner hears of a call that was left to Claude when it runs.
    fn runs(&mut self, call: &str) {
        let Some(passed) = self.passed.get_mut(call) else { return };
        if std::mem::take(&mut passed.left) { self.events.push_back(DriverEvent::Runs { id: passed.request.clone() }); }
    }

    /// What let this call run does not count any more: it was refused, or Claude asks about it again.
    fn does_not_run(&mut self, call: &str) {
        if let Some(passed) = self.passed.remove(call) { self.events.push_back(DriverEvent::PermissionCancelled { id: passed.request }); }
    }

    fn add_command(&mut self, name: &str, about: &str, made: bool) {
        let name = name.trim_start_matches('/');
        if !name.is_empty() && self.commands.len() < MAX_PENDING
            && !self.commands.iter().any(|(entry, _)| entry.name == name)
        {
            self.commands.push((AgentCommand { name: name.into(), about: clipped_tail(about).into(), skill: false }, made));
        }
    }

    fn incoming(&mut self, frame: &Value) -> Result<()> {
        let id = strings(&frame["request_id"]);
        let incoming = &frame["request"];
        let method = strings(&incoming["subtype"]);
        if !id.is_empty() && (self.pending.contains_key(id) || !remember(&mut self.seen_requests, id)) {
            self.protocol("duplicate Claude request id");
            return Ok(());
        }
        if method == "hook_callback" && !id.is_empty() { return self.hook(id, incoming); }
        let name = strings(&incoming["tool_name"]);
        let tool = strings(&incoming["tool_use_id"]);
        let permission = method == "can_use_tool" && !id.is_empty();
        let agent = incoming["agent_id"].as_str().filter(|id| !id.is_empty()).map(str::to_owned);
        let cwd = self.hooks.get(tool).and_then(Option::as_ref).cloned().unwrap_or_else(|| self.cwd.clone());
        let kind = if permission { tool_kind(name, &incoming["input"], &cwd) } else { OwnedKind::Unknown };
        let reply = if permission { Reply::Permission(id.into()) } else { Reply::Unsupported };
        let call = ToolCall { id: tool.into(), name: name.into(), input: incoming["input"].clone(), agent };
        let card = self.pending_of(|_, pending| permission && pending.call.id == tool
            && matches!(pending.reply, Reply::Following | Reply::Decided(_)));
        if let Some(card) = card {
            // The hook saw this call, unless another hook has changed it since.
            if let Some(pending) = self.pending.get_mut(&card).filter(|pending| pending.call == call) {
                let Reply::Decided(refusal) = std::mem::replace(&mut pending.reply, reply) else { return Ok(()) };
                let Some(pending) = self.pending.remove(&card) else { return Ok(()) };
                self.answer(&card, &pending, refusal.as_deref())?;
                // Only now the runner may count on the yes.
                if refusal.is_none() {
                    self.pass(tool, &card, false);
                    self.events.push_back(DriverEvent::Answered { id: card });
                }
                return Ok(());
            }
            self.withdraw(&card);
        }
        if permission { self.does_not_run(tool); }
        let about = (kind == OwnedKind::Unknown).then(|| format!("Claude {method} {name}"));
        let note = about.or_else(|| incoming["decision_reason"].as_str().map(str::to_owned));
        let key = if id.is_empty() { format!("missing-{}", uuid::Uuid::new_v4()) } else { id.to_owned() };
        let what = request_label(Some(&kind), if name.is_empty() { method } else { name });
        self.report(key, Pending { call, kind, what, reply }, &cwd, note.as_deref())?;
        if id.is_empty() { self.protocol("Claude request cannot be tracked"); }
        Ok(())
    }

    /// Claude waits here for a few seconds, before every tool, also of a subagent.
    fn hook(&mut self, id: &str, incoming: &Value) -> Result<()> {
        let input = &incoming["input"];
        let tool = input["tool_use_id"].as_str().or_else(|| incoming["tool_use_id"].as_str()).unwrap_or_default();
        let full = self.hooks.len() >= MAX_PENDING || self.pending.len() >= MAX_PENDING;
        if full || tool.is_empty() || self.hooks.contains_key(tool) || input["hook_event_name"] != "PreToolUse" {
            // Nothing ties this to a call. Claude asks with a request of its own.
            return self.ask(id);
        }
        let hook_cwd = input["cwd"].as_str().filter(|cwd| Path::new(cwd).is_absolute()).map(PathBuf::from);
        let cwd = hook_cwd.clone().unwrap_or_else(|| self.cwd.clone());
        let agent = input["agent_id"].as_str().filter(|id| !id.is_empty()).map(str::to_owned);
        let name = strings(&input["tool_name"]);
        let call = ToolCall { id: tool.into(), name: name.into(), input: input["tool_input"].clone(), agent };
        self.hooks.insert(tool.into(), hook_cwd);
        let kind = tool_kind(name, &input["tool_input"], &cwd);
        let note = (kind == OwnedKind::Unknown).then(|| format!("Claude tool {name}"));
        let reply = Reply::Hook { until: Instant::now() + HOOK_LIMIT, auto: input["permission_mode"] == "auto" };
        let what = request_label(Some(&kind), name);
        self.report(id.into(), Pending { call, kind, what, reply }, &cwd, note.as_deref())
    }

    fn report(&mut self, id: RequestId, pending: Pending, cwd: &Path, note: Option<&str>) -> Result<()> {
        if self.interrupting { return self.answer(&id, &pending, Some(STOPPED)); }
        if let Some(agent) = &pending.call.agent { self.register_agent(agent, None); }
        if pending.call.agent.is_some() && (is_crew_tool(&pending.kind) || crate::crew::calls::is_tool(&pending.call.name)) {
            self.answer(&id, &pending, Some(SUBAGENT_CREW_TOOL))?;
            self.events.push_back(DriverEvent::Refused { what: pending.what, reason: SUBAGENT_CREW_TOOL.into() });
            return Ok(());
        }
        let child = pending.call.agent.as_ref().and_then(|id| self.agents.get(id)).map(String::as_str);
        let request = request(pending.kind.clone(), cwd, note, child);
        self.events.push_back(DriverEvent::Request { id: id.clone(), request, escalated: false });
        if self.pending.len() >= MAX_PENDING {
            self.protocol("Claude request cannot be tracked");
            return Ok(());
        }
        self.track_tool(&pending.call.id, pending.kind.clone());
        self.pending.insert(id, pending);
        Ok(())
    }

    fn track_tool(&mut self, id: &str, kind: OwnedKind) {
        if id.is_empty() || !matches!(kind, OwnedKind::Edit(_) | OwnedKind::Command(_)) { return; }
        if self.tools.len() >= MAX_PENDING && !self.tools.contains_key(id) {
            self.protocol("too many Claude tool calls");
            return;
        }
        self.tools.insert(id.into(), kind);
    }

    fn message(&mut self, frame: &Value) {
        if let Some(id) = frame["agent_id"].as_str() { self.register_agent(id, None); }
        let blocks = &frame["message"]["content"];
        if blocks.as_array().is_some_and(|blocks| blocks.len() > MAX_PENDING) {
            self.protocol("too many blocks in Claude message");
            return;
        }
        let own = is_own(frame);
        if own && frame["type"] == "assistant" { self.fills(&frame["message"]); }
        if !own && self.usage.is_none() && self.helpers.len() < MAX_PENDING && let Some(id) = frame["message"]["id"].as_str() {
            self.helpers.insert(id.into(), used(&frame["message"]["usage"]));
        }
        let agent = frame["agent_id"].as_str().filter(|id| self.agents.contains_key(*id));
        if let Some(spent) = agent.and_then(|id| self.spent.get_mut(id)).filter(|spent| spent.len() < MAX_PENDING) && let Some(id) = frame["message"]["id"].as_str() {
            spent.insert(id.into(), used(&frame["message"]["usage"]));
        }
        for block in rows(blocks) {
            match block["type"].as_str() {
                Some("text") if frame["type"] == "assistant" => {
                    self.begin_turn();
                    self.events.push_back(DriverEvent::Message(strings(&block["text"]).to_owned()));
                }
                Some("thinking") if own => {
                    self.events.push_back(DriverEvent::Thinking(strings(&block["thinking"]).to_owned()));
                }
                Some("tool_use") => {
                    self.begin_turn();
                    let id = strings(&block["id"]);
                    let name = strings(&block["name"]);
                    let kind = tool_kind(name, &block["input"], &self.cwd);
                    let summary = match &kind {
                        OwnedKind::Command(line) | OwnedKind::Skill(line) => line.as_str(),
                        OwnedKind::Read(path) => path.to_str().unwrap_or(name),
                        OwnedKind::Edit(paths) => paths.first().and_then(|path| path.to_str()).unwrap_or(name),
                        _ => block["input"]["description"].as_str().unwrap_or(name),
                    };
                    self.events.push_back(DriverEvent::ToolStart { id: id.into(), name: name.into(), summary: summary.into(), agent: agent.map(str::to_owned) });
                    self.track_tool(id, kind);
                    if own { self.plans(id, name, &block["input"]); }
                }
                Some("tool_result") => self.tool_result(frame, block),
                _ => {}
            }
        }
    }

    /// All that Claude sent for this message, with its answer, is what fills its context now.
    fn fills(&mut self, message: &Value) {
        let parts = ["input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens", "output_tokens"];
        let used = parts.iter().filter_map(|name| message["usage"][name].as_u64()).sum();
        let Some(event) = self.room.fills(Some(used), self.window) else { return };
        strings(&message["model"]).clone_into(&mut self.model);
        self.events.push_back(event);
    }

    fn plans(&mut self, id: &str, tool: &str, input: &Value) {
        match tool {
            "TodoWrite" => return self.events.push_back(plan(&input["todos"], "content")),
            // Its number comes with the result.
            "TaskCreate" if self.new_steps.len() < MAX_PENDING => {
                self.new_steps.insert(id.into(), strings(&input["subject"]).into());
                return;
            }
            "TaskUpdate" => {}
            _ => return,
        }
        // One of an earlier process has no text here, so it is not shown.
        let Some(at) = self.plan.iter().position(|(id, ..)| *id == number(&input["taskId"])) else { return };
        if input["status"] == "deleted" { self.plan.remove(at); } else {
            let (_, step, present) = &mut self.plan[at];
            *present = true;
            if !input["status"].is_null() { step.state = StepState::read(&input["status"]); }
            if let Some(subject) = input["subject"].as_str() { subject.clone_into(&mut step.text); }
        }
        self.tell_plan();
    }

    fn new_step(&mut self, text: String, result: &Value) {
        let id = number(&result["task"]["id"]);
        if id.is_empty() || text.trim().is_empty() || self.plan.len() >= MAX_PENDING { return; }
        self.plan.push((id, PlanStep { text, state: StepState::Todo }, true));
        self.tell_plan();
    }

    fn tell_plan(&mut self) { self.events.push_back(DriverEvent::Plan(self.plan.iter().filter(|(.., present)| *present).map(|(_, step, _)| step.clone()).collect())); }

    fn tool_result(&mut self, frame: &Value, block: &Value) {
        let id = strings(&block["tool_use_id"]);
        let ok = block["is_error"] != true;
        if let Some(text) = self.new_steps.remove(id).filter(|_| ok) { self.new_step(text, &frame["tool_use_result"]); }
        let content = &block["content"];
        let summary = content.as_str().map_or_else(|| content.to_string(), str::to_owned);
        let tail = clipped_tail(&summary);
        let meta = rows(&frame["tool_result_meta"]).find(|meta| meta["id"] == id);
        // It ran without asking for the yes that was on its way, so the yes counted.
        let had = |pending: &Pending| pending.call.id == id && matches!(pending.reply, Reply::Decided(None));
        if !id.is_empty() && (ok || meta.is_some()) && meta.is_none_or(|meta| meta["non_execution_kind"].is_null()) && let Some(card) = self.pending_of(|_, pending| had(pending)) {
            self.pending.remove(&card);
            self.events.push_back(DriverEvent::Answered { id: card });
        }
        self.events.push_back(DriverEvent::ToolEnd { id: id.into(), ok, summary: tail.into() });
        let kind = self.tools.remove(id);
        self.hooks.remove(id);
        if !id.is_empty() && let Some(open) = self.pending_of(|_, pending| pending.call.id == id) { self.withdraw(&open); }
        let known_refusal = self.refused.iter().position(|tool| tool == id)
            .and_then(|pos| self.refused.remove(pos)).is_some();
        // A call that an interrupt ended may not have begun.
        let ran = !known_refusal && meta.is_none_or(|meta| meta["non_execution_kind"].is_null()) && (ok || !self.interrupting);
        if ran { self.runs(id); } else { self.does_not_run(id); }
        self.passed.remove(id);
        if meta.is_some_and(|meta| meta["non_execution_kind"] == "permission-rule") {
            if !known_refusal {
                self.events.push_back(DriverEvent::Refused { what: request_label(kind.as_ref(), id), reason: tail.into() });
            }
            return;
        }
        if known_refusal { return; }
        match kind {
            Some(OwnedKind::Edit(files)) if ok => {
                self.events.extend(files.into_iter().map(|path| DriverEvent::FileChange { path: path.to_string_lossy().into_owned() }));
            }
            Some(OwnedKind::Command(line)) => {
                let result = &frame["tool_use_result"];
                if let Some(task_id) = result["backgroundTaskId"].as_str() {
                    if let Some(task) = self.tasks.get_mut(task_id) { task.command = Some(line); }
                    return;
                }
                let exit = result["exitCode"].as_i64().or_else(|| result["exit_code"].as_i64())
                    .and_then(|code| i32::try_from(code).ok()).or_else(|| {
                        let head = summary.lines().next()?.strip_prefix("Exit code ")?;
                        head.trim_end_matches(':').parse().ok()
                    }).or_else(|| ok.then_some(0));
                if let Some(exit) = exit {
                    self.events.push_back(DriverEvent::CommandEnd { line, exit, tail: tail.into() });
                }
            }
            _ => {}
        }
    }

    fn result(&mut self, frame: &Value) {
        if !self.active {
            self.events.push_back(DriverEvent::ProtocolError("Claude ended a turn that was not running".into()));
            return;
        }
        let mut totals = Tokens::default();
        if let Some(models) = frame["modelUsage"].as_object() {
            for usage in models.values() {
                let number = |name| usage[name].as_u64().unwrap_or(0);
                totals.new = totals.new.saturating_add(number("inputTokens")).saturating_add(number("cacheCreationInputTokens"));
                totals.cached = totals.cached.saturating_add(number("cacheReadInputTokens"));
                totals.out = totals.out.saturating_add(number("outputTokens"));
            }
            // Those of its subagents stand there too.
            let own = models.iter().find(|(name, entry)| **name == self.model || name.split('[').next() == Some(&self.model) || entry["canonicalModel"] == self.model.as_str())
                .or_else(|| models.iter().next().filter(|_| models.len() == 1));
            self.window = own.and_then(|(_, entry)| entry["contextWindow"].as_u64()).or(self.window);
            let used = self.room.now.map(|(used, _)| used);
            self.events.extend(self.room.fills(used, self.window));
        }
        let before = self.usage.unwrap_or_else(|| {
            let mut turn = used(&frame["usage"]);
            for helper in std::mem::take(&mut self.helpers).into_values() { turn += helper; }
            Tokens { new: totals.new.saturating_sub(turn.new), cached: totals.cached.saturating_sub(turn.cached), out: totals.out.saturating_sub(turn.out) }
        });
        let delta = Tokens {
            new: totals.new.saturating_sub(before.new), cached: totals.cached.saturating_sub(before.cached),
            out: totals.out.saturating_sub(before.out),
        };
        if delta != Tokens::default() { self.events.push_back(delta.into()); }
        // A turn without totals says nothing about those before.
        if totals != Tokens::default() {
            self.usage = Some(Tokens { new: before.new.max(totals.new), cached: before.cached.max(totals.cached), out: before.out.max(totals.out) });
        }
        self.child.set_deadline(None);
        while let Some(id) = self.pending.keys().next().cloned() { self.withdraw(&id); }
        self.hooks.clear();
        self.passed.clear();
        let by_task = frame["origin"]["kind"] == "task-notification";
        if by_task && self.asked {
            self.events.push_back(DriverEvent::TaskTurnOver);
            if !self.interrupting && frame["is_error"] != true {
                self.begins = Some(Instant::now() + OWN_TURN);
                return;
            }
        }
        // It came too late for this turn, so Claude goes on with one for it.
        if !self.added.is_empty() && !self.interrupting && frame["is_error"] != true {
            self.begins = Some(Instant::now() + OWN_TURN);
            self.first.push_str(strings(&frame["result"]));
            self.first.push_str("\n\n");
            return;
        }
        self.events.extend(std::mem::take(&mut self.added).into_iter().map(|_| DriverEvent::Added(false)));
        self.active = false;
        if by_task && !self.asked { self.events.push_back(DriverEvent::WokenByTask); }
        self.asked = false;
        self.begins = None;
        // Keep tool calls until their result arrives, including events after the top-level result.
        let text = frame["result"].as_str().map(str::to_owned).unwrap_or_else(|| {
            rows(&frame["errors"]).filter_map(Value::as_str).collect::<Vec<_>>().join("\n")
        });
        let limit = self.limit.take();
        let first = std::mem::take(&mut self.first);
        if frame["is_error"] == true && !self.interrupting {
            if limit.is_some() || limits::limited(&text) {
                self.events.push_back(DriverEvent::RateLimited { resets_at: limit.flatten() });
            } else {
                let error = if text.is_empty() { format!("Claude turn failed: {}", frame["subtype"]) } else { text.clone() };
                self.events.push_back(DriverEvent::ProtocolError(error));
            }
        }
        let cut = std::mem::take(&mut self.interrupting) || frame["is_error"] == true;
        let text = if cut { text } else { format!("{first}{text}").trim().to_owned() };
        self.events.push_back(DriverEvent::TurnDone { text, refused: false, cut });
    }
}

/// A text with its images, as Claude takes them.
fn content(text: &str, images: &[PathBuf]) -> Result<Value> {
    if images.is_empty() { return Ok(json!(text)); }
    let mut blocks = vec![json!({"type":"text","text":text})];
    for image in images {
        let (mime, data) = images::data(image)?;
        blocks.push(json!({"type":"image","source":{"type":"base64","media_type":mime,"data":data}}));
    }
    Ok(json!(blocks))
}

fn remember(ids: &mut VecDeque<String>, id: &str) -> bool {
    if ids.iter().any(|previous| previous == id) { return false; }
    if ids.len() >= MAX_PENDING { ids.pop_front(); }
    ids.push_back(id.into());
    true
}

/// Whether a frame is about the role's own session, not one of a subagent.
/// The tokens of one message, or of the role's own part of one turn.
fn used(usage: &Value) -> Tokens {
    let number = |name: &str| usage[name].as_u64().unwrap_or(0);
    Tokens { new: number("input_tokens").saturating_add(number("cache_creation_input_tokens")), cached: number("cache_read_input_tokens"), out: number("output_tokens") }
}

fn is_own(frame: &Value) -> bool { frame["parent_tool_use_id"].is_null() && frame["agent_id"].is_null() }

/// An id that is a number or a text.
fn number(id: &Value) -> String { id.as_str().map_or_else(|| id.as_u64().map_or_else(String::new, |id| id.to_string()), str::to_owned) }

fn exit_code(summary: &str) -> Option<i32> {
    let (_, code) = summary.rsplit_once(" (exit code ")?;
    code.strip_suffix(')')?.parse().ok()
}

fn request_label(kind: Option<&OwnedKind>, fallback: &str) -> String {
    match kind {
        Some(OwnedKind::Command(line)) => line.clone(),
        Some(OwnedKind::Edit(files)) => files.iter().map(|path| path.to_string_lossy()).collect::<Vec<_>>().join(", "),
        _ => fallback.into(),
    }
}

/// Where a Glob looks: the start of its pattern without wildcards. None if what follows can lead elsewhere.
fn found_by(folder: PathBuf, pattern: &str) -> Option<OwnedKind> {
    let fixed: PathBuf = Path::new(pattern).components()
        .take_while(|part| !part.as_os_str().to_string_lossy().contains(['*', '?', '[', '{', '\\', '!', '('])).collect();
    let rest = Path::new(pattern).strip_prefix(&fixed).ok()?.to_string_lossy().into_owned();
    if rest.contains("..") || rest.contains("{/") || rest.contains(",/") || rest.contains('\\') { return None; }
    Some(OwnedKind::Read(if pattern.starts_with('~') { fixed } else { folder.join(fixed) }))
}

fn tool_kind(name: &str, input: &Value, cwd: &Path) -> OwnedKind {
    if !input.is_object() { return OwnedKind::Unknown; }
    let path = |key| input[key].as_str().filter(|path| !path.is_empty()).map(PathBuf::from);
    match name {
        "Bash" => input["command"].as_str().filter(|line| !line.is_empty()).map(|line| OwnedKind::Command(line.into())),
        "Write" | "Edit" | "MultiEdit" => path("file_path").map(|path| OwnedKind::Edit(vec![path])),
        "NotebookEdit" => path("notebook_path").map(|path| OwnedKind::Edit(vec![path])),
        "Read" => path("file_path").map(OwnedKind::Read),
        "Glob" => found_by(path("path").unwrap_or_else(|| cwd.to_owned()), input["pattern"].as_str().unwrap_or_default()),
        "Grep" => {
            let folder = path("path").unwrap_or_else(|| cwd.to_owned());
            // It searches the logins themselves: `.env*`.
            let names = input["glob"].as_str().filter(|glob| crate::crew::policy::looks_for_login(glob));
            Some(OwnedKind::Read(names.map_or_else(|| folder.clone(), |glob| folder.join(glob))))
        }
        "WebFetch" => input["url"].as_str().map(|url| OwnedKind::Network(url.into())),
        "WebSearch" => input["query"].as_str().map(|query| OwnedKind::Network(query.into())),
        // A field like `isolation` makes Claude work in another place; frag does not know what a new one does.
        "Task" | "Agent" => input.as_object().is_some_and(|input| input.keys().all(|key| matches!(key.as_str(),
            "description" | "prompt" | "subagent_type" | "model" | "effort" | "run_in_background"))).then_some(OwnedKind::Delegate),
        "Skill" => input["skill"].as_str().filter(|name| !name.is_empty()).map(|name| {
            OwnedKind::Skill([name, input["args"].as_str().unwrap_or_default()].join(" ").trim_end().into())
        }),
        // It reaches only what this session has started itself.
        "TaskStop" => input.as_object().is_some_and(|input| input.keys().all(|key| matches!(key.as_str(), "task_id" | "shell_id"))).then(|| OwnedKind::Tool { server: String::new(), name: name.into() }),
        "ToolSearch" | "TodoWrite" | "TaskCreate" | "TaskUpdate" | "TaskList" | "TaskGet" => Some(OwnedKind::Tool { server: String::new(), name: name.into() }),
        _ => name.strip_prefix("mcp__").and_then(|name| name.split_once("__")).and_then(|(server, name)|
            (!server.is_empty() && !name.is_empty()).then(|| OwnedKind::Tool { server: server.into(), name: name.into() })),
    }.unwrap_or(OwnedKind::Unknown)
}

impl Driver for ClaudeDriver {
    fn send(&mut self, turn: TurnInput) -> Result<()> {
        self.write_turn(content(&prefaced([self.resume_prompt.as_deref().unwrap_or_default(), ""], &turn.text), &turn.images)?)?;
        self.resume_prompt = None;
        Ok(())
    }

    fn add(&mut self, more: &TurnInput) -> Result<bool> {
        // Between two turns it would begin one of its own.
        if !self.active || self.interrupting || self.begins.is_some() || self.added.len() >= MAX_PENDING { return Ok(false); }
        let id = uuid::Uuid::new_v4().to_string();
        self.child.send(&json!({"type":"user","message":{"role":"user","content":content(&more.text, &more.images)?},
            "session_id":"","parent_tool_use_id":null,"uuid":id}))?;
        self.added.push_back(id);
        Ok(true)
    }

    fn interrupt(&mut self) -> Result<()> {
        if !self.active || self.interrupting { return Ok(()); }
        self.interrupting = true;
        // Claude ends the turn only after its requests are answered, also those still to come.
        while let Some((id, pending)) = self.pending.pop_first() {
            self.answer(&id, &pending, Some(STOPPED))?;
            if !matches!(pending.reply, Reply::Decided(Some(_))) {
                self.events.push_back(DriverEvent::PermissionCancelled { id });
            }
        }
        self.child.set_deadline(Some(Instant::now() + CONTROL_TIMEOUT));
        self.control(json!({"subtype":"interrupt"}), CONTROL_TIMEOUT)?;
        Ok(())
    }

    fn decide(&mut self, id: &RequestId, decision: Decision) -> Result<Decided> {
        // A no can still take back a yes that Claude has not got.
        let answered = self.pending.get(id).is_none_or(|pending| match &pending.reply {
            Reply::Decided(refusal) => refusal.is_some() || !matches!(decision, Decision::Deny { .. }),
            _ => false,
        });
        ensure!(!answered, "unknown or answered Claude request");
        let mut pending = self.pending.remove(id).context("unknown Claude request")?;
        let impossible = matches!((&decision, &pending.reply), (Decision::Allow, Reply::Unsupported));
        let refusal = match (&decision, &pending.reply) {
            (Decision::Agent, Reply::Hook { auto: true, .. }) => {
                self.response(id, json!({}))?;
                self.pass(&pending.call.id, id, true);
                return Ok(Decided::Left);
            }
            // After "ask", or when Claude's own check gave the call back, only the user is left.
            (Decision::Ask | Decision::Agent, _) => {
                if matches!(pending.reply, Reply::Hook { .. }) {
                    self.ask(id)?;
                    pending.reply = Reply::Following;
                }
                self.pending.insert(id.clone(), pending);
                return Ok(Decided::Card);
            }
            (Decision::Allow, Reply::Unsupported) => Some("Claude request has no supported response".into()),
            (Decision::Allow, _) => None,
            (Decision::Deny { reason }, _) => Some(reason.clone()),
        };
        self.answer(id, &pending, refusal.as_deref())?;
        let early = matches!(pending.reply, Reply::Following | Reply::Decided(_));
        match refusal.clone() {
            Some(reason) => self.events.push_back(DriverEvent::Refused { what: pending.what.clone(), reason }),
            None if early => {}
            None => self.pass(&pending.call.id, id, false),
        }
        if early {
            let yes = refusal.is_none();
            pending.reply = Reply::Decided(refusal);
            self.pending.insert(id.clone(), pending);
            if yes { return Ok(Decided::Later); }
        }
        Ok(if impossible { Decided::Refused } else { Decided::Answered })
    }

    fn set_mode(&mut self, mode: Mode) -> Result<Applied> {
        if self.planned && mode != Mode::Plan && self.access != Access::Read { return Ok(Applied::Restart); }
        let native = role_mode(mode, self.access);
        // In Bypass the hook allows everything, whatever Claude's mode is.
        if native != self.native_mode && mode != Mode::Bypass {
            let name = if native == "manual" { "default" } else { native };
            self.control(json!({"subtype":"set_permission_mode","mode":name}), CONTROL_TIMEOUT)?;
            self.native_mode = native;
        }
        Ok(Applied::Now)
    }

    fn background(&mut self) -> Result<Vec<BackgroundTask>> {
        Ok(self.tasks.values().map(|task| BackgroundTask {
            running: task.info.running || task.wait_for_output.is_some() || ending(&self.events, &task.info.id), ..task.info.clone()
        }).collect())
    }

    fn stop_background(&mut self, id: &str, limit: Duration) -> Result<()> {
        if self.has_ended(id) { return Ok(()); }
        let stopped = self.control(json!({"subtype":"stop_task","task_id":id}), limit);
        // It can have ended by itself before Claude read this.
        if self.has_ended(id) { Ok(()) } else { stopped.map(drop) }
    }

    /// Claude lists the skills built into it as well. They are commands here: some of them it cannot load by itself.
    fn commands(&mut self) -> Result<Vec<AgentCommand>> {
        let works = |name: &str| crate::crew::commands::CLAUDE_COMMANDS.contains(&name);
        Ok(self.commands.iter().filter(|(command, made)| *made || works(&command.name))
            .map(|(command, made)| AgentCommand { skill: *made && (self.skills.contains(&command.name) || self.synced.contains(&command.name)), ..command.clone() }).collect())
    }

    fn check_command(&mut self, name: &str) -> Result<()> {
        let known = self.commands()?;
        ensure!(self.skills_seen || !name.contains(':') || !known.iter().any(|command| command.name == name),
            "Claude tells only with its first message whether '/{name}' is a command or a skill: write one first, or name it with @{name}");
        crate::crew::commands::check(name, &known)
    }

    fn run_command(&mut self, name: &str, args: &str) -> Result<()> {
        self.check_command(name)?;
        let text = if args.is_empty() { format!("/{name}") } else { format!("/{name} {args}") };
        self.write_turn(json!(text))
    }

    fn make_room(&mut self) -> Result<()> { self.write_turn(json!("/compact")) }

    fn native_id(&self) -> Option<&str> { Some(&self.native_id) }

    fn poll(&mut self) -> Result<Option<DriverEvent>> {
        self.late_hooks()?;
        for _ in 0..32 {
            if let Some(event) = self.events.pop_front() { return Ok(Some(event)); }
            match self.child.poll() {
                Some(Item::Json(frame)) => self.frame(&frame)?,
                Some(other) => return Ok(child_event(other)),
                None => break,
            }
        }
        let now = Instant::now();
        for task in self.tasks.values_mut() {
            if task.wait_for_output.take_if(|until| *until <= now).is_none() { continue; }
            task.told = true;
            // One that has only left the list: Claude did not say that it ended.
            if !std::mem::take(&mut task.info.running) {
                self.events.push_back(DriverEvent::TaskFinished { id: task.info.id.clone(),
                    line: task.command.clone().unwrap_or_else(|| task.info.title.clone()), ok: task.info.ok, exit: None, tail: String::new() });
            }
            self.events.push_back(DriverEvent::BackgroundChanged);
        }
        if self.begins.take_if(|until| *until <= now).is_some() {
            self.child.set_deadline(None);
            self.first.clear();
            self.active = false;
            self.asked = false;
            self.interrupting = false;
            self.events.extend(std::mem::take(&mut self.added).into_iter().map(|_| DriverEvent::Added(false)));
            self.events.push_back(DriverEvent::ProtocolError("Claude ended a turn of its own and did not begin the one it was given".into()));
            self.events.push_back(DriverEvent::TurnDone { text: String::new(), refused: false, cut: true });
        }
        Ok(self.events.pop_front())
    }

    fn shutdown(mut self: Box<Self>) -> Result<()> { self.child.shutdown() }
}
