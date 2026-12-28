//! Antigravity Agent Client Protocol. Agy keeps background commands inside their turn.

use super::*;
use crate::adapters::agy::acp_options;
use crate::crew::def::Access;
use anyhow::bail;
use std::collections::{BTreeMap, BTreeSet};
use std::process::Command;
use std::sync::{Mutex, PoisonError};

/// Bytes of an answer that are kept, from its end: there stands what came out of the work.
const MAX_TEXT: usize = 64 * 1024;
const MAX_TOOL_BYTES: usize = 128 * 1024;

struct Permission {
    raw_id: Value,
    allow: Option<String>,
    deny: Option<String>,
    what: String,
    native_permission: bool,
    /// Asked by a subagent. Its refusal does not end the turn of the role.
    subagent: bool,
    tool: String,
}

#[derive(Default)]
struct Tool {
    line: Option<String>,
    files: BTreeSet<PathBuf>,
    running: bool,
    /// It ran, and then Agy asked whether it may.
    waits: bool,
    /// Refused: it never runs, though Agy still says `in_progress` before it says that it failed.
    denied: bool,
    ended: bool,
    exit_reported: bool,
}

pub(super) struct AgyDriver {
    rpc: Rpc,
    session: String,
    cwd: PathBuf,
    images: bool,
    preamble: String,
    active: Option<u64>,
    /// The prompt that `active` was added to. Agy ends it as soon as it goes on with the new one.
    before: Option<u64>,
    /// How that one ended, if it did not simply go on with the newer one.
    broke: Option<Value>,
    /// The user stopped the turn, and Agy has not ended it yet.
    cancelling: bool,
    latest_usage: Option<Tokens>,
    refused: bool,
    refusal_reason: Option<String>,
    text: String,
    /// The bytes that `text` has lost at its start.
    lost: usize,
    progress: String,
    commands: Vec<AgentCommand>,
    commands_seen: bool,
    room: Room,
    /// The turn only makes room.
    makes_room: bool,
    access: Access,
    /// The crew asks for Agy's own mode `auto`: its mode is auto and the role may change something.
    wants_auto: bool,
    /// Agy's mode is `auto`. In `default` it asks frag about everything.
    in_auto: bool,
    /// Why this Agy did not take `auto`.
    no_auto: Option<String>,
    /// Session and role, to tell that only once.
    who: (String, String),
    /// For its folders with skills, which its protocol does not list.
    paths: Paths,
    permissions: BTreeMap<RequestId, Permission>,
    seen_requests: BTreeSet<RequestId>,
    children: BTreeMap<String, String>,
    /// Those that did something in this turn.
    working: BTreeSet<String>,
    invocation: Option<(String, String)>,
    overlapping_children: bool,
    named_child: bool,
    tools: BTreeMap<String, Tool>,
    events: VecDeque<DriverEvent>,
}

impl AgyDriver {
    pub fn launch(mut command: Command, role: &RoleStart<'_>, servers: RoleServers, paths: &Paths) -> Result<Self> {
        ensure!(role.def.subagents, "Antigravity cannot switch its subagents off");
        let mut rpc = Rpc::spawn(&mut command, true)?;
        let init = rpc.call("initialize", json!({
            "protocolVersion":1, "clientCapabilities":{},
            "clientInfo":{"name":"frag","version":env!("CARGO_PKG_VERSION")},
        }), START_TIMEOUT)?;
        ensure!(init["protocolVersion"] == 1, "unsupported Antigravity ACP version");

        // Agy keeps the user's configured servers. Add the role server in this ACP session.
        let crew = &servers.stdio(role)[role.server()];
        let env: Vec<_> = crew["env"].as_object().into_iter().flatten()
            .map(|(name, value)| json!({"name":name, "value":value})).collect();
        let mut params = json!({
            "cwd":role.cwd, "mcpServers":[{
                "name":role.server(), "command":crew["command"], "args":crew["args"], "env":env,
            }],
        });
        if !role.in_crew() { params["mcpServers"] = json!([]); }
        let (opened, session) = if let Some(id) = role.resume {
            ensure!(init["agentCapabilities"]["loadSession"] == true, "Antigravity cannot load a session");
            params["sessionId"] = json!(id);
            let opened = rpc.call_filter("session/load", params, START_TIMEOUT, |frame| {
                frame.get("id").is_some() || frame["method"] != "session/update"
                    || frame["params"]["sessionId"] != id
                    || matches!(frame["params"]["update"]["sessionUpdate"].as_str(), Some("available_commands_update" | "usage_update"))
            })?;
            ensure!(opened.get("sessionId").is_none_or(|session| session == id),
                "Antigravity loaded a different session");
            (opened, id.to_owned())
        } else {
            let opened = rpc.call("session/new", params, START_TIMEOUT)?;
            let id = nonempty(&opened["sessionId"]).context("Antigravity omitted the session id")?.to_owned();
            (opened, id)
        };
        ensure!(crate::adapters::valid_native_id(&session), "invalid Antigravity session id");
        let mut config = opened["configOptions"].clone();
        let options = acp_options(&role.def.model, &role.def.effort);
        for &(key, value) in &options {
            apply_option(&mut rpc, &session, &mut config, key, value)?;
        }
        for &(key, value) in &options {
            ensure!(current_option(&config, key, value), "Antigravity reset {key} during configuration");
        }
        let events = VecDeque::from([DriverEvent::Ready { native_id: session.clone() }]);
        let mut driver = Self {
            rpc, session, cwd: role.cwd.to_owned(), images: init["agentCapabilities"]["promptCapabilities"]["image"] == true,
            preamble: role.prompt.into(),
            active: None, before: None, broke: None, cancelling: false, latest_usage: None, refused: false, refusal_reason: None,
            text: String::new(), lost: 0, progress: String::new(), commands: Vec::new(), commands_seen: false, room: Room::default(), makes_room: false, paths: paths.clone(), permissions: BTreeMap::new(),
            seen_requests: BTreeSet::new(), children: BTreeMap::new(), working: BTreeSet::new(), invocation: None,
            overlapping_children: false, named_child: false, tools: BTreeMap::new(), events,
            access: role.def.access, wants_auto: wants_auto(role.mode, role.def.access), in_auto: false, no_auto: None,
            who: (role.session.into(), role.role.into()),
        };
        driver.sync_mode()?;
        driver.drain_ready()?;
        Ok(driver)
    }

