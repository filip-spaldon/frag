use super::{crew_state::role_name, selection::{self, Document, Region}, theme, ui};
use crate::cli::Ctx;
use crate::crew::{db, model::{Event, Role}};
use crate::model::AgentKind;
use anyhow::Result;
use crossterm::event::KeyCode;
use ratatui::{Frame, layout::Rect, style::Style, text::{Line, Span}, widgets::Paragraph};
use rusqlite::{OptionalExtension, params};
use serde_json::Value;
use std::{cell::RefCell, collections::{BTreeMap, BTreeSet, HashMap}, path::{Path, PathBuf}, sync::LazyLock};

/// Lines shown before opening a long engine report.
const FOLD: usize = 12;
const HEADER_DETAILS_WIDTH: usize = 65;
const TOOL_PADDING_WIDTH: usize = 56;
const TOOL_NAME_WIDTH: usize = 15;

#[derive(Default)]
pub(super) struct Chat {
    cursor: i64,
    selected: Option<ChatKey>,
    folded: BTreeSet<i64>,
    open_groups: BTreeSet<i64>,
    expand_all: bool,
    /// Individual Enter overrides while Ctrl+O is showing all steps.
    closed_steps: BTreeSet<ChatKey>,
    memory_row: Option<usize>,
    memory_turn: Option<i64>,
    expanded: Option<(i64, String)>,
    filter: Filter,
    rows: Vec<ChatRow>,
    tools: HashMap<i64, usize>,
    questions: HashMap<i64, Speaker>,
    turns: HashMap<i64, Event>,
    roles: BTreeMap<Role, RoleDetails>,
    /// The resolved live name of each model id, from the agents' catalogs.
    pub(super) names: HashMap<(AgentKind, String), String>,
    task_numbers: HashMap<i64, i64>,
    attempts: HashMap<i64, i64>,
    failed_checks: HashMap<i64, (Role, Option<i64>)>,
    tracker: Option<crate::crew::changes::Tracker>,
    cwd: PathBuf,
    home: PathBuf,
    user_count: usize,
    plan_count: usize,
    view: RefCell<View>,
}

