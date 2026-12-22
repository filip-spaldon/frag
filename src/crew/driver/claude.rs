//! Claude's SDK stream. PreToolUse defers to the host permission request.

use super::*;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;

#[cfg(test)]
mod tests;

struct Pending {
    what: String,
    tool_id: String,
    input: Option<Value>,
}

struct HookContext {
    cwd: Option<PathBuf>,
    agent: Option<String>,
}

struct Task {
    info: BackgroundTask,
    command: Option<String>,
}

pub(super) struct ClaudeDriver {
    child: JsonChild,
    /// Removed with the driver.
    _files: Vec<crate::launch::PrivateFile>,
    cwd: PathBuf,
    native_id: String,
    resume_prompt: Option<String>,
    active: bool,
    interrupting: bool,
    usage: Tokens,
    events: VecDeque<DriverEvent>,
    pending: BTreeMap<RequestId, Pending>,
    seen_requests: VecDeque<RequestId>,
    seen_responses: VecDeque<RequestId>,
    /// Calls that were given up. Their replies mean nothing any more.
    unanswered: VecDeque<RequestId>,
    hooks: BTreeMap<String, HookContext>,
    tools: BTreeMap<String, OwnedKind>,
    refused: VecDeque<String>,
    agents: BTreeMap<String, String>,
    tasks: BTreeMap<String, Task>,
    commands: Vec<AgentCommand>,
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
            {"matcher":null,"hookCallbackIds":["frag-permission"],"timeout":4}
        ]}}), START_TIMEOUT)?;
        for entry in rows(&init["commands"]).take(MAX_PENDING) {
            driver.add_command(strings(&entry["name"]), strings(&entry["description"]));
        }
        driver.events.push_front(DriverEvent::Ready { native_id: driver.native_id.clone() });
        Ok(driver)
    }

    fn new(child: JsonChild, role: &RoleStart<'_>, native_id: String) -> Self {
        Self {
            child, _files: Vec::new(), cwd: role.cwd.to_owned(), native_id,
            resume_prompt: role.resume.filter(|_| !role.prompt.is_empty()).map(|_| role.prompt.to_owned()),
            active: false, interrupting: false, usage: Tokens::default(), events: VecDeque::new(),
            pending: BTreeMap::new(), seen_requests: VecDeque::new(), seen_responses: VecDeque::new(),
            unanswered: VecDeque::new(),
            hooks: BTreeMap::new(), tools: BTreeMap::new(), refused: VecDeque::new(),
            agents: BTreeMap::new(), tasks: BTreeMap::new(), commands: Vec::new(),
        }
    }

    fn control(&mut self, request: Value, timeout: Duration) -> Result<Value> {
        let id = uuid::Uuid::new_v4().to_string();
        self.child.send(&json!({"type":"control_request","request_id":id,"request":request}))?;
        let deadline = Instant::now() + timeout;
        let mut bytes = 0;
        while bytes < MAX_BACKLOG && let Some(item) = self.child.read_until(deadline) {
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

    fn answer(&mut self, id: &str, pending: &Pending, refusal: Option<&str>) -> Result<()> {
        if refusal.is_some() && !pending.tool_id.is_empty() { remember(&mut self.refused, &pending.tool_id); }
        match (&pending.input, refusal) {
            (Some(input), None) => self.response(id, json!({"behavior":"allow","updatedInput":input})),
            (Some(_), Some(reason)) => self.response(id, json!({"behavior":"deny","message":reason})),
            (None, reason) => self.child.send(&json!({"type":"control_response","response":{
                "subtype":"error","request_id":id,"error":reason
            }})),
        }
    }

    fn frame(&mut self, frame: &Value) -> Result<()> {
        match frame["type"].as_str() {
            Some("system") => self.system(frame),
            Some("control_request") => self.incoming(frame)?,
            Some("control_cancel_request") => {
                let id = strings(&frame["request_id"]);
                if self.pending.remove(id).is_some() {
                    self.events.push_back(DriverEvent::PermissionCancelled { id: id.into() });
                }
            }
            Some("control_response") => {
                let id = strings(&frame["response"]["request_id"]);
                if self.unanswered.iter().any(|given_up| given_up == id) { return Ok(()); }
                let why = if self.seen_responses.iter().any(|previous| previous == id) { "duplicate" } else { "unexpected" };
                self.protocol(format!("{why} Claude control response"));
            }
            Some("assistant" | "user") => self.message(frame),
            Some("result") => self.result(frame),
            _ => {}
        }
        Ok(())
    }

    fn protocol(&mut self, message: impl Into<String>) {
        self.child.fail(message.into());
    }

    fn write_turn(&mut self, text: String) -> Result<()> {
        ensure!(!self.active, "Claude turn is already active");
        self.child.send(&json!({"type":"user","message":{"role":"user","content":text},
            "session_id":"","parent_tool_use_id":null}))?;
        self.begin_turn();
        Ok(())
    }

    fn begin_turn(&mut self) {
        if self.active { return; }
        self.active = true;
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
                for command in rows(&frame["slash_commands"]).chain(rows(&frame["skills"])).take(MAX_PENDING) {
                    self.add_command(strings(command), "");
                }
            }
            Some("task_started") if frame["task_type"] == "local_agent" => {
                self.register_agent(strings(&frame["task_id"]), Some(strings(&frame["description"])));
            }
            Some("task_started") if frame["task_type"] == "local_bash" => {
                let command = self.tools.get(strings(&frame["tool_use_id"])).and_then(|kind| match kind {
                    OwnedKind::Command(line) => Some(line.clone()), _ => None,
                });
                self.task_started(frame, command);
                self.events.push_back(DriverEvent::BackgroundChanged);
            }
            Some("background_tasks_changed") => {
                for task in rows(&frame["tasks"]).filter(|task| task["task_type"] == "local_bash") {
                    self.task_started(task, None);
                    if self.tasks.len() >= MAX_PENDING { break; }
                }
                self.events.push_back(DriverEvent::BackgroundChanged);
            }
            Some("task_updated" | "task_notification") => self.task_done(frame),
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

    fn task_started(&mut self, frame: &Value, command: Option<String>) {
        let id = strings(&frame["task_id"]);
        if id.is_empty() { return; }
        if let Some(task) = self.tasks.get_mut(id) {
            if command.is_some() { task.command = command; }
            return;
        }
        if self.tasks.len() >= MAX_PENDING {
            if let Some(done) = self.tasks.values().find(|task| !task.info.running).map(|task| task.info.id.clone()) {
                self.tasks.remove(&done);
            } else {
                self.protocol("too many Claude background tasks");
                return;
            }
        }
        let title = clipped_tail(strings(&frame["description"])).to_owned();
        let info = BackgroundTask { id: id.into(), title, running: true, ok: None };
        self.tasks.insert(id.into(), Task { info, command });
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
        task.info.running = false;
        task.info.ok = ok;
        if frame["subtype"] == "task_notification" && let Some(line) = task.command.take() {
            let tail = strings(&frame["summary"]);
            if ok.is_some() && let Some(exit) = exit_code(tail) {
                self.events.push_back(DriverEvent::CommandEnd { line, exit, tail: clipped_tail(tail).into() });
            }
        }
        self.events.push_back(DriverEvent::BackgroundChanged);
    }

    fn add_command(&mut self, name: &str, about: &str) {
        let name = name.trim_start_matches('/');
        if !name.is_empty() && self.commands.len() < MAX_PENDING
            && !self.commands.iter().any(|entry| entry.name == name)
        {
            self.commands.push(AgentCommand { name: name.into(), about: clipped_tail(about).into() });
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
        if method == "hook_callback" && !id.is_empty() {
            let input = &incoming["input"];
            let tool_id = input["tool_use_id"].as_str().or_else(|| incoming["tool_use_id"].as_str());
            let tracked = tool_id.filter(|id| !id.is_empty())
                .filter(|id| self.hooks.len() < MAX_PENDING && !self.hooks.contains_key(*id));
            let Some(tool_id) = tracked.filter(|_| input["hook_event_name"] == "PreToolUse") else {
                let request = request(OwnedKind::Unknown, &self.cwd, Some("Malformed Claude SDK callback"), None);
                self.events.push_back(DriverEvent::Request { id: id.into(), request });
                self.protocol("Claude SDK callback could not be tracked");
                return Ok(());
            };
            self.hooks.insert(tool_id.into(), HookContext {
                cwd: input["cwd"].as_str().filter(|cwd| Path::new(cwd).is_absolute()).map(PathBuf::from),
                agent: input["agent_id"].as_str().map(str::to_owned),
            });
            // The measured SDK callback has a short deadline. Ask creates the can_use_tool
            // request that the runner can hold while the user reads its permission card.
            return self.response(id, json!({"hookSpecificOutput":{"hookEventName":"PreToolUse",
                "permissionDecision":"ask","permissionDecisionReason":"frag reviews role tools"}}));
        }
        let name = strings(&incoming["tool_name"]);
        let tool = strings(&incoming["tool_use_id"]);
        let hook = self.hooks.remove(tool);
        let agent = incoming["agent_id"].as_str().or_else(|| hook.as_ref().and_then(|context| context.agent.as_deref()));
        if let Some(agent) = agent { self.register_agent(agent, None); }
        let child = agent.and_then(|id| self.agents.get(id)).map(String::as_str);
        let cwd = hook.as_ref().and_then(|context| context.cwd.as_deref()).unwrap_or(&self.cwd);
        let kind = if method == "can_use_tool" && !id.is_empty() {
            tool_kind(name, &incoming["input"], cwd)
        } else { OwnedKind::Unknown };
        let about = (kind == OwnedKind::Unknown).then(|| format!("Claude {method} {name}"));
        let note = about.as_deref().or_else(|| incoming["decision_reason"].as_str());
        let request = request(kind.clone(), cwd, note, child);
        let key = if id.is_empty() { format!("missing-{}", uuid::Uuid::new_v4()) } else { id.to_owned() };
        self.events.push_back(DriverEvent::Request { id: key.clone(), request });
        if self.pending.len() >= MAX_PENDING || id.is_empty() {
            self.protocol("Claude request cannot be tracked");
            return Ok(());
        }
        let what = request_label(Some(&kind), if name.is_empty() { method } else { name });
        self.track_tool(tool, kind);
        self.pending.insert(key, Pending {
            what, tool_id: tool.into(),
            input: (method == "can_use_tool").then(|| incoming["input"].clone()),
        });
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
        for block in rows(blocks) {
            match block["type"].as_str() {
                Some("text") if frame["type"] == "assistant" => {
                    self.begin_turn();
                    self.events.push_back(DriverEvent::Message(strings(&block["text"]).to_owned()));
                }
                Some("thinking") => {
                    self.events.push_back(DriverEvent::Thinking(strings(&block["thinking"]).to_owned()));
                }
                Some("tool_use") => {
                    self.begin_turn();
                    let id = strings(&block["id"]);
                    let name = strings(&block["name"]);
                    let kind = tool_kind(name, &block["input"], &self.cwd);
                    let summary = match &kind {
                        OwnedKind::Command(line) => line.as_str(),
                        _ => block["input"]["description"].as_str().unwrap_or(name),
                    };
                    self.events.push_back(DriverEvent::ToolStart { id: id.into(), name: name.into(), summary: summary.into() });
                    self.track_tool(id, kind);
                }
                Some("tool_result") => self.tool_result(frame, block),
                _ => {}
            }
        }
    }

    fn tool_result(&mut self, frame: &Value, block: &Value) {
        let id = strings(&block["tool_use_id"]);
        let ok = block["is_error"] != true;
        let content = &block["content"];
        let summary = content.as_str().map_or_else(|| content.to_string(), str::to_owned);
        let tail = clipped_tail(&summary);
        self.events.push_back(DriverEvent::ToolEnd { id: id.into(), ok, summary: tail.into() });
        let kind = self.tools.remove(id);
        self.hooks.remove(id);
        let meta = rows(&frame["tool_result_meta"]).find(|meta| meta["id"] == id);
        let known_refusal = self.refused.iter().position(|tool| tool == id)
            .and_then(|pos| self.refused.remove(pos)).is_some();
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
        }
        let delta = Tokens {
            new: totals.new.saturating_sub(self.usage.new), cached: totals.cached.saturating_sub(self.usage.cached),
            out: totals.out.saturating_sub(self.usage.out),
        };
        if delta != Tokens::default() {
            self.events.push_back(delta.into());
            self.usage = Tokens { new: self.usage.new.max(totals.new), cached: self.usage.cached.max(totals.cached),
                out: self.usage.out.max(totals.out) };
        }
        self.active = false;
        self.child.set_deadline(None);
        for id in std::mem::take(&mut self.pending).into_keys() {
            self.events.push_back(DriverEvent::PermissionCancelled { id });
        }
        self.hooks.clear();
        // Keep tool calls until their result arrives, including events after the top-level result.
        let text = frame["result"].as_str().map(str::to_owned).unwrap_or_else(|| {
            rows(&frame["errors"]).filter_map(Value::as_str).collect::<Vec<_>>().join("\n")
        });
        if frame["is_error"] == true && !self.interrupting {
            let error = if text.is_empty() { format!("Claude turn failed: {}", frame["subtype"]) } else { text.clone() };
            self.events.push_back(DriverEvent::ProtocolError(error));
        }
        self.interrupting = false;
        self.events.push_back(DriverEvent::TurnDone { text, refused: false });
    }
}

fn remember(ids: &mut VecDeque<String>, id: &str) -> bool {
    if ids.iter().any(|previous| previous == id) { return false; }
    if ids.len() >= MAX_PENDING { ids.pop_front(); }
    ids.push_back(id.into());
    true
}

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

fn tool_kind(name: &str, input: &Value, cwd: &Path) -> OwnedKind {
    if !input.is_object() { return OwnedKind::Unknown; }
    let path = |key| input[key].as_str().filter(|path| !path.is_empty()).map(PathBuf::from);
    match name {
        "Bash" => input["command"].as_str().filter(|line| !line.is_empty()).map(|line| OwnedKind::Command(line.into())),
        "Write" | "Edit" | "MultiEdit" => path("file_path").map(|path| OwnedKind::Edit(vec![path])),
        "NotebookEdit" => path("notebook_path").map(|path| OwnedKind::Edit(vec![path])),
        "Read" => path("file_path").map(OwnedKind::Read),
        "Glob" | "Grep" => Some(OwnedKind::Read(path("path").unwrap_or_else(|| cwd.to_owned()))),
        "WebFetch" => input["url"].as_str().map(|url| OwnedKind::Network(url.into())),
        "WebSearch" => input["query"].as_str().map(|query| OwnedKind::Network(query.into())),
        "Task" | "Agent" => Some(OwnedKind::Delegate),
        _ => name.strip_prefix("mcp__").and_then(|name| name.split_once("__")).and_then(|(server, name)|
            (!server.is_empty() && !name.is_empty()).then(|| OwnedKind::Tool { server: server.into(), name: name.into() })),
    }.unwrap_or(OwnedKind::Unknown)
}

impl Driver for ClaudeDriver {
    fn send(&mut self, turn: TurnInput) -> Result<()> {
        let text = match &self.resume_prompt {
            Some(prompt) => format!("{prompt}\n\n{}", turn.text),
            None => turn.text,
        };
        self.write_turn(text)?;
        self.resume_prompt = None;
        Ok(())
    }

    fn interrupt(&mut self) -> Result<()> {
        if !self.active || self.interrupting { return Ok(()); }
        self.interrupting = true;
        // Claude ends the turn only after its requests are answered.
        for (id, pending) in std::mem::take(&mut self.pending) {
            self.answer(&id, &pending, Some("The user stopped this turn."))?;
            self.events.push_back(DriverEvent::PermissionCancelled { id });
        }
        self.child.set_deadline(Some(Instant::now() + CONTROL_TIMEOUT));
        self.control(json!({"subtype":"interrupt"}), CONTROL_TIMEOUT)?;
        Ok(())
    }

    fn decide(&mut self, id: &RequestId, decision: Decision) -> Result<()> {
        let pending = self.pending.remove(id).context("unknown or answered Claude request")?;
        let refusal = match decision {
            Decision::Deny { reason } => Some(reason),
            Decision::Allow if pending.input.is_none() => Some("Claude request has no supported response".into()),
            Decision::Allow => None,
        };
        self.answer(id, &pending, refusal.as_deref())?;
        if let Some(reason) = refusal { self.events.push_back(DriverEvent::Refused { what: pending.what, reason }); }
        Ok(())
    }

    fn set_mode(&mut self, _: Mode) -> Result<Applied> { Ok(Applied::Now) }

    fn background(&mut self) -> Result<Vec<BackgroundTask>> {
        Ok(self.tasks.values().map(|task| task.info.clone()).collect())
    }

    fn stop_background(&mut self, id: &str) -> Result<()> {
        ensure!(self.tasks.get(id).is_some_and(|task| task.info.running), "unknown or finished Claude background task");
        self.control(json!({"subtype":"stop_task","task_id":id}), CONTROL_TIMEOUT)?;
        Ok(())
    }

    fn commands(&mut self) -> Result<Vec<AgentCommand>> { Ok(self.commands.clone()) }

    fn run_command(&mut self, name: &str, args: &str) -> Result<()> {
        let name = name.trim_start_matches('/');
        ensure!(self.commands.iter().any(|command| command.name == name), "unknown Claude slash command");
        let text = if args.is_empty() { format!("/{name}") } else { format!("/{name} {args}") };
        self.write_turn(text)
    }

    fn native_id(&self) -> Option<&str> { Some(&self.native_id) }

    fn poll(&mut self) -> Result<Option<DriverEvent>> {
        for _ in 0..32 {
            if let Some(event) = self.events.pop_front() { return Ok(Some(event)); }
            match self.child.poll() {
                Some(Item::Json(frame)) => self.frame(&frame)?,
                Some(other) => return Ok(child_event(other)),
                None => break,
            }
        }
        Ok(self.events.pop_front())
    }

    fn shutdown(mut self: Box<Self>) -> Result<()> { self.child.shutdown() }
}
