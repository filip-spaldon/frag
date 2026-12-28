//! Codex app-server. Requests and token totals are scoped to this thread and its children.

use super::*;
use crate::adapters::codex::{role_mode, turn_mode};
use crate::crew::def::Access;
use crate::crew::policy::starts_root;
use anyhow::bail;
use std::collections::{BTreeMap, BTreeSet};
use std::process::Command;

const RECENT: usize = 512;
/// How long Codex may take to confirm the start of a turn. The turn itself has no limit.
const START_LIMIT: Duration = Duration::from_secs(60);
/// The one command of Codex that its protocol has for a client.
const REVIEW: &str = "review";
/// How long a terminal has to be missing at least before the next list decides that its result is lost.
const MISSING: Duration = Duration::from_secs(1);

struct Pending {
    id: Value,
    response: Response,
    thread: String,
    turn: Option<String>,
    item: Option<String>,
    what: String,
    /// A command whose decision can still be left to the sandbox.
    sandboxed: bool,
}

enum Response { Approval, Permissions(Value), Elicitation, Question, Unsupported }

/// A denied action is already over. Unlike a server request, its card can outlive its turn.
struct Denial {
    thread: String,
    /// The role turn that owns this review, also for a child thread.
    owner: Option<String>,
    event: Value,
    what: String,
}

#[derive(Default)]
struct Reviews {
    next: u64,
    seen: VecDeque<(String, String)>,
    cards: BTreeMap<RequestId, Denial>,
    approving: BTreeMap<u64, (RequestId, Denial, Instant)>,
    ignored: VecDeque<u64>,
    done: Option<(Option<String>, DriverEvent)>,
    /// Steps approved after their turn ended, to retry together once the last card closes.
    retry: Vec<Denial>,
}

struct Turn {
    /// The call that started it, until Codex confirms it, and how long that may take.
    start: Option<(u64, Instant)>,
    id: Option<String>,
    /// Early completions before the confirmation, keyed by turn id.
    early_ends: BTreeMap<String, Value>,
    interrupt: bool,
    /// An internal interrupt continues the same role turn.
    root: Option<String>,
    /// Exact child actions the user already answered for this continuation.
    child_retries: Vec<Value>,
    text: String,
    /// It only makes room. Codex names its id not in the reply but in the events.
    room: bool,
    /// A review. Its reviewer works in a turn of its own inside this one, and only that one can be interrupted.
    review: bool,
    inner: Option<String>,
}

impl Turn {
    fn new(start: Option<(u64, Instant)>, id: Option<String>) -> Self {
        Self { start, id, early_ends: BTreeMap::new(), interrupt: false, root: None, child_retries: Vec::new(),
            text: String::new(), room: false, review: false, inner: None }
    }
}

struct Terminal {
    /// Output deltas name only the item.
    item: String,
    title: String,
    /// Since when it is not in Codex's list. The result of its command can come after that.
    missing: Option<Instant>,
}

pub(super) struct CodexDriver {
    rpc: Rpc,
    thread: String,
    cwd: PathBuf,
    children: BTreeMap<String, String>,
    access: Access,
    mode: Mode,
    /// The limits Codex has now. Those of a new mode go out with the next turn.
    limits: Value,
    /// Folders outside the project where the sandbox lets it write now, and those for the next turn.
    writable: Vec<PathBuf>,
    next_writable: Vec<PathBuf>,
    subagents: bool,
    resume_usage: bool,
    totals: BTreeMap<String, Tokens>,
    /// The totals of subagents when they ended last, and those that have ended.
    children_told: BTreeMap<String, Tokens>,
    children_done: BTreeSet<String>,
    /// The user's quota windows, as Codex reports them between its other messages.
    quota: Value,
    turn: Option<Turn>,
    control: BTreeSet<u64>,
    events: VecDeque<DriverEvent>,
    pending: BTreeMap<String, Pending>,
    reviews: Reviews,
    /// The requests that got a yes, by thread and item, until the item ends.
    passed: BTreeMap<(String, String), String>,
    requests: VecDeque<String>,
    completed: VecDeque<(String, String)>,
    completed_turns: BTreeSet<(String, String)>,
    edits: BTreeMap<(String, String), Vec<PathBuf>>,
    /// The background terminals by native task id.
    terminals: BTreeMap<String, Terminal>,
    /// Those that have ended, until the runner has heard of it.
    ended: Vec<BackgroundTask>,
    next_terminal_check: Instant,
    stopped: BTreeSet<String>,
    /// Calls that gave a turn the reason of a refusal, until Codex answers them.
    told: BTreeSet<u64>,
    /// Calls that gave the running turn more to read.
    added: BTreeSet<u64>,
    added_until: Option<Instant>,
    resume_prompt: String,
    room: Room,
}

impl CodexDriver {
    pub fn launch(mut command: Command, role: &RoleStart<'_>, servers: RoleServers, root: &Path) -> Result<Self> {
        let cwd = role.cwd.canonicalize().unwrap_or_else(|_| role.cwd.to_owned());
        let mut rpc = Rpc::spawn(&mut command, false)?;
        rpc.call("initialize", json!({
            "clientInfo":{"name":"frag","version":env!("CARGO_PKG_VERSION")},
            "capabilities":{"experimentalApi":true},
        }), START_TIMEOUT)?;
        rpc.notify("initialized", Value::Null)?;
        let effective = rpc.call("config/read", json!({"cwd":cwd}), START_TIMEOUT)?;
        let (method, params) = thread_start(role, &cwd, &servers, &effective["config"])?;
        let unasked = if params["approvalPolicy"] == "never" { Vec::new() } else { unasked(role, &cwd, root, &effective["config"]) };
        let reply = rpc.call(method, params, START_TIMEOUT)?;
        let thread = nonempty(&reply["thread"]["id"]).context("Codex did not return a thread id")?;
        ensure!(role.resume.is_none_or(|id| id == thread), "Codex resumed another thread");
        // A resumed thread keeps its name: it can be one of the user's.
        if role.resume.is_none() {
            // Without the name the thread works, too. Nobody would hide it if this ended the start.
            let _ = rpc.call("thread/name/set", json!({"threadId":thread,"name":match (role.solo, role.role) {
                (false, name) => format!("crew {} · {name}", role.session),
                (true, crate::crew::def::COORDINATOR) => format!("frag {}", role.session),
                (true, _) => format!("frag {} · helper", role.session),
            }}),
                CONTROL_TIMEOUT);
        }
        let mut driver = Self::new(rpc, thread.into(), cwd, role);
        if role.resume.is_some() { driver.resume_prompt = role.prompt.into(); }
        driver.events.push_back(DriverEvent::Ready { native_id: thread.into() });
        if !unasked.is_empty() { driver.events.push_back(DriverEvent::Unasked(unasked)); }
        Ok(driver)
    }

    fn new(rpc: Rpc, thread: String, cwd: PathBuf, role: &RoleStart<'_>) -> Self {
        Self { rpc, thread, cwd, children: BTreeMap::new(), access: role.def.access, mode: role.mode,
            limits: role_mode(role.mode, role.def.access), writable: Vec::new(), next_writable: Vec::new(),
            subagents: role.def.subagents, resume_usage: role.resume.is_some(), totals: BTreeMap::new(), children_told: BTreeMap::new(), children_done: BTreeSet::new(),
            quota: Value::Null, turn: None, control: BTreeSet::new(), events: VecDeque::new(), pending: BTreeMap::new(),
            reviews: Reviews::default(), passed: BTreeMap::new(), requests: VecDeque::new(), completed: VecDeque::new(),
            completed_turns: BTreeSet::new(), edits: BTreeMap::new(),
            terminals: BTreeMap::new(), ended: Vec::new(), next_terminal_check: Instant::now(), stopped: BTreeSet::new(),
            told: BTreeSet::new(), added: BTreeSet::new(), added_until: None, resume_prompt: String::new(), room: Room::default() }
    }

