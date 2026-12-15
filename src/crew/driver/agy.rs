use super::{Answer, Applied, Driver, DriverEvent, RequestId, TurnInput, CONTROL_TIMEOUT, SHUTDOWN_GRACE, START_TIMEOUT, child_event};
use super::process::Item;
use super::rpc::Rpc;
use super::super::model::Role;
use crate::adapters::{HeadlessRequest, agy::{AcpSetup, AgyAdapter, acp_model_options}};
use crate::config::{AgentCfg, Paths};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::process::Command;
use std::time::Duration;

#[derive(Default)]
struct Tool {
    edits: bool,
    paths: BTreeSet<String>,
    crew_name: Option<String>,
}

pub(super) struct AgyDriver {
    rpc: Rpc,
    session: String,
    effort: String,
    config: Value,
    context_window: Option<u64>,
    context_used: Option<u64>,
    preamble: Option<String>,
    active: Option<(u64, Role)>,
    interrupted: bool,
    structured: bool,
    text: String,
    progress: String,
    image_prompts: bool,
    events: VecDeque<DriverEvent>,
    permissions: BTreeMap<String, (Value, Value, Value)>,
    tools: BTreeMap<String, Tool>,
}

impl AgyDriver {
    pub fn launch(req: HeadlessRequest, cfg: &AgentCfg, paths: &Paths) -> Result<Self> {
        let (mut command, setup) = AgyAdapter::new(paths.agy_root()).headless_command(&req, cfg)?;
        Self::open(&mut command, setup, req.effort, req.resume.as_deref())
    }

    #[cfg(test)]
    fn spawn(command: &mut Command, setup: AcpSetup, effort: String) -> Result<Self> { Self::open(command, setup, effort, None) }

    fn open(command: &mut Command, setup: AcpSetup, effort: String, resume: Option<&str>) -> Result<Self> {
        let mut rpc = Rpc::spawn(command, true)?;
        let init = rpc.call("initialize", json!({
            "protocolVersion":1,"clientCapabilities":{},
            "clientInfo":{"name":"frag","version":env!("CARGO_PKG_VERSION")},
        }))?;
        ensure!(init["protocolVersion"] == 1, "unsupported Antigravity ACP version");
        // LIVE-CHECK: a disposable ACP session worked without MCP. Verify the stdio frag
        // server and its env in an authenticated session before choosing a fallback.
        let mut params = json!({"cwd":setup.cwd,"mcpServers":setup.mcp_servers});
        let (result, session) = if let Some(id) = resume {
            ensure!(init["agentCapabilities"]["loadSession"] == true, "Antigravity cannot load a session");
            params["sessionId"] = json!(id);
            rpc.replaying = true;
            let result = rpc.call("session/load", params)?;
            rpc.replaying = false;
            (result, id.to_owned())
        } else {
            let result = rpc.call("session/new", params)?;
            let session = result["sessionId"].as_str().context("Antigravity omitted the session id")?.to_owned();
            (result, session)
        };
        let mut driver = Self {
            rpc, session, effort, config: result["configOptions"].clone(), context_window: None, context_used: None,
            // A loaded session already has its instructions.
            preamble: resume.is_none().then_some(setup.preamble), active: None, interrupted: false, structured: false,
            image_prompts: init["agentCapabilities"]["promptCapabilities"]["image"] == true,
            text: String::new(), progress: String::new(), events: VecDeque::new(), permissions: BTreeMap::new(), tools: BTreeMap::new(),
        };
        let mut options = setup.options;
        // A default model without a thought-level selector cannot accept an effort.
        if !options.iter().any(|(id, _)| *id == "model") && current(&driver.config, "thought_level").is_none() {
            options.retain(|(id, _)| *id != "thought_level");
        }
        driver.set_options(&options, START_TIMEOUT)?;
        driver.events.push_back(DriverEvent::Ready {
            native_id: driver.session.clone(), model: current(&driver.config, "model").unwrap_or_default().into(),
        });
        Ok(driver)
    }

    fn set_options(&mut self, options: &[(&str, String)], timeout: Duration) -> Result<()> {
        for (id, value) in options {
            if current(&self.config, id) == Some(value) { continue; }
            let result = self.rpc.call_timeout("session/set_config_option", json!({
                "sessionId":self.session,"configId":id,"value":value,
            }), timeout)?;
            self.config = result["configOptions"].clone();
            ensure!(current(&self.config, id) == Some(value), "Antigravity did not apply {id}={value}");
        }
        for (id, value) in options {
            ensure!(current(&self.config, id) == Some(value), "Antigravity reset {id} during configuration");
        }
        Ok(())
    }