#[derive(Default)]
struct RoleDetails {
    agent: Option<AgentKind>,
    model: Option<String>,
    effort: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Speaker {
    Role(Role, Option<i64>, Option<i64>),
    You,
    Crew,
    Rule,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum ChatKey {
    Header(i64),
    Group(i64),
    Row(i64),
}

struct ViewRow {
    key: ChatKey,
    start: usize,
    end: usize,
    stop: bool,
}

/// What the last draw put where, in lines: the keys scroll by it.
#[derive(Default)]
struct View {
    document: std::sync::Arc<Document>,
    lines: Vec<Line<'static>>,
    width: usize,
    rows: Vec<ViewRow>,
    end: usize,
    height: usize,
    top: usize,
    pinned: bool,
}

/// What `f` narrows the Chat to: one role, or one subagent (its line and what runs under it).
#[derive(Clone, Default, PartialEq)]
enum Filter {
    #[default]
    All,
    Role(Role),
    Subagent(String),
}

struct ChatRow {
    event: Event,
    speaker: Speaker,
    depth: usize,
    /// The subagent this line belongs to (its own name on the subagent line).
    sub: Option<String>,
    run: Option<usize>,
    tool: Option<Tool>,
    /// Inbox arguments of a handled crew tool, when available.
    args: Value,
    note: String,
    hidden: bool,
}

#[derive(Default)]
struct Tool {
    name: String,
    frag_search: bool,
    argument: String,
    detail: String,
    files: Vec<PatchFile>,
    streamed: String,
    result: String,
    tail: String,
    result_clipped: bool,
    finished: bool,
    ok: Option<bool>,
    exit: Option<i64>,
    calls: usize,
    spawn: bool,
    tokens: Option<u64>,
}

struct PatchFile {
    path: String,
    diff: String,
    added: u64,
    removed: u64,
    counted: bool,
}

impl Chat {
    pub fn refresh(&mut self, ctx: &Ctx, sid: &str, tracker: &crate::crew::changes::Tracker) -> Result<()> {
        let conn = &ctx.store.conn;
        let events = db::events_after(conn, sid, self.cursor)?;
        if self.tracker.is_none() || !events.is_empty() {
            self.invalidate();
            self.tracker = Some(tracker.clone());
        }
        if events.is_empty() {
            return Ok(());
        }
        if self.cursor == 0 {
            self.cwd = conn.query_row("SELECT cwd FROM sessions WHERE id=?1", [sid],
                |row| row.get::<_, String>(0))?.into();
            self.home = ctx.paths.home.clone();
        }
        let mut roles = conn.prepare_cached("SELECT role,agent,model,effort FROM crew_roles WHERE session_id=?1")?;
        self.roles.clear();
        for row in roles.query_map([sid], |row| Ok((
            row.get::<_, String>(0)?,
            RoleDetails { agent: row.get::<_, Option<String>>(1)?.as_deref().and_then(AgentKind::parse),
                model: row.get(2)?, effort: row.get(3)? },
        )))? {
            let (role, details) = row?;
            if let Ok(role) = role.parse() {
                self.roles.insert(role, details);
            }
        }
        self.task_numbers = conn.prepare_cached("SELECT id,ord FROM crew_tasks WHERE session_id=?1")?
            .query_map([sid], |row| Ok((row.get(0)?, row.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
        let mut inbox = conn.prepare_cached("SELECT payload_json FROM crew_inbox WHERE session_id=?1 AND id=?2")?;
        for mut event in events {
            if event.kind == "message" && event.text.len() >= 15_997
                && let Some(key) = event.parent_id.and_then(|id| self.turns.get(&id))
                    .and_then(|turn| turn.payload["turn_key"].as_str())
                && let Some(role) = event.role
            {
                let prefix = format!("{key}:%");
                let visible = event.text.strip_suffix('…').unwrap_or(&event.text);
                if let Some(text) = conn.query_row(
                    "SELECT i.text FROM crew_roles r JOIN segments g ON g.session_id=r.role_session_id
                     JOIN items i ON i.segment_id=g.id WHERE r.session_id=?1 AND r.role=?2
                     AND i.kind='assistant' AND i.source_ref LIKE ?3 AND substr(i.text,1,length(?4))=?4 ORDER BY i.ord LIMIT 1",
                    params![sid, role.to_string(), prefix, visible], |r| r.get(0),
                ).optional()? {
                    event.text = text;
                }
            }
            let mut args = Value::Null;
            if event.kind == "handoff" && let Some(id) = event.payload.as_i64() {
                let raw: Option<String> = inbox.query_row(params![sid, id], |row| row.get(0)).optional()?;
                if let Some(raw) = raw {
                    args = serde_json::from_str(&raw)?;
                }
            }
            self.push(event, args);
        }
        Ok(())
    }

    fn push(&mut self, mut event: Event, args: Value) {
        self.invalidate();
        self.cursor = event.id;
        let kind = event.kind.as_str();
        let parent = event.parent_id.and_then(|id| self.tools.get(&id)).copied();
        let parent_row = parent.map(|index| &self.rows[index]);
        let turn = parent_row.and_then(|row| match row.speaker {
            Speaker::Role(_, turn, _) => turn,
            _ => None,
        }).or_else(|| event.parent_id.filter(|id| self.turns.contains_key(id)));
        let task = event.task_id.or_else(|| turn.and_then(|id| self.turns.get(&id)).and_then(|turn| turn.task_id));
        let task_order = event.payload["task_ord"].as_i64()
            .or_else(|| turn.and_then(|id| self.turns.get(&id)).and_then(|turn| turn.payload["task_ord"].as_i64()))
            .or_else(|| task.map(|task| self.task_number(task)));
        let mut speaker = event.role.map_or(Speaker::Crew, |role| Speaker::Role(role, turn, task));
        let request = event.payload["question_id"].as_i64().or_else(|| event.payload.as_i64());
        let asker = request.and_then(|id| self.questions.get(&id)).copied();

        if kind == "role_model" {
            if let Some(turn) = turn.and_then(|id| self.turns.get_mut(&id)) {
                turn.payload["model"] = event.payload["model"].clone();
            }
            return;
        }
        if kind == "memory_pass" {
            self.memory_row = Some(self.rows.len());
            self.memory_turn = None;
        } else if let Some(index) = self.memory_row {
            if kind == "turn" && self.memory_turn.is_none() {
                self.memory_turn = Some(event.id);
            }
            if kind == "memory_error" || (kind == "message" && turn.is_some() && turn == self.memory_turn) {
                let row = &mut self.rows[index];
                let text = event.text.trim();
                if !text.is_empty() {
                    row.event.text = one_line(text);
                    append_detail(&mut row.note, text);
                }
                return;
            }
            if turn.is_some() && turn == self.memory_turn {
                return;
            }
        }

        if kind == "user" && let Some(images) = event.payload["images"].as_array() {
            for (i, image) in images.iter().enumerate() {
                if let (Some(width), Some(height)) = (image["width"].as_u64(), image["height"].as_u64()) {
                    if !event.text.is_empty() { event.text.push(' '); }
                    event.text.push_str(&format!("[image {} · {width}x{height}]", i + 1));
                }
            }
        }
        let mut note = String::new();
        // The result of the memory pass is one quiet line, not the Coordinator's answer.
        if kind == "message" && turn.and_then(|id| self.turns.get(&id)).is_some_and(|turn| turn.payload["memory_pass"] == true) {
            event.kind = "memory_note".into();
            self.rows.push(ChatRow { event, speaker: Speaker::Rule, depth: 0, sub: None, run: None, tool: None, args, note, hidden: false });
            return;
        }
        match kind {
            "turn" => {
                if let Some(task) = event.task_id
                    && let Some(attempt) = self.attempts.get(&task)
                    && event.payload.is_object() && event.payload["try"].is_null()
                {
                    event.payload["try"] = Value::from(attempt + 1);
                }
                self.turns.insert(event.id, event);
                return;
            }
            "tool_result" | "tool_output" => {
                if let Some(row) = parent.map(|id| &mut self.rows[id])
                    && let Some(tool) = row.tool.as_mut()
                {
                    tool.receive(&event);
                    if let Some((id, detail)) = &mut self.expanded && *id == row.event.id {
                        *detail = tool.expanded();
                    }
                }
                return;
            }
            "cost" | "turn_usage" | "driver_start" | "before_edit" | "snapshot_result" | "snapshot_diff" => return,
            "file_change" => {
                // Older patch events can end in the middle of JSON. Their file events retain paths.
                if let Some(tool) = self.rows.iter_mut().rev().take_while(|row| row.speaker == speaker)
                    .find_map(|row| row.tool.as_mut().filter(|tool| tool.name == "apply_patch"))
                    && !tool.files.iter().any(|file| file.path == event.text)
                {
                    tool.files.push(PatchFile::from_event(&event));
                }
                return;
            }
            "plan" if event.payload["snapshot"] == true => return,
            "plan" => {
                self.plan_count += 1;
                let count = event.payload["last"].as_i64().zip(event.payload["first"].as_i64())
                    .map(|(last, first)| last - first + 1);
                note = format!("plan v{}", self.plan_count);
                if let Some(count) = count {
                    note.push_str(&format!(" · {count} {}", if count == 1 { "task" } else { "tasks" }));
                }
            }
            "user" => {
                self.user_count += 1;
                speaker = Speaker::You;
                note = format!("#{}", self.user_count);
            }
            "question" | "permission" => {
                if let Some(id) = request {
                    self.questions.insert(id, speaker);
                }
                if kind == "question" {
                    self.hide_tool(speaker, "crew_ask");
                }
            }
            "ask_user" => {
                if let Some(asker) = asker {
                    speaker = asker;
                    note = "crew_ask_user".into();
                } else if let Some(id) = request {
                    self.questions.insert(id, speaker);
                }
            }
            "role_changed" => {
                if self.user_count == 0 { return; }
                if let Some(last) = self.rows.last_mut().filter(|row| row.event.kind == "role_changed"
                    && row.event.payload["role"] == event.payload["role"])
                {
                    last.event.text = event.text;
                    last.event.payload = event.payload;
                    return;
                }
            }
            "thinking" => {
                if event.text.trim().is_empty() { return; }
                if let Some(last) = self.rows.last_mut().filter(|row| row.event.kind == "thinking" && row.speaker == speaker) {
                    last.event.text.push_str(&event.text);
                    return;
                }
            }
            "message" if event.role == Some(Role::Executor) => {
                if let Some(report) = self.rows.iter_mut().rev().find(|row| row.speaker == speaker
                    && row.event.kind == "handoff" && row.event.text == "crew_done")
                {
                    if !repeats_report(&report.args, &event.text) {
                        append_detail(&mut report.note, event.text.trim());
                    }
                    return;
                }
            }
            "answer" if event.payload["answered_by"] == "coordinator" => {
                let from_memory = event.payload["source"].as_str().map_or_else(
                    || turn.and_then(|id| self.turns.get(&id)).is_some_and(|turn| {
                        turn.text.to_ascii_lowercase().starts_with("answer the executor from memory")
                    }),
                    |source| source.eq_ignore_ascii_case("memory"));
                let mut notes = vec![if from_memory { "answered without you, from memory" } else { "answered without you" }];
                if let Some(reason) = event.payload["reason"].as_str() { notes.push(reason); }
                note = notes.join(" · ");
                speaker = asker.unwrap_or(speaker);
            }
            "answer" => {
                speaker = Speaker::You;
                note = match asker {
                    Some(Speaker::Role(role, ..)) => format!("answer for the {}", role_name(role)),
                    _ => "answer".into(),
                };
            }
            "permission_answer" => speaker = asker.unwrap_or(speaker),
            "check_failed" => {
                if let Some((task, attempt)) = event.task_id.zip(request) {
                    self.attempts.insert(task, attempt);
                    if let Some((number, role)) = task_order.zip(event.role) {
                        let attempt = turn.and_then(|id| self.turns.get(&id)).and_then(|turn| turn.payload["try"].as_i64());
                        self.failed_checks.insert(number, (role, attempt));
                    }
                }
            }
            "task_dispatched" => {
                if let Some((task, attempt)) = task_order.zip(event.payload["try"].as_i64())
                    && attempt > 1
                    && let Some((role, previous)) = self.failed_checks.remove(&task)
                    && previous.is_none_or(|previous| previous == attempt - 1) {
                    note = format!(" with the {}’s failure", role_name(role));
                }
                if let Some(instruction) = event.payload["reason"].as_str() {
                    event.text = instruction.to_owned();
                }
            }
            "handoff" => {
                self.hide_tool(speaker, &event.text);
                self.hide_superseded_messages(speaker);
                if matches!(event.text.as_str(), "crew_test" | "crew_review") && !args.is_null() {
                    for row in self.rows.iter_mut().rev().take_while(|row| row.event.parent_id == event.parent_id) {
                        if row.event.kind == "check_failed" {
                            row.hidden = true;
                            break;
                        }
                    }
                }
                match event.text.as_str() {
                    "crew_test" | "crew_review" => {
                        if (args["result"] == "fail" || args["verdict"] == "fail")
                            && let Some((number, role)) = task_order.zip(event.role) {
                            let attempt = turn.and_then(|id| self.turns.get(&id)).and_then(|turn| turn.payload["try"].as_i64());
                            self.failed_checks.insert(number, (role, attempt));
                        }
                    }
                    "crew_run" if args["role"] == "executor" => {
                        if let Some(dispatch) = self.rows.last_mut().filter(|row| matches!(row.event.kind.as_str(), "task_dispatched" | "planner_first")
                            && row.event.parent_id == event.parent_id)
                        {
                            dispatch.args = args;
                            return;
                        }
                        if let Some(task) = args["task"].as_i64().or(event.task_id)
                            && let Some(attempt) = self.attempts.get(&task)
                        {
                            note = format!("task {} back to the Executor (try {})", self.task_number(task), attempt + 1);
                        }
                    }
                    "crew_done" if !args.is_null() => {
                        let from = self.rows.iter().rposition(|row| row.speaker == speaker && !row.hidden
                            && row.event.kind != "message").map_or(0, |index| index + 1);
                        for row in self.rows[from..].iter_mut().filter(|row| row.speaker == speaker && !row.hidden) {
                            row.hidden = true;
                            if !repeats_report(&args, &row.event.text) {
                                append_detail(&mut note, row.event.text.trim());
                            }
                        }
                    }
                    "crew_done" | "crew_submit_plan" | "crew_answer" | "crew_ask_user" | "crew_task" | "crew_set_tasks" => return,
                    _ => {}
                }
            }
            _ => {}
        }

        if kind == "tool_start" && self.agent(speaker) == Some(AgentKind::Agy)
            && let Some(previous) = self.rows.last_mut().filter(|row| row.speaker == speaker && row.event.kind == "message")
        {
            previous.event.kind = "progress".into();
        }
        let parent_row = parent.map(|index| &self.rows[index]);
        let mut tool = match kind {
            "tool_start" | "snapshot_tool" | "subagent_start" => Some(Tool::new(&event)),
            _ => None,
        };
        let depth = parent_row.map_or(0, |row| row.depth + usize::from(row.sub.is_some())).min(8);
        let mut sub = parent_row.and_then(|row| row.sub.clone());
        let mut run = parent_row.and_then(|row| row.run);
        if let Some(tool) = &mut tool {
            let explicit = kind == "subagent_start";
            if explicit || tool.spawn {
                if explicit && tool.argument.is_empty() {
                    tool.argument = parent_row.and_then(|row| row.tool.as_ref())
                        .map_or_else(String::new, |parent| parent.argument.clone());
                }
                sub = Some(tool.name.clone());
                run = Some(self.rows.len());
            }
            if let Some(index) = parent_row.and_then(|row| row.run)
                && let Some(parent) = self.rows[index].tool.as_mut()
            {
                parent.calls += 1;
            }
            self.tools.insert(event.id, self.rows.len());
        }

        let is_message = kind == "message";
        let message_speaker = speaker;
        if matches!(kind, "accepted" | "paused" | "resumed" | "stopped" | "approvals" | "role_changed" | "plan"
            | "snapshot" | "task" | "continued" | "handback" | "undo" | "post_review" | "level" | "planner_first" | "branch_finished"
            | "review_start" | "memory_pass" | "memory_error" | "settings")
            || kind == "task_dispatched"
        {
            speaker = Speaker::Rule;
        }
        self.rows.push(ChatRow { event, speaker, depth, sub, run, tool, args, note, hidden: false });
        if is_message { self.hide_superseded_messages(message_speaker); }
    }

    pub(super) fn plan_context(&self, turn: i64, plan: i64) -> (Vec<(&'static str, &str)>, Vec<String>) {
        let mut context = Vec::new();
        let mut subagents = Vec::new();
        for row in self.rows.iter().take_while(|row| row.event.id < plan)
            .filter(|row| matches!(row.speaker, Speaker::Role(Role::Planner, Some(id), _) if id == turn))
        {
            let Some(tool) = &row.tool else { continue };
            let source = match tool.name.as_str() {
                "memory_query" => Some("memory"),
                "history_search" | "history_show" => Some("history"),
                _ => None,
            };
            if let Some(source) = source && tool.ok != Some(false) && !tool.result.trim().is_empty()
                && !tool.argument.trim().is_empty() {
                context.push((source, tool.argument.as_str()));
            }
            if row.run.is_some_and(|run| self.rows[run].event.id == row.event.id) {
                let mut summary = tool.name.clone();
                if !tool.argument.trim().is_empty() { summary.push_str(&format!(" · {}", tool.argument)); }
                summary.push_str(&format!(" · {} tool{}", tool.calls, if tool.calls == 1 { "" } else { "s" }));
                if let Some(tokens) = tool.tokens {
                    summary.push_str(&format!(" · {} tok", crate::usage::fmt_tokens(tokens.min(i64::MAX as u64) as i64)));
                }
                subagents.push(summary);
            }
        }
        (context, subagents)
    }

    /// The agent, model and effort of the Executor's last turn on a task.
    pub(super) fn ran_on(&self, task: i64) -> Option<String> {
        let turn = self.turns.values().filter(|turn| turn.role == Some(Role::Executor) && turn.task_id == Some(task)).max_by_key(|turn| turn.id)?;
        let agent = turn.payload["agent"].as_str().and_then(AgentKind::parse)?;
        let model = turn.payload["model"].as_str().unwrap_or_default();
        let model = self.names.get(&(agent, model.to_owned())).map_or(model, String::as_str);
        Some([agent.name(), model, turn.payload["effort"].as_str().unwrap_or_default()].into_iter()
            .filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" "))
    }

    fn hide_tool(&mut self, speaker: Speaker, name: &str) {
        if let Some(row) = self.rows.iter_mut().rev()
            .take_while(|row| row.speaker == speaker || row.speaker == Speaker::Rule
                || matches!(row.event.kind.as_str(), "answer" | "ask_user"))
            .find(|row| !row.hidden && row.tool.as_ref().is_some_and(|tool| tool.name == name))
        {
            row.hidden = true;
        }
    }

    /// When a turn has a final message immediately following an earlier message (ignoring hidden
    /// rows such as internal `crew_run` handoffs), keep only the final reply visible.
    fn hide_superseded_messages(&mut self, speaker: Speaker) {
        if !matches!(speaker, Speaker::Role(_, Some(_), _)) { return; }
        let mut seen_message = false;
        for row in self.rows.iter_mut().rev()
            .take_while(|row| row.speaker == speaker || row.speaker == Speaker::Rule
                || matches!(row.event.kind.as_str(), "answer" | "ask_user"))
        {
            if row.speaker != speaker || row.hidden { continue; }
            if row.event.kind == "message" {
                if seen_message {
                    row.hidden = true;
                } else {
                    seen_message = true;
                }
            } else {
                seen_message = false;
            }
        }
    }

    fn task_number(&self, id: i64) -> i64 {
        self.task_numbers.get(&id).copied().unwrap_or(id)
    }

    fn agent(&self, speaker: Speaker) -> Option<AgentKind> {
        let Speaker::Role(role, turn, _) = speaker else { return None };
        turn.and_then(|id| self.turns.get(&id)).and_then(|event| event.payload["agent"].as_str())
            .and_then(AgentKind::parse).or_else(|| self.roles.get(&role).and_then(|details| details.agent))
    }

    fn visible(&self) -> impl DoubleEndedIterator<Item = &ChatRow> {
        self.rows.iter().filter(|row| !row.hidden && match &self.filter {
            Filter::All => true,
            Filter::Role(role) => row.event.role == Some(*role)
                || matches!(row.speaker, Speaker::Role(speaker, ..) if speaker == *role),
            Filter::Subagent(name) => row.sub.as_ref() == Some(name),
        })
    }

    pub fn label(&self) -> String {
        match &self.filter {
            Filter::All => "1 Chat".into(),
            Filter::Role(role) => format!("1 Chat ({})", role_name(*role)),
            Filter::Subagent(name) => format!("1 Chat (▸ {name})"),
        }
    }

    /// The next filter: all, each role, each subagent seen so far, all.
    fn next_filter(&self) -> Filter {
        let mut names = self.rows.iter().filter_map(|row| row.sub.clone()).collect::<Vec<_>>();
        names.sort();
        names.dedup();
        match &self.filter {
            Filter::All => Filter::Role(Role::Coordinator),
            Filter::Role(role) => match Role::ALL.iter().position(|candidate| candidate == role).and_then(|i| Role::ALL.get(i + 1)) {
                Some(next) => Filter::Role(*next),
                None => names.into_iter().next().map_or(Filter::All, Filter::Subagent),
            },
            Filter::Subagent(name) => names.into_iter().find(|candidate| candidate > name).map_or(Filter::All, Filter::Subagent),
        }
    }

    pub fn key(&mut self, ctx: &Ctx, sid: &str, key: KeyCode) -> Result<()> {
        match key {
            KeyCode::Char('f') => {
                self.invalidate();
                self.filter = self.next_filter();
                self.selected = None;
                self.expanded = None;
                self.view.get_mut().pinned = false;
            }
            KeyCode::Up | KeyCode::PageUp | KeyCode::Down | KeyCode::PageDown | KeyCode::Home | KeyCode::End => self.scroll(key),
            KeyCode::Enter => self.toggle(ctx, sid)?,
            _ => {}
        }
        Ok(())
    }

    pub(super) fn toggle_expand_all(&mut self) {
        self.invalidate();
        self.expand_all = !self.expand_all;
        if !self.expand_all {
            self.open_groups.clear();
            self.closed_steps.clear();
            self.expanded = None;
        }
    }

    pub(super) fn wheel(&mut self, up: bool) {
        for _ in 0..3 { self.scroll_line(up); }
    }

    pub(super) fn scroll_line(&mut self, up: bool) {
        let view = self.view.get_mut();
        let bottom = view.end.saturating_sub(view.height);
        view.top = if up { view.top.saturating_sub(1) } else { (view.top + 1).min(bottom) };
        view.pinned = view.top < bottom;
    }

    pub(super) fn activate(&mut self, ctx: &Ctx, sid: &str, key: ChatKey) -> Result<()> {
        self.selected = Some(key);
        self.toggle(ctx, sid)
    }

    fn toggle(&mut self, ctx: &Ctx, sid: &str) -> Result<()> {
        let view = self.view.get_mut();
        let mut stops = view.rows.iter().filter(|row| row.stop && (view.top..view.top + view.height).contains(&row.start));
        let key = self.selected.filter(|key| stops.clone().any(|row| row.key == *key))
            .or_else(|| stops.next_back().map(|row| row.key));
        let Some(key) = key else { return Ok(()) };
        match key {
            ChatKey::Header(id) => {
                let turn = self.rows.iter().find(|row| row.event.id == id).map_or(id, ChatRow::turn_id);
                if !self.folded.remove(&turn) { self.folded.insert(turn); }
            }
            ChatKey::Group(id) if !self.expand_all => {
                if !self.open_groups.remove(&id) { self.open_groups.insert(id); }
            }
            ChatKey::Group(_) => {
                if !self.closed_steps.remove(&key) { self.closed_steps.insert(key); }
            }
            ChatKey::Row(id) => {
                let Some(row) = self.rows.iter().find(|row| row.event.id == id) else { return Ok(()) };
                if self.expand_all && row.activity().is_some() {
                    if !self.closed_steps.remove(&key) { self.closed_steps.insert(key); }
                } else if self.expanded.as_ref().is_some_and(|(open, _)| *open == id) {
                    self.expanded = None;
                } else {
                    self.expanded = Some((id, self.full_text(ctx, sid, row)?));
                }
            }
        }
        self.invalidate();
        self.selected = Some(key);
        self.view.get_mut().pinned = true;
        Ok(())
    }

    /// Move to a stop only when reaching it requires at most one new line.
    fn scroll(&mut self, key: KeyCode) {
        let view = self.view.get_mut();
        if view.height == 0 || view.rows.is_empty() { return; }
        let bottom = view.end.saturating_sub(view.height);
        let stops = || view.rows.iter().filter(|row| row.stop);
        let top = view.top;
        let edge = top + view.height;
        match key {
            KeyCode::Home | KeyCode::End | KeyCode::PageUp | KeyCode::PageDown => {
                view.top = match key {
                    KeyCode::Home => 0,
                    KeyCode::PageUp => top.saturating_sub(view.height),
                    KeyCode::PageDown => (top + view.height).min(bottom),
                    _ => bottom,
                };
                view.pinned = matches!(key, KeyCode::Home | KeyCode::PageUp) || view.top < bottom;
                let visible = stops().filter(|row| (view.top..view.top + view.height).contains(&row.start));
                self.selected = if !view.pinned { None }
                    else if matches!(key, KeyCode::Home | KeyCode::PageUp) { visible.map(|row| row.key).next() }
                    else { visible.map(|row| row.key).next_back() };
            }
            KeyCode::Up | KeyCode::Down => {
                let current = stops().find(|row| Some(row.key) == self.selected).map(|row| row.start);
                let up = key == KeyCode::Up;
                // The end is the end: without a stop in view to go on from, Down never starts again at the top.
                if !up && top == bottom && !current.is_some_and(|line| (top..edge).contains(&line)) {
                    view.pinned = false;
                    return;
                }
                let next = if up {
                    let before = current.filter(|line| (top..edge).contains(line)).unwrap_or(edge);
                    stops().rfind(|row| row.start < before && row.start >= top.saturating_sub(1))
                } else {
                    let from = current.filter(|line| (top..edge).contains(line)).map_or(top, |line| line + 1);
                    stops().find(|row| (from..=edge).contains(&row.start))
                };
                view.pinned = true;
                if let Some(row) = next {
                    self.selected = Some(row.key);
                    if row.start < top { view.top = top - 1; }
                    if row.start == edge { view.top = (top + 1).min(bottom); }
                } else if up {
                    view.top = top.saturating_sub(1);
                } else {
                    view.top = (top + 1).min(bottom);
                    if view.top == bottom { view.pinned = false; }
                }
            }
            _ => {}
        }
    }

    fn full_text(&self, ctx: &Ctx, sid: &str, row: &ChatRow) -> Result<String> {
        let event = &row.event;
        let turn = match row.speaker {
            Speaker::Role(_, id, _) => id.and_then(|id| self.turns.get(&id)),
            _ => None,
        };
        let turn_key = turn.and_then(|turn| turn.payload["turn_key"].as_str());
        if let Some(tool) = &row.tool {
            // Legacy rows may have a shorter copy than the searchable role transcript.
            if (event.text.len() >= 3_997 && event.text.ends_with('…') || tool.result_clipped)
                && let (Some(key), Some(role), Some(call)) = (turn_key, event.role, event.payload["id"].as_str())
            {
                let prefix = format!("{key}:%");
                let transcript: Option<(Option<String>, Option<String>)> = ctx.store.conn.query_row(
                    "SELECT i.tool_input,i.tool_output FROM crew_roles r JOIN segments g ON g.session_id=r.role_session_id
                     JOIN items i ON i.segment_id=g.id WHERE r.session_id=?1 AND r.role=?2
                     AND i.kind='tool' AND i.source_ref LIKE ?3 AND i.tool_call_id=?4 ORDER BY i.ord DESC LIMIT 1",
                    params![sid, role.to_string(), prefix, call], |r| Ok((r.get(0)?, r.get(1)?)),
                ).optional()?;
                if let Some((input, output)) = transcript {
                    let recovered = input.filter(|input| input.len() > event.text.len()).map(|text| {
                        let event = Event { text, ..event.clone() };
                        Tool::new(&event)
                    });
                    let output = output.filter(|text| tool.result_clipped && !text.ends_with('…'))
                        .map(|text| result_text(&text, &parse_json(&text)));
                    return Ok(tool.expanded_with(recovered.as_ref(), output.as_deref()));
                }
            }
            return Ok(tool.expanded());
        }
        if event.kind == "memory_pass" { return Ok(row.note.clone()); }
        if row.speaker == Speaker::Rule { return Ok(self.rule_text(row)); }
        if event.kind == "permission" {
            return Ok(permission_description(&event.text));
        }
        let mut detail = event.text.clone();
        if matches!(event.kind.as_str(), "handoff" | "task_dispatched") && !row.args.is_null() {
            detail.push_str(&format!("\n{}", readable(&row.args, false)));
        }
        Ok(detail)
    }

    pub(super) fn tracker_changed(&mut self) {
        self.tracker = None;
    }

    pub(super) fn invalidate(&mut self) {
        self.view.get_mut().width = 0;
    }

    pub fn draw(&self, frame: &mut Frame, area: Rect, panel: bool) {
        let height = usize::from(area.height);
        let width = usize::from(area.width).max(1);
        let mut view = self.view.borrow_mut();
        if width == view.width && height == view.height {
            self.draw_visible(frame, area, panel, &view);
            return;
        }
        let rows: Vec<_> = self.visible().collect();
        if rows.is_empty() {
            *view = View::default();
            let text = if self.filter == Filter::All { "Send a message to start." } else { "No messages for this filter." };
            frame.render_widget(Paragraph::new(text), area);
            return;
        }
        let ordered = verdict_order(&rows).into_iter().map(|index| rows[index]).collect::<Vec<_>>();
        let mut layout = Vec::new();
        let mut document = Document::default();
        let mut lines = Vec::new();
        let mut headers = BTreeSet::new();
        for block in ordered.chunk_by(|a, b| a.speaker == b.speaker && a.speaker != Speaker::You) {
            let first = block[0];
            let speaker = first.speaker;
            if speaker == Speaker::You {
                let start = lines.len();
                user_prompt(&mut lines, &mut document, &first.event.text, width, height);
                layout.push(ViewRow { key: ChatKey::Row(first.event.id), start, end: lines.len(), stop: false });
                continue;
            }
            let role = matches!(speaker, Speaker::Role(..));
            let card = role && width >= 4;
            let color = self.agent(speaker).map_or_else(theme::line, theme::agent);
            let inner = width - usize::from(card) * 2;
            let turn = first.turn_id();
            let folded = role && self.folded.contains(&turn);
            let first_header = speaker != Speaker::Rule && headers.insert(turn);
            if folded && !first_header { continue; }
            if speaker != Speaker::Rule {
                let key = ChatKey::Header(if first_header { turn } else { first.event.id });
                let summary = folded.then(|| {
                    if matches!(speaker, Speaker::Role(_, Some(_), _)) {
                        self.fold_summary(ordered.iter().copied().filter(|row| row.turn_id() == turn), inner)
                    } else {
                        self.fold_summary(block.iter().copied(), inner)
                    }
                });
                let mut header = self.header(first, inner, summary);
                if card {
                    header.spans.insert(0, Span::styled("╭", color));
                    header.spans.push(Span::styled("╮", color));
                    // Fill the top border between title and clock.
                    for span in &mut header.spans {
                        if span.content.len() >= 2 && span.content.bytes().all(|byte| byte == b' ') {
                            span.content = format!(" {} ", "─".repeat(span.content.len() - 2)).into();
                            span.style = color;
                        }
                    }
                }
                if role {
                    header.spans.insert(usize::from(card), Span::raw(if folded { "▸ " } else { "▾ " }));
                }
                layout.push(ViewRow { key, start: lines.len(), end: lines.len() + 1, stop: role });
                document.skip();
                lines.push(header);
            }
            if folded { continue; }
            let body_start = lines.len();
            for run in block.chunk_by(|a, b| role && a.activity().is_some() && b.activity().is_some()) {
                if run.len() > 1 {
                    let id = run[0].event.id;
                    let key = ChatKey::Group(id);
                    let open = (self.expand_all || self.open_groups.contains(&id)) && !self.closed_steps.contains(&key);
                    if let Some(line) = activity_summary(run, open, inner) {
                        layout.push(ViewRow { key, start: lines.len(), end: lines.len() + 1, stop: true });
                        document.skip();
                        lines.push(line);
                        if !open { continue; }
                    }
                }
                for row in run {
                    let start = lines.len();
                    let (body, stop) = self.row_lines(row, inner);
                    document.extend(&body, isize::from(card));
                    lines.extend(body);
                    if lines.len() > start {
                        layout.push(ViewRow { key: ChatKey::Row(row.event.id), start, end: lines.len(), stop });
                    }
                }
            }
            if card {
                for line in &mut lines[body_start..] {
                    let pad = inner.saturating_sub(line.width());
                    line.spans.insert(0, Span::styled("│", color));
                    line.spans.push(Span::styled(format!("{}│", " ".repeat(pad)), color));
                }
            }
            if card && height > 3 {
                document.skip();
                lines.push(Line::styled(format!("╰{}╯", "─".repeat(inner)), color));
            }
        }

        let bottom = lines.len().saturating_sub(height);
        let top = view.top;
        let after_top = view.rows.partition_point(|row| row.start <= top);
        view.top = if !view.pinned {
            bottom
        } else {
            let at_top = after_top.checked_sub(1).and_then(|i| view.rows.get(i));
            let find = |old: &ViewRow| layout.iter().find(|row| row.key == old.key);
            if let Some((old, new)) = at_top.and_then(|old| find(old).map(|new| (old, new))) {
                let offset = top - old.start;
                let limit = if top < old.end { new.end - new.start - 1 } else { offset };
                (new.start + offset.min(limit)).min(bottom)
            } else if let Some((old, new)) = view.rows[after_top..].iter().find_map(|old| find(old).map(|new| (old, new))) {
                new.start.saturating_sub(old.start - top).min(bottom)
            } else {
                top.min(bottom)
            }
        };
        view.rows = layout;
        view.end = lines.len();
        view.height = height;
        view.width = width;
        view.document = document.into();
        view.lines = lines;
        self.draw_visible(frame, area, panel, &view);
    }

    fn draw_visible(&self, frame: &mut Frame, area: Rect, panel: bool, view: &View) {
        use super::{console::Pointer, mouse::{self, Target}};
        selection::register(Region::Chat, area, view.top, view.document.clone());
        let first = view.rows.partition_point(|row| row.start < view.top);
        for row in view.rows[first..].iter().take_while(|r| r.start < view.top + view.height).filter(|r| r.stop) {
            mouse::hit(mouse::row(area, row.start - view.top), Target::Console(Pointer::Chat(row.key)));
        }
        let mut lines = view.lines[view.top..].iter().take(view.height).cloned().collect::<Vec<_>>();
        if panel && let Some(selected) = self.selected
            && let Some(row) = view.rows.iter().find(|row| row.stop && row.key == selected)
            && let Some(line) = row.start.checked_sub(view.top).and_then(|i| lines.get_mut(i))
        {
            line.style = line.style.patch(theme::selected());
            for span in &mut line.spans { span.style = theme::on_selected(span.style); }
        }
        frame.render_widget(Paragraph::new(lines), area);
    }

    fn fold_summary<'a>(&self, block: impl Iterator<Item = &'a ChatRow>, width: usize) -> String {
        let mut tools = 0;
        let mut result = None;
        let mut report = None;
        let mut prose = None;
        for row in block {
            if let Some(tool) = &row.tool {
                tools += 1;
                if let Some((tail, _)) = tool.result_tail(width) { result = Some(tail); }
            } else if row.event.kind == "handoff" && row.event.text == "crew_done" {
                report = row.args["summary"].as_str().map(one_line);
            } else if matches!(row.event.kind.as_str(), "handoff" | "check_failed") {
                report = self.handoff(row, None, width).first().map(|line| {
                    line.spans.iter().map(|span| span.content.as_ref()).collect::<String>().trim().to_owned()
                });
            } else if matches!(row.event.kind.as_str(), "message" | "answer") {
                prose = Some(one_line(&row.event.text));
            } else if matches!(row.event.kind.as_str(), "question" | "ask_user") {
                prose = Some(format!("asked: {}", one_line(&row.event.text)));
            } else if row.event.kind == "thinking" && prose.is_none() {
                prose = Some("thinking".into());
            }
        }
        let summary = report.or(prose).or(result).unwrap_or_default();
        if tools == 0 { return summary; }
        let count = format!("{tools} {}", if tools == 1 { "tool" } else { "tools" });
        if summary.is_empty() { count } else { format!("{count} · {summary}") }
    }

    fn header(&self, row: &ChatRow, width: usize, folded: Option<String>) -> Line<'static> {
        let role_header = matches!(row.speaker, Speaker::Role(..));
        let width = width.saturating_sub(usize::from(role_header) * 2);
        let (name, note, ts) = match row.speaker {
            Speaker::You => ("You", row.note.clone(), row.event.ts),
            Speaker::Role(role, id, task) => {
                let turn = id.and_then(|id| self.turns.get(&id));
                let payload = turn.map_or(&Value::Null, |event| &event.payload);
                let fallback = self.roles.get(&role);
                let task = task.filter(|_| role != Role::Coordinator).map(|task| {
                    let number = payload["task_ord"].as_i64().unwrap_or_else(|| self.task_number(task));
                    let attempt = payload["try"].as_i64();
                    match attempt.filter(|attempt| *attempt > 1) {
                        Some(attempt) => format!("task {number}, try {attempt}"),
                        None => format!("task {number}"),
                    }
                });
                let model = payload["model"].as_str().or_else(|| fallback.and_then(|role| role.model.as_deref()));
                let resolved = self.agent(row.speaker).zip(model)
                    .and_then(|(agent, model)| self.names.get(&(agent, model.to_owned())));
                let model = resolved.map(String::as_str).or(model);
                let effort = payload["effort"].as_str().or_else(|| fallback.and_then(|role| role.effort.as_deref()));
                let wide = [model, effort, task.as_deref()].into_iter().flatten().filter(|part| !part.is_empty())
                    .collect::<Vec<_>>().join(" · ");
                let metadata = if width >= HEADER_DETAILS_WIDTH && display_width(&wide) + role_name(role).len() + 8 <= width {
                    wide
                } else {
                    task.unwrap_or_default()
                };
                (role_name(role), metadata, turn.map_or(row.event.ts, |event| event.ts))
            }
            _ => ("Crew", String::new(), row.event.ts),
        };
        let note = folded.unwrap_or(note);
        let clock = clock(ts);
        let mut spans = vec![Span::styled(fit(name, width.saturating_sub(clock.len() + 1)), theme::bold())];
        let available = width.saturating_sub(span_width(&spans) + clock.len() + 3);
        if !note.is_empty() && available > 0 {
            spans.push(Span::styled(format!("  {}", fit(&note, available)), theme::dim()));
        }
        right_aligned(spans, &clock, width)
    }

    fn row_lines(&self, row: &ChatRow, width: usize) -> (Vec<Line<'static>>, bool) {
        let event = &row.event;
        let kind = event.kind.as_str();
        let key = ChatKey::Row(event.id);
        let detail = self.expanded.as_ref().filter(|(id, _)| *id == event.id).map(|(_, text)| text.as_str());
        if row.speaker == Speaker::Rule {
            let caption = self.rule_text(row);
            let memory = kind == "memory_pass";
            let stop = if memory { !row.note.is_empty() } else { display_width(&one_line(&caption)) > width.saturating_sub(9) };
            let mut lines = vec![rule_line(&caption, width, stop, detail.is_some())];
            if let Some(text) = detail { lines.extend(wrapped(if memory { &row.note } else { text }, "  ", width)); }
            return (lines, stop);
        }
        let open = (detail.is_some() || self.expand_all) && !self.closed_steps.contains(&key);
        if let Some(tool) = &row.tool {
            let stop = tool.has_detail();
            let mut lines = self.tool_lines(row, tool, width, stop, open);
            if open && stop {
                let live;
                let output = if let Some(text) = detail { text } else {
                    live = tool.expanded();
                    &live
                };
                lines.extend(wrapped(output, "    ", width));
            }
            return (lines, stop);
        }
        let mut stop = false;
        let lines = match kind {
            "handoff" if event.text == "crew_done" => {
                let mut report = executor_report(&row.args);
                append_detail(&mut report, &row.note);
                super::markdown::render(&report, "  ", width, theme::plain())
            }
            "thinking" | "progress" => {
                stop = true;
                let mut caption = format!("  {} {kind}", disclosure(true, open));
                if !open { caption.push_str(&format!(" · {}", one_line(event.text.trim()))); }
                let mut lines = vec![Line::styled(fit(&caption, width), theme::dim())];
                if open { lines.extend(wrapped(event.text.trim(), "    ", width)); }
                lines
            }
            "handoff" | "check_failed" => {
                stop = kind == "handoff" && !row.args.is_null()
                    && !matches!(event.text.as_str(), "crew_test" | "crew_review");
                let mut lines = self.handoff(row, detail, width);
                if stop && let Some(line) = lines.first_mut() {
                    line.spans[0] = Span::styled(format!("{} ", disclosure(true, detail.is_some())), theme::accent());
                }
                lines
            }
            "question" => marked("?", theme::warn(), &format!("asks: {}", event.text), "crew_ask", width),
            "ask_user" if !row.note.is_empty() =>
                marked("↳ Coordinator:", self.coordinator_style(),
                    event.payload["reason"].as_str().filter(|reason| !reason.is_empty() && *reason != event.text)
                        .or_else(|| (!event.text.is_empty() && event.text.ends_with("asking you")).then_some(event.text.as_str()))
                        .unwrap_or("asking you"), &row.note, width),
            "ask_user" => marked("?", theme::warn(), &format!("asks: {}", event.text), "crew_ask_user", width),
            "answer" if event.payload["answered_by"] == "coordinator" =>
                marked("↳ Coordinator:", self.coordinator_style(), &event.text, &row.note, width),
            "permission" => {
                let description = permission_description(&event.text);
                let first = one_line(description.lines().next().unwrap_or(&description));
                let single_width = display_width(&format!("  ! approval: {description}  approvals: ask"));
                if description.contains('\n') || single_width > width {
                    stop = true;
                    let marker = disclosure(true, open);
                    let mut spans = vec![
                        Span::styled(format!("  {marker} "), theme::accent()),
                        Span::styled("! ", theme::warn()),
                    ];
                    let right = "approvals: ask";
                    let room = width.saturating_sub(span_width(&spans) + display_width(right) + 2);
                    spans.push(Span::raw(fit(&format!("approval: {first}"), room)));
                    let mut lines = vec![if room > 0 {
                        let mut line = spans;
                        let used = span_width(&line);
                        if width > used + display_width(right) + 1 {
                            line.push(Span::raw("  "));
                            line.push(Span::styled(right, theme::dim()));
                        }
                        Line::from(line)
                    } else {
                        Line::styled(fit(&format!("  {marker} ! approval: {first}"), width), theme::warn())
                    }];
                    if open {
                        lines.extend(wrapped(&description, "    ", width));
                    }
                    lines
                } else {
                    marked("!", theme::warn(), &format!("approval: {description}"), "approvals: ask", width)
                }
            }
            "permission_remembered" | "permission_bypassed" | "permission_denied" => {
                let denied = kind == "permission_denied";
                let (mark, style) = verdict_style(!denied);
                let label = if denied { "denied: " } else { "" };
                if event.text.contains('\n') || 4 + label.len() + display_width(&event.text) > width {
                    stop = true;
                    let first = one_line(event.text.lines().next().unwrap_or(&event.text));
                    let marker = disclosure(true, open);
                    let mut lines = vec![Line::from(vec![
                        Span::styled(format!("  {marker} "), theme::accent()),
                        Span::styled(format!("{mark} "), style),
                        Span::raw(fit(&format!("{label}{first}"), width.saturating_sub(6))),
                    ])];
                    if open { lines.extend(wrapped(&event.text, "    ", width)); }
                    lines
                } else {
                    marked(mark, style, &format!("{label}{}", event.text), "", width)
                }
            }
            "permission_answer" => {
                let allowed = event.text.eq_ignore_ascii_case("allowed");
                let (mark, style) = verdict_style(allowed);
                marked(mark, style, &format!("{} by you · {}", event.text.to_lowercase(), clock(event.ts)), "", width)
            }
            "rate_limit" => marked("⏸", theme::warn(), &format!("paused: {}", event.text), "", width),
            "message" => super::markdown::render(detail.unwrap_or(&event.text), "  ", width, theme::plain()),
            _ => {
                let mut text = wrapped(detail.unwrap_or(&event.text), "  ", width);
                stop = detail.is_some() || text.len() > FOLD + 1;
                if stop && let Some(line) = text.first_mut() {
                    line.spans[0] = Span::styled(format!("{} ", disclosure(true, detail.is_some())), theme::accent());
                }
                if stop && detail.is_none() {
                    let more = text.len() - FOLD;
                    text.truncate(FOLD);
                    text.push(Line::styled(fit(&format!("  … {more} more lines"), width), theme::dim()));
                }
                text
            }
        };
        (lines, stop)
    }

    fn coordinator_style(&self) -> Style {
        self.roles.get(&Role::Coordinator).and_then(|role| role.agent)
            .map_or_else(theme::bold, |agent| theme::agent(agent).patch(theme::bold()))
    }

    fn handoff(&self, row: &ChatRow, detail: Option<&str>, width: usize) -> Vec<Line<'static>> {
        let event = &row.event;
        if matches!(event.text.as_str(), "crew_test" | "crew_review") || event.kind == "check_failed" {
            let old = parse_json(&event.text);
            let args = if row.args.is_null() { &old } else { &row.args };
            let tester = event.text == "crew_test" || event.role == Some(Role::Tester);
            let passed = if tester { args["result"] == "pass" }
                else { args["verdict"] == "pass" || args["verdict"] == "accept" };
            let label = match (tester, passed) {
                (true, true) => "pass", (true, false) => "fail",
                (false, true) => "accept", (false, false) => "revise",
            };
            let mut evidence = ["evidence", "findings", "failures"].iter()
                .filter_map(|key| args.get(key)).map(|value| readable(value, false))
                .filter(|text| !text.is_empty()).collect::<Vec<_>>().join("\n");
            if event.kind == "check_failed" && args.is_null() { evidence = event.text.clone(); }
            let (mark, style) = verdict_style(passed);
            if evidence.is_empty() { return marked(mark, style, label, "", width); }
            if evidence.contains('\n') {
                let mut lines = marked(mark, style, &format!("{label}:"), "", width);
                lines.extend(super::markdown::render(&evidence, "    ", width, theme::plain()));
                return lines;
            }
            let mut spans = vec![Span::styled(format!("{mark} "), style), Span::raw(format!("{label}: "))];
            spans.extend(super::markdown::inline(&evidence, theme::plain()));
            let mut lines = ui::wrap_line(&Line::from(spans), width.saturating_sub(2));
            for line in &mut lines { line.spans.insert(0, Span::raw("  ")); }
            return lines;
        }
        let label = if row.args["role"] == "planner" && event.text == "crew_run" {
            row.args["instruction"].as_str().filter(|text| !text.is_empty())
                .map_or_else(|| "routed: plan first".into(), |text| format!("routed: plan first · {text}"))
        } else if !row.note.is_empty() {
            row.note.clone()
        } else if let Some(role) = row.args["role"].as_str() {
            format!("{} {role}", event.text)
        } else {
            event.text.clone()
        };
        let mut lines = marked(if row.note.is_empty() { "→" } else { "↩" }, theme::dim(), &label, "", width);
        if let Some(detail) = detail {
            lines.extend(wrapped(detail, "    ", width));
        }
        lines
    }

    fn rule_text(&self, row: &ChatRow) -> String {
        let event = &row.event;
        let payload = &event.payload;
        let task = payload["task_ord"].as_i64().or_else(|| event.task_id.map(|task| self.task_number(task)));
        match event.kind.as_str() {
            "accepted" if let Some(task) = task => {
                let mut segments = vec![format!("task {task} accepted")];
                if payload["snapshot"] == true {
                    segments.push(format!("snapshot t{task}-after"));
                }
                if let Some(files) = payload["files"].as_i64().or_else(|| payload.as_i64()).filter(|count| *count > 0) {
                    let summary = payload["stat"].as_str().unwrap_or_default();
                    let counts = [("insertion", "+"), ("deletion", "−")].into_iter()
                        .filter_map(|(kind, sign)| git_stat_count(summary, kind).map(|count| format!("{sign}{count}")))
                        .collect::<Vec<_>>().join(" ");
                    segments.push(format!("{files} {}{}", if files == 1 { "file" } else { "files" },
                        if counts.is_empty() { counts } else { format!(" {counts}") }));
                }
                if payload["all_done"] == true {
                    segments.push("all tasks done".into());
                }
                segments.join(" · ")
            }
            "task_dispatched" if let Some(task) = task => {
                let snapshot = if payload["snapshot"] == true { format!("snapshot t{task}-before · ") } else { String::new() };
                let mut label = if let Some(attempt) = payload["try"].as_i64().filter(|attempt| *attempt > 1) {
                    format!("↩ task {task} back to the Executor (try {attempt}){}", row.note)
                } else { format!("{snapshot}task {task} to Executor") };
                if let Some(level) = payload["level"].as_str() { label.push_str(&format!(" · {level}")); }
                if let Some(reason) = payload["reason"].as_str().or_else(|| row.args["instruction"].as_str())
                    .filter(|text| !text.is_empty()) {
                    label.push_str(&format!(" · {reason}"));
                }
                label
            }
            "level" | "planner_first" => {
                let reason = row.args["instruction"].as_str().filter(|text| !text.is_empty());
                format!("{}{}", event.text, reason.map_or_else(String::new, |reason| format!(" · {reason}")))
            }
            "memory_note" => format!("memory · {}", event.text),
            "plan" => row.note.clone(),
            "memory_pass" => {
                let summary = if row.note.is_empty() { "running" } else { row.event.text.as_str() };
                let summary = summary.strip_prefix("memory:").unwrap_or(summary).trim();
                let mut chars = summary.chars();
                let first = chars.next().into_iter().flat_map(char::to_lowercase).collect::<String>();
                format!("memory: {first}{}", chars.as_str())
            }
            "role_changed" if let Some(role) = payload["role"].as_str().and_then(|role| role.parse::<Role>().ok()) => {
                let config = &payload["config"];
                if let Some(agent) = config["agent"].as_str().and_then(AgentKind::parse) {
                    let details = [config["model"].as_str(), config["effort"].as_str()].into_iter().flatten()
                        .filter(|value| !value.is_empty()).collect::<Vec<_>>().join(" · ");
                    format!("{} → {} {details}, from its next turn", role_name(role), agent.name())
                } else if payload.get("config").is_some() {
                    format!("{} off", role_name(role))
                } else {
                    event.text.clone()
                }
            }
            "approvals" if let (Some(from), Some(to)) = (payload["from"].as_str(), payload["to"].as_str()) =>
                format!("approvals {from} → {to} by you · from each role’s next turn"),
            _ => event.text.clone(),
        }
    }

    fn tool_lines(&self, row: &ChatRow, tool: &Tool, width: usize, stop: bool, open: bool) -> Vec<Line<'static>> {
        let indent = "  ".repeat(row.depth.min(width.saturating_sub(12) / 2) + 1);
        let marker = disclosure(stop, open);
        if row.run.is_some_and(|run| self.rows[run].event.id == row.event.id) {
            let mut stats = format!("{} tool{}", tool.calls, if tool.calls == 1 { "" } else { "s" });
            if let Some(tokens) = tool.tokens {
                stats.push_str(&format!(" · {} tok", crate::usage::fmt_tokens(tokens.min(i64::MAX as u64) as i64)));
            }
            if tool.finished {
                let (mark, _) = verdict_style(tool.ok != Some(false));
                stats = format!("{mark} {stats}");
            }
            let left = width.saturating_sub(display_width(&stats) + 1);
            let mut spans = vec![Span::styled(format!("{indent}{marker} "), theme::accent()),
                Span::styled(fit(&tool.name, left.saturating_sub(indent.len() + 2)), theme::brand())];
            let room = left.saturating_sub(span_width(&spans));
            spans.push(Span::styled(fit(&format!("  subagent {}", tool.argument), room), theme::dim()));
            return vec![right_aligned(spans, &stats, width)];
        }
        if !tool.files.is_empty() {
            return tool.files.iter().enumerate().flat_map(|(index, file)| {
                let path = self.display_path(&file.path);
                let mut counts = Vec::new();
                if file.counted && (file.added > 0 || file.removed == 0) {
                    counts.push(Span::styled(format!("+{}", file.added), theme::ok()));
                }
                if file.counted && file.removed > 0 {
                    if !counts.is_empty() { counts.push(Span::raw(" ")); }
                    counts.push(Span::styled(format!("−{}", file.removed), theme::err()));
                }
                if tool.finished && index + 1 == tool.files.len() {
                    if !counts.is_empty() { counts.push(Span::raw("  ")); }
                    let (result, style) = tool.status();
                    counts.push(Span::styled(result, style));
                }
                let mut line = tool_line(&indent, marker, &tool.name, &path, counts, width);
                let absolute = if let Some(relative) = file.path.strip_prefix("~/") { self.home.join(relative) }
                    else { self.cwd.join(&file.path) };
                let tracked = row.event.task_id.or(match row.speaker {
                    Speaker::Role(_, _, task) => task,
                    _ => None,
                }).is_some_and(|task| self.tracker.as_ref().is_some_and(|tracker| {
                    let tracker = tracker.task_tracker(task);
                    tracker.mode == crate::crew::model::Changes::Snapshots && !absolute.starts_with(&tracker.cwd)
                        && tracker.tasks.get(&task).is_some_and(|change| change.edited.contains(&absolute))
                        && tracker.has_preimage(task, &absolute)
                }));
                if tracked {
                    let note = "outside the repo · tracked by snapshots";
                    let used = line.width();
                    if used + display_width(note) + 3 <= width {
                        line.spans.push(Span::styled(format!("   {note}"), theme::dim()));
                    } else {
                        let mut lines = vec![line];
                        lines.extend(wrapped(note, &indent, width).into_iter().map(|line| line.style(theme::dim())));
                        return lines;
                    }
                }
                vec![line]
            }).collect();
        }
        let tail = tool.result_tail(width).into_iter().map(|(text, style)| Span::styled(text, style)).collect();
        vec![tool_line(&indent, marker, &tool.name, &tool.argument, tail, width)]
    }

    fn display_path(&self, path: &str) -> String {
        let path = Path::new(path);
        if !self.cwd.as_os_str().is_empty() && let Ok(relative) = path.strip_prefix(&self.cwd) {
            return relative.display().to_string();
        }
        if !self.home.as_os_str().is_empty() && let Ok(relative) = path.strip_prefix(&self.home) {
            return format!("~/{}", relative.display());
        }
        path.display().to_string()
    }
}

impl Tool {
    fn new(event: &Event) -> Self {
        let (name, input) = if event.kind == "snapshot_tool" {
            event.text.split_once(": ").unwrap_or(("Tool", &event.text))
        } else {
            (event.payload["name"].as_str().unwrap_or("Tool"), event.text.as_str())
        };
        let mut tool = Self {
            name: short_name(name).into(),
            frag_search: matches!(name, "mcp__frag__history_search" | "mcp__frag__memory_query"),
            ..Self::default()
        };
        let value = parse_json(input);
        match tool.name.as_str() {
            "exec_command" if !looks_like_json(input) => {
                tool.detail = shell_command(input);
                tool.argument = tool.detail.clone();
            }
            "apply_patch" => {
                let files = event.payload["files"].as_array().or_else(|| value.as_array()).or_else(|| value["changes"].as_array());
                tool.files = files.into_iter().flatten().filter_map(PatchFile::from_value).collect();
                tool.detail = if looks_like_json(input) { String::new() } else { input.to_owned() };
                tool.argument = tool.detail.clone();
            }
            "Agent" | "Task" if value["subagent_type"].is_string() || value["description"].is_string() => {
                tool.spawn = true;
                tool.name = value["subagent_type"].as_str().unwrap_or("Agent").into();
                tool.argument = value["description"].as_str().or_else(|| value["prompt"].as_str()).unwrap_or_default().into();
                tool.detail = readable(&value, false);
            }
            _ => {
                tool.argument = tool_argument(&tool.name, input, &value);
                tool.detail = readable_input(input, false);
            }
        }
        tool.detail = if tool.detail == "…" && tool.argument != "…" {
            format!("{}\n…", tool.argument)
        } else {
            tool.detail
        };
        tool
    }

