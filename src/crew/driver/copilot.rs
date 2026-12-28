//! GitHub Copilot over the Agent Client Protocol, with the events and the steering that Copilot adds to it.
//!
//! Its turn ends with the event `assistant.idle`: the reply to the prompt waits for every command the agent left running. When
//! such a command ends, Copilot goes on by itself.

use super::acp::*;
use super::*;
use crate::crew::def::Access;
use anyhow::bail;
use std::collections::{BTreeMap, BTreeSet};
use std::process::Command;
use std::sync::{Mutex, PoisonError};

/// Where Copilot puts what the protocol does not have.
const OWN: &str = "github.com/copilot";
const EVENT: &str = "github.com/copilot/sessionEvent";
/// The events frag asks for. An older Copilot leaves out those it does not know; the reply to the prompt ends the turn then.
const EVENTS: [&str; 10] = ["assistant.turn_start", "assistant.idle", "assistant.usage", "session.idle", "session.error", "session.compaction_start",
    "session.compaction_complete", "subagent.started", "subagent.completed", "subagent.failed"];
/// The mode for work, beside those that only plan or never ask.
const AGENT_MODE: &str = "https://agentclientprotocol.com/protocol/session-modes#agent";
/// What it writes into its answer when a turn is cut off.
const CANCELLED: &str = "Info: Operation cancelled by user";
/// Its search among the tools it has not loaded yet.
const TOOL_SEARCH: &str = "tool_search_tool";
/// How long it may take to go on with what was added when it had just finished.
const GOES_ON: Duration = Duration::from_secs(10);
const NO_STOP: &str = "Copilot has no way to stop a command that it left running. Stop all with their tasks to end it";

struct Permission {
    raw_id: Value,
    allow: Option<String>,
    deny: Option<String>,
    what: String,
    native_permission: bool,
    tool: String,
}

#[derive(Default)]
struct Tool {
    name: String,
    line: Option<String>,
    agent: Option<String>,
    /// The shell that the tool reads or stops.
    shell: Option<String>,
    ended: bool,
}

/// A command that goes on after its tool.
struct Shell { id: String, line: String }

pub(super) struct CopilotDriver {
    rpc: Rpc,
    session: String,
    cwd: PathBuf,
    server: &'static str,
    images: bool,
    steers: bool,
    preamble: String,
    active: bool,
    /// Copilot has begun to work on this turn. An `assistant.idle` before that is the late end of the one before.
    begun: bool,
    /// The prompt of the turn, while its reply is still to come. A turn that a command has woken has none.
    prompt: Option<u64>,
    /// Prompts whose turns are over. Their replies come when the last command they left has ended.
    old_prompts: BTreeSet<u64>,
    /// What was added to the turn and has no reply yet.
    steering: Option<u64>,
    /// Copilot was done before it said what came of that.
    held: bool,
    /// It took that after it was done, and has to go on until then.
    goes_on: Option<Instant>,
    cancelling: bool,
    refused: bool,
    refusal_reason: Option<String>,
    /// The error the turn ends with, if nothing follows: its kind and its text.
    failed: Option<(String, String)>,
    words: Words,
    message: String,
    progress: String,
    commands: Vec<AgentCommand>,
    commands_seen: bool,
    room: Room,
    makes_room: bool,
    access: Access,
    /// The crew asks for Copilot's own check (`allow_all=auto`, "Assisted"): its mode is auto and the role may change something.
    wants_auto: bool,
    /// That check is on. Without it Copilot asks frag about everything.
    in_auto: bool,
    no_auto: Option<String>,
    who: (String, String),
    paths: Paths,
    permissions: BTreeMap<RequestId, Permission>,
    seen_requests: BTreeSet<RequestId>,
    /// The subagents that work, by their ids.
    children: BTreeMap<String, String>,
    /// The step that began last is one of a subagent.
    child_speaks: bool,
    tools: BTreeMap<String, Tool>,
    /// Commands left running, by the number of their shell.
    shells: BTreeMap<String, Shell>,
    /// Something in the background has ended, which wakes Copilot.
    news: bool,
    events: VecDeque<DriverEvent>,
}