    fn frame(&mut self, frame: Value) -> Result<()> {
        let params = &frame["params"];
        if params["sessionId"].as_str().is_some_and(|id| id != self.session) {
            if !frame["id"].is_null() { self.rpc.reject(&frame["id"], -32602, "Unexpected ACP session")?; }
            return Ok(());
        }
        match frame["method"].as_str() {
            Some("session/update") if params["update"]["sessionUpdate"] == "usage_update" => {
                self.context_window = params["update"]["size"].as_u64();
                if self.active.is_some() {
                    self.context_used = params["update"]["used"].as_u64();
                }
            }
            Some("session/update") if self.active.is_some() => self.update(&params["update"]),
            Some("session/request_permission") if !frame["id"].is_null() => {
                if self.interrupted {
                    return self.rpc.reply(&frame["id"], json!({"outcome":{"outcome":"cancelled"}}));
                }
                let call = &params["toolCall"];
                let name = if call["rawInput"].is_object() {
                    crew_mcp_name(call)
                } else {
                    call["toolCallId"].as_str().and_then(|id| self.tools.get(id))
                        .and_then(|tool| tool.crew_name.as_deref())
                };
                if let Some((_, role)) = self.active
                    && name.is_some_and(|name| crate::mcp::crew_allows_tool(role, name, false)
                        || (role == Role::Coordinator && crate::mcp::crew_allows_tool(role, name, true)))
                    && let Some(option) = permission_option(&params["options"], "allow_once")
                {
                    // This role's frag MCP endpoint still checks the driver, memory_pass and validates each call.
                    return self.rpc.reply(&frame["id"], json!({"outcome":{"outcome":"selected","optionId":option}}));
                }
                let id = string(&frame["id"]);
                self.permissions.insert(id.clone(), (frame["id"].clone(), params["options"].clone(), call["toolCallId"].clone()));
                let bypass_sandbox = call["rawInput"]["BypassSandbox"].as_bool() == Some(true);
                let (edit, edit_scope_unknown) = permission_edit(call);
                let kind = if edit.is_some() {
                    None
                } else {
                    match call["kind"].as_str() {
                        Some("read" | "search") => Some(super::PermissionKind::Read),
                        Some("execute") if !bypass_sandbox => Some(super::PermissionKind::Command),
                        _ => None,
                    }
                };
                let path = call["locations"][0]["path"].as_str()
                    .or_else(|| (edit.is_some() || kind == Some(super::PermissionKind::Read)).then(|| {
                        call["rawInput"]["Path"].as_str()
                            .or_else(|| call["rawInput"]["path"].as_str())
                            .or_else(|| call["rawInput"]["FilePath"].as_str())
                            .or_else(|| call["rawInput"]["TargetFile"].as_str())
                            .or_else(|| call["rawInput"]["SearchDirectory"].as_str())
                    }).flatten())
                    .map(str::to_owned);
                let scope_unknown = edit_scope_unknown || (edit.is_some() && path.is_none());
                let mut description = if let Some(edit) = edit.as_ref().filter(|e| e.patch.is_some() || e.text_edit.is_some()) {
                    edit.tool.clone()
                } else {
                    let mut description = call["title"].as_str().unwrap_or("Antigravity tool approval").to_owned();
                    if let Some(input) = call.get("rawInput").filter(|input| !input.is_null()) {
                        describe_input(&mut description, &call["kind"], input);
                    }
                    description
                };
                if let Some(super::PermissionEdit { kind: Some(super::PatchKind::Move { destination }), .. }) = &edit
                    && !description.contains(destination)
                {
                    description.push_str(&format!("\n→ {destination}"));
                }
                self.events.push_back(DriverEvent::Permission {
                    id, description, path, edit, scope_unknown, kind,
                });
            }
            Some(_) if !frame["id"].is_null() => {
                self.rpc.reject(&frame["id"], -32601, "Unsupported ACP client operation")?;
            }
            None if self.active.is_some_and(|(id, _)| frame["id"] == id) => {
                self.active = None;
                self.permissions.clear();
                let context_used = self.context_used.take();
                let result = &frame["result"];
                let usage = &result["usage"];
                let new_input = input_tokens(usage);
                if usage.is_object() {
                    self.events.push_back(DriverEvent::Usage {
                        input: new_input,
                        cache_read: usage["cachedReadTokens"].as_u64(),
                        output: usage["outputTokens"].as_u64(),
                    });
                }
                let error = frame["error"]["message"].as_str();
                let (mut text, progress) = (std::mem::take(&mut self.text), std::mem::take(&mut self.progress));
                if text.trim().is_empty() { text = progress; }
                if limited(&text) || error.is_some_and(limited) {
                    let now = chrono::Utc::now().timestamp();
                    let resets_at = error.and_then(|error| quota_reset(error, now))
                        .or_else(|| quota_reset(&text, now));
                    self.events.push_back(DriverEvent::RateLimited { resets_at });
                } else if let Some(error) = error {
                    self.events.push_back(DriverEvent::Exited { code: None, error: Some(error.into()) });
                    return Ok(());
                } else {
                    // `session/prompt` usage sums `inputTokens` across every model call in a
                    // multi-tool turn, so current context occupancy comes only from the latest
                    // `usage_update.used`; when absent, leave context unknown (no fresh_session).
                    self.events.push_back(DriverEvent::ContextUsage(super::ContextUsage::from_counts(
                        context_used, self.context_window,
                    )));
                }
                let structured = if self.structured { serde_json::from_str(&text).ok() } else { None };
                self.events.push_back(DriverEvent::TurnDone { text: error.map(str::to_owned).unwrap_or(text), structured });
            }
            _ => {}
        }
        Ok(())
    }