    fn receive(&mut self, event: &Event) {
        if event.kind == "tool_output" {
            if self.streamed.len() < 32_000 {
                self.streamed.push_str(&readable_input(&event.text, false));
            }
            return;
        }
        self.finished = true;
        let value = if event.payload["complete_output"] == true { Value::Null } else { parse_json(&event.text) };
        self.ok = event.payload["ok"].as_bool().or_else(|| {
            if value["isError"] == true || value["success"] == false || !value["error"].is_null()
                || matches!(value["status"].as_str(), Some("failed" | "declined")) { Some(false) }
            else if value["status"] == "completed" { Some(true) } else { None }
        });
        self.exit = event.payload["exit_code"].as_i64().or_else(|| value["exitCode"].as_i64())
            .or_else(|| complete_field(&event.text, "exitCode").and_then(|code| code.parse().ok()));
        self.tokens = event.payload["tokens"].as_u64().or_else(|| subagent_tokens(&event.text));
        if self.name == "apply_patch" && value["type"] == "fileChange" {
            if self.files.is_empty() {
                self.files = value["changes"].as_array().into_iter().flatten().filter_map(PatchFile::from_value).collect();
            }
            return;
        }
        self.tail = event.payload["output_tail"].as_str().unwrap_or_default().to_owned();
        self.result_clipped = !self.tail.is_empty() || event.text.len() >= 3_997 && event.text.ends_with('…');
        if event.payload["complete_output"] == true
            || value["aggregatedOutput"].as_str().is_some_and(|output| !output.is_empty())
        {
            self.streamed.clear();
        }
        self.result = result_text(&event.text, &value);
    }