impl CopilotDriver {
    pub fn launch(mut command: Command, role: &RoleStart<'_>, servers: RoleServers, paths: &Paths) -> Result<Self> {
        let mut rpc = Rpc::spawn(&mut command, true)?;
        rpc.child.shells = true;
        let init = rpc.call("initialize", json!({
            "protocolVersion":1,
            "clientCapabilities":{"fs":{"readTextFile":false,"writeTextFile":false}, "terminal":false, "_meta":{OWN:{"interactive":true, "events":EVENTS}}},
            "clientInfo":{"name":"frag","version":env!("CARGO_PKG_VERSION")},
        }), START_TIMEOUT)?;
        ensure!(init["protocolVersion"] == 1, "unsupported version of Copilot's agent protocol");
        let mut params = json!({"cwd":role.cwd, "mcpServers":acp::servers(&servers, role)});
        let (opened, session) = if let Some(id) = role.resume {
            ensure!(init["agentCapabilities"]["loadSession"] == true, "Copilot cannot load a session");
            params["sessionId"] = json!(id);
            // It tells the whole history again.
            let opened = rpc.call_filter("session/load", params, START_TIMEOUT, |frame| {
                frame.get("id").is_some() || frame["method"] == "session/update" && frame["params"]["sessionId"] == id
                    && matches!(frame["params"]["update"]["sessionUpdate"].as_str(), Some("available_commands_update" | "usage_update"))
            }).map_err(signed_out)?;
            ensure!(opened.get("sessionId").is_none_or(|session| session == id), "Copilot loaded a different session");
            (opened, id.to_owned())
        } else {
            let opened = rpc.call("session/new", params, START_TIMEOUT).map_err(signed_out)?;
            let id = nonempty(&opened["sessionId"]).context("Copilot omitted the session id")?.to_owned();
            (opened, id)
        };
        ensure!(crate::adapters::valid_native_id(&session), "invalid Copilot session id");
        let mut config = opened["configOptions"].clone();
        // The user can have left the session in the mode that only plans.
        if rows(&config).any(|row| row["id"] == "mode") { apply_option(&mut rpc, &session, &mut config, "mode", AGENT_MODE)?; }
        // One that allowed everything keeps that. Without this switch frag could not say who is asked.
        apply_option(&mut rpc, &session, &mut config, "allow_all", "off")?;
        let events = VecDeque::from([DriverEvent::Ready { native_id: session.clone() }]);
        let mut driver = Self {
            rpc, session, cwd: role.cwd.to_owned(), server: role.server(), images: init["agentCapabilities"]["promptCapabilities"]["image"] == true,
            steers: init["_meta"]["steering"]["supported"] == true, preamble: role.prompt.into(),
            active: false, begun: false, prompt: None, old_prompts: BTreeSet::new(), steering: None, held: false, goes_on: None, cancelling: false,
            refused: false, refusal_reason: None, failed: None, words: Words::default(), message: String::new(), progress: String::new(),
            commands: Vec::new(), commands_seen: false, room: Room::default(), makes_room: false,
            access: role.def.access, wants_auto: wants_auto(role.mode, role.def.access), in_auto: false, no_auto: None,
            who: (role.session.into(), role.role.into()), paths: paths.clone(), permissions: BTreeMap::new(), seen_requests: BTreeSet::new(),
            children: BTreeMap::new(), child_speaks: false, tools: BTreeMap::new(), shells: BTreeMap::new(), news: false, events,
        };
        driver.sync_mode()?;
        driver.drain_ready()?;
        Ok(driver)
    }

    fn frame(&mut self, frame: Value) -> Result<()> {
        let params = &frame["params"];
        let own = params["sessionId"] == self.session;
        match frame.get("method") {
            Some(method) if frame.get("id").is_some() || method == "session/request_permission" => self.incoming_request(method, &frame["id"], params),
            Some(method) if method == "session/update" && own => { self.update(&params["update"]); Ok(()) }
            Some(method) if method == EVENT && own => { self.session_event(params); Ok(()) }
            Some(_) => Ok(()),
            None if self.steering.is_some_and(|id| frame["id"] == id) => { self.steered(&frame); Ok(()) }
            None if frame["id"].as_u64().is_some_and(|id| self.old_prompts.remove(&id)) => Ok(()),
            None if self.prompt.is_some_and(|id| frame["id"] == id) => {
                self.prompt = None;
                // It was done, and says so once more. What was added to it decides whether the turn goes on.
                if self.held || self.goes_on.is_some() { return Ok(()); }
                // The same when that is all it says. What was added may still have come through.
                if self.steering.is_some() && !self.cancelling && frame["error"].is_null() && frame["result"]["stopReason"] != "cancelled" { self.held = true; return Ok(()); }
                let error = (!frame["error"].is_null()).then(|| nonempty(&frame["error"]["message"]).unwrap_or("Copilot's turn failed").to_owned());
                self.finish(error, strings(&frame["result"]["stopReason"]));
                Ok(())
            }
            None if frame.get("id").is_some() => {
                self.events.push_back(DriverEvent::ProtocolError("unexpected or repeated ACP reply".into()));
                Ok(())
            }
            None => Ok(()),
        }
    }