    fn update(&mut self, update: &Value) {
        match update["sessionUpdate"].as_str() {
            Some("agent_message_chunk") => {
                if let Some(text) = update["content"]["text"].as_str() {
                    self.text.push_str(text);
                    self.events.push_back(DriverEvent::TextDelta(text.into()));
                } else if let Some(block) = update.get("content") {
                    self.events.push_back(DriverEvent::Message(block.to_string()));
                }
            }
            Some("agent_thought_chunk") => {
                if let Some(text) = update["content"]["text"].as_str() {
                    self.events.push_back(DriverEvent::Thinking(text.into()));
                }
            }
            Some("tool_call" | "tool_call_update") => self.tool(update),
            _ => {}
        }
    }

    fn tool(&mut self, update: &Value) {
        let Some(id) = update["toolCallId"].as_str() else { return };
        let tool = self.tools.entry(id.into()).or_insert_with(|| {
            // Previous message chunks were delivered before this call. They are the reply only
            // when the turn ends without more text.
            let text = std::mem::take(&mut self.text);
            if !text.trim().is_empty() { self.progress = text; }
            let name = update["title"].as_str().or_else(|| update["kind"].as_str()).unwrap_or("ACP tool");
            self.events.push_back(DriverEvent::ToolStart {
                id: id.into(), name: name.into(), parent: None,
                summary: update.get("rawInput").map_or_else(|| update.to_string(), string),
            });
            Tool::default()
        });
        if let Some(name) = crew_mcp_name(update) { tool.crew_name = Some(name.into()); }
        // LIVE-CHECK: Phase 0 hit quota before an ACP edit. Treat vendor paths as
        // observations with no preimage until authenticated diff events are verified.
        tool.edits |= matches!(update["kind"].as_str(), Some("edit" | "delete" | "move"));
        if tool.edits {
            tool.paths.extend(update["locations"].as_array().into_iter().flatten()
                .filter_map(|location| location["path"].as_str().map(str::to_owned)));
        }
        for block in update["content"].as_array().into_iter().flatten() {
            if block["type"] == "diff" && let Some(path) = block["path"].as_str() {
                tool.paths.insert(path.into());
            }
        }
        for value in ["content", "rawOutput"].iter().filter_map(|key| update.get(key)) {
            let text = string(value);
            self.events.push_back(DriverEvent::ToolOutputDelta { id: id.into(), text: format!("{text}\n") });
        }
        if matches!(update["status"].as_str(), Some("completed" | "failed")) {
            let tool = self.tools.remove(id).expect("ACP tool just inserted");
            let ok = update["status"] == "completed";
            self.events.push_back(DriverEvent::ToolEnd {
                id: id.into(), ok, summary: update.to_string(),
            });
            if ok {
                self.events.extend(tool.paths.into_iter().map(|path| DriverEvent::FileChange { tool_id: Some(id.into()),
                    path, added: 0, removed: 0, patch: None, kind: None,
                }));
            }
        }
    }
}