    fn expanded(&self) -> String {
        self.expanded_with(None, None)
    }

    fn expanded_with(&self, recovered: Option<&Tool>, output: Option<&str>) -> String {
        let input = recovered.filter(|input| input.detail != "…").unwrap_or(self);
        let mut parts = vec![input.detail.as_str()];
        let files = if input.files.is_empty() { &self.files } else { &input.files };
        for file in files {
            parts.extend([file.path.as_str(), file.diff.as_str()]);
        }
        if let Some(output) = output {
            parts.push(output);
        } else {
            parts.extend([self.streamed.as_str(), self.result.as_str(), self.tail.as_str()]);
        }
        parts.into_iter().filter(|part| !part.trim().is_empty()).collect::<Vec<_>>().join("\n")
    }

    fn has_detail(&self) -> bool {
        !self.detail.trim().is_empty() || !self.streamed.trim().is_empty()
            || !self.result.trim().is_empty() || !self.tail.trim().is_empty() || !self.files.is_empty()
    }

    fn status(&self) -> (String, Style) {
        if self.ok == Some(false) || self.exit.is_some_and(|code| code != 0) {
            ("✗ failed".into(), theme::err())
        } else {
            ("✓ done".into(), theme::ok())
        }
    }

    fn result_tail(&self, width: usize) -> Option<(String, Style)> {
        let output = if !self.tail.is_empty() { &self.tail }
            else if !self.result.trim().is_empty() { &self.result }
            else { &self.streamed };
        let mut failure = self.ok == Some(false) || self.exit.is_some_and(|exit| exit != 0);
        if let Some((passed, failed)) = test_counts(output) {
            failure |= failed > 0;
            let (mark, style) = verdict_style(!failure);
            if failed > 0 || !failure {
                let (count, label) = if failure { (failed, "failed") } else { (passed, "passed") };
                if self.result_clipped || (self.result.is_empty() && !self.streamed.is_empty()) {
                    return Some((format!("partial · {mark} {count} {label}"), style));
                }
                if width < 55 { return Some((format!("{mark} {count}"), style)); }
                return Some((format!("{mark} {count} {label}"), style));
            }
        }
        let first = output.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or_default();
        if failure {
            let cause = match self.exit.filter(|code| *code != 0) {
                Some(code) => format!("exit {code}"),
                None if !first.is_empty() => fit(first, 25),
                None => "failed".into(),
            };
            return Some((format!("✗ {cause}"), theme::err()));
        }
        if let Some(hits) = self.hits(output) {
            return Some((format!("✓ {hits} {}", if hits == 1 { "hit" } else { "hits" }), theme::ok()));
        }
        if self.name == "history_show" {
            let turns = history_turn_count(output);
            if turns > 0 {
                let label = if turns == 1 { "turn" } else { "turns" };
                return Some((format!("✓ {turns} {label}"), theme::ok()));
            }
        }
        if first.is_empty() || matches!(self.name.as_str(), "Read" | "read_file") || first.starts_with('…') {
            return self.finished.then(|| self.status());
        }
        if self.finished || matches!(self.name.as_str(), "Bash" | "exec_command" | "run_shell_command") && display_width(first) <= 30 {
            let summary = fit(first, 30);
            return Some(if self.finished {
                (format!("✓ {summary}"), theme::ok())
            } else {
                (summary, theme::dim())
            });
        }
        None
    }