    fn session_event(&mut self, params: &Value) {
        let data = &params["data"];
        let child = nonempty(&params["agentId"]);
        match (strings(&params["type"]), child) {
            ("assistant.turn_start", child) => {
                self.child_speaks = child.is_some();
                if child.is_some() { return; }
                self.failed = None;
                if !self.active {
                    self.begin();
                    if std::mem::take(&mut self.news) { self.events.push_back(DriverEvent::WokenByTask); }
                }
                (self.begun, self.goes_on) = (true, None);
            }
            // One that failed or was interrupted before its first step says no more than that.
            ("assistant.idle", None) if self.active && (self.begun || self.cancelling || self.failed.is_some()) => {
                if self.steering.is_some() && !self.cancelling && data["aborted"] != true {
                    self.held = true;
                    // Its reply can come only when a command ends, long after Copilot took what was added.
                    self.old_prompts.extend(self.prompt.take());
                } else { self.finish(None, if data["aborted"] == true { "cancelled" } else { "" }); }
            }
            ("assistant.usage", child) => {
                let cached = data["cacheReadTokens"].as_u64().unwrap_or_default();
                let tokens = Tokens { new: data["inputTokens"].as_u64().unwrap_or_default().saturating_sub(cached), cached, out: data["outputTokens"].as_u64().unwrap_or_default() };
                match child {
                    Some(id) => self.events.push_back(DriverEvent::SubagentUsage { native_id: id.into(), tokens }),
                    None => {
                        self.events.push_back(tokens.into());
                        let name = nonempty(&data["modelDisplayName"]).or_else(|| nonempty(&data["model"]));
                        if data["isAuto"] == true && let Some(name) = name { self.tell_model(clipped_tail(name)); }
                    }
                }
            }
            ("subagent.started", Some(id)) if id.len() <= 256 && self.children.len() < MAX_PENDING => {
                let name = nonempty(&data["agentDisplayName"]).or_else(|| nonempty(&data["agentName"])).unwrap_or("Copilot subagent");
                self.children.insert(id.into(), clipped_tail(name).into());
                self.events.push_back(DriverEvent::SubagentStarted { native_id: id.into(), name: clipped_tail(name).into() });
            }
            (kind @ ("subagent.completed" | "subagent.failed"), Some(id)) if self.children.remove(id).is_some() => {
                self.news |= !self.active;
                self.child_speaks &= !self.children.is_empty();
                let ok = (data["cancelled"] != true).then_some(kind == "subagent.completed");
                self.events.push_back(DriverEvent::SubagentEnded { native_id: id.into(), ok, tokens: None });
            }
            ("session.error", None) => self.failed = Some((strings(&data["errorType"]).into(), nonempty(&data["message"]).unwrap_or("Copilot's turn failed").into())),
            ("session.compaction_start", None) => self.room.begins(),
            ("session.compaction_complete", None) if data["success"] == true => {
                self.makes_room = false;
                let (before, after) = (data["preCompactionTokens"].as_u64(), data["postCompactionTokens"].as_u64());
                let made = self.room.made();
                self.events.push_back(if before.is_some() && after.is_some() { DriverEvent::Compacted { before, after } } else { made });
            }
            ("session.compaction_complete", None) => {
                self.room.before = None;
                if std::mem::take(&mut self.makes_room) && self.words.is_blank() { self.words.push(nonempty(&data["error"]).unwrap_or("Copilot could not sum up its session")); }
            }
            _ => {}
        }
    }

    /// With `auto` Copilot chooses the model itself. The user hears which one it is, once for each.
    fn tell_model(&mut self, name: &str) {
        let mut told = TOLD_MODEL.lock().unwrap_or_else(PoisonError::into_inner);
        if told.insert(self.who.clone(), name.to_owned()).as_deref() == Some(name) { return; }
        self.events.push_back(DriverEvent::Notice(format!("Copilot chose the model {name}")));
    }

    fn update(&mut self, update: &Value) {
        let child = nonempty(&update["_meta"][OWN]["agentId"]);
        match update["sessionUpdate"].as_str() {
            Some("agent_message_chunk") if self.active && child.is_none() => {
                let Some(text) = update["content"]["text"].as_str().filter(|text| *text != CANCELLED) else { return };
                let message = strings(&update["messageId"]);
                if self.message != message {
                    if !self.words.is_blank() { self.words.push("\n\n"); }
                    self.message = message.into();
                }
                self.words.push(text);
                self.events.push_back(DriverEvent::TextDelta(text.into()));
            }
            Some("agent_thought_chunk") if self.active && child.is_none() => {
                if let Some(text) = update["content"]["text"].as_str() { self.events.push_back(DriverEvent::Thinking(text.into())); }
            }
            Some("available_commands_update") => {
                self.commands_seen = true;
                self.commands = rows(&update["availableCommands"]).take(MAX_PENDING)
                    .filter_map(|row| row["name"].as_str().map(bare).filter(|name| !name.is_empty() && name.len() <= 256)
                        .map(|name| AgentCommand { name: name.into(), about: clipped_tail(strings(&row["description"])).into(), skill: false }))
                    .collect();
            }
            // It does not say whose context that is, but only one that has begun a step tells of it.
            Some("usage_update") if !self.child_speaks => self.events.extend(self.room.fills(update["used"].as_u64(), update["size"].as_u64())),
            Some("plan") if self.active => self.events.push_back(plan(&update["entries"], "content")),
            Some("tool_call" | "tool_call_update") => self.tool(update, child),
            _ => {}
        }
    }