/// Adds what the title leaves out: summary and folder first for multi-line commands,
/// omitting internal harness timing fields; raw JSON only for other tools.
fn describe_input(description: &mut String, kind: &Value, input: &Value) {
    let field = |names: &[&'static str]| names.iter().find_map(|&name|
        input[name].as_str().filter(|text| !text.is_empty()).map(|text| (name, text)));
    let command = (kind == "execute").then(|| field(&["CommandLine", "commandLine", "command"])).flatten();
    let Some((command_key, command)) = command else {
        description.push_str(&format!("\n{input}"));
        return;
    };
    let folder = field(&["Cwd", "cwd"]);
    let summary = field(&["toolSummary", "toolAction"]);
    let mut extras = Vec::new();
    for (name, value) in input.as_object().into_iter().flatten() {
        if name == command_key
            || folder.is_some_and(|(key, _)| name == key)
            || summary.is_some_and(|(key, _)| name == key)
            || value.is_null()
            || matches!(name.as_str(), "WaitMsBeforeAsync" | "NotificationTimeoutSeconds")
            || matches!(name.as_str(), "BypassSandbox" | "IsDaemon") && value.as_bool() == Some(false)
        { continue; }
        let value = value.as_str().map_or_else(|| value.to_string(), str::to_owned);
        extras.push(format!("{name}: {value}"));
    }
    if command.contains('\n') {
        let mut head = Vec::new();
        let trimmed = description.trim().trim_end_matches("...").trim_end_matches('…').trim();
        let title_is_command = description.trim() == command.trim()
            || (!trimmed.is_empty() && command.starts_with(trimmed))
            || description == "Antigravity tool approval";
        if let Some((_, summary)) = summary {
            head.push(summary.to_owned());
            if !title_is_command && !summary.contains(description.as_str()) {
                head.push(description.clone());
            }
        } else if !title_is_command {
            head.push(description.clone());
        }
        if let Some((_, folder)) = folder {
            head.push(format!("in {folder}"));
        }
        head.extend(extras);
        if head.is_empty() {
            *description = command.to_owned();
        } else {
            *description = format!("{}\n\n{command}", head.join("\n"));
        }
        return;
    }
    if let Some((_, summary)) = summary
        && !description.contains(summary)
    {
        if description.trim() == command.trim() || description == "Antigravity tool approval" {
            *description = format!("{summary}\n{command}");
        } else {
            description.push_str(&format!("\n{summary}"));
        }
    }
    if !description.contains(command) { description.push_str(&format!("\n{command}")); }
    if let Some((_, folder)) = folder { description.push_str(&format!("\nin {folder}")); }
    for extra in extras {
        description.push_str(&format!("\n{extra}"));
    }
}

fn permission_edit(call: &Value) -> (Option<super::PermissionEdit>, bool) {
    let Some(call_kind) = call["kind"].as_str().filter(|k| matches!(*k, "edit" | "delete" | "move")) else {
        return (None, false);
    };
    let input = &call["rawInput"];
    let tool = call["name"].as_str().unwrap_or(match call_kind {
        "delete" => "Delete",
        "move" => "Move",
        _ => "Edit",
    }).to_owned();
    let (patch_kind, scope_unknown) = match call_kind {
        "delete" => (Some(super::PatchKind::Delete), false),
        "move" => {
            let dest = ["Destination", "destination", "NewPath", "newPath", "To", "to"]
                .iter().find_map(|key| input[key].as_str().filter(|s| !s.is_empty()));
            match dest {
                Some(destination) => (Some(super::PatchKind::Move { destination: destination.to_owned() }), false),
                None => (None, true),
            }
        }
        _ => {
            let is_add = tool == "write_file" && input["Overwrite"] != true && input["Append"] != true;
            (Some(if is_add { super::PatchKind::Add } else { super::PatchKind::Update }), false)
        }
    };
    let mut text_edit = None;
    let mut patch = None;
    if call_kind == "edit" {
        if let (Some(old), Some(new)) = (input["Target"].as_str(), input["Replacement"].as_str()) {
            text_edit = Some(super::TextEdit { old: old.to_owned(), new: new.to_owned() });
        } else if let Some(edits) = input["Edits"].as_array().filter(|list| !list.is_empty()) {
            if edits.len() == 1
                && let (Some(old), Some(new)) = (edits[0]["Target"].as_str(), edits[0]["Replacement"].as_str())
            {
                text_edit = Some(super::TextEdit { old: old.to_owned(), new: new.to_owned() });
            } else {
                let mut hunks = Vec::new();
                for item in edits {
                    if let (Some(old), Some(new)) = (item["Target"].as_str(), item["Replacement"].as_str()) {
                        if !hunks.is_empty() { hunks.push("@@".to_owned()); }
                        hunks.extend(old.split_terminator('\n').map(|line| format!("-{line}")));
                        hunks.extend(new.split_terminator('\n').map(|line| format!("+{line}")));
                    }
                }
                if !hunks.is_empty() { patch = Some(hunks.join("\n")); }
            }
        } else if let Some(content) = input["Content"].as_str() {
            let lines = content.split_terminator('\n').map(|line| format!("+{line}")).collect::<Vec<_>>();
            if !lines.is_empty() { patch = Some(lines.join("\n")); }
        } else if let Some(blocks) = call["content"].as_array() {
            for block in blocks {
                if block["type"] == "diff" {
                    if let Some(diff) = block["diff"].as_str().filter(|s| !s.is_empty()) {
                        patch = Some(diff.to_owned());
                        break;
                    }
                    if let (Some(old), Some(new)) = (block["oldText"].as_str(), block["newText"].as_str()) {
                        text_edit = Some(super::TextEdit { old: old.to_owned(), new: new.to_owned() });
                        break;
                    }
                    if let Some(new) = block["newText"].as_str().filter(|s| !s.is_empty()) {
                        patch = Some(new.split_terminator('\n').map(|line| format!("+{line}")).collect::<Vec<_>>().join("\n"));
                        break;
                    }
                }
            }
        }
    }
    (Some(super::PermissionEdit { tool, patch, kind: patch_kind, text_edit }), scope_unknown)
}