    fn hits(&self, output: &str) -> Option<usize> {
        if let Some((count, "hit" | "hits")) = output.trim().split_once(' ')
            && let Ok(count) = count.parse()
        {
            return Some(count);
        }
        if !self.frag_search || output.ends_with('…') {
            return None;
        }
        if output.trim() == "no matches" {
            return Some(0);
        }
        if self.name == "memory_query" {
            let count = output.lines().filter(|line| line.starts_with("  path: ") && line.contains("  snippet: ")).count();
            return (count > 0).then_some(count);
        }
        let mut count = 0;
        for line in output.lines() {
            let (id, rest) = line.split_once(" t")?;
            let (turn, _) = rest.split_once(' ')?;
            if id.len() != 8 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) || turn.parse::<u64>().is_err() {
                return None;
            }
            count += 1;
        }
        (count > 0).then_some(count)
    }
}

impl PatchFile {
    fn from_value(value: &Value) -> Option<Self> {
        let path = value["path"].as_str()?.to_owned();
        let diff = value["diff"].as_str().unwrap_or_default().to_owned();
        let added = value["added"].as_u64().unwrap_or_else(|| diff.lines()
            .filter(|line| line.starts_with('+') && !line.starts_with("+++ ")).count() as u64);
        let removed = value["removed"].as_u64().unwrap_or_else(|| diff.lines()
            .filter(|line| line.starts_with('-') && !line.starts_with("--- ")).count() as u64);
        let counted = value["added"].is_number() || !diff.is_empty();
        Some(Self { path, diff, added, removed, counted })
    }