    fn tool(&mut self, update: &Value, child: Option<&str>) {
        let Some(id) = nonempty(&update["toolCallId"]).filter(|id| id.len() <= 256) else {
            self.events.push_back(DriverEvent::ProtocolError("ACP tool update omitted a valid id".into()));
            return;
        };
        let output = &update["rawOutput"];
        // Whoever reads a shell says how the command in it ended, also when that is Copilot itself between two turns.
        for end in rows(&output["contents"]).filter(|end| end["type"] == "shell_exit") {
            let exit = end["exitCode"].as_i64().and_then(|code| i32::try_from(code).ok());
            self.shell_ended(strings(&end["shellId"]), exit, exit.map(|code| code == 0), &shell_text(output));
        }
        if update["title"] == TOOL_SEARCH { return; }
        if !self.tools.contains_key(id) {
            if update["sessionUpdate"] != "tool_call" || !self.active && child.is_none() { return; }
            if self.tools.len() >= MAX_PENDING {
                let Some(ended) = self.tools.iter().find(|(_, tool)| tool.ended).map(|(id, _)| id.clone()) else {
                    self.rpc.child.fail("too many pending ACP tools".into());
                    return;
                };
                self.tools.remove(&ended);
            }
            if child.is_none() && !self.words.is_blank() {
                self.progress = self.words.take();
                self.events.push_back(DriverEvent::Message(self.progress.clone()));
            }
            let (name, summary) = describe(update, self.server);
            let input = raw_input(update);
            let tool = Tool {
                name: clipped_tail(&name).into(), line: command_line(update).map(str::to_owned), agent: child.map(str::to_owned),
                shell: nonempty(&input["shellId"]).map(str::to_owned), ended: false,
            };
            if tool.line.as_ref().is_some_and(|line| line.len() > MAX_TOOL_BYTES) {
                self.rpc.child.fail("ACP command exceeds retained tool limit".into());
                return;
            }
            self.events.push_back(DriverEvent::ToolStart {
                id: id.into(), name: tool.name.clone(), summary: clipped_tail(&summary).into(), agent: tool.agent.clone(),
            });
            self.tools.insert(id.into(), tool);
        }
        let ok = match update["status"].as_str() { Some("completed") => true, Some("failed") => false, _ => return };
        let Some(tool) = self.tools.get_mut(id).filter(|tool| !tool.ended) else { return };
        tool.ended = true;
        let text = shell_text(output);
        self.events.push_back(DriverEvent::ToolEnd { id: id.into(), ok, summary: clipped_tail(&text).into() });
        // A rule that frag gave Copilot at its start. Unlike a no from outside it does not end the turn.
        if output["code"] == "denied" {
            let root = tool.line.as_deref().is_some_and(crate::crew::policy::starts_root);
            let what = tool.line.clone().unwrap_or_else(|| tool.name.clone());
            let reads = self.access == Access::Read && strings(&output["message"]).contains("`write`");
            let reason = if root { crate::crew::policy::NO_ROOT } else if reads { crate::crew::policy::READ_ONLY } else { strings(&output["message"]) };
            self.events.push_back(DriverEvent::Refused { what: clipped_tail(&what).into(), reason: clipped_tail(reason).into() });
        }
        if ok {
            let files = rows(&update["content"]).filter(|block| block["type"] == "diff").filter_map(|block| nonempty(&block["path"]));
            self.events.extend(files.take(MAX_PENDING).map(|path| DriverEvent::FileChange { path: path.into() }));
        }
        let number = nonempty(&output["structuredContent"]["shellId"]);
        let exit = rows(&output["contents"]).find(|end| end["type"] == "shell_exit");
        match (&tool.line, exit) {
            (Some(line), Some(end)) => if let Some(exit) = end["exitCode"].as_i64().and_then(|code| i32::try_from(code).ok()) {
                self.events.push_back(DriverEvent::CommandEnd { line: line.clone(), exit, tail: clipped_tail(&text).into() });
            },
            (Some(line), None) => if ok && let Some(number) = number && self.shells.len() < MAX_PENDING {
                self.shells.insert(number.into(), Shell { id: id.into(), line: line.clone() });
                self.events.push_back(DriverEvent::BackgroundChanged);
            },
            // Copilot has stopped the shell itself.
            (None, None) => if ok && text.trim_end().ends_with("stopped>") && let Some(number) = tool.shell.clone() {
                self.shell_ended(&number, None, None, "");
            },
            (None, Some(_)) => {}
        }
    }

    fn shell_ended(&mut self, number: &str, exit: Option<i32>, ok: Option<bool>, tail: &str) {
        let Some(shell) = self.shells.remove(number) else { return };
        self.news |= !self.active;
        self.events.push_back(DriverEvent::TaskFinished { id: shell.id, line: shell.line, ok, exit, tail: crate::crew::db::task_tail(tail).into() });
        self.events.push_back(DriverEvent::BackgroundChanged);
    }