    fn frame(&mut self, frame: Value) -> Result<()> {
        let params = &frame["params"];
        let method = frame.get("method").map(|method| method.as_str().unwrap_or("<invalid method>"))
            .or_else(|| frame.get("params").map(|_| "<missing method>"));
        let Some(method) = method else { return self.response(&frame) };
        let thread = nonempty(&params["threadId"]);
        let valid_thread = thread.is_none_or(|id| id == self.thread || self.children.contains_key(id));
        if let Some(id) = frame.get("id") {
            if !id.is_string() && id.as_u64().is_none() && id.as_i64().is_none() {
                let key = format!("invalid:{}", id);
                let request = request(OwnedKind::Unknown, &self.cwd, Some(method), None);
                self.events.push_back(DriverEvent::Request { id: key, request, escalated: false });
                return self.protocol_error("Codex gave its request an invalid id");
            }
            if !valid_thread {
                if remember(&mut self.requests, id.to_string()) {
                    self.rpc.reject(id, -32602, "Unexpected Codex thread")?;
                }
                self.events.push_back(DriverEvent::Refused { what: method.into(), reason: "Unexpected Codex thread".into() });
                return Ok(());
            }
            return self.server_request(method, id, params);
        }
        if !valid_thread {
            // After a restart the total of a child can be told before the child is. What it used until then was counted.
            if self.resume_usage && method == "thread/tokenUsage/updated" && self.totals.len() < MAX_PENDING && let Some(id) = thread { self.usage(id, params); }
            return Ok(());
        }
        let thread = thread.unwrap_or(&self.thread).to_owned();
        let own_turn = thread == self.thread;
        match method {
            "item/autoApprovalReview/started" => self.auto_review(params, true)?,
            "item/autoApprovalReview/completed" if self.limits["approvalsReviewer"] == "auto_review" => self.auto_review(params, false)?,
            "turn/started" if own_turn => {
                let Some(id) = nonempty(&params["turn"]["id"]) else {
                    return self.protocol_error("Codex omitted the turn id");
                };
                let is_inner = nonempty(&params["turn"]["rootTurnId"]).is_some_and(|root| root != id);
                if is_inner && let Some(turn) = &mut self.turn {
                    turn.inner = Some(id.into());
                    // Stopped before there was a reviewer.
                    if turn.interrupt { self.control.insert(self.rpc.request("turn/interrupt", json!({"threadId":self.thread,"turnId":id}))?); }
                } else if self.turn.is_none() {
                    self.turn = Some(Turn::new(None, Some(id.into())));
                    self.events.push_back(DriverEvent::TurnStarted);
                } else {
                    self.set_turn_id(id)?;
                }
            }
            "turn/completed" if own_turn => {
                let Some(id) = nonempty(&params["turn"]["id"]) else { return Ok(()); };
                if let Some(turn) = self.turn.as_mut().filter(|turn| turn.inner.as_deref() == Some(id)) {
                    turn.inner = None;
                    return self.remember_turn(thread, id.to_owned());
                }
                let key = (thread, id.to_owned());
                match &mut self.turn {
                    Some(turn) if turn.start.is_some() => {
                        if !self.completed_turns.contains(&key) && turn.id.as_deref().is_none_or(|open| open == id) {
                            if turn.early_ends.len() >= MAX_PENDING && !turn.early_ends.contains_key(id) {
                                return self.protocol_error("Codex exceeded the pending turn completion limit");
                            }
                            turn.early_ends.insert(key.1, params["turn"].clone());
                        }
                    }
                    Some(turn) if turn.id.as_deref() == Some(id) || turn.room && turn.id.is_none() => self.complete_turn(&params["turn"])?,
                    _ => {}
                }
            }
            "turn/completed" => {
                if let Some(id) = nonempty(&params["turn"]["id"]) {
                    self.remember_turn(thread, id.to_owned())?;
                }
            }
            "item/agentMessage/delta" | "item/plan/delta" if own_turn && self.reviews.done.is_none() => {
                if let Some(text) = nonempty(&params["delta"]) { self.events.push_back(DriverEvent::TextDelta(text.into())); }
            }
            "item/commandExecution/outputDelta" => {
                if let Some(item) = nonempty(&params["itemId"]) && let Some(delta) = nonempty(&params["delta"])
                    && let Some((id, _)) = self.terminals.iter().find(|(id, listed)| listed.item == item
                        && id.rsplit_once('/').is_some_and(|(owner, _)| owner == thread))
                {
                    self.events.push_back(DriverEvent::TaskOutput { id: id.clone(), delta: crate::crew::db::task_tail(delta).into() });
                }
            }
            "item/started" | "item/completed" => self.item(&thread, &params["item"], method == "item/completed")?,
            "thread/tokenUsage/updated" => self.usage(&thread, params),
            "turn/plan/updated" if own_turn => self.events.push_back(plan(&params["plan"], "step")),
            "serverRequest/resolved" => {
                let id = params["requestId"].to_string();
                if self.pending.get(&id).is_some_and(|pending| pending.thread == thread) {
                    self.pending.remove(&id);
                    self.events.push_back(DriverEvent::PermissionCancelled { id });
                }
            }
            "account/rateLimits/updated" => self.quota = params["rateLimits"].clone(),
            // The end of the turn says it again.
            "error" if limited(&params["error"]) => {}
            "error" if params["willRetry"] != true && self.reviews.done.is_none() => {
                if let Some(message) = nonempty(&params["error"]["message"]) {
                    self.events.push_back(DriverEvent::ProtocolError(message.into()));
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn response(&mut self, frame: &Value) -> Result<()> {
        let Some(id) = frame["id"].as_u64() else { return self.protocol_error("Codex response omitted the id"); };
        if self.turn.as_ref().is_some_and(|turn| turn.start.is_some_and(|(start, _)| start == id)) {
            // There was nothing to do, or it cannot do it: the session goes on as it is.
            if !frame["error"].is_null() && self.turn.as_ref().is_some_and(|turn| turn.room) {
                self.turn = None;
                let text = nonempty(&frame["error"]["message"]).unwrap_or_default().into();
                self.events.push_back(DriverEvent::TurnDone { text, refused: false, cut: false });
                return Ok(());
            }
            if !frame["error"].is_null() {
                let message = nonempty(&frame["error"]["message"]).unwrap_or("Codex rejected turn/start");
                return self.protocol_error(message);
            }
            if let Some(turn) = self.turn.as_mut().filter(|turn| turn.room) {
                turn.start = None;
                let end = turn.early_ends.pop_first().map(|(_, end)| end);
                return end.map_or(Ok(()), |end| self.complete_turn(&end));
            }
            let Some(id) = nonempty(&frame["result"]["turn"]["id"]) else {
                return self.protocol_error("Codex turn/start response omitted the turn id");
            };
            let Some(turn) = &mut self.turn else { return Ok(()) };
            if turn.id.as_deref().is_some_and(|previous| previous != id) {
                return self.protocol_error("Codex replaced the active turn id");
            }
            turn.start = None;
            let end = turn.early_ends.remove(id);
            let others: Vec<_> = std::mem::take(&mut turn.early_ends).into_keys().collect();
            let thread = self.thread.clone();
            for done in others { self.remember_turn(thread.clone(), done)?; }
            match end {
                Some(end) => {
                    if let Some(turn) = &mut self.turn { turn.id = Some(id.into()); }
                    self.complete_turn(&end)
                }
                None => self.set_turn_id(id),
            }
        } else if self.reviews.approving.contains_key(&id) {
            self.approval_reply(id, frame)
        } else if self.added.remove(&id) {
            // The turn may have ended meanwhile.
            self.events.push_back(DriverEvent::Added(frame["error"].is_null()));
            self.finish_reviews()
        } else if self.told.remove(&id) || self.reviews.ignored.contains(&id) {
            // A review takes no words, and the turn may have ended. The refusal holds without them.
            Ok(())
        } else if self.control.remove(&id) {
            // An internal stop can race the end of the turn. Its completion still has a deadline.
            if !frame["error"].is_null() && self.turn.as_ref().is_some_and(|turn| !turn.review && turn.root.is_none()) {
                return self.protocol_error(nonempty(&frame["error"]["message"]).unwrap_or("Codex rejected interrupt"));
            }
            Ok(())
        } else {
            self.protocol_error("Codex sent an unexpected or duplicate response")
        }
    }

    fn set_turn_id(&mut self, id: &str) -> Result<()> {
        if let Some(turn) = &mut self.turn {
            if turn.id.as_deref().is_some_and(|previous| previous != id) {
                return self.protocol_error("Codex replaced the active turn id");
            }
            turn.early_ends.retain(|ended, _| ended == id);
            let first = turn.id.replace(id.into()).is_none();
            if first && turn.interrupt && !turn.early_ends.contains_key(id) { self.stop_turn()?; }
        }
        Ok(())
    }

    fn remember_turn(&mut self, thread: String, turn: String) -> Result<()> {
        if turn.is_empty() { return Ok(()); }
        let key = (thread, turn);
        if self.completed_turns.contains(&key) { return Ok(()); }
        let (thread, turn) = &key;
        self.passed.retain(|(owner, _), _| owner != thread);
        self.pending.retain(|id, pending| {
            // A request without a turn id may still belong to the outer review. complete_turn drains it.
            let ended = &pending.thread == thread && pending.turn.as_ref() == Some(turn);
            if ended { self.events.push_back(DriverEvent::PermissionCancelled { id: id.clone() }); }
            !ended
        });
        if self.completed_turns.len() >= RECENT * 16 {
            return self.protocol_error("Codex exceeded the completed turn limit");
        }
        self.completed_turns.insert(key);
        Ok(())
    }

    fn protocol_error(&mut self, message: &str) -> Result<()> {
        self.rpc.child.fail(message.into());
        Ok(())
    }

    fn complete_turn(&mut self, frame: &Value) -> Result<()> {
        let thread = self.thread.clone();
        for item in rows(&frame["items"]).take(RECENT) {
            if !matches!(item["status"].as_str(), Some("inProgress" | "pending")) {
                self.item(&thread, item, true)?;
            }
        }
        let Some(turn) = self.turn.take() else { return Ok(()); };
        if let Some(id) = &turn.id { self.remember_turn(thread.clone(), id.clone())?; }
        // An interrupt reply can arrive after its turn, even after the continuation starts.
        for id in std::mem::take(&mut self.control) { remember(&mut self.reviews.ignored, id); }
        self.rpc.child.set_deadline(None);
        for (id, pending) in std::mem::take(&mut self.pending) {
            // Nobody will answer the subagent any more.
            if pending.thread != thread { self.answer(&pending, false)?; }
            self.events.push_back(DriverEvent::PermissionCancelled { id });
        }
        if frame["status"] == "failed" {
            if self.reviews.done.is_some() {
                self.cancel_reviews(|card| card.owner == turn.id);
            } else {
                self.cancel_reviews(|_| true);
                if limited(&frame["error"]) {
                    let now = chrono::Utc::now().timestamp();
                    let resets_at = limits::exhausted(&self.quota).filter(|at| *at > now);
                    self.events.push_back(DriverEvent::RateLimited { resets_at });
                } else {
                    let error = nonempty(&frame["error"]["message"]).unwrap_or("Codex turn failed");
                    self.events.push_back(DriverEvent::ProtocolError(error.into()));
                }
            }
        }
        if let Some(line) = turn.root && frame["status"] != "failed" {
            self.continue_turn(format!("Running as root is never allowed here. Do not try another way. Write the exact command in your result. \
                The user will run it. Continue with the rest of the task. Command:\n{line}"))?;
        } else {
            let cut = turn.interrupt || matches!(frame["status"].as_str(), Some("failed" | "interrupted"));
            // A background wakeup while the user is deciding must not replace the original answer.
            self.reviews.done.get_or_insert((turn.id, DriverEvent::TurnDone { text: turn.text, refused: false, cut }));
            self.finish_reviews()?;
        }
        self.events.push_back(DriverEvent::BackgroundChanged);
        Ok(())
    }

    fn usage(&mut self, thread: &str, params: &Value) {
        let usage = &params["tokenUsage"];
        if thread == self.thread { self.events.extend(self.room.fills(usage["last"]["totalTokens"].as_u64(), usage["modelContextWindow"].as_u64())); }
        let Some(total) = tokens(&usage["total"]) else { return; };
        let previous = if let Some(previous) = self.totals.get(thread).copied() {
            previous
        } else if thread == self.thread && self.resume_usage {
            let current = self.turn.as_ref().is_some_and(|turn| {
                turn.id.as_deref().is_none_or(|id| params["turnId"] == id)
            }) || self.reviews.done.as_ref().is_some_and(|(id, _)| id.as_deref() == nonempty(&params["turnId"]));
            if current {
                subtract(total, tokens(&usage["last"]).unwrap_or_default())
            } else { total }
        } else if self.resume_usage {
            // A child of before the restart goes on with its old total, and until it does its numbers are only told again.
            let before = if self.children.contains_key(thread) { subtract(total, tokens(&usage["last"]).unwrap_or_default()) } else { total };
            self.children_told.insert(thread.into(), before);
            before
        } else { Tokens::default() };
        // Delayed or duplicate notifications must not move any counter backwards.
        self.totals.insert(thread.into(), Tokens { new: total.new.max(previous.new),
            cached: total.cached.max(previous.cached), out: total.out.max(previous.out) });
        let delta = subtract(total, previous);
        if delta != Tokens::default() {
            let event = if thread == self.thread { delta.into() }
                else { DriverEvent::SubagentUsage { native_id: thread.into(), tokens: delta } };
            self.events.push_back(event);
        }
    }

    fn item(&mut self, thread: &str, item: &Value, ended: bool) -> Result<()> {
        let (Some(kind), Some(id)) = (nonempty(&item["type"]), nonempty(&item["id"])) else {
            return self.protocol_error("Codex omitted an item id or type");
        };
        let key = (thread.to_owned(), id.to_owned());
        if ended && !remember(&mut self.completed, key.clone()) { return Ok(()); }
        match kind {
            "subAgentActivity" if item["kind"] == "started" => {
                let Some(child) = nonempty(&item["agentThreadId"]) else { return self.protocol_error("Codex omitted a child thread id"); };
                if child == self.thread { return Ok(()); }
                if let Some(name) = self.children.get(child) {
                    // One that had ended goes on.
                    if self.children_done.remove(child) { self.events.push_back(DriverEvent::SubagentStarted { native_id: child.into(), name: name.clone() }); }
                    return Ok(());
                }
                if self.children.len() >= MAX_PENDING { return self.protocol_error("Codex exceeded the child thread limit"); }
                let name = nonempty(&item["agentPath"]).and_then(|path| path.rsplit('/').find(|s| !s.is_empty())).unwrap_or(child);
                self.children.insert(child.into(), name.into());
                self.events.push_back(DriverEvent::SubagentStarted { native_id: child.into(), name: name.into() });
                if !self.subagents {
                    return self.protocol_error("Codex spawned a subagent with agents.enabled=false");
                }
            }
            "subAgentActivity" if item["kind"] == "completed" && ended => {
                let child = strings(&item["agentThreadId"]);
                if self.children.contains_key(child) {
                    self.children_done.insert(child.into());
                    // What it used since its last end.
                    let total = self.totals.get(child).copied();
                    let before = total.and_then(|total| self.children_told.insert(child.into(), total)).unwrap_or_default();
                    self.events.push_back(DriverEvent::SubagentEnded { native_id: child.into(), ok: Some(true), tokens: total.map(|total| subtract(total, before)) });
                }
            }
            "agentMessage" | "plan" if ended && thread == self.thread && self.reviews.done.is_none() => {
                if let Some(text) = nonempty(&item["text"]) {
                    if kind == "agentMessage" && let Some(turn) = &mut self.turn {
                        turn.text = text.into();
                    }
                    self.events.push_back(DriverEvent::Message(text.into()));
                }
            }
            // What it thought, summed up by itself. The whole of it Codex does not give.
            "reasoning" if ended && thread == self.thread => {
                let parts = |field: &str| rows(&item[field]).filter_map(Value::as_str).filter(|part| !part.trim().is_empty()).collect::<Vec<_>>().join("\n\n");
                let text = [parts("summary"), parts("content")].into_iter().find(|text| !text.is_empty());
                self.events.extend(text.map(DriverEvent::Thinking));
            }
            "exitedReviewMode" if ended && thread == self.thread => {
                if let (Some(text), Some(turn)) = (nonempty(&item["review"]), &mut self.turn) { turn.text = text.into(); }
            }
            "contextCompaction" if thread == self.thread => {
                if ended { self.events.push_back(self.room.made()); } else { self.room.begins(); }
            }
            "commandExecution" | "fileChange" | "mcpToolCall" | "dynamicToolCall" | "collabAgentToolCall"
            | "webSearch" | "imageView" | "imageGeneration" => {
                let summary = ["command", "tool", "status"].iter().find_map(|field| nonempty(&item[field]))
                    .unwrap_or(kind).to_owned();
                if ended {
                    self.edits.remove(&key);
                    self.passed.remove(&key);
                    self.completed_item(item, thread, &format!("{thread}/{id}"), summary);
                } else {
                    if kind == "fileChange" {
                        if self.edits.len() >= MAX_PENDING { return self.protocol_error("Codex exceeded the pending file item limit"); }
                        if let Some(paths) = file_paths(&item["changes"]) { self.edits.insert(key, paths); }
                    }
                    let name = if kind == "mcpToolCall" { mcp_tool(strings(&item["server"]), strings(&item["tool"])) } else { kind.into() };
                    let agent = self.children.contains_key(thread).then(|| thread.to_owned());
                    self.events.push_back(DriverEvent::ToolStart { id: format!("{thread}/{id}"), name, summary, agent });
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn completed_item(&mut self, item: &Value, thread: &str, id: &str, summary: String) {
        let kind = strings(&item["type"]);
        let status = strings(&item["status"]);
        let exit = item["exitCode"].as_i64().and_then(|code| i32::try_from(code).ok());
        let task = item["processId"].as_str().map(|pid| format!("{thread}/{pid}"));
        let stopped = task.as_ref().is_some_and(|id| self.stopped.remove(id));
        let background = task.filter(|id| self.terminals.remove(id).is_some_and(|terminal| {
            self.ended.push(BackgroundTask { id: id.clone(), title: terminal.title, running: true, ok: None });
            true
        }));
        let ok = stopped || (!matches!(status, "failed" | "declined" | "cancelled") &&
            item["success"] != false && item["error"].is_null() && exit.is_none_or(|code| code == 0));
        match kind {
            "commandExecution" => {
                if let Some(id) = background {
                    let ok = match status {
                        "completed" | "failed" if !stopped => Some(ok),
                        _ => exit.filter(|_| !stopped).map(|exit| exit == 0),
                    };
                    self.events.push_back(DriverEvent::TaskFinished { id, line: summary.clone(), ok,
                        exit: exit.filter(|_| !stopped), tail: crate::crew::db::task_tail(strings(&item["aggregatedOutput"])).into() });
                } else if !stopped && let Some(exit) = exit {
                    self.events.push_back(DriverEvent::CommandEnd {
                        line: summary.clone(), exit, tail: clipped_tail(strings(&item["aggregatedOutput"])).to_owned(),
                    });
                }
                self.events.push_back(DriverEvent::BackgroundChanged);
            }
            "fileChange" if ok && status == "completed" => {
                for path in file_paths(&item["changes"]).into_iter().flatten() {
                    self.events.push_back(DriverEvent::FileChange { path: path.to_string_lossy().into_owned() });
                }
            }
            _ => {}
        }
        self.events.push_back(DriverEvent::ToolEnd { id: id.into(), ok, summary });
    }

    fn auto_review(&mut self, params: &Value, started: bool) -> Result<()> {
        let Some(thread) = nonempty(&params["threadId"]) else { return Ok(()) };
        let turn = nonempty(&params["turnId"]);
        let open = self.is_open(thread, turn);
        let status = strings(&params["review"]["status"]);
        if !started && (!open || matches!(status, "approved" | "aborted")) { return Ok(()); }
        let action = &params["action"];
        let line = review_command(action);
        let crew_tool = thread != self.thread && action["server"].as_str().is_some_and(crate::crew::calls::is_server);
        let root = line.as_deref().is_some_and(starts_root);
        // A child can still run when the role is stopping, between turns or already in a new mode.
        if started && (crew_tool || root) && (thread != self.thread || !open) && let Some(id) = turn {
            let call = self.rpc.request("turn/interrupt", json!({"threadId":thread,"turnId":id}))?;
            remember(&mut self.reviews.ignored, call);
        }
        if crew_tool {
            self.events.push_back(DriverEvent::Refused { what: action.to_string(), reason: SUBAGENT_CREW_TOOL.into() });
            return Ok(());
        }
        if root && let Some(line) = line {
            self.events.push_back(DriverEvent::Refused { what: line.clone(), reason: "Running as root is never allowed here".into() });
            if started && open {
                if let Some(active) = &mut self.turn {
                    active.root = Some(line);
                    if active.id.is_none() && thread == self.thread { active.id = turn.map(str::to_owned); }
                }
                self.stop_turn()?;
            }
            return Ok(());
        }
        if started { return Ok(()); }
        if let Some(id) = nonempty(&params["reviewId"]) && !remember(&mut self.reviews.seen, (thread.into(), id.into())) {
            return Ok(());
        }
        let rationale = nonempty(&params["review"]["rationale"]);
        let Some((kind, event)) = denied_event(params, line.as_deref()) else {
            let why = if status == "timedOut" { "Codex review timed out" } else { "Codex review failed or is unsupported" };
            let reason = rationale.map_or_else(|| why.into(), |text| format!("{why}: {text}"));
            self.events.push_back(DriverEvent::Refused { what: line.unwrap_or_else(|| strings(&action["type"]).into()), reason });
            return Ok(());
        };
        let cwd = nonempty(&action["cwd"]).map(Path::new).unwrap_or(&self.cwd);
        let what = match &kind {
            OwnedKind::Command(line) => line.clone(),
            OwnedKind::Edit(paths) => paths.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>().join(", "),
            _ => action.to_string(),
        };
        // A child's approval cannot be transferred to another thread. A second denial stands.
        if self.turn.as_ref().is_some_and(|turn| turn.child_retries.contains(&event["action"])) {
            let reason = format!("Codex refused the approved subagent step again: {}", rationale.unwrap_or("no reason given"));
            self.events.push_back(DriverEvent::Refused { what, reason });
            return Ok(());
        }
        // Keep one card for a repeated action, with the most recent event until the answer goes out.
        let same = |card: &Denial| card.thread == thread && card.event["action"] == event["action"];
        if self.reviews.approving.values().any(|(_, card, _)| same(card)) { return Ok(()); }
        if let Some(card) = self.reviews.cards.values_mut().find(|card| same(card)) {
            card.event = event;
            return Ok(());
        }
        if self.reviews.cards.len() + self.reviews.approving.len() >= MAX_PENDING {
            self.events.push_back(DriverEvent::Refused { what, reason: "Too many pending Codex reviews".into() });
            return Ok(());
        }
        let mut note = format!("Codex refused this: {}", rationale.unwrap_or("no reason given"));
        if kind == OwnedKind::Unknown { note.push_str(&format!(" — {what}")); }
        let request = request(kind, cwd, Some(&note), self.children.get(thread).map(String::as_str));
        self.reviews.next += 1;
        // Server request keys are JSON strings or numbers.
        let id = format!("guardian:{}", self.reviews.next);
        let owner = self.turn.as_ref().and_then(|turn| turn.id.clone());
        self.reviews.cards.insert(id.clone(), Denial { thread: thread.into(), owner, event, what });
        self.events.push_back(DriverEvent::Request { id, request, escalated: true });
        Ok(())
    }

    fn decide_review(&mut self, id: &RequestId, decision: Decision) -> Result<Decided> {
        if matches!(decision, Decision::Ask | Decision::Agent) { return Ok(Decided::Card); }
        let card = self.reviews.cards.remove(id).context("Codex review was withdrawn")?;
        if let Decision::Deny { reason } = decision {
            self.tell_reason(&card.thread, nonempty(&card.event["turn_id"]), &card.what, &reason)?;
            self.events.push_back(DriverEvent::Refused { what: card.what, reason });
            self.finish_reviews()?;
            return Ok(Decided::Answered);
        }
        let call = self.rpc.request("thread/approveGuardianDeniedAction", json!({"threadId":card.thread,"event":card.event}))?;
        self.reviews.approving.insert(call, (id.clone(), card, Instant::now() + CONTROL_TIMEOUT));
        Ok(Decided::Later)
    }

    fn approval_reply(&mut self, call: u64, frame: &Value) -> Result<()> {
        let Some((id, card, _)) = self.reviews.approving.remove(&call) else { return Ok(()) };
        if !frame["error"].is_null() || !frame["result"].is_object() {
            let message = nonempty(&frame["error"]["message"]).unwrap_or("Codex did not accept the approval");
            self.events.push_back(DriverEvent::PermissionCancelled { id });
            self.events.push_back(DriverEvent::ProtocolError(message.into()));
        } else {
            self.events.push_back(DriverEvent::Answered { id });
            if !self.is_open(&card.thread, nonempty(&card.event["turn_id"])) {
                self.reviews.retry.push(card);
            }
        }
        self.finish_reviews()
    }

    fn finish_reviews(&mut self) -> Result<()> {
        // Whether the turn has read what it was given last is said before its end.
        if !self.reviews.cards.is_empty() || !self.reviews.approving.is_empty() || !self.added.is_empty() || self.turn.is_some() { return Ok(()); }
        let Some((_, done)) = self.reviews.done.take() else { return Ok(()) };
        let retry = std::mem::take(&mut self.reviews.retry);
        if retry.is_empty() {
            self.events.push_back(done);
        } else {
            let mut note = "The user allowed exactly the following steps once.".to_string();
            if retry.iter().any(|card| card.thread != self.thread) {
                note.push_str(" Do the subagent steps yourself or through a subagent. If Codex refuses again, report that and do not retry.");
            }
            let steps = Value::Array(retry.iter().map(|card| json!({"threadId":card.thread,"action":card.event["action"]})).collect());
            self.continue_turn(format!("{note} Complete them and finish your answer. Steps: {steps}"))?;
            if let Some(turn) = &mut self.turn {
                turn.child_retries = retry.into_iter().filter(|card| card.thread != self.thread)
                    .map(|mut card| card.event["action"].take()).collect();
            }
        }
        Ok(())
    }

    fn continue_turn(&mut self, note: String) -> Result<()> {
        if self.mode == Mode::Auto { self.next_writable.clone_from(&self.writable); }
        self.input(Vec::new(), crate::noise::crew_note(&note))
    }

    fn cancel_approvals(&mut self, cancel: impl Fn(&Denial) -> bool) {
        // Codex has no revoke RPC. Withdraw unconfirmed answers locally and ignore late replies.
        self.reviews.approving.retain(|&call, (id, card, _)| {
            if !cancel(card) { return true; }
            remember(&mut self.reviews.ignored, call);
            self.events.push_back(DriverEvent::PermissionCancelled { id: id.clone() });
            false
        });
        self.reviews.retry.retain(|card| !cancel(card));
    }

    fn cancel_reviews(&mut self, cancel: impl Fn(&Denial) -> bool) {
        self.reviews.cards.retain(|id, card| {
            if !cancel(card) { return true; }
            self.events.push_back(DriverEvent::PermissionCancelled { id: id.clone() });
            false
        });
        self.cancel_approvals(cancel);
    }

    fn stop_turn(&mut self) -> Result<()> {
        if self.turn.is_none() { return Ok(()); }
        // Codex ends the turn only after its requests are answered.
        for (id, pending) in std::mem::take(&mut self.pending) {
            self.answer(&pending, false)?;
            self.events.push_back(DriverEvent::PermissionCancelled { id });
        }
        let Some(turn) = &mut self.turn else { return Ok(()); };
        if let Some(id) = turn.inner.as_ref().or(turn.id.as_ref()) {
            if turn.interrupt && !self.control.is_empty() { return Ok(()); }
            ensure!(self.control.len() < MAX_PENDING, "Codex exceeded the pending interrupt limit");
            self.control.insert(self.rpc.request("turn/interrupt", json!({"threadId":self.thread,"turnId":id}))?);
        }
        self.rpc.child.set_deadline(Some(Instant::now() + CONTROL_TIMEOUT));
        turn.interrupt = true;
        Ok(())
    }

    fn server_request(&mut self, method: &str, id: &Value, params: &Value) -> Result<()> {
        let key = id.to_string();
        if self.pending.contains_key(&key) || !remember(&mut self.requests, key.clone()) {
            self.events.push_back(DriverEvent::ProtocolError("Codex repeated a server request id".into()));
            return Ok(());
        }
        if self.pending.len() >= MAX_PENDING { return self.protocol_error("Codex exceeded the pending request limit"); }
        let thread = nonempty(&params["threadId"]).unwrap_or(&self.thread);
        let cwd = nonempty(&params["cwd"]).map(Path::new).unwrap_or(&self.cwd);
        let command = nonempty(&params["command"]);
        let changes = params.get("changes").and_then(file_paths).or_else(|| {
            let item = nonempty(&params["itemId"])?;
            self.edits.get(&(thread.into(), item.into())).cloned()
        });
        let (kind, response) = match method {
            "item/commandExecution/requestApproval" => (command_kind(params, command), Response::Approval),
            "item/fileChange/requestApproval" => {
                let kind = if params["grantRoot"].is_null() && fields(params, &[
                    "threadId", "turnId", "itemId", "startedAtMs", "reason", "grantRoot", "changes", "cwd",
                ]) { changes.clone().map_or(OwnedKind::Unknown, OwnedKind::Edit) } else { OwnedKind::Unknown };
                (kind, Response::Approval)
            }
            "item/permissions/requestApproval" => (OwnedKind::Unknown, Response::Permissions(params["permissions"].clone())),
            "mcpServer/elicitation/request" => {
                let kind = match (nonempty(&params["serverName"]), nonempty(&params["_meta"]["tool_name"])) {
                    (Some(server), Some(name)) if params["mode"] == "form" && params["_meta"]["codex_approval_kind"] == "mcp_tool_call" =>
                        OwnedKind::Tool { server: server.into(), name: name.into() },
                    _ => OwnedKind::Unknown,
                };
                (kind, Response::Elicitation)
            }
            "item/tool/requestUserInput" => (OwnedKind::Unknown, Response::Question),
            _ => (OwnedKind::Unknown, Response::Unsupported),
        };
        // Without a thread frag cannot tell whose request it is.
        let kind = if nonempty(&params["threadId"]).is_some() { kind } else { OwnedKind::Unknown };
        let reason = nonempty(&params["reason"]).or_else(|| nonempty(&params["message"]));
        let rights = (method == "item/permissions/requestApproval").then(|| rights(&params["permissions"]));
        let what = match &kind {
            _ if let Some(Some(rights)) = &rights => format!("{rights}, for the rest of this turn"),
            OwnedKind::Command(line) => line.clone(),
            OwnedKind::Tool { server, name } => format!("{server}/{name}"),
            OwnedKind::Edit(paths) => paths.iter().map(|path| path.to_string_lossy()).collect::<Vec<_>>().join(", "),
            _ => command.map(str::to_owned).or_else(|| changes.map(|paths|
                paths.iter().map(|path| path.to_string_lossy()).collect::<Vec<_>>().join(", "))).unwrap_or_else(|| method.into()),
        };
        let note = if kind == OwnedKind::Unknown {
            let details = if what == method { String::new() } else { format!(": {what}") };
            let reason = reason.map_or_else(String::new, |reason| format!(" — {reason}"));
            Some(format!("{method}{details}{reason}"))
        } else if matches!(kind, OwnedKind::Network(_)) {
            command.map(|line| reason.map_or_else(|| line.into(), |reason| format!("{line} — {reason}")))
        } else { reason.map(str::to_owned) };
        // Codex gives a reason only for what is to run outside the sandbox, at once or in a second try. That one has an id of its own.
        let crew_tool = is_crew_tool(&kind)
            || (method == "mcpServer/elicitation/request" && nonempty(&params["serverName"]).is_some_and(crate::crew::calls::is_server));
        let escalated = matches!(kind, OwnedKind::Command(_) | OwnedKind::Edit(_)) && (!params["reason"].is_null() || !params["approvalId"].is_null());
        // When Codex is already reviewing, a question that still reaches us needs a person.
        let sandboxed = matches!(kind, OwnedKind::Command(_)) && !escalated && self.limits["approvalsReviewer"] != "auto_review";
        let item = nonempty(&params["itemId"]).map(str::to_owned);
        let turn = nonempty(&params["turnId"]).map(str::to_owned);
        let pending = Pending { id: id.clone(), response, thread: thread.into(), turn, item: item.clone(), what, sandboxed };
        if !self.is_open(thread, pending.turn.as_deref()) {
            self.answer(&pending, false)?;
            // Of a turn that the user stops, only the end is news.
            if self.turn.as_ref().is_none_or(|turn| !turn.interrupt) {
                self.events.push_back(DriverEvent::Refused { what: pending.what, reason: "Its Codex turn is not open".into() });
            }
            return Ok(());
        }
        if thread != self.thread && crew_tool {
            self.answer(&pending, false)?;
            self.events.push_back(DriverEvent::Refused { what: pending.what, reason: SUBAGENT_CREW_TOOL.into() });
            return Ok(());
        }
        // The user cannot say yes to what frag cannot name.
        if rights == Some(None) && self.mode != Mode::Bypass {
            let reason = "frag does not know all the rights it asks for";
            self.tell_reason(&pending.thread, pending.turn.as_deref(), &pending.what, reason)?;
            self.answer(&pending, false)?;
            self.events.push_back(DriverEvent::Refused { what: pending.what, reason: reason.into() });
            return Ok(());
        }
        // A second try of the same call. The yes to the first is used up.
        if let Some(earlier) = item.and_then(|item| self.passed.remove(&(thread.to_owned(), item))) {
            self.events.push_back(DriverEvent::PermissionCancelled { id: earlier });
        }
        let request = request(kind, cwd, note.as_deref(), self.children.get(thread).map(String::as_str));
        self.pending.insert(key.clone(), pending);
        self.events.push_back(DriverEvent::Request { id: key, request, escalated });
        Ok(())
    }

    /// Whether a request of this turn can still be answered. A subagent works only inside a turn of the role.
    fn is_open(&self, thread: &str, turn: Option<&str>) -> bool {
        let Some(open) = self.turn.as_ref().filter(|open| !open.interrupt) else { return false };
        let Some(turn) = turn else { return true };
        let other = thread == self.thread && open.id.as_deref().is_some_and(|id| id != turn) && open.inner.as_deref() != Some(turn);
        let ended_early = thread == self.thread && open.early_ends.contains_key(turn);
        !other && !ended_early && !self.completed_turns.contains(&(thread.into(), turn.into()))
    }

    /// Codex keeps the approved MCP tools of a thread and what its subagents may do, whatever the next turn says.
    fn leaves_bypass(&self) -> bool { self.mode != Mode::Bypass && self.limits["sandbox"] == "danger-full-access" }

    fn input(&mut self, mut input: Vec<Value>, text: String) -> Result<()> {
        ensure!(self.turn.is_none(), "Codex turn is already active");
        ensure!(!self.leaves_bypass(), "Codex has to start again to leave the mode bypass");
        let text = prefaced([&self.resume_prompt, ""], &text);
        input.push(json!({"type":"text","text":text,"text_elements":[]}));
        let limits = role_mode(self.mode, self.access);
        let writable = std::mem::take(&mut self.next_writable);
        let mut params = if limits["approvalsReviewer"] == "auto_review" || limits != self.limits || writable != self.writable {
            turn_mode(self.mode, self.access, &writable)
        } else { json!({}) };
        params["threadId"] = json!(self.thread);
        params["input"] = json!(input);
        let id = self.rpc.request("turn/start", params)?;
        (self.limits, self.writable) = (limits, writable);
        self.resume_prompt.clear();
        self.turn = Some(Turn::new(Some((id, Instant::now() + START_LIMIT)), None));
        self.events.push_back(DriverEvent::TurnStarted);
        Ok(())
    }

    /// A "decline" of Codex carries no reason, so the turn that asked gets it as a word of its own, before the answer.
    fn tell_reason(&mut self, thread: &str, turn: Option<&str>, what: &str, reason: &str) -> Result<()> {
        let open = self.turn.as_ref().and_then(|turn| turn.id.as_deref()).filter(|_| thread == self.thread);
        let Some(turn) = turn.or(open) else { return Ok(()) };
        if reason.trim().is_empty() || self.told.len() >= MAX_PENDING { return Ok(()); }
        let text = crate::noise::crew_note(clipped_tail(&format!("Permission refused for {what}: {reason}")));
        self.told.insert(self.rpc.request("turn/steer", json!({"threadId":thread,"expectedTurnId":turn,
            "input":[{"type":"text","text":text,"text_elements":[]}]}))?);
        Ok(())
    }

    fn answer(&mut self, pending: &Pending, allow: bool) -> Result<()> {
        match &pending.response {
            Response::Approval => self.rpc.reply(&pending.id, json!({"decision": if allow { "accept" } else { "decline" }})),
            Response::Permissions(permissions) => self.rpc.reply(&pending.id, json!({
                "permissions": if allow && permissions.is_object() { permissions.clone() } else { json!({}) }, "scope":"turn",
            })),
            Response::Elicitation => self.rpc.reply(&pending.id, if allow { json!({"action":"accept","content":{}}) }
                else { json!({"action":"decline"}) }),
            Response::Question => self.rpc.reply(&pending.id, json!({"answers":{}})),
            Response::Unsupported => self.rpc.reject(&pending.id, -32601, "Unsupported Codex server request"),
        }
    }

    /// Takes what Codex has sent already.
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

    /// Codex lists no terminal whose process has ended.
    fn has_ended(&self, id: &str) -> bool { self.terminals.get(id).is_none_or(|terminal| terminal.missing.is_some()) }

    fn list_terminals(&mut self, end: Instant) -> Result<Vec<BackgroundTask>> {
        self.next_terminal_check = Instant::now() + Duration::from_secs(5);
        self.drain_ready()?;
        let mut tasks: Vec<BackgroundTask> = Vec::new();
        let threads: Vec<_> = std::iter::once(self.thread.clone()).chain(self.children.keys().cloned()).collect();
        let mut terminals = BTreeMap::new();
        for thread in threads {
            let mut cursor = Value::Null;
            loop {
                let left = end.checked_duration_since(Instant::now()).context("listing Codex background terminals timed out")?;
                let result = self.rpc.call("thread/backgroundTerminals/list", json!({"threadId":thread,"cursor":cursor}), left)?;
                for item in rows(&result["data"]) {
                    ensure!(tasks.len() < MAX_PENDING, "Codex exceeded the background terminal limit");
                    if let Some(pid) = nonempty(&item["processId"]) {
                        let id = format!("{thread}/{pid}");
                        let title = strings(&item["command"]).to_owned();
                        terminals.insert(id.clone(), Terminal { item: strings(&item["itemId"]).into(), title: title.clone(), missing: None });
                        tasks.push(BackgroundTask { id, title, running: true, ok: None });
                    }
                }
                if result["nextCursor"].is_null() { break; }
                cursor = result["nextCursor"].clone();
            }
        }
        for (id, mut gone) in std::mem::take(&mut self.terminals) {
            if terminals.contains_key(&id) || gone.missing.is_some_and(|since| since.elapsed() >= MISSING) { continue; }
            gone.missing.get_or_insert_with(Instant::now);
            tasks.push(BackgroundTask { id: id.clone(), title: gone.title.clone(), running: true, ok: None });
            terminals.insert(id, gone);
        }
        self.terminals = terminals;
        self.ended.retain(|task| ending(&self.events, &task.id));
        let ended = self.ended.iter().filter(|ended| !tasks.iter().any(|task| task.id == ended.id)).cloned().collect::<Vec<_>>();
        tasks.extend(ended);
        Ok(tasks)
    }

    fn skills(&mut self) -> Result<Vec<AgentCommand>> {
        let result = self.rpc.call("skills/list", json!({"cwds":[self.cwd],"forceReload":true}), CONTROL_TIMEOUT)?;
        Ok(rows(&result["data"]).flat_map(|group| rows(&group["skills"])).filter_map(|skill| {
            if skill["enabled"] == false { return None; }
            Some(AgentCommand { name: nonempty(&skill["name"])?.into(), about: strings(&skill["description"]).into(), skill: true })
        }).take(RECENT).collect())
    }
}

fn local_images(images: &[PathBuf]) -> Result<Vec<Value>> {
    images.iter().map(|image| {
        images::data(image)?;
        Ok(json!({"type":"localImage","path":image}))
    }).collect()
}

impl Driver for CodexDriver {
    fn send(&mut self, turn: TurnInput) -> Result<()> {
        ensure!(self.reviews.done.is_none(), "Codex turn is already active");
        let images = local_images(&turn.images)?;
        self.next_writable = turn.writable;
        self.input(images, turn.text)
    }

    fn add(&mut self, more: &TurnInput) -> Result<bool> {
        let open = self.turn.as_ref().filter(|turn| turn.start.is_none() && !turn.interrupt && turn.root.is_none() && !turn.room && !turn.review);
        // One at a time: `Added` does not say which one it is about.
        let Some(id) = open.and_then(|turn| turn.id.clone()).filter(|_| self.reviews.done.is_none() && self.added.is_empty()) else { return Ok(false) };
        let mut input = local_images(&more.images)?;
        input.push(json!({"type":"text","text":more.text,"text_elements":[]}));
        self.added.insert(self.rpc.request("turn/steer", json!({"threadId":self.thread,"expectedTurnId":id,"input":input}))?);
        self.added_until = Some(Instant::now() + super::CONTROL_TIMEOUT);
        Ok(true)
    }

    fn interrupt(&mut self) -> Result<()> {
        self.cancel_reviews(|_| true);
        // A stopped wakeup must finish before the runner can start the next turn.
        self.finish_reviews()?;
        if let Some(turn) = &mut self.turn { turn.root = None; }
        self.stop_turn()
    }

    fn decide(&mut self, id: &RequestId, decision: Decision) -> Result<Decided> {
        self.drain_ready()?;
        if self.reviews.cards.contains_key(id) { return self.decide_review(id, decision); }
        let Some(pending) = self.pending.remove(id) else {
            bail!("Codex request was answered or withdrawn");
        };
        if !self.is_open(&pending.thread, pending.turn.as_deref()) {
            self.events.push_back(DriverEvent::PermissionCancelled { id: id.clone() });
            bail!("Codex turn ended before the decision");
        }
        if decision == Decision::Ask || decision == Decision::Agent && !pending.sandboxed {
            self.pending.insert(id.clone(), pending);
            return Ok(Decided::Card);
        }
        if let Decision::Deny { reason } = &decision { self.tell_reason(&pending.thread, pending.turn.as_deref(), &pending.what, reason)?; }
        self.answer(&pending, !matches!(decision, Decision::Deny { .. }))?;
        if let Decision::Deny { reason } = decision {
            self.events.push_back(DriverEvent::Refused { what: pending.what, reason });
        } else if matches!(pending.response, Response::Question | Response::Unsupported) {
            self.events.push_back(DriverEvent::ProtocolError("Codex request has no supported allow reply".into()));
            return Ok(Decided::Refused);
        } else if let Some(item) = pending.item && self.passed.len() < RECENT {
            self.passed.insert((pending.thread, item), id.clone());
        }
        Ok(Decided::Answered)
    }

    fn set_mode(&mut self, mode: Mode) -> Result<Applied> {
        let stricter = mode.freedom() < self.mode.freedom();
        self.mode = mode;
        if stricter {
            self.cancel_approvals(|_| true);
            self.finish_reviews()?;
        }
        if self.leaves_bypass() { return Ok(Applied::Restart); }
        let waits = (self.turn.is_some() || self.reviews.done.is_some()) && role_mode(mode, self.access) != self.limits;
        Ok(if waits { Applied::NextTurn } else { Applied::Now })
    }

    fn background(&mut self) -> Result<Vec<BackgroundTask>> { self.list_terminals(Instant::now() + CONTROL_TIMEOUT) }

    fn stop_background(&mut self, id: &str, limit: Duration) -> Result<()> {
        let end = Instant::now() + limit;
        if self.has_ended(id) { return Ok(()); }
        let (thread, process) = id.rsplit_once('/').context("invalid Codex background task id")?;
        let stopped = self.rpc.call("thread/backgroundTerminals/terminate", json!({"threadId":thread,"processId":process}), limit)
            .and_then(|result| {
                ensure!(result["terminated"] == true, "Codex did not terminate the background task");
                Ok(())
            });
        if let Err(error) = stopped {
            // It can have ended by itself before Codex read this. The list knows.
            ensure!(self.list_terminals(end).is_ok() && self.has_ended(id), error);
            return Ok(());
        }
        self.terminals.remove(id);
        if self.stopped.len() < MAX_PENDING { self.stopped.insert(id.into()); }
        self.events.push_back(DriverEvent::BackgroundChanged);
        Ok(())
    }

    /// The commands of its window are no part of its protocol. A review is.
    fn commands(&mut self) -> Result<Vec<AgentCommand>> {
        let review = AgentCommand { name: REVIEW.into(), about: "Review the changes that are not committed, or what the text says".into(), skill: false };
        Ok(std::iter::once(review).chain(self.skills()?).collect())
    }

    fn check_command(&mut self, name: &str) -> Result<()> {
        if name != REVIEW { return crate::crew::commands::check(name, &self.commands()?); }
        // Its reviewer asks nobody: it does what the sandbox lets it.
        ensure!(!matches!(self.mode, Mode::Ask | Mode::Edits), "/review of Codex runs commands without asking, which this mode does not allow: use /mode auto or plan");
        // A review takes no mode, only a message does.
        ensure!(role_mode(self.mode, self.access) == self.limits, "the mode has changed, and Codex takes a new one only with a message: write one first");
        Ok(())
    }

    fn run_command(&mut self, name: &str, args: &str) -> Result<()> {
        self.check_command(name)?;
        ensure!(self.turn.is_none() && self.reviews.done.is_none(), "Codex turn is already active");
        let target = if args.is_empty() { json!({"type":"uncommittedChanges"}) } else { json!({"type":"custom","instructions":args}) };
        let id = self.rpc.request("review/start", json!({"threadId":self.thread,"target":target}))?;
        self.turn = Some(Turn { review: true, ..Turn::new(Some((id, Instant::now() + START_LIMIT)), None) });
        self.events.push_back(DriverEvent::TurnStarted);
        Ok(())
    }

    fn make_room(&mut self) -> Result<()> {
        ensure!(self.turn.is_none() && self.reviews.done.is_none(), "Codex turn is already active");
        let id = self.rpc.request("thread/compact/start", json!({"threadId":self.thread}))?;
        self.turn = Some(Turn { room: true, ..Turn::new(Some((id, Instant::now() + START_LIMIT)), None) });
        self.events.push_back(DriverEvent::TurnStarted);
        Ok(())
    }

    fn native_id(&self) -> Option<&str> { Some(&self.thread) }

    fn poll(&mut self) -> Result<Option<DriverEvent>> {
        for _ in 0..MAX_PENDING {
            if let Some(event) = self.events.pop_front() { return Ok(Some(event)); }
            match self.rpc.poll() {
                Some(Item::Json(frame)) => self.frame(frame)?,
                Some(other) => return Ok(child_event(other)),
                None => break,
            }
        }
        let expired: Vec<_> = self.reviews.approving.iter().filter_map(|(&id, (_, _, end))| (*end <= Instant::now()).then_some(id)).collect();
        for id in expired {
            remember(&mut self.reviews.ignored, id);
            self.approval_reply(id, &json!({"error":{"message":"Codex did not confirm the approval in time"}}))?;
        }
        // The end of the turn does not wait for ever for the word about that.
        if self.reviews.done.is_some() && !self.added.is_empty() && self.added_until.is_some_and(|end| end <= Instant::now()) {
            for id in std::mem::take(&mut self.added) { remember(&mut self.reviews.ignored, id); }
            self.events.push_back(DriverEvent::Added(false));
            self.finish_reviews()?;
        }
        let late = self.turn.as_mut().and_then(|turn| turn.start.take_if(|(_, limit)| *limit <= Instant::now()));
        if late.is_some() {
            self.protocol_error(&format!("Codex did not confirm the start of the turn within {} seconds", START_LIMIT.as_secs()))?;
        }
        if self.events.is_empty() && !self.terminals.is_empty() && Instant::now() >= self.next_terminal_check {
            self.next_terminal_check = Instant::now() + Duration::from_secs(5);
            return Ok(Some(DriverEvent::BackgroundChanged));
        }
        Ok(self.events.pop_front())
    }

    fn shutdown(mut self: Box<Self>) -> Result<()> {
        self.cancel_reviews(|_| true);
        self.rpc.child.shutdown()
    }
}

fn review_command(action: &Value) -> Option<String> {
    if action["type"] != "execve" { return nonempty(&action["command"]).map(str::to_owned); }
    let program = nonempty(&action["program"])?;
    let args = action["argv"].as_array()?;
    let skip = args.first().and_then(Value::as_str).is_some_and(|arg| Path::new(arg).file_name() == Path::new(program).file_name());
    std::iter::once(Some(program)).chain(args.iter().skip(usize::from(skip)).map(Value::as_str)).map(|arg| {
        let arg = arg?;
        Some(if !arg.is_empty() && arg.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b)) {
            arg.to_owned()
        } else { format!("'{}'", arg.replace('\'', "'\\''")) })
    }).collect::<Option<Vec<_>>>().map(|args| args.join(" "))
}

/// Only translate known denied actions. The event is the protocol's snake_case representation,
/// not the app-server notification. Command text, paths and other user values stay verbatim.
fn denied_event(params: &Value, line: Option<&str>) -> Option<(OwnedKind, Value)> {
    let review = &params["review"];
    if review["status"] != "denied" || params["decisionSource"] != "agent"
        || !fields(params, &["threadId", "turnId", "startedAtMs", "completedAtMs", "reviewId", "targetItemId", "decisionSource", "review", "action"])
        || !fields(review, &["status", "riskLevel", "userAuthorization", "rationale"])
        || !(review["rationale"].is_null() || review["rationale"].is_string())
        || !(review["riskLevel"].is_null() || matches!(strings(&review["riskLevel"]), "low" | "medium" | "high" | "critical"))
        || !(review["userAuthorization"].is_null() || matches!(strings(&review["userAuthorization"]), "unknown" | "low" | "medium" | "high"))
        || !(params["targetItemId"].is_null() || nonempty(&params["targetItemId"]).is_some()) { return None; }
    let a = &params["action"];
    let mut kind = OwnedKind::Unknown;
    let cwd = || nonempty(&a["cwd"]).filter(|s| Path::new(s).is_absolute());
    let action = match strings(&a["type"]) {
        "command" | "execve" => {
            let source = match strings(&a["source"]) { "shell" => "shell", "unifiedExec" => "unified_exec", _ => return None };
            cwd()?;
            if a["type"] == "command" && !fields(a, &["type", "command", "source", "cwd"])
                || a["type"] == "execve" && !fields(a, &["type", "program", "argv", "source", "cwd"]) { return None; }
            kind = OwnedKind::Command(line?.into());
            let mut action = a.clone();
            action["source"] = json!(source);
            action
        }
        "applyPatch" if fields(a, &["type", "cwd", "files"]) => {
            let files = a["files"].as_array()?.iter().map(|file| nonempty(file).map(PathBuf::from)).collect::<Option<Vec<_>>>()?;
            if files.is_empty() { return None; }
            kind = OwnedKind::Edit(files);
            json!({"type":"apply_patch","cwd":cwd()?,"files":a["files"]})
        }
        "writeStdin" if fields(a, &["type", "approvalId", "cwd", "processId", "stdin"]) => {
            json!({"type":"write_stdin","approval_id":nonempty(&a["approvalId"])?,"cwd":cwd()?,
                "process_id":nonempty(&a["processId"])?,"stdin":a["stdin"].as_str()?})
        }
        "networkAccess" if fields(a, &["type", "host", "port", "protocol", "target"]) => {
            let protocol = match strings(&a["protocol"]) {
                p @ ("http" | "https") => p, "socks5Tcp" => "socks5_tcp", "socks5Udp" => "socks5_udp", _ => return None,
            };
            json!({"type":"network_access","host":nonempty(&a["host"])?,"port":u16::try_from(a["port"].as_u64()?).ok()?,
                "protocol":protocol,"target":nonempty(&a["target"])?})
        }
        "mcpToolCall" if fields(a, &["type", "server", "toolName", "toolTitle", "connectorId", "connectorName"]) => {
            if ["connectorId", "connectorName", "toolTitle"].iter().any(|key| !a[key].is_null() && !a[key].is_string()) { return None; }
            json!({"type":"mcp_tool_call","server":nonempty(&a["server"])?,"tool_name":nonempty(&a["toolName"])?,
                "tool_title":a["toolTitle"],"connector_id":a["connectorId"],"connector_name":a["connectorName"]})
        }
        "requestPermissions" if fields(a, &["type", "permissions", "reason"]) => {
            rights(&a["permissions"])?;
            if !a["reason"].is_null() && !a["reason"].is_string() { return None; }
            let mut permissions = a["permissions"].clone();
            if let Some(files) = permissions.as_object_mut()?.remove("fileSystem") { permissions["file_system"] = files; }
            json!({"type":"request_permissions","permissions":permissions,"reason":a["reason"]})
        }
        _ => return None,
    };
    Some((kind, json!({"id":nonempty(&params["reviewId"])?,"target_item_id":params["targetItemId"],"turn_id":nonempty(&params["turnId"])?,
        "started_at_ms":params["startedAtMs"].as_i64()?,"completed_at_ms":params["completedAtMs"].as_i64()?,
        "status":"denied","risk_level":review["riskLevel"],"user_authorization":review["userAuthorization"],
        "rationale":review["rationale"],"decision_source":"agent","action":action})))
}

/// What this role can do in its folder without a request, whatever frag's policy says.
fn unasked(role: &RoleStart<'_>, cwd: &Path, root: &Path, config: &Value) -> Vec<String> {
    let trusted = project_trust(config, cwd) == "trusted";
    let mut rules = crate::adapters::codex::unasked(root, trusted.then_some(cwd), config);
    // The foreign servers of a lean role are off.
    if role.def.is_lean() { rules.retain(|rule| !rule.starts_with("mcp(") || rule.starts_with("mcp(frag/")); }
    rules
}

fn thread_start(role: &RoleStart<'_>, cwd: &Path, servers: &RoleServers, effective: &Value) -> Result<(&'static str, Value)> {
    ensure!(effective.is_object(), "Codex config/read omitted the effective config");
    let mut params = role_mode(role.mode, role.def.access);
    params["cwd"] = json!(cwd);
    // Under `never` Codex refuses the tools of a server without approval, frag's too, and says nothing.
    let approve = params["approvalPolicy"] == "never";
    let config = &mut params["config"];
    config[format!("projects.{}.trust_level", toml::Value::from(cwd.to_str().context("Codex folder is not UTF-8")?))] =
        json!(project_trust(effective, cwd));
    let mut entries = servers.stdio(role);
    if approve {
        for name in ["frag", role.server()] { entries[name]["default_tools_approval_mode"] = json!("approve"); }
    }
    if role.in_crew() { config[format!("mcp_servers.{}", role.server())] = entries[role.server()].clone(); }
    for name in [crate::crew::calls::SERVER, crate::crew::calls::SOLO_SERVER] {
        let own = role.in_crew() && name == role.server();
        if !own && effective["mcp_servers"].get(name).is_some() { config[format!("mcp_servers.{name}.enabled")] = json!(false); }
    }
    if effective["mcp_servers"].get("frag").is_none() {
        config["mcp_servers.frag"] = entries["frag"].clone();
    }
    // The user's yes to this tool is for their own sessions. Here frag gets the question and refuses.
    if !role.in_crew() { config["mcp_servers.frag.tools.memory_write.approval_mode"] = json!("prompt"); }
    if role.def.is_lean() {
        config["features.plugins"] = json!(false);
        config["features.apps"] = json!(false);
        config["features.hooks"] = json!(false);
    }
    for name in effective["mcp_servers"].as_object().into_iter().flat_map(|servers| servers.keys()) {
        let key = if name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')) {
            name.clone()
        } else { toml::Value::from(name.as_str()).to_string() };
        match name.as_str() {
            "" => {}
            name if crate::crew::calls::is_server(name) => {}
            name if role.def.is_lean() && name != "frag" => config[format!("mcp_servers.{key}.enabled")] = json!(false),
            _ if approve => config[format!("mcp_servers.{key}.default_tools_approval_mode")] = json!("approve"),
            _ => {}
        }
    }
    // The user reads it in the details of the crew. Their own choice counts.
    if effective["model_reasoning_summary"].is_null() { config["model_reasoning_summary"] = json!("auto"); }
    if !role.def.effort.is_empty() { config["model_reasoning_effort"] = json!(role.def.effort); }
    if !role.def.subagents { config["agents.enabled"] = json!(false); }
    if !role.def.model.is_empty() { params["model"] = json!(role.def.model); }
    if let Some(id) = role.resume {
        params["threadId"] = json!(id);
        params["excludeTurns"] = json!(true);
        Ok(("thread/resume", params))
    } else {
        let own = nonempty(&effective["developer_instructions"]);
        if !role.prompt.is_empty() {
            params["developerInstructions"] = json!(own.map_or_else(|| role.prompt.into(), |own| format!("{own}\n\n{}", role.prompt)));
        }
        Ok(("thread/start", params))
    }
}

/// What the user decided about the folder or, as Codex does, about the main folder of its repository.
fn project_trust<'a>(config: &'a Value, cwd: &Path) -> &'a str {
    let git = crate::memory::find_git_root(cwd).and_then(|(_, config)|
        Some(config.parent()?.canonicalize().ok()?.parent()?.to_owned()));
    [Some(cwd), git.as_deref()].into_iter().flatten().filter_map(Path::to_str)
        .find_map(|path| match config["projects"][path]["trust_level"].as_str() {
            trust @ Some("trusted" | "untrusted") => trust,
            _ => None,
        }).unwrap_or("untrusted")
}

fn file_paths(changes: &Value) -> Option<Vec<PathBuf>> {
    let changes = changes.as_array()?;
    if changes.is_empty() || changes.len() > MAX_PENDING { return None; }
    let mut paths = Vec::new();
    for change in changes {
        paths.push(nonempty(&change["path"])?.into());
        match change["kind"]["type"].as_str() {
            Some("update") if !change["kind"]["move_path"].is_null() =>
                paths.push(nonempty(&change["kind"]["move_path"])?.into()),
            Some("add" | "delete" | "update") => {}
            _ => return None,
        }
    }
    Some(paths)
}

fn command_kind(params: &Value, command: Option<&str>) -> OwnedKind {
    if !fields(params, &["threadId", "turnId", "itemId", "startedAtMs", "approvalId", "environmentId",
        "kind", "command", "cwd", "reason", "commandActions", "networkApprovalContext", "additionalPermissions",
        "proposedExecpolicyAmendment", "proposedNetworkPolicyAmendments", "availableDecisions"]) ||
        !params["additionalPermissions"].is_null() {
        return OwnedKind::Unknown;
    }
    if !params["networkApprovalContext"].is_null() {
        return nonempty(&params["networkApprovalContext"]["host"]).map_or(OwnedKind::Unknown, |host| OwnedKind::Network(host.into()));
    }
    if params["kind"].as_str().is_some_and(|kind| !matches!(kind, "command" | "humanCommand")) ||
        nonempty(&params["cwd"]).is_none() {
        return OwnedKind::Unknown;
    }
    command.map_or(OwnedKind::Unknown, |command| OwnedKind::Command(command.into()))
}

fn limited(error: &Value) -> bool {
    let known = &error["codexErrorInfo"];
    matches!(known.as_str(), Some("usageLimitExceeded" | "rateLimitExceeded")) || known.get("usageLimitExceeded").is_some()
        || limits::limited(strings(&error["message"]))
}

fn fields(value: &Value, known: &[&str]) -> bool {
    value.as_object().is_some_and(|object| object.keys().all(|key| known.contains(&key.as_str())))
}

/// All the rights that Codex asks for with `item/permissions/requestApproval`. None if there is one that frag does not know.
fn rights(asked: &Value) -> Option<String> {
    // An empty field asks for nothing, whatever its name.
    let only = |value: &Value, known: &[&str]| value.as_object().is_some_and(|fields| fields.iter().all(|(key, value)| value.is_null() || known.contains(&key.as_str())));
    if !only(asked, &["network", "fileSystem"]) { return None; }
    let (network, files) = (&asked["network"], &asked["fileSystem"]);
    let mut rights = Vec::new();
    if !network.is_null() {
        if !only(network, &["enabled"]) { return None; }
        match &network["enabled"] { Value::Bool(true) => rights.push("connect to the network".to_owned()), Value::Bool(false) | Value::Null => {} _ => return None }
    }
    if !files.is_null() {
        if !only(files, &["read", "write", "entries"]) { return None; }
        // The same paths can stand in both forms.
        let entries = if files["entries"].is_null() { &[][..] } else { files["entries"].as_array()? };
        if !entries.iter().all(|entry| fields(entry, &["path", "access"]) && fields(&entry["path"], &["type", "path"]) && entry["path"]["type"] == "path"
            && matches!(entry["access"].as_str(), Some("read" | "write"))) { return None; }
        for (key, does) in [("write", "write in"), ("read", "read")] {
            let listed = if files[key].is_null() { &[][..] } else { files[key].as_array()? };
            let mut paths = Vec::new();
            for path in listed.iter().chain(entries.iter().filter(|entry| entry["access"] == key).map(|entry| &entry["path"]["path"])) {
                let path = path.as_str().filter(|path| Path::new(path).is_absolute())?;
                if !paths.contains(&path) { paths.push(path); }
            }
            if !paths.is_empty() { rights.push(format!("{does} {}", paths.join(", "))); }
        }
    }
    Some(if rights.is_empty() { "no more rights".into() } else { rights.join("; ") })
}

fn nonempty(value: &Value) -> Option<&str> { value.as_str().filter(|s| !s.trim().is_empty()) }

fn tokens(usage: &Value) -> Option<Tokens> {
    let input = usage["inputTokens"].as_u64()?;
    let cached = usage["cachedInputTokens"].as_u64().unwrap_or(0);
    let out = usage["outputTokens"].as_u64().unwrap_or(0);
    Some(Tokens { new: input.saturating_sub(cached), cached, out })
}

fn subtract(total: Tokens, previous: Tokens) -> Tokens {
    Tokens { new: total.new.saturating_sub(previous.new), cached: total.cached.saturating_sub(previous.cached),
        out: total.out.saturating_sub(previous.out) }
}

fn remember<T: Eq>(recent: &mut VecDeque<T>, value: T) -> bool {
    if recent.contains(&value) { return false; }
    if recent.len() >= RECENT { recent.pop_front(); }
    recent.push_back(value);
    true
}

#[cfg(test)]
mod tests;