    fn from_event(event: &Event) -> Self {
        Self { path: event.text.clone(), diff: String::new(),
            added: 0, removed: 0, counted: false }
    }
}

fn permission_description(text: &str) -> String {
    text.split_once(" {").map_or_else(|| text.to_owned(), |(name, input)| {
        format!("{} {}", short_name(name), readable_input(&format!("{{{input}"), false))
    })
}

fn short_name(name: &str) -> &str {
    if let Some(tool) = name.strip_prefix("mcp__").and_then(|name| name.split_once("__")).map(|(_, tool)| tool) {
        return tool;
    }
    match name.strip_prefix("MCP Tool ").unwrap_or(name) {
        "commandExecution" => "exec_command",
        "fileChange" => "apply_patch",
        name => name,
    }
}

/// A tool call in one short text, worded as in the Chat.
pub(super) fn tool_summary(name: &str, input: &str) -> String {
    let name = short_name(name);
    let argument = match name {
        "exec_command" if !looks_like_json(input) => shell_command(input),
        "apply_patch" if !looks_like_json(input) => input.to_owned(),
        "apply_patch" => String::new(),
        _ => tool_argument(name, input, &parse_json(input)),
    };
    format!("{name} {argument}")
}

fn tool_argument(name: &str, input: &str, value: &Value) -> String {
    let keys: &[&str] = match name {
        "Bash" | "exec_command" | "run_shell_command" | "execute_command" | "terminal" => &["command", "cmd"],
        "Read" | "Edit" | "Write" | "MultiEdit" | "read" | "edit" | "write" | "read_file"
        | "write_file" | "replace" | "view_file" => &["file_path", "path", "AbsolutePath", "file"],
        "Grep" | "Glob" | "grep" | "glob" | "grep_search" | "find_by_name" => &["pattern", "query", "Query", "Pattern"],
        "Task" | "Agent" => &["description", "prompt"],
        _ => &["query", "pattern", "command", "path"],
    };
    if let Some(argument) = keys.iter().find_map(|key| {
        value.get(key).map(|value| readable(value, true)).or_else(|| complete_field(input, key))
    }) {
        if matches!(name, "Read" | "read" | "read_file" | "view_file") {
            let start = value["offset"].as_u64().or_else(|| value["StartLine"].as_u64());
            let end = value["EndLine"].as_u64().or_else(|| start.zip(value["limit"].as_u64())
                .map(|(start, count)| start.saturating_add(count.saturating_sub(1))));
            return match (start, end) {
                (Some(start), Some(end)) => format!("{argument}:{start}–{end}"),
                (Some(start), None) => format!("{argument}:{start}–"),
                _ => argument,
            };
        }
        return if name == "exec_command" { shell_command(&argument) } else { argument };
    }
    readable_input(input, true)
}