    fn frame(&mut self, frame: Value) -> Result<()> {
        let params = &frame["params"];
        match frame.get("method") {
            Some(method) if frame.get("id").is_some() || method == "session/request_permission" => {
                self.incoming_request(method, &frame["id"], params)
            }
            Some(method) if method == "session/update" && params["sessionId"] == self.session => {
                self.update(&params["update"]);
                Ok(())
            }
            None if self.before.is_some_and(|id| frame["id"] == id) => {
                self.before = None;
                // An error or a cancel says nothing about the newer one: its own reply does.
                if !frame["error"].is_null() || frame["result"]["stopReason"] != "end_turn" {
                    self.broke = Some(frame);
                    return Ok(());
                }
                self.events.extend(usage(&frame["result"]["usage"]).map(DriverEvent::from));
                self.events.push_back(DriverEvent::Added(true));
                Ok(())
            }
            // Not taken: the turn goes on as it was.
            None if self.before.is_some() && !frame["error"].is_null() && self.active.is_some_and(|id| frame["id"] == id) => {
                self.active = self.before.take();
                self.events.push_back(DriverEvent::Added(false));
                Ok(())
            }
            None if self.active.is_some_and(|id| frame["id"] == id) => {
                let Some(broke) = self.broke.take() else {
                    self.finish(&frame);
                    return Ok(());
                };
                // One that ended early, at a limit of tokens for example, was taken all the same.
                let has = frame["error"].is_null() && frame["result"]["stopReason"] != "cancelled";
                self.events.push_back(DriverEvent::Added(has));
                // What the turn of one it did not take came to is what the first one came to.
                self.finish(if has { &frame } else { &broke });
                Ok(())
            }
            None if frame.get("id").is_some() => {
                self.events.push_back(DriverEvent::ProtocolError("unexpected or repeated ACP reply".into()));
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn incoming_request(&mut self, method: &Value, raw_id: &Value, params: &Value) -> Result<()> {
        let valid_id = raw_id.is_i64() || raw_id.is_u64() || nonempty(raw_id).is_some_and(|id| id.len() <= 256);
        let id = if valid_id { raw_id.to_string() } else { "<missing ACP request id>".into() };
        if self.seen_requests.contains(&id) || self.permissions.len() >= MAX_PENDING
            || self.seen_requests.len() >= MAX_PENDING * 8
        {
            self.rpc.child.fail("duplicate or excessive ACP requests".into());
            return Ok(());
        }
        self.seen_requests.insert(id.clone());
        if !params["sessionId"].is_null() && params["sessionId"] != self.session {
            let reason = "Unexpected Antigravity session";
            if valid_id { self.rpc.reject(raw_id, -32602, reason)?; }
            self.events.push_back(DriverEvent::Refused { what: strings(method).into(), reason: reason.into() });
            return Ok(());
        }
        let tool = &params["toolCall"];
        let same_session = params["sessionId"] == self.session;
        let native_permission = method == "session/request_permission" && same_session;
        let answer_to = if valid_id { raw_id } else { &Value::Null };
        if self.active.is_none() || self.cancelling { return self.withdraw(answer_to, native_permission); }
        let child = same_session.then(|| self.child_name(strings(&tool["toolCallId"]), true)).flatten();
        let input = raw_input(tool);
        let mut kind = if native_permission && valid_id { tool_kind(tool, &self.cwd) } else { OwnedKind::Unknown };
        let crew_tool = is_crew_tool(&kind)
            || (native_permission && tool["name"] == "call_mcp_tool" && nonempty(&input["ServerName"]).is_some_and(crate::crew::calls::is_server));
        let cwd = field_string(input, &["Cwd", "cwd"]).map_or_else(
            || self.cwd.clone(), |cwd| self.cwd.join(cwd),
        );
        let bypass = input["BypassSandbox"] == true;
        // In `auto` the policy weighs the command itself, as one that leaves the sandbox. In the other modes, and for what
        // is no command, it stays unknown, which is a card.
        let escalated = bypass && self.wants_auto && matches!(kind, OwnedKind::Command(_));
        let note = if escalated {
            Some("Agy asks to run this outside its sandbox".to_owned())
        } else if bypass {
            kind = OwnedKind::Unknown;
            command_line(tool).map(|line| format!("Agy requests bypassing its sandbox: {line}"))
        } else if native_permission {
            nonempty(&tool["title"]).map(str::to_owned)
        } else {
            Some(method.as_str().unwrap_or("Malformed ACP request method").to_owned())
        };
        let what = match &kind {
            OwnedKind::Command(line) => line.as_str(),
            _ => note.as_deref().unwrap_or("Antigravity tool"),
        };
        if child.is_some() && crew_tool {
            if !answer_to.is_null() {
                let deny = option(&params["options"], "reject_once");
                let outcome = deny.map_or_else(cancelled, |id| json!({"outcome":{"outcome":"selected","optionId":id}}));
                self.rpc.reply(answer_to, outcome)?;
            }
            self.events.push_back(DriverEvent::Refused { what: clipped_tail(what).to_owned(), reason: SUBAGENT_CREW_TOOL.into() });
            return Ok(());
        }
        let permission = Permission {
            raw_id: answer_to.clone(),
            allow: option(&params["options"], "allow_once"), deny: option(&params["options"], "reject_once"),
            what: clipped_tail(what).to_owned(), native_permission, subagent: child.is_some(),
            tool: strings(&tool["toolCallId"]).to_owned(),
        };
        self.permissions.insert(id.clone(), permission);
        let request = request(kind, &cwd, note.as_deref(), child.as_deref());
        self.events.push_back(DriverEvent::Request { id, request, escalated });
        Ok(())
    }

    /// Answers a request that nobody will decide.
    fn withdraw(&mut self, raw_id: &Value, native_permission: bool) -> Result<()> {
        if raw_id.is_null() { return Ok(()); }
        if native_permission { return self.rpc.reply(raw_id, cancelled()); }
        self.rpc.reject(raw_id, -32601, "ACP request cancelled")
    }

    /// Sets Agy's mode to the one the crew asks for. An Agy without `auto` stays in `default`.
    fn sync_mode(&mut self) -> Result<()> {
        let auto = self.wants_auto && self.no_auto.is_none();
        if auto == self.in_auto { return Ok(()); }
        if let Err(error) = self.set_agy_mode(if auto { "auto" } else { "default" }) {
            if !auto { return Err(error); }
            // It may have taken it after all, when only its reply was lost.
            self.set_agy_mode("default")?;
            self.no_auto = Some(format!("{error:#}"));
            return Ok(());
        }
        self.in_auto = auto;
        Ok(())
    }

    fn set_agy_mode(&mut self, value: &str) -> Result<()> {
        apply_option(&mut self.rpc, &self.session, &mut Value::Null, "mode", value)
    }

    /// The text since the last tool, or its end with a word about the rest.
    fn take_text(&mut self) -> String {
        let text = std::mem::take(&mut self.text);
        match std::mem::take(&mut self.lost) {
            0 => text,
            lost => format!("[frag left out the first {lost} bytes of this answer]\n{text}"),
        }
    }

    /// The subagent whose tool this is. `works`: the tool runs, it is not told again how one ended.
    fn child_name(&mut self, tool_id: &str, works: bool) -> Option<String> {
        let (id, _) = tool_id.split_once(":call_")?;
        if !crate::adapters::valid_native_id(id) || id == self.session { return None; }
        if let Some(name) = self.children.get(id).cloned() {
            // It goes on in another turn.
            if works && self.working.insert(id.into()) { self.events.push_back(DriverEvent::SubagentStarted { native_id: id.into(), name: name.clone() }); }
            return Some(name);
        }
        let name = match &self.invocation {
            Some((_, name)) if !self.overlapping_children && !self.named_child => {
                self.named_child = true;
                name.clone()
            }
            _ => id.to_owned(),
        };
        if self.children.len() < MAX_PENDING {
            self.children.insert(id.into(), name.clone());
            self.working.insert(id.into());
        }
        self.events.push_back(DriverEvent::SubagentStarted { native_id: id.into(), name: name.clone() });
        Some(name)
    }

    fn update(&mut self, update: &Value) {
        match update["sessionUpdate"].as_str() {
            Some("agent_message_chunk") if self.active.is_some() => {
                if let Some(text) = update["content"]["text"].as_str() {
                    self.text.push_str(text);
                    let excess = self.text.ceil_char_boundary(self.text.len().saturating_sub(MAX_TEXT));
                    self.text.drain(..excess);
                    self.lost += excess;
                    self.events.push_back(DriverEvent::TextDelta(text.into()));
                }
            }
            Some("agent_thought_chunk") if self.active.is_some() => {
                if let Some(text) = update["content"]["text"].as_str() {
                    self.events.push_back(DriverEvent::Thinking(text.into()));
                }
            }
            Some("available_commands_update") => {
                self.commands_seen = true;
                self.commands = rows(&update["availableCommands"]).take(MAX_PENDING)
                    .filter_map(|row| row["name"].as_str().map(bare).filter(|name| !name.is_empty() && name.len() <= 256)
                        .map(|name| AgentCommand { name: name.into(), about: clipped_tail(strings(&row["description"])).into(), skill: false }))
                    .collect();
            }
            Some("usage_update") => {
                self.events.extend(self.room.fills(update["used"].as_u64(), update["size"].as_u64()));
                if self.active.is_some() && let Some(sample) = usage(&update["_meta"]["antigravity"]["turnUsage"]) {
                    self.latest_usage = Some(sample);
                }
            }
            Some("plan") if self.active.is_some() => self.events.push_back(plan(&update["entries"], "content")),
            Some("compaction_update") => match update["status"].as_str() {
                Some("in_progress") => self.room.begins(),
                Some("completed") => { self.makes_room = false; self.events.push_back(self.room.made()); }
                _ => {}
            },
            Some("tool_call" | "tool_call_update") => self.tool(update),
            _ => {}
        }
    }

    fn tool(&mut self, update: &Value) {
        let Some(id) = nonempty(&update["toolCallId"]).filter(|id| id.len() <= 256) else {
            self.events.push_back(DriverEvent::ProtocolError("ACP tool update omitted a valid id".into()));
            return;
        };
        self.child_name(id, !matches!(update["status"].as_str(), Some("completed" | "failed")));
        let name = nonempty(&update["name"]).or_else(|| nonempty(&update["title"])).unwrap_or("ACP tool");
        if name == "invoke_subagent" && update["status"] == "in_progress" && self.active.is_some() {
            let other = self.invocation.as_ref().is_some_and(|(active, _)| active != id);
            if other && !self.named_child {
                self.overlapping_children = true;
            } else if other || self.invocation.is_none() {
                let name = nonempty(&raw_input(update)["Role"]).unwrap_or("Antigravity subagent");
                self.invocation = Some((id.into(), clipped_tail(name).into()));
                self.named_child = false;
            }
        }
        let completed = matches!(update["status"].as_str(), Some("completed" | "failed"));
        if !self.tools.contains_key(id) && self.tools.len() >= MAX_PENDING {
            let finished = self.tools.iter().find(|(_, tool)| tool.ended && !tool.running).map(|(id, _)| id.clone());
            if let Some(finished) = finished { self.tools.remove(&finished); }
            else {
                self.rpc.child.fail("too many pending ACP tools".into());
                return;
            }
        }
        if !self.tools.contains_key(id) {
            if self.active.is_some() && !self.text.trim().is_empty() { self.progress = self.take_text(); }
            let name = match tool_kind(update, &self.cwd) {
                OwnedKind::Tool { server, name } => mcp_tool(&server, &name),
                _ => name.to_owned(),
            };
            self.events.push_back(DriverEvent::ToolStart {
                id: id.into(), name: clipped_tail(&name).into(), summary: clipped_tail(strings(&update["title"])).into(),
                agent: id.split_once(":call_").map(|(child, _)| child).filter(|child| self.children.contains_key(*child)).map(str::to_owned),
            });        }
        let tool = self.tools.entry(id.into()).or_default();
        if let Some(line) = command_line(update) {
            if line.len() > MAX_TOOL_BYTES {
                self.rpc.child.fail("ACP command exceeds retained tool limit".into());
                return;
            }
            tool.line = Some(line.into());
        }
        tool.files.extend(edit_paths(update));
        if tool.files.iter().map(|path| path.as_os_str().len()).sum::<usize>() > MAX_TOOL_BYTES
            || tool.files.len() > MAX_PENDING
        {
            self.rpc.child.fail("ACP tool file list exceeds retained limit".into());
            return;
        }
        if !completed {
            // Pending: the command waits for permission. Agy may have said before that it runs: it is the same task then.
            let running = match update["status"].as_str() {
                Some("in_progress") => tool.line.is_some() && !tool.ended && !tool.denied,
                _ => tool.running,
            };
            match update["status"].as_str() {
                Some("in_progress") => tool.waits = false,
                Some("pending") => tool.waits = tool.running,
                _ => {}
            }
            if std::mem::replace(&mut tool.running, running) != running {
                self.events.push_back(DriverEvent::BackgroundChanged);
            }
            return;
        }

        let ok = update["status"] == "completed";
        let output = &update["rawOutput"];
        let tail = nonempty(&output["output"]).unwrap_or_else(|| strings(output));
        if !tool.ended {
            tool.ended = true;
            self.events.push_back(DriverEvent::ToolEnd { id: id.into(), ok, summary: clipped_tail(tail).into() });
            if ok {
                self.events.extend(std::mem::take(&mut tool.files).into_iter().map(|path| DriverEvent::FileChange {
                    path: path.to_string_lossy().into_owned(),
                }));
            }
        }
        // It never ran.
        if std::mem::take(&mut tool.waits) && !ok {
            tool.running = false;
            self.events.push_back(DriverEvent::BackgroundChanged);
        }
        // A failed update can precede the output. Keep its task until the output or the prompt reply.
        if tool.running && (ok || !output.is_null()) && let Some(line) = &tool.line {
            tool.running = false;
            let exit = output["exit_code"].as_i64().and_then(|code| i32::try_from(code).ok());
            let ok = (!self.cancelling).then_some(ok);
            tool.exit_reported = exit.is_some() || self.cancelling;
            self.events.push_back(DriverEvent::TaskFinished { id: id.into(), line: line.clone(), ok,
                exit: exit.filter(|_| !self.cancelling), tail: crate::crew::db::task_tail(tail).into() });
            self.events.push_back(DriverEvent::BackgroundChanged);
        }
        // A cancelled tool may first report failure and send its actual exit code in the next update.
        if !tool.exit_reported
            && let Some(line) = &tool.line
            && let Some(exit) = output["exit_code"].as_i64().and_then(|code| i32::try_from(code).ok())
        {
            tool.exit_reported = true;
            self.events.push_back(DriverEvent::CommandEnd { line: line.clone(), exit, tail: clipped_tail(tail).into() });
        }
    }

    fn finish(&mut self, frame: &Value) {
        (self.active, self.before, self.broke) = (None, None, None);
        self.rpc.child.set_deadline(None);
        self.events.extend(std::mem::take(&mut self.permissions).into_keys()
            .map(|id| DriverEvent::PermissionCancelled { id }));
        let result = &frame["result"];
        let sample = self.latest_usage.take();
        if let Some(tokens) = usage(&result["usage"]).or(sample) {
            self.events.push_back(tokens.into());
        }
        let error = (!frame["error"].is_null()).then(|| {
            frame["error"]["message"].as_str().filter(|msg| !msg.trim().is_empty()).map(str::to_owned).unwrap_or_else(|| {
                match frame["error"]["code"].as_i64() {
                    Some(code) => format!("Antigravity ACP error {code}"),
                    None => "Antigravity ACP turn failed".into(),
                }
            })
        });
        if let Some(error) = error.as_deref().filter(|error| limits::limited(error)) {
            let resets_at = limits::reset_in(error, chrono::Utc::now().timestamp());
            self.events.push_back(DriverEvent::RateLimited { resets_at });
        } else if let Some(error) = error.as_deref() {
            self.events.push_back(DriverEvent::ProtocolError(clipped_tail(error).into()));
        }
        let text = self.take_text();
        let progress = std::mem::take(&mut self.progress);
        let text = if let Some(error) = error.as_deref() { clipped_tail(error).into() }
            else if text.trim().is_empty() { progress }
            else { text };
        let refused = std::mem::take(&mut self.refused) || result["stopReason"] == "refusal";
        // Agy runs no command after its turn, also when it does not say how one ended.
        let cut = std::mem::take(&mut self.cancelling) || error.is_some() || result["stopReason"] == "cancelled";
        for (id, tool) in self.tools.iter_mut().filter(|(_, tool)| tool.running) {
            tool.running = false;
            // Without a word about its end nobody knows what came of it.
            if !tool.ended {
                self.events.push_back(DriverEvent::BackgroundChanged);
            } else if let Some(line) = &tool.line {
                self.events.push_back(DriverEvent::TaskFinished { id: id.clone(), line: line.clone(),
                    ok: (!cut).then_some(false), exit: None, tail: String::new() });
            }
        }
        // For a room it was asked for Agy sends no news of its own.
        if std::mem::take(&mut self.makes_room) && !cut && !refused { self.events.push_back(self.room.made()); }
        // Agy does not say when one of them ends. A later step of it shows that it goes on.
        self.events.extend(std::mem::take(&mut self.working).into_iter().map(|native_id| DriverEvent::SubagentEnded { native_id, ok: None, tokens: None }));
        self.events.push_back(DriverEvent::TurnDone { text, refused, cut });
        if let Some(why) = &self.no_auto && TOLD_NO_AUTO.lock().unwrap_or_else(PoisonError::into_inner).insert(self.who.clone()) {
            let text = format!("Antigravity did not take its mode auto and goes on in default, where it asks about everything: {why}");
            self.events.push_back(DriverEvent::Notice(clipped_tail(&text).into()));
        }
    }

    /// Agy tells its commands soon after its start.
    fn read_commands(&mut self) -> Result<()> {
        self.drain_ready()?;
        // Meanwhile no role gets an answer, and Claude waits four seconds for one.
        let end = Instant::now() + Duration::from_secs(2);
        while !self.commands_seen && let Some(item) = self.rpc.child.read_until(end) {
            match item {
                Item::Json(frame) => self.frame(frame)?,
                other => { self.events.extend(child_event(other)); break; }
            }
        }
        Ok(())
    }

    fn skills(&self) -> crate::crew::commands::Found { crate::crew::commands::skill_files(&self.paths, AgentKind::Agy, &self.cwd) }

    fn drain_ready(&mut self) -> Result<()> {
        for _ in 0..MAX_PENDING {
            match self.rpc.poll() {
                Some(Item::Json(frame)) => self.frame(frame)?,
                Some(other) => {
                    self.events.extend(child_event(other));
                    break;
                }
                None => break,
            }
        }
        Ok(())
    }

    fn prompt(&mut self, text: &str, images: &[PathBuf]) -> Result<()> {
        ensure!(self.active.is_none(), "Antigravity turn is already active");
        ensure!(self.permissions.is_empty(), "Antigravity has pending permission requests");
        ensure!(images.is_empty() || self.images, "Antigravity takes no images");
        self.sync_mode()?;
        self.active = Some(self.request_prompt(text, images)?);
        self.seen_requests.clear();
        self.invocation = None;
        self.overlapping_children = false;
        self.named_child = false;
        self.refused = false;
        self.makes_room = false;
        self.events.push_back(DriverEvent::TurnStarted);
        Ok(())
    }

    fn request_prompt(&mut self, text: &str, images: &[PathBuf]) -> Result<u64> {
        let mut prompt = vec![json!({"type":"text","text":text})];
        for image in images {
            let (mime, data) = images::data(image)?;
            prompt.push(json!({"type":"image","mimeType":mime,"data":data}));
        }
        self.rpc.request("session/prompt", json!({"sessionId":self.session, "prompt":prompt}))
    }
}

impl Driver for AgyDriver {
    fn send(&mut self, turn: TurnInput) -> Result<()> {
        let refusal = self.refusal_reason.as_ref().map(|reason| format!("Previous permission refused: {reason}"));
        let text = prefaced([&self.preamble, refusal.as_deref().unwrap_or_default()], &turn.text);
        self.prompt(&text, &turn.images)?;
        self.preamble.clear();
        self.refusal_reason = None;
        Ok(())
    }

    fn add(&mut self, more: &TurnInput) -> Result<bool> {
        // Agy refuses it while a permission is open, and one at a time is told apart from the prompt before.
        if self.active.is_none() || self.before.is_some() || self.broke.is_some() || self.cancelling || self.makes_room || !self.permissions.is_empty()
            || !more.images.is_empty() && !self.images { return Ok(false); }
        let new = self.request_prompt(&more.text, &more.images)?;
        self.before = self.active.replace(new);
        Ok(true)
    }

    fn interrupt(&mut self) -> Result<()> {
        for (id, permission) in std::mem::take(&mut self.permissions) {
            self.withdraw(&permission.raw_id, permission.native_permission)?;
            self.events.push_back(DriverEvent::PermissionCancelled { id });
        }
        if self.active.is_some() && !self.cancelling {
            // The user ends this turn, so its refusals are no news for the next one.
            self.refused = false;
            self.refusal_reason = None;
            self.cancelling = true;
            self.rpc.notify("session/cancel", json!({"sessionId":self.session}))?;
            self.rpc.child.set_deadline(Some(Instant::now() + CONTROL_TIMEOUT));
        }
        Ok(())
    }

    fn decide(&mut self, id: &RequestId, decision: Decision) -> Result<Decided> {
        let Some(permission) = self.permissions.get(id) else {
            let error = "unknown or answered ACP permission request";
            self.events.push_back(DriverEvent::ProtocolError(error.into()));
            bail!("{error}");
        };
        let denial = match decision {
            Decision::Allow => None,
            Decision::Deny { reason } => Some(reason),
            // Agy's sandbox and review have had their say: what it asks frag in the end, a person answers.
            Decision::Ask | Decision::Agent => return Ok(Decided::Card),
        };
        let impossible = denial.is_none() && (permission.raw_id.is_null() || !permission.native_permission || permission.allow.is_none());
        let reply = if permission.raw_id.is_null() {
            self.events.push_back(DriverEvent::ProtocolError("cannot reply to ACP request without a valid id".into()));
            Ok(())
        } else if !permission.native_permission {
            if denial.is_none() {
                self.events.push_back(DriverEvent::ProtocolError("cannot approve unsupported ACP request".into()));
            }
            self.rpc.reject(&permission.raw_id, -32601, denial.as_deref().unwrap_or("unsupported ACP request method"))
        } else {
            let option = if denial.is_some() { permission.deny.as_deref() } else { permission.allow.as_deref() };
            if denial.is_none() && option.is_none() {
                self.events.push_back(DriverEvent::ProtocolError("Antigravity did not offer a one-time approval".into()));
            }
            let outcome = option.map_or_else(cancelled, |id| json!({"outcome":{"outcome":"selected","optionId":id}}));
            self.rpc.reply(&permission.raw_id, outcome)
        };
        reply?;
        let what = permission.what.clone();
        let ends_turn = permission.native_permission && !permission.subagent;
        let tool = permission.tool.clone();
        self.permissions.remove(id);
        if let Some(reason) = denial {
            if let Some(tool) = self.tools.get_mut(&tool) {
                tool.denied = true;
                if std::mem::take(&mut tool.running) { self.events.push_back(DriverEvent::BackgroundChanged); }
            }
            if ends_turn {
                self.refused = true;
                let previous = self.refusal_reason.get_or_insert_with(String::new);
                if !previous.is_empty() { previous.push('\n'); }
                previous.push_str(&reason);
                *previous = clipped_tail(previous).into();
            }
            self.events.push_back(DriverEvent::Refused { what, reason });
        }
        Ok(if impossible { Decided::Refused } else { Decided::Answered })
    }

    fn set_mode(&mut self, mode: Mode) -> Result<Applied> {
        self.wants_auto = wants_auto(mode, self.access);
        let looser = self.wants_auto && !self.in_auto && self.no_auto.is_none();
        let stricter = !self.wants_auto && self.in_auto;
        // A turn that runs gets more freedom only with the next one. What takes freedom away is sent at once, but nobody
        // has seen whether Agy holds to it before the turn ends.
        if self.active.is_some() && looser { return Ok(Applied::NextTurn); }
        // In `auto` Agy asks frag only about a part of what it does, so a turn that stays there cannot go on.
        if let Err(error) = self.sync_mode() { return if self.active.is_some() && stricter { Ok(Applied::Cut) } else { Err(error) }; }
        Ok(if self.active.is_some() && stricter { Applied::NextTurn } else { Applied::Now })
    }

    fn background(&mut self) -> Result<Vec<BackgroundTask>> {
        Ok(self.tools.iter().filter(|(id, tool)| tool.running || ending(&self.events, id)).filter_map(|(id, tool)| {
            Some(BackgroundTask { id: id.clone(), title: tool.line.clone()?, running: true, ok: None })
        }).collect())
    }

    fn stop_background(&mut self, id: &str, _: Duration) -> Result<()> {
        // Nothing of a turn is left when it has ended, and only commands that have ended are forgotten.
        if self.active.is_none() || self.tools.get(id).is_none_or(|tool| !tool.running) { return Ok(()); }
        self.interrupt()
    }

    fn commands(&mut self) -> Result<Vec<AgentCommand>> {
        self.drain_ready()?;
        // Until then nobody knows what else there is.
        if !self.commands_seen { return Ok(Vec::new()); }
        let skills = self.skills();
        // It lists the skills of some folders too. A command of its own with the name of one says something else.
        let start = |about: &str| about.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(40).collect::<String>();
        let is_skill = |command: &AgentCommand| skills.get(&command.name).is_some_and(|(skill, _)| start(&skill.about) == start(&command.about));
        let left_out = |name: &str| crate::crew::commands::AGY_LEFT_OUT.contains(&name);
        let own: Vec<_> = self.commands.iter().filter(|command| !left_out(&command.name) && !is_skill(command)).cloned().collect();
        Ok(own.into_iter().chain(skills.into_values().map(|(skill, _)| skill)).collect())
    }

    fn check_command(&mut self, name: &str) -> Result<()> {
        self.read_commands()?;
        crate::crew::commands::check(name, &self.commands()?)
    }

    fn run_command(&mut self, name: &str, args: &str) -> Result<()> {
        self.check_command(name)?;
        self.prompt(&if args.is_empty() { format!("/{name}") } else { format!("/{name} {args}") }, &[])
    }

    fn make_room(&mut self) -> Result<()> {
        self.read_commands()?;
        if !self.commands.iter().any(|command| command.name == "compact") {
            let text = "this version of Antigravity makes room only by itself".into();
            self.events.extend([DriverEvent::TurnStarted, DriverEvent::TurnDone { text, refused: false, cut: false }]);
            return Ok(());
        }
        self.prompt("/compact", &[])?;
        self.makes_room = true;
        self.room.begins();
        Ok(())
    }

    fn native_id(&self) -> Option<&str> { Some(&self.session) }

    fn poll(&mut self) -> Result<Option<DriverEvent>> {
        for _ in 0..MAX_PENDING {
            if let Some(event) = self.events.pop_front() { return Ok(Some(event)); }
            match self.rpc.poll() {
                Some(Item::Json(frame)) => self.frame(frame)?,
                Some(other) => return Ok(child_event(other)),
                None => break,
            }
        }
        Ok(self.events.pop_front())
    }

    fn shutdown(mut self: Box<Self>) -> Result<()> {
        self.rpc.child.shutdown()
    }
}


fn wants_auto(mode: Mode, access: Access) -> bool { mode == Mode::Auto && access != Access::Read }

/// The roles whose user has heard that Agy has no `auto`. Their processes start anew often.
static TOLD_NO_AUTO: Mutex<BTreeSet<(String, String)>> = Mutex::new(BTreeSet::new());

fn apply_option(rpc: &mut Rpc, session: &str, config: &mut Value, key: &str, value: &str) -> Result<()> {
    if !current_option(config, key, value) {
        let reply = rpc.call("session/set_config_option", json!({
            "sessionId":session, "configId":key, "value":value,
        }), CONTROL_TIMEOUT)?;
        *config = reply["configOptions"].clone();
        ensure!(current_option(config, key, value), "Antigravity did not apply {key}={value}");
    }
    Ok(())
}

fn current_option(config: &Value, key: &str, value: &str) -> bool {
    rows(config).any(|row| row["id"] == key && row["currentValue"] == value)
}

/// A command without the slash some versions write before its name.
fn bare(name: &str) -> &str { name.strip_prefix('/').unwrap_or(name) }

fn nonempty(value: &Value) -> Option<&str> { value.as_str().filter(|value| !value.is_empty()) }

fn field_string<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| nonempty(&value[*key]))
}

fn raw_input(tool: &Value) -> &Value {
    if tool["rawInput"].is_object() { &tool["rawInput"] } else { &tool["args"] }
}

fn path_fields(tool: &Value) -> BTreeSet<PathBuf> {
    let input = raw_input(tool);
    rows(&tool["locations"]).filter_map(|row| nonempty(&row["path"]))
        .chain(["Path", "path", "FilePath", "TargetFile", "SearchDirectory"].into_iter()
            .filter_map(|key| nonempty(&input[key])))
        .map(PathBuf::from).collect()
}

fn edit_paths(tool: &Value) -> BTreeSet<PathBuf> {
    let mut paths: BTreeSet<_> = rows(&tool["content"]).filter(|block| block["type"] == "diff")
        .filter_map(|block| nonempty(&block["path"])).map(PathBuf::from).collect();
    if matches!(tool["kind"].as_str(), Some("edit" | "move" | "delete")) {
        paths.extend(path_fields(tool));
        if let Some(destination) = field_string(raw_input(tool), &["Destination", "destination", "NewPath", "newPath", "To", "to"]) {
            paths.insert(destination.into());
        }
    }
    paths
}

fn command_line(tool: &Value) -> Option<&str> {
    if tool["kind"] != "execute" && tool["name"] != "run_command" { return None; }
    field_string(raw_input(tool), &["CommandLine", "commandLine", "command"])
}

/// Reads often name a file twice: as it was asked for, and where that really lies, as behind a link.
fn one_file(paths: BTreeSet<PathBuf>, cwd: &Path) -> Option<PathBuf> {
    let real = |path: &PathBuf| cwd.join(path).canonicalize().ok();
    let mut all = paths.iter();
    let first = all.next()?;
    let same = paths.len() == 1 || real(first).is_some_and(|own| all.all(|path| real(path).as_ref() == Some(&own)));
    same.then(|| first.clone())
}

fn tool_kind(tool: &Value, cwd: &Path) -> OwnedKind {
    let input = raw_input(tool);
    match tool["kind"].as_str() {
        Some("execute") if tool["name"] == "call_mcp_tool" => {
            if let (Some(server), Some(name)) = (nonempty(&input["ServerName"]), nonempty(&input["ToolName"])) {
                return OwnedKind::Tool { server: server.into(), name: name.into() };
            }
        }
        Some("execute") => {
            if let Some(line) = command_line(tool) { return OwnedKind::Command(line.into()); }
        }
        Some("read" | "search") => {
            if let Some(path) = one_file(path_fields(tool), cwd) { return OwnedKind::Read(path); }
        }
        Some("edit" | "delete" | "move") => {
            let paths = edit_paths(tool);
            let move_has_destination = tool["kind"] != "move" || paths.len() >= 2;
            if !paths.is_empty() && move_has_destination { return OwnedKind::Edit(paths.into_iter().collect()); }
        }
        _ if tool["name"] == "invoke_subagent" => return OwnedKind::Delegate,
        _ => {}
    }
    OwnedKind::Unknown
}

fn option(options: &Value, kind: &str) -> Option<String> {
    rows(options).find(|row| row["kind"] == kind).and_then(|row| nonempty(&row["optionId"]))
        .filter(|id| id.len() <= 256).map(str::to_owned)
}

fn cancelled() -> Value { json!({"outcome":{"outcome":"cancelled"}}) }

/// ACP sends cumulative turn usage while working, then repeats the final counters on completion.
/// Older prompt responses included cache reads in inputTokens. Agy 1.6 lists them separately.
fn usage(value: &Value) -> Option<Tokens> {
    let input = value["inputTokens"].as_u64()?;
    let cached = value["cachedReadTokens"].as_u64().unwrap_or_default();
    let out = value["outputTokens"].as_u64().unwrap_or_default();
    let new = if value["totalTokens"].as_u64() == Some(input.saturating_add(out)) {
        input.saturating_sub(cached)
    } else { input };
    Some(Tokens { new, cached, out })
}

#[cfg(test)]
#[path = "agy/tests.rs"]
mod tests;
