use super::{Answer, Applied, Driver, DriverEvent, PatchKind, RequestId, TurnInput, CONTROL_TIMEOUT, SHUTDOWN_GRACE, child_event};
use super::process::Item;
use super::rpc::Rpc;
use crate::adapters::{HeadlessRequest, codex::{CodexAdapter, CodexStart}};
use crate::config::{AgentCfg, Paths};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::process::Command;
use std::time::Duration;

const RATE_LIMIT_READ_TIMEOUT: Duration = Duration::from_secs(2);

struct Pending {
    id: Value,
    kind: String,
    params: Value,
    scope_unknown: bool,
}

pub(super) struct CodexDriver {
    rpc: Rpc,
    thread: String,
    model: String,
    effort: String,
    start_request: Option<u64>,
    turn: Option<String>,
    active: bool,
    interrupt_pending: bool,
    interrupted: bool,
    structured: bool,
    text: String,
    commentary: String,
    commentary_items: BTreeSet<String>,
    /// Last reported thread totals: input (with cached input), cached input, output.
    usage: (Option<u64>, Option<u64>, Option<u64>),
    reported_usage: bool,
    /// A resumed thread reports totals that include its earlier turns: they only set the baseline.
    resumed: bool,
    rate_limits: Value,
    events: VecDeque<DriverEvent>,
    requests: BTreeMap<String, Pending>,
    pending_edits: BTreeMap<String, Vec<FileEdit>>,
    started_items: BTreeSet<String>,
    completed_items: BTreeSet<String>,
}

impl CodexDriver {
    pub fn launch(req: HeadlessRequest, cfg: &AgentCfg, paths: &Paths) -> Result<Self> {
        let (mut command, start) = CodexAdapter::new(paths.codex_root()).headless_command(&req, cfg)?;
        Self::open(&mut command, start, req.resume.as_deref())
    }

    #[cfg(test)]
    fn spawn(command: &mut Command, start: CodexStart) -> Result<Self> { Self::open(command, start, None) }

    fn open(command: &mut Command, start: CodexStart, resume: Option<&str>) -> Result<Self> {
        let mut rpc = Rpc::spawn(command, false)?;
        rpc.call("initialize", json!({
            "clientInfo":{"name":"frag","version":env!("CARGO_PKG_VERSION")},
            "capabilities":{"experimentalApi":true},
        }))?;
        rpc.notify("initialized", Value::Null)?;
        let mut params = start.thread_start_params();
        let method = if let Some(id) = resume {
            params["threadId"] = json!(id);
            params["excludeTurns"] = json!(true);
            "thread/resume"
        } else { "thread/start" };
        let result = rpc.call(method, params)?;
        let thread = result["thread"]["id"].as_str().with_context(|| format!("Codex {method} omitted the thread id"))?;
        ensure!(resume.is_none_or(|id| id == thread), "Codex resumed another thread");
        let model = result["model"].as_str().unwrap_or(&start.model).to_owned();
        let events = VecDeque::from([DriverEvent::Ready { native_id: thread.into(), model: model.clone() }]);
        Ok(Self {
            rpc, thread: thread.into(), model, effort: start.effort, start_request: None, turn: None,
            active: false, interrupt_pending: false, interrupted: false, structured: false,
            text: String::new(), commentary: String::new(), commentary_items: BTreeSet::new(),
            usage: (None, None, None), reported_usage: false, resumed: resume.is_some(), rate_limits: Value::Null, events, requests: BTreeMap::new(),
            pending_edits: BTreeMap::new(), started_items: BTreeSet::new(), completed_items: BTreeSet::new(),
        })
    }