fn shell_command(input: &str) -> String {
    let Some((shell, flags)) = input.split_once(' ') else { return input.into() };
    if !matches!(shell.rsplit('/').next(), Some("bash" | "sh" | "zsh" | "dash")) {
        return input.into();
    }
    let Some(command) = ["-lc ", "-c ", "-cl "].iter().find_map(|flags_text| flags.strip_prefix(flags_text))
        else { return input.into() };
    if command.starts_with('\'') && command.ends_with('\'') && command.len() >= 2 {
        return command[1..command.len() - 1].replace(r"'\''", "'").replace(r#"'"'"'"#, "'");
    }
    if command.starts_with('"') && command.ends_with('"') && command.len() >= 2 {
        let mut chars = command[1..command.len() - 1].chars().peekable();
        let mut unwrapped = String::new();
        while let Some(ch) = chars.next() {
            if ch == '\\' && chars.peek().is_some_and(|ch| matches!(ch, '\\' | '"' | '$' | '`')) {
                unwrapped.push(chars.next().unwrap());
            } else {
                unwrapped.push(ch);
            }
        }
        return unwrapped;
    }
    command.into()
}

fn parse_json(text: &str) -> Value {
    // Shell paths and plain output are much more common than JSON scalars.
    if looks_like_json(text) { serde_json::from_str(text).unwrap_or_default() } else { Value::Null }
}

fn looks_like_json(text: &str) -> bool {
    text.trim_start().starts_with(['{', '['])
}

fn complete_field(input: &str, key: &str) -> Option<String> {
    if !looks_like_json(input) {
        return None;
    }
    // Old event text may end in the middle of a field. Recover only complete JSON values.
    let key = format!("\"{key}\"");
    let start = input.split_once(&key)?.1.trim_start().strip_prefix(':')?.trim_start();
    let value = serde_json::Deserializer::from_str(start).into_iter::<Value>().next()?.ok()?;
    Some(readable(&value, true))
}

fn readable_input(text: &str, compact: bool) -> String {
    let value = parse_json(text);
    if value.is_null() {
        if looks_like_json(text) && text.ends_with('…') { return "…".into(); }
        return text.to_owned();
    }
    readable(&value, compact)
}

fn readable(value: &Value, compact: bool) -> String {
    let separator = if compact { " · " } else { "\n" };
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::Array(values) => values.iter().map(|value| readable(value, compact)).filter(|value| !value.is_empty())
            .collect::<Vec<_>>().join(separator),
        Value::Object(object) => {
            if let Some(text) = value["text"].as_str().filter(|_| object.len() == 1 || value["type"].is_string()) {
                return text.to_owned();
            }
            object.iter().filter(|(key, value)| !value.is_null() && key.as_str() != "type")
                .filter_map(|(key, value)| {
                    let text = readable(value, compact);
                    (!text.is_empty()).then(|| format!("{} {text}", key.replace('_', " ")))
                }).collect::<Vec<_>>().join(separator)
        }
    }
}

fn result_text(text: &str, value: &Value) -> String {
    for output in [&value["aggregatedOutput"], &value["result"]["content"], &value["content"],
        &value["rawOutput"], &value["error"]]
    {
        if !output.is_null() {
            return readable(output, false);
        }
    }
    if value["type"].is_string() && value["status"].is_string() {
        return String::new();
    }
    readable_input(text, false)
}

fn history_turn_count(output: &str) -> usize {
    static TURN: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(
        r"(?m)^(?:t([0-9]+) (?:user|agent|summary|btw (?:user|agent)):|\[t([0-9]+)#[0-9]+ )"
    ).unwrap());
    TURN.captures_iter(output).filter_map(|line| line.get(1).or_else(|| line.get(2)))
        .map(|turn| turn.as_str()).collect::<BTreeSet<_>>().len()
}

fn subagent_tokens(text: &str) -> Option<u64> {
    static TOKENS: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"total_tokens:\s*([0-9]+)").unwrap());
    TOKENS.captures(text)?.get(1)?.as_str().parse().ok()
}

fn test_counts(output: &str) -> Option<(u64, u64)> {
    static CARGO: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(
        r"(?m)^\s*test result: (?:ok|FAILED)\. ([0-9]+) passed; ([0-9]+) failed").unwrap());
    static PYTEST: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(
        r"(?m)^\s*=+ ([^\r\n]+) in [0-9.]+s =+\s*$").unwrap());
    static COUNTS: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"([0-9]+) (passed|failed|errors?)\b").unwrap());
    let mut total: Option<(u64, u64)> = None;
    for capture in CARGO.captures_iter(output) {
        let (passed, failed) = total.get_or_insert((0, 0));
        *passed = passed.saturating_add(capture[1].parse().unwrap_or(0));
        *failed = failed.saturating_add(capture[2].parse().unwrap_or(0));
    }
    total.or_else(|| {
        let mut total: Option<(u64, u64)> = None;
        for capture in COUNTS.captures_iter(PYTEST.captures(output)?.get(1)?.as_str()) {
            let (passed, failed) = total.get_or_insert((0, 0));
            let count = if &capture[2] == "passed" { passed } else { failed };
            *count = count.saturating_add(capture[1].parse().unwrap_or(0));
        }
        total
    })
}