    fn incoming_request(&mut self, method: &Value, raw_id: &Value, params: &Value) -> Result<()> {
        let valid_id = raw_id.is_i64() || raw_id.is_u64() || nonempty(raw_id).is_some_and(|id| id.len() <= 256);
        let id = if valid_id { raw_id.to_string() } else { "<missing ACP request id>".into() };
        if self.seen_requests.contains(&id) || self.permissions.len() >= MAX_PENDING || self.seen_requests.len() >= MAX_PENDING * 8 {
            self.rpc.child.fail("duplicate or excessive ACP requests".into());
            return Ok(());
        }
        self.seen_requests.insert(id.clone());
        if !params["sessionId"].is_null() && params["sessionId"] != self.session {
            let reason = "Unexpected Copilot session";
            if valid_id { self.rpc.reject(raw_id, -32602, reason)?; }
            self.events.push_back(DriverEvent::Refused { what: strings(method).into(), reason: reason.into() });
            return Ok(());
        }
        let native_permission = method == "session/request_permission" && params["sessionId"] == self.session;
        let answer_to = if valid_id { raw_id } else { &Value::Null };
        if !self.active || self.cancelling { return self.withdraw(answer_to, native_permission); }
        let asked = &params["toolCall"];
        let tool_id = strings(&asked["toolCallId"]);
        let tool = self.tools.get(tool_id);
        let child = tool.and_then(|tool| tool.agent.as_ref()).map(|id| self.children.get(id).unwrap_or(id).clone());
        let kind = if native_permission && valid_id { tool_kind(asked, tool, &self.cwd) } else { OwnedKind::Unknown };
        let note = if native_permission { nonempty(&asked["title"]).map(str::to_owned) } else { Some(method.as_str().unwrap_or("Malformed ACP request method").to_owned()) };
        let what = match &kind { OwnedKind::Command(line) => line.as_str(), _ => note.as_deref().unwrap_or("Copilot tool") };
        if child.is_some() && is_crew_tool(&kind) {
            let outcome = option(&params["options"], "reject_once").map_or_else(cancelled, |id| json!({"outcome":{"outcome":"selected","optionId":id}}));
            self.rpc.reply(answer_to, outcome)?;
            self.refuses(SUBAGENT_CREW_TOOL);
            self.events.push_back(DriverEvent::Refused { what: clipped_tail(what).to_owned(), reason: SUBAGENT_CREW_TOOL.into() });
            return Ok(());
        }
        let permission = Permission {
            raw_id: answer_to.clone(), allow: option(&params["options"], "allow_once"), deny: option(&params["options"], "reject_once"),
            what: clipped_tail(what).to_owned(), native_permission, tool: tool_id.into(),
        };
        self.permissions.insert(id.clone(), permission);
        let request = request(kind, &self.cwd, note.as_deref(), child.as_deref());
        self.events.push_back(DriverEvent::Request { id, request, escalated: false });
        Ok(())
    }

    /// A no ends the whole turn, also one to a subagent. Copilot hears why with the next message.
    fn refuses(&mut self, reason: &str) {
        self.refused = true;
        let previous = self.refusal_reason.get_or_insert_with(String::new);
        if !previous.is_empty() { previous.push('\n'); }
        previous.push_str(reason);
        *previous = clipped_tail(previous).into();
    }

    /// Answers a request that nobody will decide.
    fn withdraw(&mut self, raw_id: &Value, native_permission: bool) -> Result<()> {
        if raw_id.is_null() { return Ok(()); }
        if native_permission { return self.rpc.reply(raw_id, cancelled()); }
        self.rpc.reject(raw_id, -32601, "ACP request cancelled")
    }

    /// Turns Copilot's own check on or off, as the crew asks for it. Where it is not to be had, Copilot goes on asking frag.
    fn sync_mode(&mut self) -> Result<()> {
        let auto = self.wants_auto && self.no_auto.is_none();
        if auto == self.in_auto { return Ok(()); }
        if let Err(error) = self.set_check(auto) {
            if !auto { return Err(error); }
            // It may have taken it after all, when only its reply was lost.
            self.set_check(false)?;
            self.no_auto = Some(format!("{error:#}"));
            return Ok(());
        }
        self.in_auto = auto;
        Ok(())
    }

    fn set_check(&mut self, auto: bool) -> Result<()> {
        apply_option(&mut self.rpc, &self.session, &mut Value::Null, "allow_all", if auto { "auto" } else { "off" })
    }

    fn begin(&mut self) {
        self.active = true;
        self.child_speaks = false;
        (self.begun, self.held, self.goes_on, self.refused, self.makes_room, self.failed) = (false, false, None, false, false, None);
        self.message.clear();
        self.words.take();
        self.progress.clear();
        self.seen_requests.clear();
        self.events.push_back(DriverEvent::TurnStarted);
    }

    /// What came of the text that `add` sent.
    fn steered(&mut self, frame: &Value) {
        self.steering = None;
        let has = frame["result"]["outcome"] == "injected";
        self.events.push_back(DriverEvent::Added(has));
        if !std::mem::take(&mut self.held) { return; }
        if !has { return self.finish(None, ""); }
        // It begins once more, with the new text.
        (self.begun, self.goes_on) = (false, Some(Instant::now() + GOES_ON));
    }