    fn frame(&mut self, frame: Value) -> Result<()> {
        let params = &frame["params"];
        let Some(method) = frame["method"].as_str() else {
            if self.start_request.is_some_and(|id| frame["id"] == id) {
                self.start_request = None;
                if frame.get("error").is_some() {
                    self.active = false;
                    let message = frame["error"]["message"].as_str().unwrap_or("Codex rejected turn/start");
                    if limited(message) {
                        self.rate_limited();
                        self.events.push_back(DriverEvent::TurnDone { text: message.into(), structured: None });
                    } else {
                        self.events.push_back(DriverEvent::Exited { code: None, error: Some(message.into()) });
                    }
                }
            }
            return Ok(());
        };
        if params["threadId"].as_str().is_some_and(|id| id != self.thread) {
            if !frame["id"].is_null() { self.rpc.reject(&frame["id"], -32602, "Unexpected Codex thread")?; }
            return Ok(());
        }
        if !frame["id"].is_null() {
            return self.server_request(method, &frame["id"], params);
        }
        if method == "account/rateLimits/updated" {
            self.rate_limits = params["rateLimits"].clone();
            crate::live::push(crate::model::AgentKind::Codex, &self.rate_limits);
            return Ok(());
        }
        if self.resumed && method == "thread/tokenUsage/updated" {
            let usage = &params["tokenUsage"];
            let current = self.turn.as_deref().is_some_and(|id| params["turnId"] == id);
            if self.turn.is_some() && !current { return Ok(()); }
            // The first current update includes the new request in its running total.
            let before = |key: &str| usage["total"][key].as_u64().map(|total|
                total.saturating_sub(if current { usage["last"][key].as_u64().unwrap_or(0) } else { 0 }));
            self.usage = (before("inputTokens"), before("cachedInputTokens"), before("outputTokens"));
            if !current { return Ok(()); }
            self.resumed = false;
        }
        if !self.active { return Ok(()); }
        match method {
            "turn/started" => {
                self.turn = Some(params["turn"]["id"].as_str().context("Codex turn/started omitted the turn id")?.into());
                if self.interrupt_pending { self.interrupt()?; }
            }
            "item/agentMessage/delta" | "item/plan/delta" => {
                let ignored = params["itemId"].as_str().is_some_and(|id| self.commentary_items.contains(id));
                if !ignored && let Some(text) = params["delta"].as_str() {
                    self.events.push_back(DriverEvent::TextDelta(text.into()));
                }
            }
            "item/commandExecution/outputDelta" | "item/fileChange/outputDelta" => {
                if let (Some(id), Some(text)) = (params["itemId"].as_str(), params["delta"].as_str()) {
                    self.events.push_back(DriverEvent::ToolOutputDelta { id: id.into(), text: text.into() });
                }
            }
            "item/started" => self.item(&params["item"], false),
            "item/completed" => self.item(&params["item"], true),
            "thread/tokenUsage/updated" => {
                if self.turn.as_deref().is_some_and(|id| params["turnId"] != id) { return Ok(()); }
                let token_usage = &params["tokenUsage"];
                let total = &token_usage["total"];
                let delta = |key: &str, previous: &mut Option<u64>| {
                    let value = total[key].as_u64()?;
                    Some(value.saturating_sub(previous.replace(value).unwrap_or(0)))
                };
                let cache_read = delta("cachedInputTokens", &mut self.usage.1);
                // inputTokens includes cachedInputTokens; only the rest is new.
                let input = delta("inputTokens", &mut self.usage.0).map(|n| n.saturating_sub(cache_read.unwrap_or(0)));
                let output = delta("outputTokens", &mut self.usage.2);
                if !self.reported_usage || [input, cache_read, output].into_iter().flatten().any(|n| n > 0) {
                    self.events.push_back(DriverEvent::Usage { input, cache_read, output });
                    self.reported_usage = true;
                }
                // last.inputTokens already includes cachedInputTokens.
                self.events.push_back(DriverEvent::ContextUsage(super::ContextUsage::from_counts(
                    token_usage["last"]["inputTokens"].as_u64(), token_usage["modelContextWindow"].as_u64(),
                )));
            }
            "serverRequest/resolved" => {
                let id = request_key(&params["requestId"]);
                if self.requests.remove(&id).is_some_and(|request| request.kind != "item/tool/requestUserInput") {
                    self.events.push_back(DriverEvent::PermissionCancelled { id });
                }
            }
            "turn/completed" => {
                let turn = &params["turn"];
                if self.turn.as_deref().is_some_and(|id| turn["id"] != id) { return Ok(()); }
                for item in turn["items"].as_array().into_iter().flatten() { self.item(item, true); }
                let error = &turn["error"];
                self.turn = None;
                self.active = false;
                self.requests.clear();
                let message = error["message"].as_str().unwrap_or("Codex turn failed");
                self.commentary_items.clear();
                let commentary = std::mem::take(&mut self.commentary);
                if is_rate_error(error) {
                    self.rate_limited();
                    self.events.push_back(DriverEvent::Message(message.into()));
                } else if turn["status"] == "failed" {
                    self.events.push_back(DriverEvent::Exited { code: None, error: Some(message.into()) });
                    self.text.clear();
                    return Ok(());
                }
                let mut text = std::mem::take(&mut self.text);
                if text.trim().is_empty() && !commentary.trim().is_empty() {
                    text = commentary;
                    self.events.push_back(DriverEvent::Message(text.clone()));
                }
                let structured = if self.structured { serde_json::from_str(&text).ok() } else { None };
                self.events.push_back(DriverEvent::TurnDone { text, structured });
            }
            "error" if params["willRetry"] != true => {
                if is_rate_error(&params["error"]) {
                    self.rate_limited();
                } else if let Some(text) = params["error"]["message"].as_str() {
                    self.events.push_back(DriverEvent::Message(text.into()));
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn rate_limited(&mut self) {
        // Capacity telemetry also arrives on successful turns. Consult it only on a terminal error.
        let now = chrono::Utc::now().timestamp();
        let resets_at = exhausted_reset(&self.rate_limits).filter(|at| *at > now).or_else(|| {
            let result = self.rpc.call_timeout("account/rateLimits/read", json!({}), RATE_LIMIT_READ_TIMEOUT).ok()?;
            let limits = result.get("rateLimits").filter(|limits| !limits.is_null())
                .unwrap_or(&result["rateLimitsByLimitId"]["codex"]);
            exhausted_reset(limits)
        });
        self.events.push_back(DriverEvent::RateLimited { resets_at });
    }

    fn item(&mut self, item: &Value, completed: bool) {
        let (Some(kind), Some(id)) = (item["type"].as_str(), item["id"].as_str()) else { return };
        if completed && !self.completed_items.insert(id.into()) { return; }
        match kind {
            "agentMessage" | "plan" => {
                let commentary = kind == "agentMessage" && item["phase"] == "commentary";
                if commentary { self.commentary_items.insert(id.into()); }
                if completed && let Some(text) = item["text"].as_str().filter(|s| !s.is_empty()) {
                    if commentary {
                        self.commentary = text.into();
                    } else {
                        if kind == "agentMessage" { self.text = text.into(); }
                        self.events.push_back(DriverEvent::Message(text.into()));
                    }
                }
            }
            "commandExecution" | "fileChange" | "mcpToolCall" | "dynamicToolCall" | "collabAgentToolCall"
            | "webSearch" | "imageView" | "imageGeneration" | "sleep" => {
                let name = match kind {
                    "mcpToolCall" => format!("mcp__{}__{}", string(&item["server"]), string(&item["tool"])),
                    "dynamicToolCall" | "collabAgentToolCall" => item["tool"].as_str().unwrap_or(kind).into(),
                    _ => kind.into(),
                };
                if self.started_items.insert(id.into()) {
                    let summary = ["arguments", "command", "changes", "prompt"].iter()
                        .find_map(|k| item.get(k)).map_or_else(|| item.to_string(), string);
                    self.events.push_back(DriverEvent::ToolStart { id: id.into(), parent: None, name, summary });
                }
                if kind == "fileChange" {
                    self.pending_edits.remove(id);
                    if !completed && let Some(edits) = file_edits(&item["changes"]) {
                        self.pending_edits.insert(id.into(), edits);
                    }
                }
                if completed {
                    let ok = !matches!(item["status"].as_str(), Some("failed" | "declined"))
                        && item["success"] != false && item["error"].is_null()
                        && item["exitCode"].as_i64().is_none_or(|code| code == 0);
                    self.events.push_back(DriverEvent::ToolEnd { id: id.into(), ok, summary: item.to_string() });
                    if kind == "fileChange" && ok && item["status"] == "completed" {
                        for change in item["changes"].as_array().into_iter().flatten() {
                            if let Some(path) = change["path"].as_str() {
                                let patch = change["diff"].as_str();
                                let (added, removed) = patch.map_or((0, 0), patch_counts);
                                let kind = file_edit_kind(&change["kind"]);
                                self.events.push_back(DriverEvent::FileChange { tool_id: Some(id.into()),
                                    path: path.into(), added, removed, patch: patch.map(str::to_owned), kind,
                                });
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn server_request(&mut self, method: &str, id: &Value, params: &Value) -> Result<()> {
        let key = request_key(id);
        let event = match method {
            // LIVE-CHECK: the installed schema and synthetic fixture pin these host exchanges.
            "item/tool/requestUserInput" => {
                let questions = params["questions"].as_array().context("Codex question list is missing")?;
                let text = questions.iter().filter_map(|q| q["question"].as_str()).collect::<Vec<_>>().join("\n");
                let options = questions.first().into_iter().flat_map(|q| q["options"].as_array().into_iter().flatten())
                    .filter_map(|o| o["label"].as_str().map(str::to_owned)).collect();
                DriverEvent::Question { id: key.clone(), text, options }
            }
            "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" | "item/permissions/requestApproval" => {
                let mut details = ["command", "cwd", "reason"].into_iter().filter_map(|field| params.get(field))
                    .filter(|value| !value.is_null()).map(string).collect::<Vec<_>>();
                let mut path = None;
                let mut edit = None;
                let scope_unknown = match method {
                    "item/fileChange/requestApproval" => {
                        let edits = if let Some(changes) = params.get("changes") {
                            file_edits(changes)
                        } else if self.active {
                            params["itemId"].as_str().and_then(|id| self.pending_edits.get(id)).cloned()
                        } else { None };
                        if let Some(edits) = edits {
                            details.extend(edits.iter().map(FileEdit::description));
                            if let Some(root) = params["grantRoot"].as_str() {
                                details.push(format!("Requested grant root: {}", root.escape_debug()));
                            }
                            if let [file] = edits.as_slice() {
                                path = Some(file.path.clone());
                                edit = Some(super::PermissionEdit { tool: "apply_patch".into(), patch: file.patch.clone(),
                                    kind: Some(file.kind.clone()), text_edit: None });
                            }
                            !known_fields(params, &["threadId", "turnId", "itemId", "startedAtMs",
                                "reason", "grantRoot", "changes"])
                                || (!params["grantRoot"].is_null() && !params["grantRoot"].as_str()
                                    .is_some_and(|root| std::path::Path::new(root).is_absolute()))
                        } else { true }
                    }
                    "item/permissions/requestApproval" => {
                        if let Some(permissions) = params["permissions"].as_object().filter(|fields| !fields.is_empty()) {
                            details.extend(permissions.iter().map(|(name, value)| format!("{name}: {value}")));
                            details.push("Grant for the rest of this turn".into());
                            !known_fields(params, &["threadId", "turnId", "itemId", "startedAtMs",
                                "cwd", "reason", "permissions"])
                                || !known_permissions(&params["permissions"])
                        } else { true }
                    }
                    _ => {
                        let context = &params["networkApprovalContext"];
                        let network = nonempty_string(&context["host"]) && matches!(context["protocol"].as_str(),
                            Some("http" | "https" | "https_connect" | "http-connect" | "socks5Tcp" | "socks5Udp"
                                | "socks5_tcp" | "socks5_udp"))
                            && known_fields(context, &["host", "protocol"]);
                        if !context.is_null() {
                            details.push(format!("Network access: {} ({})", string(&context["host"]), string(&context["protocol"])));
                        }
                        let permissions = &params["additionalPermissions"];
                        if !permissions.is_null() {
                            details.push(format!("Additional permissions: {permissions}"));
                        }
                        !known_fields(params, &["threadId", "turnId", "itemId", "startedAtMs", "approvalId",
                            "environmentId", "kind", "command", "cwd", "reason", "commandActions",
                            "networkApprovalContext", "additionalPermissions", "proposedExecpolicyAmendment",
                            "proposedNetworkPolicyAmendments", "availableDecisions"])
                            || (!params["kind"].is_null()
                                && !matches!(params["kind"].as_str(), Some("command" | "humanCommand")))
                            || (!nonempty_string(&params["command"]) && !network)
                            || (!params["command"].is_null() && !nonempty_string(&params["command"]))
                            || (!context.is_null() && !network)
                            || (!permissions.is_null() && !known_permissions(permissions))
                            || (!params["availableDecisions"].is_null()
                                && !params["availableDecisions"].as_array().is_some_and(|choices| choices.contains(&json!("accept"))))
                    }
                };
                let kind = (method == "item/commandExecution/requestApproval" && !scope_unknown
                    && params["networkApprovalContext"].is_null() && params["additionalPermissions"].is_null())
                    .then_some(super::PermissionKind::Command);
                DriverEvent::Permission { id: key.clone(), description: details.join("\n"), path, edit, scope_unknown, kind }
            }
            "mcpServer/elicitation/request" if params["mode"] == "form"
                && params["_meta"]["codex_approval_kind"] == "mcp_tool_call" =>
            {
                let description = params["message"].as_str().context("Codex MCP approval is missing its message")?;
                DriverEvent::Permission { id: key.clone(), description: description.into(), path: None, edit: None, scope_unknown: false, kind: None }
            }
            _ => return self.rpc.reject(id, -32601, "Unsupported Codex server request"),
        };
        let scope_unknown = matches!(&event, DriverEvent::Permission { scope_unknown: true, .. });
        self.requests.insert(key, Pending { id: id.clone(), kind: method.into(), params: params.clone(), scope_unknown });
        self.events.push_back(event);
        Ok(())
    }
}

fn known_fields(value: &Value, fields: &[&str]) -> bool {
    value.as_object().is_some_and(|object| object.keys().all(|key| fields.contains(&key.as_str())))
}

fn nonempty_string(value: &Value) -> bool {
    value.as_str().is_some_and(|text| !text.trim().is_empty())
}

fn known_permissions(value: &Value) -> bool {
    known_fields(value, &["network", "fileSystem"])
        && (value["network"].is_null() || (known_fields(&value["network"], &["enabled"])
            && value["network"]["enabled"].is_boolean()))
        && (value["fileSystem"].is_null() || (known_fields(&value["fileSystem"], &["read", "write"])
            && ["read", "write"].iter().all(|field| {
                let paths = &value["fileSystem"][field];
                paths.is_null() || paths.as_array().is_some_and(|paths|
                    paths.iter().all(|path| path.as_str().is_some_and(|path| std::path::Path::new(path).is_absolute())))
            })))
}

#[derive(Clone)]
struct FileEdit {
    path: String,
    kind: PatchKind,
    patch: Option<String>,
}

impl FileEdit {
    fn description(&self) -> String {
        let path = self.path.escape_debug();
        match &self.kind {
            PatchKind::Add => format!("Add {path}"),
            PatchKind::Delete => format!("Delete {path}"),
            PatchKind::Update => format!("Edit {path}"),
            PatchKind::Move { destination } => format!("Rename {path} to {}", destination.escape_debug()),
        }
    }
}

fn file_edits(changes: &Value) -> Option<Vec<FileEdit>> {
    changes.as_array().filter(|changes| !changes.is_empty())?.iter().map(|change| {
        if !known_fields(change, &["path", "kind", "diff"])
            || !known_fields(&change["kind"], &["type", "movePath", "move_path"])
            || (!change["kind"]["movePath"].is_null() && !change["kind"]["move_path"].is_null())
        {
            return None;
        }
        let path = change["path"].as_str().filter(|path| !path.trim().is_empty())?.into();
        let kind = file_edit_kind(&change["kind"])?;
        let patch = change["diff"].as_str().filter(|patch| !patch.is_empty()).map(str::to_owned);
        Some(FileEdit { path, kind, patch })
    }).collect()
}

fn file_edit_kind(kind: &Value) -> Option<PatchKind> {
    let move_path = kind.get("movePath").filter(|value| !value.is_null())
        .or_else(|| kind.get("move_path").filter(|value| !value.is_null()));
    match (kind["type"].as_str()?, move_path) {
        ("add", None) => Some(PatchKind::Add),
        ("delete", None) => Some(PatchKind::Delete),
        ("update", None) => Some(PatchKind::Update),
        ("update", Some(path)) => Some(PatchKind::Move {
            destination: path.as_str().filter(|path| !path.trim().is_empty())?.into(),
        }),
        _ => None,
    }
}

fn input(text: &str) -> Value { json!([{"type":"text","text":text,"text_elements":[]}]) }

fn string(value: &Value) -> String { value.as_str().map(str::to_owned).unwrap_or_else(|| value.to_string()) }

fn request_key(id: &Value) -> String { string(id) }

pub(in crate::crew) fn patch_counts(patch: &str) -> (u32, u32) {
    patch.lines().fold((0, 0), |(added, removed), line| {
        if line.starts_with('+') && !line.starts_with("+++ ") { (added + 1, removed) }
        else if line.starts_with('-') && !line.starts_with("--- ") { (added, removed + 1) }
        else { (added, removed) }
    })
}

fn limited(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    ["usage limit", "rate limit", "rate_limit", "quota", "too many requests"].iter().any(|needle| message.contains(needle))
}

fn is_rate_error(error: &Value) -> bool {
    matches!(error["codexErrorInfo"].as_str(), Some("usageLimitExceeded" | "rateLimitExceeded"))
        || error["codexErrorInfo"].get("usageLimitExceeded").is_some()
        || error["message"].as_str().is_some_and(limited)
}

fn exhausted_reset(limits: &Value) -> Option<i64> {
    let mut latest = None;
    for window in [&limits["primary"], &limits["secondary"]] {
        if window["usedPercent"].as_f64().is_some_and(|used| used >= 100.0)
            && let Some(at) = window["resetsAt"].as_i64().filter(|at| *at > 0)
        {
            latest = latest.max(Some(at));
        }
    }
    latest
}

impl Driver for CodexDriver {
    fn send(&mut self, turn: TurnInput) -> Result<()> {
        ensure!(!self.active, "Codex turn is already active");
        let mut items = input(&turn.text);
        let array = items.as_array_mut().expect("text input is an array");
        for path in &turn.images {
            crate::crew::images::verify(path)?;
            array.push(json!({"type":"localImage","path":path}));
        }
        let mut params = json!({"threadId":self.thread,"input":items});
        if !self.model.is_empty() { params["model"] = json!(self.model); }
        if !self.effort.is_empty() { params["effort"] = json!(self.effort); }
        self.structured = turn.output_schema.is_some();
        if let Some(schema) = turn.output_schema { params["outputSchema"] = schema; }
        self.start_request = Some(self.rpc.request("turn/start", params)?);
        self.active = true;
        self.reported_usage = false;
        self.turn = None;
        self.interrupt_pending = false;
        self.interrupted = false;
        self.started_items.clear();
        self.pending_edits.clear();
        self.completed_items.clear();
        self.text.clear();
        self.commentary.clear();
        self.commentary_items.clear();
        Ok(())
    }

    fn steer(&mut self, text: &str) -> Result<bool> {
        let Some(turn) = &self.turn else { return Ok(false); };
        self.rpc.call_timeout("turn/steer",
            json!({"threadId":self.thread,"expectedTurnId":turn,"input":input(text)}), CONTROL_TIMEOUT)?;
        Ok(true)
    }

    fn interrupt(&mut self) -> Result<()> {
        if self.active && !self.interrupted {
            if let Some(turn) = &self.turn {
                self.rpc.request("turn/interrupt", json!({"threadId":self.thread,"turnId":turn}))?;
                self.interrupted = true;
            } else {
                self.interrupt_pending = true;
            }
        }
        Ok(())
    }

    fn edit_tool_id(&self, request: &str) -> Option<&str> {
        self.requests.get(request)?.params["itemId"].as_str()
    }

    fn answer(&mut self, id: RequestId, answer: Answer) -> Result<()> {
        let request = self.requests.get(&id).context("unknown Codex server request")?;
        ensure!(!request.scope_unknown || answer != Answer::Permission(true), "Codex did not say what it wants to change");
        let result = match (request.kind.as_str(), answer) {
            ("item/tool/requestUserInput", Answer::Text(text)) => {
                let answers: serde_json::Map<String, Value> = request.params["questions"].as_array().into_iter().flatten()
                    .filter_map(|q| q["id"].as_str().map(|id| (id.into(), json!({"answers":[text]})))).collect();
                json!({"answers":answers})
            }
            ("item/permissions/requestApproval", Answer::Permission(granted)) => {
                let permissions = if granted { request.params["permissions"].clone() } else { json!({}) };
                json!({"permissions":permissions,"scope":"turn"})
            }
            ("item/commandExecution/requestApproval" | "item/fileChange/requestApproval", Answer::Permission(granted)) => {
                json!({"decision":if granted { "accept" } else { "decline" }})
            }
            ("mcpServer/elicitation/request", Answer::Permission(true)) => {
                json!({"action":"accept","content":{}})
            }
            ("mcpServer/elicitation/request", Answer::Permission(false)) => {
                json!({"action":"decline"})
            }
            _ => bail!("answer does not match the Codex request"),
        };
        self.rpc.child.ensure_running()?;
        self.rpc.reply(&request.id, result)?;
        self.requests.remove(&id);
        Ok(())
    }

    fn set_model(&mut self, model: &str, effort: Option<&str>) -> Result<Applied> {
        crate::adapters::validate_model_effort(Some(model), effort)?;
        ensure!(!(model.is_empty() && !self.model.is_empty()) && !(effort == Some("") && !self.effort.is_empty()), "clearing Codex model or effort requires a fresh process");
        // LIVE-CHECK: model and effort are accepted on turn/start; confirm a different
        // model is actually used on a second turn of the same thread.
        self.model = model.into();
        if let Some(effort) = effort { self.effort = effort.into(); }
        Ok(Applied::NextTurn)
    }

    fn native_id(&self) -> Option<&str> { Some(&self.thread) }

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

    #[test]
    fn exhausted_reset_takes_the_latest_known_exhausted_window() {
        let limits = json!({"primary": {"usedPercent": 100.0}, "secondary": {"usedPercent": 100, "resetsAt": 1800000000}});
        assert_eq!(exhausted_reset(&limits), Some(1800000000));
        assert_eq!(exhausted_reset(&json!({"primary": {"usedPercent": 40, "resetsAt": 1700000000}})), None);
    }

    fn test_start() -> CodexStart {
        CodexStart { cwd: "/fixture".into(), model: "model".into(), effort: "low".into(), developer_instructions: "role".into(),
            config: json!({}), sandbox: "workspace-write", approval_policy: "never" }
    }

    impl CodexDriver {
        fn test_driver() -> Result<Self> {
            let mut command = Command::new("python3");
            command.args(["-u", "-c", r#"
import json
f=json.loads(input()); print(json.dumps(dict(id=f['id'], result={})))
input()
f=json.loads(input()); print(json.dumps(dict(id=f['id'], result={'thread': {'id': '<thread>'}})))
"#]);
            let mut driver = Self::spawn(&mut command, test_start())?;
            driver.events.clear();
            Ok(driver)
        }
    }

    include!("tests/codex.rs");
}