fn crew_mcp_name(call: &Value) -> Option<&str> {
    let input = &call["rawInput"];
    let name = input["ToolName"].as_str()?;
    let is_mcp = call["name"] == "call_mcp_tool"
        || call["title"].as_str().and_then(|title| title.strip_prefix("MCP Tool ")) == Some(name);
    (is_mcp && input["ServerName"] == "frag").then_some(name)
}

fn permission_option<'a>(options: &'a Value, kind: &str) -> Option<&'a str> {
    options.as_array()?.iter().find(|row| row["kind"] == kind)?["optionId"].as_str()
}

fn current<'a>(config: &'a Value, id: &str) -> Option<&'a str> {
    config.as_array()?.iter().find(|row| row["id"] == id)?["currentValue"].as_str()
}

fn limited(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    ["individual quota reached", "quota exhausted", "exhausted your quota", "usage limit reached", "rate limit exceeded"]
        .iter().any(|needle| lower.contains(needle))
}

fn quota_reset(text: &str, now: i64) -> Option<i64> {
    use std::sync::LazyLock;
    static PREFIX: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(
        r"(?i)\b(?:will reset|resets?) in\s+"
    ).expect("valid quota reset regex"));
    let mut rest = &text[PREFIX.find(text)?.end()..];
    let mut reset = now;
    let mut matched = false;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == ',');
        if let Some(after_and) = rest.get(..3).filter(|p| p.eq_ignore_ascii_case("and"))
            .and_then(|_| rest.get(3..))
            .filter(|tail| tail.starts_with(char::is_whitespace))
        {
            rest = after_and.trim_start();
        }
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 { break; }
        let number = rest[..digits].parse::<i64>().ok()?;
        let after_num = rest[digits..].trim_start();
        let letters = after_num.bytes().take_while(u8::is_ascii_alphabetic).count();
        if letters == 0 { break; }
        let seconds = match after_num[..letters].to_ascii_lowercase().as_str() {
            "d" | "day" | "days" => 86400,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3600,
            "m" | "min" | "mins" | "minute" | "minutes" => 60,
            "s" | "sec" | "secs" | "second" | "seconds" => 1,
            _ if matched => break,
            _ => return None,
        };
        reset = reset.checked_add(number.checked_mul(seconds)?)?;
        matched = true;
        rest = &after_num[letters..];
    }
    matched.then_some(reset)
}

fn string(value: &Value) -> String { value.as_str().map(str::to_owned).unwrap_or_else(|| value.to_string()) }