    /// `stop`: why the turn ended, if Copilot says so.
    fn finish(&mut self, error: Option<String>, stop: &str) {
        if !self.active { return; }
        (self.active, self.begun, self.held, self.goes_on) = (false, false, false, None);
        self.old_prompts.extend(self.prompt.take());
        // Nobody knows whether it still got that. It is not lost: frag sends it again.
        if let Some(id) = self.steering.take() {
            self.old_prompts.insert(id);
            self.events.push_back(DriverEvent::Added(false));
        }
        self.rpc.child.set_deadline(None);
        // A subagent can go on without the turn, and waits for its answer.
        for (id, permission) in std::mem::take(&mut self.permissions) {
            // One that cannot be told has ended, and says so itself.
            let _ = self.withdraw(&permission.raw_id, permission.native_permission);
            self.events.push_back(DriverEvent::PermissionCancelled { id });
        }
        let failed = self.failed.take();
        let kind = failed.as_ref().map(|(kind, _)| kind.clone()).unwrap_or_default();
        let error = error.or(failed.map(|(_, text)| text)).filter(|_| !self.cancelling && !self.refused);
        if let Some(error) = error.as_deref() {
            self.events.push_back(if matches!(&*kind, "quota" | "rate_limit") || limits::limited(error) {
                DriverEvent::RateLimited { resets_at: limits::reset_in(error, chrono::Utc::now().timestamp()) }
            } else {
                DriverEvent::ProtocolError(clipped_tail(error).into())
            });
        }
        let (said, progress) = (self.words.take(), std::mem::take(&mut self.progress));
        let text = match error.as_deref() { Some(error) => clipped_tail(error).into(), None if said.trim().is_empty() => progress, None => said };
        let refused = std::mem::take(&mut self.refused) || stop == "refusal";
        let cut = std::mem::take(&mut self.cancelling) || error.is_some() || stop == "cancelled" && !refused;
        if std::mem::take(&mut self.makes_room) && !cut && !refused { self.events.push_back(self.room.made()); }
        self.events.push_back(DriverEvent::TurnDone { text, refused, cut });
        if let Some(why) = &self.no_auto && TOLD_NO_AUTO.lock().unwrap_or_else(PoisonError::into_inner).insert(self.who.clone()) {
            let text = format!("Copilot did not turn its own check of commands on, so it asks about everything: {why}");
            self.events.push_back(DriverEvent::Notice(clipped_tail(&text).into()));
        }
    }

    /// Copilot tells its commands soon after its start.
    fn read_commands(&mut self) -> Result<()> {
        self.drain_ready()?;
        let end = Instant::now() + Duration::from_secs(2);
        while !self.commands_seen && let Some(item) = self.rpc.read_until(end) {
            match item {
                Item::Json(frame) => self.frame(frame)?,
                other => { self.events.extend(child_event(other)); break; }
            }
        }
        Ok(())
    }

    fn drain_ready(&mut self) -> Result<()> {
        for _ in 0..MAX_PENDING {
            match self.rpc.poll() {
                Some(Item::Json(frame)) => self.frame(frame)?,
                Some(other) => { self.events.extend(child_event(other)); break; }
                None => break,
            }
        }
        Ok(())
    }

    fn ask(&mut self, text: &str, images: &[PathBuf]) -> Result<()> {
        ensure!(!self.active, "a turn of Copilot is already active");
        ensure!(images.is_empty() || self.images, "Copilot takes no images");
        self.sync_mode()?;
        // A prompt whose reply still waits for a command is replaced by this one. The command goes on.
        self.prompt = Some(self.rpc.request("session/prompt", json!({"sessionId":self.session, "prompt":blocks(text, images)?}))?);
        self.begin();
        // A step that Copilot had begun by itself gives way to the prompt, which hears of the same end.
        self.news = false;
        Ok(())
    }
}

impl Driver for CopilotDriver {
    fn send(&mut self, turn: TurnInput) -> Result<()> {
        let refusal = self.refusal_reason.as_ref().map(|reason| format!("Previous permission refused: {reason}"));
        let text = prefaced([&self.preamble, refusal.as_deref().unwrap_or_default()], &turn.text);
        self.ask(&text, &turn.images)?;
        self.preamble.clear();
        self.refusal_reason = None;
        Ok(())
    }

    fn add(&mut self, more: &TurnInput) -> Result<bool> {
        if !self.steers || !self.active || self.steering.is_some() || self.goes_on.is_some() || self.cancelling || self.refused || self.makes_room
            || !self.permissions.is_empty() || !more.images.is_empty() && !self.images { return Ok(false); }
        self.steering = Some(self.rpc.request("_session/steering", json!({"sessionId":self.session, "prompt":blocks(&more.text, &more.images)?}))?);
        Ok(true)
    }