fn git_stat_count(summary: &str, kind: &str) -> Option<u64> {
    summary.split(',').find_map(|part| {
        let (count, label) = part.trim().split_once(' ')?;
        label.starts_with(kind).then(|| count.parse().ok()).flatten()
    })
}

fn clock(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map_or_else(|| "—".into(), |ts| {
        ts.with_timezone(&chrono::Local).format("%H:%M").to_string()
    })
}

fn display_width(text: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(text)
}

fn span_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(Span::width).sum()
}

fn one_line(text: &str) -> String {
    text.lines().take(2).collect::<Vec<_>>().join(" ").chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch }).collect()
}

fn fit(text: &str, width: usize) -> String {
    if width == 0 { String::new() } else { ui::head_fit(text, width) }
}

fn right_aligned(mut spans: Vec<Span<'static>>, right: &str, width: usize) -> Line<'static> {
    let room = width.saturating_sub(span_width(&spans));
    spans.push(Span::raw(" ".repeat(room.saturating_sub(display_width(right)))));
    spans.push(Span::styled(fit(right, room), theme::dim()));
    Line::from(spans)
}

fn wrapped(text: &str, prefix: &str, width: usize) -> Vec<Line<'static>> {
    text.split('\n').flat_map(|line| ui::wrap_line(&Line::raw(line.to_owned()), width.saturating_sub(prefix.len()).max(1)))
        .map(|mut line| {
            line.spans.insert(0, Span::raw(prefix.to_owned()));
            line
        }).collect()
}

fn user_prompt(lines: &mut Vec<Line<'static>>, document: &mut Document, text: &str, width: usize, height: usize) {
    let padded = height > 4;
    let blank = || Line::styled(" ".repeat(width), theme::chat_user());
    if padded {
        if lines.last().is_some_and(|line| line.width() > 0) { lines.push(Line::default()); document.skip(); }
        lines.push(blank());
        document.skip();
    }
    let indent = if width >= 6 { "    " } else if width >= 4 { "  " } else { "" };
    for (i, mut line) in wrapped(text, indent, width).into_iter().enumerate() {
        document.line(&line, indent.len() as isize, 1);
        if i == 0 && !indent.is_empty() {
            line.spans[0] = Span::raw(&indent[2..]);
            line.spans.insert(1, Span::styled("❯ ", theme::you()));
        }
        line.spans.push(Span::raw(" ".repeat(width.saturating_sub(line.width()))));
        lines.push(line.style(theme::chat_user()));
    }
    if padded {
        lines.push(blank());
        lines.push(Line::default());
        document.skip();
        document.skip();
    }
}

fn verdict_style(success: bool) -> (&'static str, Style) {
    if success { ("✓", theme::ok()) } else { ("✗", theme::err()) }
}

fn marked(mark: &str, style: Style, body: &str, note: &str, width: usize) -> Vec<Line<'static>> {
    let indent = "  ";
    let mut lines = Vec::new();
    for (i, text) in body.split('\n').enumerate() {
        let mut spans = if i == 0 { vec![Span::styled(format!("{mark} "), style)] } else { vec![] };
        spans.push(Span::raw(text.to_owned()));
        if i == 0 && !note.is_empty() {
            spans.push(Span::styled(format!("  {note}"), theme::dim()));
        }
        lines.extend(ui::wrap_line(&Line::from(spans), width.saturating_sub(indent.len()).max(1))
            .into_iter().map(|mut line| {
                line.spans.insert(0, Span::raw(indent));
                line
            }));
    }
    lines
}

/// Acceptance is saved as part of the decision, before its handoff event is written.
fn verdict_order(rows: &[&ChatRow]) -> Vec<usize> {
    let verdicts: HashMap<_, _> = rows.iter().enumerate().filter_map(|(index, row)| {
        (row.event.kind == "handoff" && matches!(row.event.text.as_str(), "crew_done" | "crew_test" | "crew_review"))
            .then_some(row.event.parent_id).flatten().map(|turn| (turn, index))
    }).collect();
    let mut moved = std::collections::BTreeSet::new();
    let mut order = Vec::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        if row.event.kind == "accepted"
            && let Some(verdict) = row.event.parent_id.and_then(|turn| verdicts.get(&turn)).filter(|&&verdict| verdict > index)
            && moved.insert(*verdict)
        {
            order.push(*verdict);
        }
        if !moved.contains(&index) { order.push(index); }
    }
    order
}

fn rule_line(rule: &str, width: usize, stop: bool, open: bool) -> Line<'static> {
    let prefix = if width <= 10 { String::new() }
        else if stop { format!("─{} frag  ", disclosure(true, open)) }
        else { "── frag  ".into() };
    let text = fit(&one_line(rule), width.saturating_sub(display_width(&prefix)));
    let remaining = width.saturating_sub(display_width(&prefix) + display_width(&text) + 1);
    let mut spans = vec![Span::styled(prefix, theme::line()), Span::styled(text, theme::dim())];
    if remaining > 0 { spans.push(Span::styled(format!(" {}", "─".repeat(remaining)), theme::line())); }
    Line::from(spans)
}

fn disclosure(stop: bool, open: bool) -> &'static str {
    match (stop, open) {
        (true, true) => "▾",
        (true, false) => "▸",
        _ => " ",
    }
}

fn executor_report(args: &Value) -> String {
    format!("{}\nVerification: {}", args["summary"].as_str().unwrap_or_default(),
        args["verification"].as_str().unwrap_or_default())
}

fn repeats_report(args: &Value, text: &str) -> bool {
    let report = executor_report(args);
    let summary = args["summary"].as_str().unwrap_or_default();
    let same = |other: &str| text.split_whitespace().eq(other.split_whitespace());
    same(summary) || same(&report)
}

fn append_detail(detail: &mut String, text: &str) {
    if text.is_empty() || detail.lines().any(|line| line == text) { return; }
    if !detail.is_empty() { detail.push('\n'); }
    detail.push_str(text);
}

impl ChatRow {
    fn activity(&self) -> Option<&'static str> {
        if let Some(tool) = &self.tool {
            return Some(match tool.name.as_str() {
                "Bash" | "exec_command" | "run_shell_command" | "execute_command" | "terminal" => "command",
                "Read" | "read" | "read_file" | "view_file" => "read",
                "Grep" | "Glob" | "grep" | "glob" | "grep_search" | "find_by_name" => "search",
                _ => "tool",
            });
        }
        match self.event.kind.as_str() {
            "thinking" => Some("thinking"),
            "progress" => Some("progress"),
            "permission" | "permission_answer" | "permission_denied" | "permission_remembered" | "permission_bypassed" => Some("approval"),
            _ => None,
        }
    }

    fn turn_id(&self) -> i64 {
        match self.speaker {
            Speaker::Role(_, Some(turn), _) => turn,
            _ => self.event.id,
        }
    }
}

/// Keep an approval and its answer together as one step, even when tools run between them.
fn activity_summary(run: &[&ChatRow], open: bool, width: usize) -> Option<Line<'static>> {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    let mut pending = 0;
    let mut steps = 0;
    let mut running = None;
    for row in run {
        match row.event.kind.as_str() {
            "permission" => pending += 1,
            "permission_answer" if pending > 0 => {
                pending -= 1;
                continue;
            }
            _ => {}
        }
        let label = row.activity()?;
        steps += 1;
        if let Some((_, count)) = counts.iter_mut().find(|(name, _)| *name == label) {
            *count += 1;
        } else {
            counts.push((label, 1));
        }
        if let Some(tool) = &row.tool && !tool.finished { running = Some(&tool.name); }
    }
    if steps < 2 { return None; }
    let breakdown = counts.into_iter().map(|(name, count)| match (name, count) {
        ("thinking" | "progress", 1) => name.to_owned(),
        ("thinking" | "progress", _) => format!("{count} {name} notes"),
        ("search", 2..) => format!("{count} searches"),
        (_, 1) => format!("1 {name}"),
        _ => format!("{count} {name}s"),
    }).collect::<Vec<_>>().join(", ");
    let prefix = format!("  {} {steps} steps", disclosure(true, open));
    let mut caption = format!("{prefix} · {breakdown}");
    if let Some(name) = running {
        let hint = format!(" · running {name}…");
        let room = width.saturating_sub(display_width(&hint));
        caption = if room > display_width(&prefix) + 4 { fit(&caption, room) } else { prefix };
        caption.push_str(&hint);
    }
    Some(Line::styled(fit(&caption, width), theme::dim()))
}

fn tool_line(indent: &str, marker: &str, name: &str, argument: &str, mut tail: Vec<Span<'static>>, width: usize) -> Line<'static> {
    let mut spans = vec![Span::styled(format!("{indent}{marker} "), theme::accent())];
    let path = matches!(name, "apply_patch" | "Read" | "read" | "read_file" | "view_file");
    let padded = width >= TOOL_PADDING_WIDTH;
    let name_width = if padded { TOOL_NAME_WIDTH } else { width.saturating_sub(span_width(&spans)) / 2 };
    let name = fit(name, name_width);
    let pad = if padded { TOOL_NAME_WIDTH.saturating_sub(display_width(&name)) + 1 } else { 2 };
    spans.push(Span::styled(name, theme::bold()));
    let left = width.saturating_sub(span_width(&spans) + pad);
    let separator = if padded { "   " } else { "  " };
    let argument = one_line(argument);
    let tail_room = if argument.is_empty() { left } else { left.saturating_sub(separator.len() + 1) };
    if span_width(&tail) > tail_room {
        let text = tail.iter().map(|span| span.content.as_ref()).collect::<String>();
        tail = vec![Span::styled(fit(&text, tail_room), tail[0].style)];
    }
    let room = left.saturating_sub(if tail.is_empty() { 0 } else { span_width(&tail) + separator.len() });
    if !argument.is_empty() && room > 0 {
        spans.push(Span::raw(" ".repeat(pad)));
        spans.push(Span::raw(if path { ui::tail_fit(&argument, room) } else { fit(&argument, room) }));
        if !tail.is_empty() { spans.push(Span::raw(separator)); }
    } else if !tail.is_empty() {
        spans.push(Span::raw(" ".repeat(pad)));
    }
    spans.extend(tail);
    Line::from(spans)
}

#[cfg(test)]
#[path = "crew_chat_tests.rs"]
mod tests;