/// New input tokens (excluding cache reads) reported in an ACP `session/prompt` `usage`.
///
/// When `totalTokens` equals `inputTokens + outputTokens`, cache reads are already inside
/// `inputTokens` and are subtracted for consumption reporting; otherwise `inputTokens` is taken as is.
fn input_tokens(usage: &Value) -> Option<u64> {
    let input = usage["inputTokens"].as_u64()?;
    let cached = usage["cachedReadTokens"].as_u64().unwrap_or_default();
    let total = usage["totalTokens"].as_u64();
    let sum = input.saturating_add(usage["outputTokens"].as_u64().unwrap_or_default());
    if total == Some(sum) {
        Some(input.saturating_sub(cached))
    } else {
        Some(input)
    }
}

impl Driver for AgyDriver {
    fn send(&mut self, turn: TurnInput) -> Result<()> {
        ensure!(self.active.is_none(), "Antigravity turn is already active");
        ensure!(turn.images.is_empty() || self.image_prompts, "Antigravity did not advertise image prompts");
        // LIVE-CHECK: Phase 0 used prompt text. Agy advertised a vendor-specific
        // _meta systemPrompt extension but its request shape and behavior are unverified.
        let text = match self.preamble.as_deref() {
            Some(preamble) if !preamble.is_empty() => format!("{preamble}\n\n{}", turn.text),
            _ => turn.text,
        };
        let mut prompt = vec![json!({"type":"text","text":text})];
        for path in &turn.images {
            let (mime, data) = crate::crew::images::data(path)?;
            prompt.push(json!({"type":"image","mimeType":mime,"data":data}));
        }
        let id = self.rpc.request("session/prompt", json!({
            "sessionId":self.session,"prompt":prompt,
        }))?;
        self.preamble = None;
        self.active = Some((id, turn.role));
        self.context_used = None;
        self.interrupted = false;
        self.structured = turn.output_schema.is_some();
        self.tools.clear();
        Ok(())
    }

    fn steer(&mut self, _: &str) -> Result<bool> { Ok(false) }

    fn interrupt(&mut self) -> Result<()> {
        if self.active.is_some() && !self.interrupted {
            for (id, _, _) in self.permissions.values() {
                self.rpc.reply(id, json!({"outcome":{"outcome":"cancelled"}}))?;
            }
            self.permissions.clear();
            // LIVE-CHECK: verify cancel leads to a prompt response during inference.
            self.rpc.notify("session/cancel", json!({"sessionId":self.session}))?;
            self.interrupted = true;
        }
        Ok(())
    }

    fn edit_tool_id(&self, request: &str) -> Option<&str> {
        self.permissions.get(request)?.2.as_str()
    }

    fn answer(&mut self, id: RequestId, answer: Answer) -> Result<()> {
        let (raw_id, options, _) = self.permissions.get(&id).context("unknown ACP permission request")?;
        let Answer::Permission(granted) = answer else { bail!("Antigravity needs a permission decision"); };
        let kind = if granted { "allow_once" } else { "reject_once" };
        let outcome = match permission_option(options, kind) {
            Some(id) => json!({"outcome":"selected","optionId":id}),
            None if granted => bail!("Antigravity did not offer a one-time approval"),
            None => json!({"outcome":"cancelled"}),
        };
        self.rpc.child.ensure_running()?;
        self.rpc.reply(raw_id, json!({"outcome":outcome}))?;
        self.permissions.remove(&id);
        Ok(())
    }

    fn set_model(&mut self, model: &str, effort: Option<&str>) -> Result<Applied> {
        ensure!(self.active.is_none(), "Antigravity configuration requires an idle session");
        crate::adapters::validate_model_effort(Some(model), effort)?;
        let effort = effort.unwrap_or(&self.effort).to_owned();
        let options = acp_model_options(model, &effort);
        if options.iter().any(|(id, model)| *id == "model" && current(&self.config, id) != Some(model)) {
            self.context_window = None;
            self.context_used = None;
        }
        self.set_options(&options, CONTROL_TIMEOUT)?;
        self.effort = effort;
        Ok(Applied::Now)
    }

    fn native_id(&self) -> Option<&str> { Some(&self.session) }

    fn poll(&mut self) -> Result<Option<DriverEvent>> {
        while self.events.is_empty() {
            match self.rpc.poll() {
                Some(Item::Json(frame)) => self.frame(frame)?,
                Some(other) => return Ok(Some(child_event(other))),
                None => break,
            }
        }
        Ok(self.events.pop_front())
    }

    fn shutdown(mut self: Box<Self>) -> Result<()> { self.rpc.child.shutdown(SHUTDOWN_GRACE) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    include!("tests/agy.rs");
}