    fn interrupt(&mut self) -> Result<()> {
        for (id, permission) in std::mem::take(&mut self.permissions) {
            self.withdraw(&permission.raw_id, permission.native_permission)?;
            self.events.push_back(DriverEvent::PermissionCancelled { id });
        }
        if self.active && !self.cancelling {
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
            // Copilot's own check has had its say: what it asks frag in the end, a person answers.
            Decision::Ask | Decision::Agent => return Ok(Decided::Card),
        };
        let impossible = denial.is_none() && (permission.raw_id.is_null() || !permission.native_permission || permission.allow.is_none());
        if permission.raw_id.is_null() {
            self.events.push_back(DriverEvent::ProtocolError("cannot reply to ACP request without a valid id".into()));
        } else if !permission.native_permission {
            if denial.is_none() { self.events.push_back(DriverEvent::ProtocolError("cannot approve unsupported ACP request".into())); }
            self.rpc.reject(&permission.raw_id, -32601, denial.as_deref().unwrap_or("unsupported ACP request method"))?;
        } else {
            let option = if denial.is_some() { &permission.deny } else { &permission.allow };
            if impossible { self.events.push_back(DriverEvent::ProtocolError("Copilot did not offer a one-time approval".into())); }
            let outcome = option.as_ref().map_or_else(cancelled, |id| json!({"outcome":{"outcome":"selected","optionId":id}}));
            self.rpc.reply(&permission.raw_id, outcome)?;
        }
        let Some(permission) = self.permissions.remove(id) else { return Ok(Decided::Answered) };
        if let Some(reason) = denial {
            if permission.native_permission { self.refuses(&reason); }
            self.events.push_back(DriverEvent::Refused { what: permission.what, reason });
        } else if impossible && permission.native_permission {
            // It got a cancel, which ends the turn like a no.
            self.tools.remove(&permission.tool);
        }
        Ok(if impossible { Decided::Refused } else { Decided::Answered })
    }

    fn set_mode(&mut self, mode: Mode) -> Result<Applied> {
        self.wants_auto = wants_auto(mode, self.access);
        let looser = self.wants_auto && !self.in_auto && self.no_auto.is_none();
        let stricter = !self.wants_auto && self.in_auto;
        // Also without a turn a command that ends can wake Copilot, which would then work by the old mode.
        // A turn that runs gets more freedom only with the next one. What takes freedom away is sent at once, but nobody
        // has seen whether Copilot holds to it before the turn ends.
        if self.active && looser { return Ok(Applied::NextTurn); }
        if let Err(error) = self.sync_mode() { return if stricter { Ok(Applied::Cut) } else { Err(error) }; }
        Ok(if self.active && stricter { Applied::NextTurn } else { Applied::Now })
    }

    fn background(&mut self) -> Result<Vec<BackgroundTask>> {
        let running = self.shells.values().map(|shell| BackgroundTask { id: shell.id.clone(), title: shell.line.clone(), running: true, ok: None });
        // One whose end the runner has still to hear of counts as running.
        let ends = self.events.iter().filter_map(|event| match event {
            DriverEvent::TaskFinished { id, line, .. } => Some(BackgroundTask { id: id.clone(), title: line.clone(), running: true, ok: None }),
            _ => None,
        });
        Ok(running.chain(ends).collect())
    }

    fn stop_background(&mut self, id: &str, _: Duration) -> Result<()> {
        ensure!(!self.shells.values().any(|shell| shell.id == id), NO_STOP);
        Ok(())
    }

    fn commands(&mut self) -> Result<Vec<AgentCommand>> {
        self.drain_ready()?;
        if !self.commands_seen { return Ok(Vec::new()); }
        let works = |command: &&AgentCommand| crate::crew::commands::COPILOT_COMMANDS.contains(&&*command.name);
        let skills = crate::crew::commands::skill_files(&self.paths, AgentKind::Copilot, &self.cwd);
        Ok(self.commands.iter().filter(works).cloned().chain(skills.into_values().map(|(skill, _)| skill)).collect())
    }

    fn check_command(&mut self, name: &str) -> Result<()> {
        self.read_commands()?;
        crate::crew::commands::check(name, &self.commands()?)
    }

    fn run_command(&mut self, name: &str, args: &str) -> Result<()> {
        self.check_command(name)?;
        self.ask(&if args.is_empty() { format!("/{name}") } else { format!("/{name} {args}") }, &[])
    }

    fn make_room(&mut self) -> Result<()> {
        self.read_commands()?;
        if !self.commands.iter().any(|command| command.name == "compact") {
            let text = "this version of Copilot makes room only by itself".into();
            self.events.extend([DriverEvent::TurnStarted, DriverEvent::TurnDone { text, refused: false, cut: false }]);
            return Ok(());
        }
        self.ask("/compact", &[])?;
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
        if self.goes_on.is_some_and(|end| Instant::now() >= end) { self.finish(None, ""); }
        Ok(self.events.pop_front())
    }

    fn shutdown(mut self: Box<Self>) -> Result<()> { self.rpc.child.shutdown() }
}

fn wants_auto(mode: Mode, access: Access) -> bool { mode == Mode::Auto && access != Access::Read }

/// The roles whose user has heard that this Copilot has no check of its own.
static TOLD_NO_AUTO: Mutex<BTreeSet<(String, String)>> = Mutex::new(BTreeSet::new());
/// The model each role was last told of. Their processes start anew often.
static TOLD_MODEL: Mutex<BTreeMap<(String, String), String>> = Mutex::new(BTreeMap::new());

fn signed_out(error: anyhow::Error) -> anyhow::Error {
    let text = format!("{error:#}").to_ascii_lowercase();
    if ["authentication", "not logged in", "not authenticated", "sign in", "log in"].iter().any(|sign| text.contains(sign)) {
        anyhow::anyhow!("{}: {error:#}", crate::adapters::copilot::live::NOT_SIGNED_IN)
    } else { error }
}

fn command_line(tool: &Value) -> Option<&str> { if tool["kind"] == "execute" { nonempty(&tool["rawInput"]["command"]) } else { None } }

/// What a tool said, without the line about its shell.
fn shell_text(output: &Value) -> String {
    let text = field_string(output, &["content", "message"]).unwrap_or_else(|| strings(output));
    let last = text.trim_end().rsplit_once('\n').map_or(text.trim_end(), |(_, last)| last);
    let detached = last.starts_with("<detached command with shellId: ");
    if !(detached || last.starts_with("<shellId: ")) || !last.ends_with('>') { return text.into(); }
    let text = text.trim_end()[..text.trim_end().len() - last.len()].trim_end();
    if detached { text.strip_prefix("Output:\n").unwrap_or(text).into() } else { text.into() }
}

/// The name of a tool as the other agents call theirs, and what it works on. ACP has only a title for both.
fn describe(tool: &Value, server: &str) -> (String, String) {
    let title = strings(&tool["title"]);
    let input = raw_input(tool);
    let word = match tool["kind"].as_str() {
        Some("execute") if command_line(tool).is_some() => return ("Bash".into(), command_line(tool).unwrap_or_default().into()),
        Some("edit" | "delete" | "move") => {
            let files = edited(tool);
            return ("Edit".into(), if files.is_empty() { title.into() } else { files.iter().map(|path| path.to_string_lossy()).collect::<Vec<_>>().join(", ") });
        }
        Some("read") => return ("Read".into(), nonempty(&input["path"]).unwrap_or(title).into()),
        Some("search") => "Search",
        Some("fetch") => return ("WebFetch".into(), nonempty(&input["url"]).unwrap_or(title).into()),
        _ if is_delegate(tool) => "Task",
        _ => return (title.strip_prefix(server).and_then(|rest| rest.strip_prefix('-')).map_or_else(|| title.to_owned(), |name| mcp_tool(server, name)), title.into()),
    };
    (word.into(), title.into())
}

/// Its title is the description it was given; that of an MCP tool is the name of the tool.
fn is_delegate(tool: &Value) -> bool {
    let input = &tool["rawInput"];
    input["agent_type"].is_string() && input["prompt"].is_string() && nonempty(&input["description"]).is_some_and(|about| tool["title"] == about)
}

/// The files an edit is about: the one it names, those in its diff and those in a patch.
fn edited(tool: &Value) -> BTreeSet<PathBuf> {
    let mut files = edit_paths(tool);
    let input = &tool["rawInput"];
    files.extend(nonempty(&input["fileName"]).map(PathBuf::from));
    let mut head = false;
    for line in strings(&input["diff"]).lines() {
        if line.starts_with("diff --git ") { head = true; }
        if line.starts_with("@@") { head = false; }
        if !head { continue; }
        // The paths of a diff begin at the root.
        let named = line.strip_prefix("--- a/").or_else(|| line.strip_prefix("+++ b/")).or_else(|| line.strip_prefix("rename from ")).or_else(|| line.strip_prefix("rename to "));
        files.extend(named.map(|path| Path::new("/").join(path.trim_end_matches('\t'))));
    }
    let patch = ["*** Add File: ", "*** Update File: ", "*** Delete File: ", "*** Move to: "];
    files.extend(strings(input).lines().filter_map(|line| patch.iter().find_map(|start| line.strip_prefix(start))).map(PathBuf::from));
    files
}

/// `known`: the call as Copilot told of it before it asked. Only there stands the server of an MCP tool.
fn tool_kind(asked: &Value, known: Option<&Tool>, cwd: &Path) -> OwnedKind {
    let input = raw_input(asked);
    match asked["kind"].as_str() {
        Some("execute") => if let Some(line) = command_line(asked) { return OwnedKind::Command(line.into()); },
        Some("read" | "search") => if let Some(path) = one_file(path_fields(asked), cwd) { return OwnedKind::Read(path); },
        Some("edit" | "delete" | "move") => {
            let files = edited(asked);
            if !files.is_empty() && (asked["kind"] != "move" || files.len() >= 2) { return OwnedKind::Edit(files.into_iter().collect()); }
        }
        Some("fetch") => if let Some(url) = nonempty(&input["url"]) { return OwnedKind::Network(url.into()); },
        // Both times: this needs no yes, and an MCP tool may take the same fields.
        _ if is_delegate(asked) && known.is_some_and(|tool| tool.name == "Task") => return OwnedKind::Delegate,
        _ => if let Some(name) = known.map(|tool| &*tool.name) {
            if let Some((server, name)) = name.strip_prefix("mcp__").and_then(|rest| rest.split_once("__")) { return OwnedKind::Tool { server: server.into(), name: name.into() }; }
            let tool = strings(&asked["title"]);
            if let Some(server) = name.strip_suffix(tool).and_then(|rest| rest.strip_suffix('-')).filter(|server| !server.is_empty() && !tool.is_empty()) {
                return OwnedKind::Tool { server: server.into(), name: tool.into() };
            }
        },
    }
    OwnedKind::Unknown
}

#[cfg(test)]
#[path = "copilot/tests.rs"]
mod tests;
