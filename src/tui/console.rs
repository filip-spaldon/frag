use super::{crew_card::{Card, Choice}, crew_chat::Chat, crew_diff::Diff, crew_input::Input, crew_state::role_name, theme};
use crate::cli::{Ctx, truncate};
use crate::crew::{changes::{DiffStat, Tracker}, config::{RoleConfig, Roles}, db, engine::Command, model::{Approvals, ContextUsage, Role, Task, TaskStatus}};
use crate::model::{AgentKind, now_ms};
use anyhow::Result;
use ratatui::{Frame, layout::{Constraint, Layout, Rect}, text::{Line, Span}, widgets::{Paragraph, Wrap}};
use serde::Deserialize;
use rusqlite::OptionalExtension;
use std::path::Path;

pub struct Console {
    pub sid: String,
    pub(super) external: bool,
    /// The crew belongs to a team workspace: its Chat is shown read-only (no input, cards, undo or role changes).
    team: bool,
    data: Overview,
    panel: bool,
    tab: Tab,
    chat: Chat,
    diff: Diff,
    input: Input,
    /// The approval card the user chose Allow on (never carried over to another card).
    allow: Option<i64>,
    /// A destructive card option pressed once (card id, key, option): the same key again confirms it,
    /// only while it still names the same option (a refreshed HEAD card maps `2` to another action).
    armed: Option<(i64, crossterm::event::KeyCode, String)>,
    plan_scroll: u16,
    /// Largest useful scroll, set by the last draw.
    plan_max: std::cell::Cell<u16>,
    pub(super) pending: Vec<i64>,
    role_index: usize,
    role_edit: Option<(RoleEdit, String)>,
    /// Subagent picker of the selected role (`s` in the Roles tab): the cursor.
    subs: Option<usize>,
    sub_names: Vec<String>,
    /// A preset name the user was warned about; enter on the same name overwrites it.
    overwrite: Option<String>,
    /// 5h quota used per agent, set by `App::tick` from the live service.
    pub(super) quotas: Vec<(AgentKind, String)>,
    /// The `/approvals` picker card is open.
    picker: bool,
    /// A console card the user chose to wait on (rate limit): hidden while it stays the same.
    dismissed: Option<Card>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab { Chat, Plan, Diff, Roles }

pub(super) enum Action {
    Command(Command),
    /// An answer to the request the card shows.
    Reply(Command, i64),
    Edit(Role),
    Save(String, Roles),
}

#[derive(Clone, Copy)]
enum RoleEdit { Agent, Model, Effort, Preset, Bypass }

struct Overview {
    title: String,
    row: db::CrewRow,
    tracker: Tracker,
    tasks: Vec<Task>,
    roles: Vec<RoleState>,
    runtime: Progress,
    plan: Option<Plan>,
    snapshot: Option<SnapshotDetails>,
    branch_open: bool,
    card: Option<Card>,
    /// The older single-agent session this crew continues.
    continued: Option<String>,
    /// When the last role finished or the crew began to wait for an answer: the clock of a crew
    /// that does not work stops there.
    worked_until: Option<i64>,
}

struct Plan {
    id: i64,
    first: i64,
    last: i64,
}

struct SnapshotDetails {
    plan: String,
    results: Vec<(i64, Role, String)>,
    patches: Vec<(i64, String, String)>,
}

#[derive(Deserialize)]
struct Progress {
    started_at: i64,
    #[serde(default)]
    window_at: i64,
    tokens: u64,
    #[serde(default)]
    role_context: std::collections::BTreeMap<Role, ContextUsage>,
    /// Roles that hit a usage limit: reset time in ms, or null when the agent gave none.
    #[serde(default)]
    limits: std::collections::BTreeMap<Role, Option<i64>>,
    #[serde(default)]
    limit_pause: bool,
}

struct RoleState {
    role: Role,
    agent: Option<AgentKind>,
    model: String,
    effort: String,
    status: String,
    tokens: i64,
    subagents: i64,
    /// Subagents of the role that started and have not ended yet.
    running: Vec<String>,
    native: Option<String>,
    turns: i64,
    assignment: Option<String>,
    result: Option<String>,
}

impl Overview {
    fn load(ctx: &Ctx, sid: &str) -> Result<Self> {
        let conn = &ctx.store.conn;
        let row = db::crew(conn, sid)?;
        let tracker = serde_json::from_str(&row.tracker)?;
        let runtime = serde_json::from_str(&row.runtime)?;
        let runtime_value = serde_json::from_str(&row.runtime)?;
        // The latest pause event names the pause: a new HEAD pause is a new card, never armed by an old one.
        let pause: i64 = conn.query_row("SELECT COALESCE(MAX(id),0) FROM crew_events WHERE session_id=?1 AND kind='paused'",
            [sid], |r| r.get(0))?;
        let card = Card::load(conn, sid, &row.status, &runtime_value)?.or_else(|| Card::paused(&row.status, &runtime_value, pause));
        let tasks = db::tasks(conn, sid)?;
        let continued = conn.query_row("SELECT json_extract(payload_json,'$.session') FROM crew_events
            WHERE session_id=?1 AND kind='continued' ORDER BY id LIMIT 1", [sid], |r| r.get(0)).optional()?.flatten();
        // The clock stops at the event that started the wait; a later cost or message does not move it.
        let start: i64 = runtime_value.get("started_at").and_then(|v| v.as_i64()).unwrap_or(0)
            .max(runtime_value.get("window_at").and_then(|v| v.as_i64()).unwrap_or(0));
        // The current wait is the latest one with no later answer or resume: a wait answered inside the
        // crew (the Coordinator answers a question) does not stop the clock.
        let worked_until = conn.query_row("SELECT COALESCE((SELECT w.ts FROM crew_events w WHERE w.session_id=?1 AND w.ts>=?2
                AND w.kind IN ('paused','stopped','question','ask_user','permission')
                AND NOT EXISTS(SELECT 1 FROM crew_events r WHERE r.session_id=?1 AND r.id>w.id AND r.kind IN
                    ('answer','resumed','permission_answer','permission_cancelled','permission_denied','turn'))
                ORDER BY w.id DESC LIMIT 1),
            (SELECT MAX(ts) FROM crew_events WHERE session_id=?1
                AND kind IN ('message','cost','paused','stopped','question','ask_user','permission')))",
            rusqlite::params![sid, start], |r| r.get(0))?;
        let plan = conn.query_row(
            "SELECT id,COALESCE(json_extract(payload_json,'$.first'),1),
                COALESCE(json_extract(payload_json,'$.last'),9223372036854775807)
             FROM crew_events WHERE session_id=?1 AND kind='plan' ORDER BY id DESC LIMIT 1", [sid],
            |r| Ok(Plan { id: r.get(0)?, first: r.get(1)?, last: r.get(2)? }),
        ).optional()?;
        let snapshot = if row.preset == "snapshot" && row.approvals == "read-only" {
            let mut details = SnapshotDetails { plan: String::new(), results: Vec::new(), patches: Vec::new() };
            for event in db::events(conn, sid)? {
                match event.kind.as_str() {
                    "plan" => details.plan = event.text,
                    "snapshot_result" => {
                        if let Some((task, role)) = event.task_id.zip(event.role) {
                            details.results.push((task, role, event.text));
                        }
                    }
                    crate::crew::snapshot::DIFF_EVENT => {
                        let task = tasks.iter().find(|task| Some(task.id) == event.task_id);
                        let label = task.map_or_else(|| "Truncated".into(),
                            |task| format!("#{} {}", task.ord, task.input.title));
                        details.patches.push((event.task_id.unwrap_or(0), label, event.text));
                    }
                    _ => {}
                }
            }
            Some(details)
        } else { None };
        let branch_open = conn.query_row(
            "SELECT git_branch IS NOT NULL AND NOT EXISTS(SELECT 1 FROM crew_events WHERE session_id=?1 AND kind='branch_finished')
             FROM crews WHERE session_id=?1", [sid], |r| r.get(0),
        )?;
        let mut statement = conn.prepare(
            "SELECT r.role,r.status,r.tokens_in+r.tokens_out,
                (SELECT COUNT(*) FROM crew_events WHERE session_id=r.session_id AND role=r.role AND kind='subagent_start'),
                r.native_id,
                (SELECT COUNT(*) FROM crew_events WHERE session_id=r.session_id AND role=r.role AND kind='turn'),
                (SELECT text FROM crew_events WHERE session_id=r.session_id AND role=r.role AND kind='turn' ORDER BY id DESC LIMIT 1),
                (SELECT text FROM crew_events WHERE session_id=r.session_id AND role=r.role
                    AND kind IN ('message','accepted','check_failed','tool_result','handoff','snapshot_result') ORDER BY id DESC LIMIT 1),
                CASE WHEN r.status IN ('running','waiting') THEN
                    (SELECT group_concat(json_extract(s.payload_json,'$.name'), char(31)) FROM crew_events s
                     WHERE s.session_id=r.session_id AND s.role=r.role AND s.kind='subagent_start'
                       -- Only the current turn: a crashed earlier turn leaves unmatched starts behind.
                       AND s.id > COALESCE((SELECT MAX(t.id) FROM crew_events t WHERE t.session_id=r.session_id
                           AND t.role=r.role AND t.kind='turn'), 0)
                       AND NOT EXISTS(SELECT 1 FROM crew_events e WHERE e.session_id=s.session_id AND e.id>s.id
                           AND e.parent_id=s.id AND e.kind='tool_result')) END
             FROM crew_roles r WHERE r.session_id=?1")?;
        let roles = statement.query_map([sid], |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get(3)?,
            r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get::<_, Option<String>>(8)?)))?
            .map(|r| -> Result<_> {
                let (name, status, tokens, subagents, native, turns, assignment, result, running) = r?;
                let running = running.map_or_else(Vec::new, |names| names.split('\u{1f}').map(str::to_owned).collect());
                let role = name.parse()?;
                let spec = row.roles.get(&role).and_then(Option::as_ref);
                Ok(RoleState {
                    role, status, tokens, subagents, running, native, turns, assignment, result,
                    agent: spec.map(|spec| spec.agent),
                    model: spec.map_or_else(String::new, |spec| spec.model.clone()),
                    effort: spec.map_or_else(String::new, |spec| spec.effort.clone()),
                })
            }).collect::<Result<Vec<_>>>()?;
        let mut roles = roles;
        roles.sort_by_key(|r| r.role);
        // The role the crew waits on you for is waiting, not idle.
        if let Some(card) = card.as_ref().filter(|card| card.takes_answer() || card.is_permission())
            && let Some(waiting) = roles.iter_mut().find(|r| r.role == card.role && r.status == "idle") {
            waiting.status = "waiting".into();
        }
        Ok(Self { title: ctx.store.session(sid)?.title, row, tracker, tasks, roles, runtime, plan, snapshot, branch_open, card, continued, worked_until })
    }

    fn can_finish(&self) -> bool {
        self.branch_open && matches!(self.row.status.as_str(), "done" | "stopped" | "idle")
    }

    /// The rate-limit pause in words: who waits and until when, or that the reset time is unknown.
    fn rate_text(&self) -> Option<String> {
        if self.row.status != "paused" || !self.runtime.limit_pause || self.runtime.limits.is_empty() { return None; }
        let roles = self.runtime.limits.keys().map(|role| role_name(*role)).collect::<Vec<_>>().join(", ");
        let resets: Option<Vec<i64>> = self.runtime.limits.values().copied().collect();
        Some(match resets.and_then(|resets| resets.into_iter().max()) {
            Some(at) => format!("{roles} rate limited until {} · resumes by itself", crate::crew::engine::clock_text(at)),
            None => format!("{roles} rate limited · reset time unknown, /resume when it is over"),
        })
    }

    /// Work time since the user last started the crew (a message, an answer or a resume).
    fn elapsed(&self) -> String {
        let start = self.runtime.started_at.max(self.runtime.window_at);
        // A crew that waits for your answer does not work: its clock stands still until the answer.
        let end = if self.row.status == "running" { now_ms() } else { self.worked_until.unwrap_or(start) };
        let seconds = end.saturating_sub(start).max(0) / 1000;
        if seconds < 60 { format!("{seconds}s") } else { format!("{}m {}s", seconds / 60, seconds % 60) }
    }
}

impl Console {
    pub(super) fn open(ctx: &Ctx, sid: String, external: bool) -> Result<Self> {
        let mut chat = Chat::default();
        chat.refresh(ctx, &sid)?;
        let team = ctx.store.session(&sid)?.workspace != "personal";
        let mut data = Overview::load(ctx, &sid)?;
        if team { data.card = None; }
        Ok(Self { picker: false, dismissed: None,
            data, sid, external, team, panel: false, tab: Tab::Chat, chat,
            input: Input::default(), allow: None, armed: None, plan_scroll: 0, plan_max: Default::default(), pending: Vec::new(), diff: Diff::default(), role_index: 0, role_edit: None, subs: None, sub_names: Vec::new(), overwrite: None,
            quotas: Vec::new(),
        })
    }

    /// The agents of this crew's roles.
    pub(super) fn agents(&self) -> Vec<AgentKind> { self.data.roles.iter().filter_map(|role| role.agent).collect() }

    /// Whether the open tab chooses models.
    pub(super) fn shows_models(&self) -> bool { self.tab == Tab::Roles && !self.read_only() }

    pub(super) fn refresh(&mut self, ctx: &Ctx) -> Result<()> {
        let data = Overview::load(ctx, &self.sid)?;
        if data.plan.as_ref().is_some_and(|plan| self.data.plan.as_ref().is_none_or(|old| old.id != plan.id)) {
            self.tab = Tab::Plan;
            self.plan_scroll = 0;
        }
        // An error here must not stop the rest of the refresh: report it after the data is stored.
        let diff = if self.tab == Tab::Diff && data.row.tracker != self.data.row.tracker {
            self.diff.refresh(&data.tracker)
        } else { Ok(()) };
        if data.card.as_ref().is_some_and(|card| self.data.card.as_ref().is_none_or(|old| old.id != card.id)) {
            // Allow is chosen on one card only, however the input looks.
            self.allow = None;
            if self.input.text().is_empty() { self.panel = false; }
        }
        self.data = data;
        self.local_card();
        let chat = self.chat.refresh(ctx, &self.sid);
        diff.and(chat)
    }

    /// Cards the console keeps itself: a dismissed rate-limit card stays hidden, the approvals picker stays open.
    fn local_card(&mut self) {
        if self.dismissed.is_some() && self.data.card != self.dismissed { self.dismissed = None; }
        if self.dismissed.is_some() { self.data.card = None; }
        if self.picker && self.data.card.is_none() { self.data.card = Some(Card::approvals(&self.data.row.approvals)); }
        if self.team { self.data.card = None; }
        // A confirmation is armed on the card shown now; a later card with the same id starts unarmed.
        if self.armed.as_ref().is_some_and(|(id, ..)| self.data.card.as_ref().is_none_or(|card| card.id != *id)) {
            self.armed = None;
        }
    }

    fn close_picker(&mut self) -> bool {
        if !std::mem::take(&mut self.picker) { return false; }
        if self.data.card.as_ref().is_some_and(Card::is_approvals) { self.data.card = None; }
        true
    }

    /// Opens the prompt that changes a role's model, effort or agent.
    fn open_role_edit(&mut self, role: Role, edit: RoleEdit) -> Result<()> {
        self.role_spec(role)?;
        self.role_index = Role::ALL.iter().position(|candidate| *candidate == role).unwrap_or(0);
        self.role_edit = Some((edit, String::new()));
        Ok(())
    }

    fn card_choice(&mut self, choice: Choice) -> Result<Option<Action>> {
        match choice {
            Choice::Command(command) => {
                self.close_picker();
                return Ok(Some(Action::Command(command)));
            }
            Choice::Wait => {
                self.dismissed = self.data.card.take();
            }
            Choice::Model(role) => self.open_role_edit(role, RoleEdit::Model)?,
            Choice::Agent(role) => self.open_role_edit(role, RoleEdit::Agent)?,
            Choice::Bypass => {
                self.close_picker();
                self.role_edit = Some((RoleEdit::Bypass, String::new()));
            }
        }
        Ok(None)
    }

    pub(super) fn draft(&self) -> &str { self.input.text() }

    pub(super) fn restore_draft(&mut self, text: &str) { self.input.set(text); }

    fn read_only(&self) -> bool { self.external || self.team }

    fn allowing(&self) -> bool { self.data.card.as_ref().is_some_and(|card| self.allow == Some(card.id)) }

    pub(super) fn key(&mut self, ctx: &Ctx, key: crossterm::event::KeyEvent) -> Result<Option<Action>> {
        use crossterm::event::{KeyCode, KeyModifiers};
        let armed = self.armed.take();
        if let Some((edit, mut text)) = self.role_edit.take() {
            if key.code == KeyCode::Enter && !text.trim().is_empty() {
                anyhow::ensure!(!self.read_only(), "crew is read-only");
                let role = Role::ALL[self.role_index];
                if matches!(edit, RoleEdit::Preset) {
                    if ctx.cfg.crew.presets.contains_key(&text) && self.overwrite.as_deref() != Some(&text) {
                        self.overwrite = Some(text.clone());
                        self.role_edit = Some((edit, text.clone()));
                        anyhow::bail!("preset {text} exists: press enter again to overwrite it");
                    }
                    return Ok(Some(Action::Save(text, self.data.row.roles.clone())));
                }
                if matches!(edit, RoleEdit::Bypass) {
                    anyhow::ensure!(text == "bypass", "type bypass to confirm");
                    return Ok(Some(Action::Command(Command::Approvals(Approvals::Bypass, Some(text)))));
                }
                return self.edit_spec(ctx, role, edit, &text).map(Some);
            }
            super::app::text_edit(&mut text, key);
            self.role_edit = Some((edit, text));
            return Ok(None);
        }
        if self.subs.is_some() && self.panel && self.tab == Tab::Roles {
            return self.subagent_key(ctx, key);
        }
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            if key.code == KeyCode::Tab && !self.panel && !self.read_only() && self.input.complete() { return Ok(None); }
            self.panel = !self.panel;
            return Ok(None);
        }
        if !self.panel {
            if self.tab == Tab::Chat && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
                self.chat.key(ctx, &self.sid, key.code)?;
                return Ok(None);
            }
            if self.read_only() { return Ok(None); }
            if let Some(card) = self.data.card.as_ref().filter(|_| self.input.text().is_empty()) {
                if let Some(command) = card.key(key) { return Ok(Some(Action::Reply(command, card.id))); }
                if let Some(choice) = card.choice(key) {
                    if let Some(option) = card.confirms(key) && armed != Some((card.id, key.code, option.to_owned())) {
                        self.armed = Some((card.id, key.code, option.to_owned()));
                        anyhow::bail!("press {} again to {option}", key.code);
                    }
                    return self.card_choice(choice);
                }
                if card.is_permission() {
                    match key.code {
                        KeyCode::Left | KeyCode::Up => { self.allow = None; return Ok(None); }
                        KeyCode::Right | KeyCode::Down => { self.allow = Some(card.id); return Ok(None); }
                        KeyCode::Enter => return Ok(Some(Action::Reply(Command::Permission(self.allow == Some(card.id)), card.id))),
                        _ => {}
                    }
                }
            }
            if key.code == KeyCode::Enter && !key.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT)
                && !self.input.text().trim().is_empty()
            {
                return self.input_command(ctx);
            }
            self.input.key(key);
            return Ok(None);
        }
        if self.tab == Tab::Diff && self.diff.confirming() {
            return self.diff.key(&self.data.tracker, key, !self.read_only(), self.data.can_finish()).map(|cmd| cmd.map(Action::Command));
        }
        match key.code {
            KeyCode::Char('1') => self.tab = Tab::Chat,
            KeyCode::Char('2') if self.data.plan.is_some() => self.tab = Tab::Plan,
            KeyCode::Char('3') => {
                if let Some(snapshot) = &self.data.snapshot {
                    self.diff.refresh_snapshot(&self.data.tracker, &snapshot.patches);
                } else {
                    self.diff.refresh(&self.data.tracker)?;
                }
                self.tab = Tab::Diff;
            }
            KeyCode::Char('4') => self.tab = Tab::Roles,
            KeyCode::Char('p') if self.tab != Tab::Roles && !self.read_only() =>
                return Ok(Some(Action::Command(Command::Pause))),
            // The Roles panel in the sidebar: `r` selects a role, `a m e o` change it from any tab.
            KeyCode::Char('r') if self.tab != Tab::Roles => self.role_index = (self.role_index + 1) % Role::ALL.len(),
            KeyCode::Char('R') if self.tab != Tab::Roles =>
                self.role_index = (self.role_index + Role::ALL.len() - 1) % Role::ALL.len(),
            KeyCode::Char('a' | 'm' | 'e' | 'o') if self.tab != Tab::Roles
                && !(self.tab == Tab::Diff && key.code == KeyCode::Char('m') && self.data.can_finish()) =>
                return self.role_key(ctx, key),
            key if self.tab == Tab::Chat => self.chat.key(ctx, &self.sid, key)?,
            KeyCode::Up if self.tab == Tab::Plan => self.plan_scroll = self.plan_scroll.saturating_sub(1),
            KeyCode::Down if self.tab == Tab::Plan => self.plan_scroll = (self.plan_scroll + 1).min(self.plan_max.get()),
            _ if self.tab == Tab::Diff =>
                return self.diff.key(&self.data.tracker, key, !self.read_only(), self.data.can_finish()).map(|cmd| cmd.map(Action::Command)),
            _ if self.tab == Tab::Roles => return self.role_key(ctx, key),
            _ => {}
        }
        Ok(None)
    }

    fn input_command(&mut self, ctx: &Ctx) -> Result<Option<Action>> {
        use anyhow::{Context, ensure};
        let text = self.input.text().trim().to_owned();
        let Some(command) = text.strip_prefix('/') else {
            if let Some(card) = self.data.card.as_ref().filter(|card| card.takes_answer()) {
                return Ok(Some(Action::Reply(Command::Answer(text), card.id)));
            }
            let text = if self.tab == Tab::Plan { format!("Plan change: {text}") } else { text };
            return Ok(Some(Action::Command(Command::Message(text))));
        };
        let (name, args) = command.split_once(char::is_whitespace).map_or((command, ""), |(name, args)| (name, args.trim()));
        let no_args = || ensure_args_empty(args);
        let command = match name {
            "pause" => { no_args()?; Command::Pause }
            "resume" => {
                no_args()?;
                if self.data.row.status == "stopped" { Command::Restart } else { Command::Resume }
            }
            "stop" => { no_args()?; Command::Stop }
            "steer" => { ensure!(!args.is_empty(), "usage /steer <text>"); Command::Steer(args.into()) }
            "fix" => {
                ensure!(!args.is_empty(), "usage /fix <task numbers> [text] or /fix <text>");
                // Leading numbers pick tasks (findings); the rest is a note for the Coordinator.
                let mut ids = Vec::new();
                let mut rest = args;
                while let Some((word, tail)) = rest.split_once(char::is_whitespace).map_or(Some((rest, "")), Some)
                    && let Ok(id) = word.trim_end_matches(',').parse::<i64>() {
                    ids.push(id);
                    rest = tail.trim_start();
                    if rest.is_empty() { break; }
                }
                // Numbers are the task numbers the Tasks panel and the findings show (`ord`). They pick
                // tasks only when every one is a proposed task; otherwise `/fix 2024 date regression`
                // is free text.
                let picks = !ids.is_empty() && ids.iter().all(|id| self.data.tasks.iter()
                    .any(|task| task.ord == *id && task.status == crate::crew::model::TaskStatus::Proposed));
                if !picks { Command::Message(format!("Fix request: {args}")) }
                // Free text after the numbers rides along: the engine passes it on only when the picks validate.
                else { Command::RunTasks(ids, (!rest.is_empty()).then(|| rest.to_owned())) }
            }
            "approvals" if args.is_empty() => {
                ensure!(self.data.card.is_none(), "answer the card first");
                self.picker = true;
                self.local_card();
                // The picker takes digits: the command leaves the input.
                self.input.remember();
                return Ok(None);
            }
            "approvals" => {
                let approvals: Approvals = args.parse().context("usage /approvals auto|bypass|ask")?;
                if approvals == Approvals::Bypass {
                    self.role_edit = Some((RoleEdit::Bypass, String::new()));
                    return Ok(None);
                }
                Command::Approvals(approvals, None)
            }
            "model" | "effort" | "agent" => {
                let edit = match name { "model" => RoleEdit::Model, "effort" => RoleEdit::Effort, _ => RoleEdit::Agent };
                let (first, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
                let target = first.trim_start_matches('@').parse::<Role>().ok();
                let limited = self.data.runtime.limits.keys().next().copied().unwrap_or(Role::Executor);
                let role = target.unwrap_or(if self.tab == Tab::Roles { Role::ALL[self.role_index] } else { limited });
                let value = if target.is_some() { rest.trim() } else { args };
                if value.is_empty() {
                    self.open_role_edit(role, edit)?;
                    return Ok(None);
                }
                return self.edit_spec(ctx, role, edit, value).map(Some);
            }
            _ => anyhow::bail!("unknown command /{name}"),
        };
        Ok(Some(Action::Command(command)))
    }

    fn edit_spec(&self, ctx: &Ctx, role: Role, edit: RoleEdit, value: &str) -> Result<Action> {
        use anyhow::Context;
        let mut spec = self.role_spec(role)?;
        match edit {
            RoleEdit::Agent => {
                let agent = AgentKind::parse(value).context("use claude, codex or agy")?;
                spec = super::crew_new::agent_defaults(ctx, agent);
            }
            RoleEdit::Model => spec.model = value.to_owned(),
            RoleEdit::Effort => spec.effort = value.to_owned(),
            RoleEdit::Preset | RoleEdit::Bypass => unreachable!(),
        }
        Ok(Action::Command(Command::SetRole(role, Some(spec))))
    }

    fn role_spec(&self, role: Role) -> Result<RoleConfig> {
        use anyhow::Context;
        self.data.row.roles.get(&role).and_then(Option::as_ref).cloned().with_context(|| format!("{role} is off"))
    }

    /// Shared subagents enabled for the role's agent.
    fn available_subagents(&self, ctx: &Ctx, spec: &RoleConfig) -> Vec<String> {
        crate::settings::subagents_for(&ctx.paths, &ctx.cfg, spec.agent).into_iter().map(|(name, _, _)| name).collect()
    }

    fn subagent_key(&mut self, ctx: &Ctx, key: crossterm::event::KeyEvent) -> Result<Option<Action>> {
        use crossterm::event::KeyCode;
        let role = Role::ALL[self.role_index];
        let spec = self.role_spec(role)?;
        let names = self.available_subagents(ctx, &spec);
        let at = self.subs.unwrap_or(0).min(names.len().saturating_sub(1));
        match key.code {
            KeyCode::Up => self.subs = Some(at.saturating_sub(1)),
            KeyCode::Down => self.subs = Some((at + 1).min(names.len().saturating_sub(1))),
            KeyCode::Esc | KeyCode::Char('s') | KeyCode::Char('q') => self.subs = None,
            KeyCode::Char(' ') | KeyCode::Enter if !self.read_only() && !names.is_empty() => {
                let mut spec = spec;
                spec.toggle_subagent(&names[at], &names);
                return Ok(Some(Action::Command(Command::SetRole(role, Some(spec)))));
            }
            _ => {}
        }
        Ok(None)
    }

    fn role_key(&mut self, ctx: &Ctx, key: crossterm::event::KeyEvent) -> Result<Option<Action>> {
        use crossterm::event::{KeyCode, KeyModifiers};
        match key.code {
            KeyCode::Up => self.role_index = self.role_index.saturating_sub(1),
            KeyCode::Down => self.role_index = (self.role_index + 1).min(Role::ALL.len() - 1),
            _ if self.read_only() => {}
            _ => {
                let role = Role::ALL[self.role_index];
                return Ok(match key.code {
                    KeyCode::Char('a') => {
                        let current = self.role_spec(role)?.agent;
                        let agent = AgentKind::ALL[(current.index() + 1) % AgentKind::ALL.len()];
                        Some(Action::Command(Command::SetRole(role, Some(super::crew_new::agent_defaults(ctx, agent)))))
                    }
                    KeyCode::Char('o') => {
                        anyhow::ensure!(!role.required(), "{role} is required");
                        let spec = if self.role_spec(role).is_ok() { None } else {
                            ctx.cfg.crew.preset("default")?[&role].clone()
                                .or_else(|| Some(super::crew_new::agent_defaults(ctx, AgentKind::Claude)))
                        };
                        Some(Action::Command(Command::SetRole(role, spec)))
                    }
                    KeyCode::Char('m') | KeyCode::Char('e') => {
                        self.role_spec(role)?;
                        let edit = if key.code == KeyCode::Char('m') { RoleEdit::Model } else { RoleEdit::Effort };
                        self.role_edit = Some((edit, String::new()));
                        None
                    }
                    KeyCode::Char('p') => Some(Action::Edit(role)),
                    KeyCode::Char('s') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        let spec = self.role_spec(role)?;
                        anyhow::ensure!(role.access() != crate::crew::model::Access::ToolsOnly, "{role} uses no subagents");
                        self.sub_names = self.available_subagents(ctx, &spec);
                        anyhow::ensure!(!self.sub_names.is_empty(), "no shared subagents for {}", spec.agent.name());
                        self.subs = Some(0);
                        None
                    }
                    KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        self.role_edit = Some((RoleEdit::Preset, String::new()));
                        None
                    }
                    _ => None,
                });
            }
        }
        Ok(None)
    }

    pub(super) fn cancel(&mut self) -> bool { self.role_edit.take().is_some() || self.close_picker() || self.subs.take().is_some() || self.diff.cancel() }

    pub(super) fn submitted(&mut self, request: i64) {
        self.pending.push(request);
        self.allow = None;
        if !self.panel { self.input.remember(); }
    }

}

fn ensure_args_empty(args: &str) -> Result<()> {
    anyhow::ensure!(args.is_empty(), "this command takes no arguments");
    Ok(())
}

fn one(frame: &mut Frame, rect: Rect, text: impl Into<Line<'static>>) {
    frame.render_widget(Paragraph::new(text.into()), rect);
}

pub(super) fn draw(frame: &mut Frame, console: &Console, config: &Path, message: Option<&str>) {
    let area = frame.area();
    let data = &console.data;
    let compact = area.width < 94 || area.height < 17;
    let prompt = if console.team { "Read-only" } else if data.card.as_ref().is_some_and(Card::takes_answer) { "Answer" }
        else if console.tab == Tab::Plan { "Plan change" } else { "Message" };
    let focused = !console.panel && !console.read_only();
    let input_rows = super::crew_input::wrap(&format!("{prompt} › {}", console.input.display(focused)), usize::from(area.width));
    let input_height = input_rows.len().clamp(1, if compact { 2 } else { 4 }) as u16;
    let card = data.card.as_ref().map(|card| card.lines(area.width, 
        usize::from(area.height.saturating_sub(3 + u16::from(compact) + input_height)).min(5), console.allowing()));
    let [header, summary, body, card_area, input, footer] = Layout::vertical([
        Constraint::Length(1), Constraint::Length(u16::from(compact)),
        Constraint::Min(1), Constraint::Length(card.as_ref().map_or(0, Vec::len) as u16),
        Constraint::Length(input_height), Constraint::Length(1),
    ]).areas(area);
    if let Some(card) = card { frame.render_widget(Paragraph::new(card), card_area); }
    let done = data.tasks.iter().filter(|task| matches!(task.status, TaskStatus::Accepted | TaskStatus::Skipped)).count();
    let tokens = crate::usage::fmt_tokens(data.runtime.tokens.min(i64::MAX as u64) as i64);
    let state = if data.rate_text().is_some() {
        let reset = data.runtime.limits.values().copied().collect::<Option<Vec<_>>>().and_then(|r| r.into_iter().max());
        format!("⏸ rate limit {}", reset.map_or("?".into(), crate::crew::engine::clock_text))
    } else { data.row.status.clone() };
    let stats = format!("{state} {done}/{} · {} · {tokens} tok · {}", data.tasks.len(), data.elapsed(), data.row.approvals);
    let title = truncate(&data.title, usize::from(area.width).saturating_sub(stats.chars().count() + 3).max(8));
    one(frame, header, Line::from(vec![Span::styled(title, theme::bold()), Span::raw(format!(" · {stats}"))]));
    if compact {
        let active = data.roles.iter().find(|role| role.status == "running" || role.status == "waiting");
        let task = data.tasks.iter().find(|task| !matches!(task.status, TaskStatus::Accepted | TaskStatus::Skipped));
        let role = active.map_or_else(|| "—".into(), |role| role.running.iter()
            .fold(role_name(role.role).to_owned(), |text, name| format!("{text} ▸ {name}")));
        let title = task.map_or("—", |task| task.input.title.as_str());
        one(frame, summary, Line::styled(format!("Roles {role} · Tasks {done}/{} {title}", data.tasks.len()), theme::dim()));
    }
    let right = if compact { body } else {
        let [left, right] = Layout::horizontal([Constraint::Length(37), Constraint::Min(1)]).areas(body);
        draw_sidebar(frame, left, console, &tokens);
        right
    };
    let [tabs, notice, content] = Layout::vertical([
        Constraint::Length(1), Constraint::Length(u16::from(console.read_only())), Constraint::Min(0),
    ]).areas(right);
    let tabs_line = [(Tab::Chat, console.chat.label()), (Tab::Plan, "2 Plan".into()),
        (Tab::Diff, "3 Diff".into()), (Tab::Roles, "4 Roles".into())].into_iter()
        .filter(|(tab, _)| *tab != Tab::Plan || data.plan.is_some())
        .flat_map(|(tab, name)| [Span::styled(name, if tab == console.tab { theme::pill() } else { theme::plain() }), Span::raw("  ")])
        .collect::<Vec<_>>();
    one(frame, tabs, Line::from(tabs_line));
    if console.team {
        one(frame, notice, Line::styled("Team workspace crew · read-only", theme::warn()));
    } else if console.external {
        one(frame, notice, Line::styled("Running in another frag process · read-only", theme::warn()));
    }
    match console.tab {
        Tab::Chat => console.chat.draw(frame, content, console.panel),
        Tab::Plan => draw_plan(frame, content, data, console.plan_scroll, &console.plan_max),
        Tab::Roles => draw_roles(frame, content, console, config),
        Tab::Diff => console.diff.draw(frame, content),
    }
    let window = super::crew_input::window(&input_rows, usize::from(input.height));
    frame.render_widget(Paragraph::new(window)
        .style(if focused { theme::accent() } else { theme::dim() }), input);
    let hint = if let Some((edit, text)) = &console.role_edit {
        let label = match edit { RoleEdit::Agent => "Agent", RoleEdit::Model => "Model", RoleEdit::Effort => "Effort",
            RoleEdit::Preset => "Preset name", RoleEdit::Bypass => "Bypass skips write approvals. Type bypass to confirm" };
        // The sidebar with the selection is hidden on a small terminal: name the role.
        let role = match edit { RoleEdit::Model | RoleEdit::Effort => format!(" · {}", role_name(Role::ALL[console.role_index])),
            _ => String::new() };
        format!("{label}{role} › {text}▏")
    } else if console.tab == Tab::Diff && console.panel { console.diff.hint(!console.read_only(), data.can_finish()) }
    else if console.tab == Tab::Roles && console.panel && console.subs.is_some() {
        "↑↓ Subagent · space Toggle · esc Close".into()
    } else if console.tab == Tab::Roles && console.panel && !console.read_only() {
        if frame.area().width < 90 { "↑↓ Role · a m e o · s Subagents · p Prompt".into() }
        else { "↑↓ Role · a Agent · m Model · e Effort · o On/off · s Subagents · p Prompt · ^s Preset".into() }
    } else if console.tab == Tab::Plan && console.panel { "↑↓ Scroll · tab Focus · esc Back".into() }
    else if console.tab == Tab::Chat && console.panel {
        if frame.area().width < 70 { "↑↓ Scroll · enter Expand · f Filter".into() }
        else if frame.area().width < 100 || console.read_only() { "↑↓ Scroll · enter Expand · f Filter · tab Focus · esc Back".into() }
        else { "↑↓ Scroll · enter Expand · f Filter · r Role · a m e o · tab Focus · esc Back".into() }
    } else if let Some(text) = data.rate_text().filter(|_| focused && console.input.text().is_empty()) {
        if frame.area().width < 70 { "rate limit · /agent switches the agent · /resume".into() }
        else { format!("{text} · /agent <agent> switches it") }
    } else if focused && frame.area().height < 8 && data.card.as_ref().is_some_and(|_| console.input.text().is_empty()) {
        data.card.as_ref().map_or_else(String::new, |card| card.hint(console.allowing()))
    } else if focused && frame.area().width < 56 { "enter Send · tab Focus · esc Back".into() }
    else if focused && console.tab == Tab::Chat && frame.area().width >= 80 {
        "enter Send · alt+enter New line · pgup/pgdn Scroll · tab Focus · esc Back".into()
    } else if focused { "enter Send · alt+enter New line · tab Focus · esc Back".into() }
    else { "tab Focus · esc Back".into() };
    one(frame, footer, Line::styled(message.unwrap_or(&hint).to_owned(), theme::key()));
}

fn draw_roles(frame: &mut Frame, area: Rect, console: &Console, config: &Path) {
    let data = &console.data;
    let selected = Role::ALL[console.role_index];
    let mut lines = Vec::new();
    let narrow = area.width < 90;
    let full_table = area.height >= 8;
    let context = |role| data.runtime.role_context.get(&role)
        .map_or_else(|| "-".into(), |usage| format!("{}%", usage.percent()));
    if full_table {
        let header = if narrow { "Role         ctx  Model · Effort · Tokens · State" }
            else { "Role         ctx  Agent · Model · Effort · Access · Subagents · Tokens · State" };
        lines.push(Line::styled(header, theme::bold()));
    }
    lines.extend(data.roles.iter().filter(|role| full_table || role.role == selected).map(|role| {
        let subagents = data.row.roles.get(&role.role).and_then(Option::as_ref).map_or("—".into(), |spec| {
            if spec.subagents.is_empty() { role.subagents.to_string() }
            else if spec.subagents[0] == crate::crew::config::NO_SUBAGENTS { "none".into() } else { spec.subagents.join(", ") }
        });
        let running = role.running.iter().map(|name| format!(" ▸ {name}")).collect::<String>();
        let ctx = context(role.role);
        let ctx = if full_table { format!("{ctx:<4}") } else { format!("ctx {ctx}") };
        let prefix = format!("{:<12} {ctx}", role_name(role.role));
        let config = role.agent.map_or("off".into(), |agent| format!("{} {} {}", agent.name(), role.model, role.effort));
        let text = if narrow {
            let short = role.agent.map_or("off".into(), |_| format!("{} {}", role.model, role.effort));
            format!("{prefix} {short} · {} · {}{running}", role.tokens, role.status)
        } else {
            format!("{prefix} {config} · {} · {subagents}{running} · {} · {}",
                role.role.access(), role.tokens, role.status)
        };
        Line::styled(text, if role.role == selected && console.panel { theme::selected() } else { theme::plain() })
    }));
    if let Some(at) = console.subs {
        let spec = data.row.roles.get(&selected).and_then(Option::as_ref);
        lines.push(Line::styled(format!("Subagents of {selected} · space toggles · esc closes"), theme::bold()));
        let room = usize::from(area.height).saturating_sub(lines.len()).max(1);
        let first = (at + 1).saturating_sub(room);
        lines.extend(console.sub_names.iter().enumerate().skip(first).take(room).map(|(i, name)| {
            let on = spec.is_some_and(|spec| spec.allows_subagent(name));
            Line::styled(format!("[{}] {name}", if on { "x" } else { " " }), if i == at { theme::selected() } else { theme::plain() })
        }));
    } else if let Some(role) = data.roles.iter().find(|role| role.role == selected) {
        let detail_room = usize::from(area.height).saturating_sub(lines.len());
        match (!console.team).then(|| crate::crew::prompts::additions(config, selected)) {
            Some(Ok(Some(_))) => {
                let path = format!("roles/{selected}.md");
                let prompt = format!("Prompt built-in + {path}");
                let width = usize::from(area.width);
                if prompt.len() <= width {
                    if detail_room > 2 { lines.push(Line::raw("")); }
                    lines.push(Line::raw(prompt));
                } else {
                    let compact = format!("Prompt {path}");
                    let path_lines = super::ui::wrap_line(&Line::raw(path), width);
                    if detail_room > path_lines.len() {
                        if detail_room > path_lines.len() + 2 { lines.push(Line::raw("")); }
                        lines.push(Line::raw("Prompt built-in +"));
                        lines.extend(path_lines);
                    } else if compact.len() <= width {
                        lines.push(Line::raw(compact));
                    } else {
                        lines.extend(path_lines);
                    }
                }
            }
            Some(source) => {
                if detail_room > 2 { lines.push(Line::raw("")); }
                lines.push(Line::raw(if source.is_ok() { "Prompt built-in" } else { "Prompt unavailable" }));
            }
            None => {}
        }
        lines.extend([
            Line::raw(format!("ctx {} · {} turns · Native ID {}", context(selected), role.turns, role.native.as_deref().unwrap_or("—"))),
            Line::raw(format!("Last assignment · {}", role.assignment.as_deref().unwrap_or("—"))),
            Line::raw(format!("Last result · {}", role.result.as_deref().unwrap_or("—"))),
        ]);
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_plan(frame: &mut Frame, area: Rect, data: &Overview, scroll: u16, max: &std::cell::Cell<u16>) {
    let Some(plan) = &data.plan else { return };
    let lines = if let Some(snapshot) = &data.snapshot {
        let mut lines = snapshot.plan.lines().map(|line| Line::raw(line.to_owned())).collect::<Vec<_>>();
        for task in &data.tasks {
            lines.push(Line::raw(""));
            lines.push(Line::styled(format!("#{} {} · {} · {} tries", task.ord, task.input.title, task.status, task.tries), theme::bold()));
            if snapshot.plan.is_empty() {
                lines.push(Line::raw(task.input.details_md.clone()));
            }
            for (_, role, text) in snapshot.results.iter().filter(|(id, _, _)| *id == task.id) {
                lines.push(Line::raw(format!("{} · {text}", role_name(*role))));
            }
        }
        lines
    } else {
        data.tasks.iter().filter(|task| (plan.first..=plan.last).contains(&task.ord)).flat_map(|task| [
            Line::styled(format!("{}. {}", task.ord, task.input.title), theme::bold()),
            Line::raw(task.input.details_md.clone()),
            Line::raw(format!("Verify · {}", task.input.verify_md)),
            Line::raw(""),
        ]).collect()
    }.iter().flat_map(|line| super::ui::wrap_line(line, usize::from(area.width).max(1))).collect::<Vec<_>>();
    let most = lines.len().saturating_sub(usize::from(area.height));
    max.set(most.min(usize::from(u16::MAX)) as u16);
    let scroll = usize::from(scroll).min(most);
    frame.render_widget(Paragraph::new(lines.into_iter().skip(scroll).collect::<Vec<_>>()), area);
}

fn role_lines(data: &Overview, selected: Option<Role>, details: bool, width: usize) -> Vec<Line<'static>> {
    data.roles.iter().flat_map(|role| {
        let mark = if selected == Some(role.role) { theme::selected() } else { theme::bold() };
        let mut spans = vec![Span::styled(format!("{:<12}", role_name(role.role)), mark)];
        if let Some(agent) = role.agent {
            spans.push(Span::styled(agent.name(), theme::agent(agent)));
            // A long model name gives way to the effort, which would be cut at the pane edge.
            let room = width.saturating_sub(12 + agent.name().chars().count() + 2 + role.effort.chars().count());
            let model = if role.model.chars().count() > room && room > 1 {
                format!("{}…", role.model.chars().take(room - 1).collect::<String>())
            } else { role.model.clone() };
            spans.push(Span::raw(format!(" {model} {}", role.effort)));
        } else {
            spans.push(Span::raw("off"));
        }
        let running = role.running.iter().map(|name| format!("▸ {name}")).collect::<Vec<_>>().join(" ");
        if !details && !running.is_empty() { spans.push(Span::styled(format!(" {running}"), theme::dim())); }
        let mut lines = vec![Line::from(spans)];
        if details {
            let subagents = if running.is_empty() { format!("{} subagents", role.subagents) } else { running };
            lines.push(Line::styled(format!("  {} · {} tok · {subagents}", role.status, role.tokens), theme::dim()));
        }
        lines
    }).collect()
}

/// "+12 -3" from the summary line of `git diff --stat`, or nothing when it has none.
fn line_stat(stat: &str) -> Option<String> {
    let summary = stat.lines().last()?;
    let count = |word: &str| summary.split(',').find(|part| part.contains(word))
        .and_then(|part| part.split_whitespace().next()?.parse::<u64>().ok()).unwrap_or(0);
    summary.contains("changed").then(|| format!("+{} -{}", count("insertion"), count("deletion")))
}

fn draw_sidebar(frame: &mut Frame, area: Rect, console: &Console, tokens: &str) {
    let data = &console.data;
    let [roles, tasks, crew] = Layout::vertical([
        Constraint::Length(if area.height >= 23 { 12 } else { 7 }), Constraint::Min(2),
        Constraint::Length(6 + u16::from(data.continued.is_some()) + u16::from(!console.quotas.is_empty())),
    ]).areas(area);
    let selected = (console.panel && !console.read_only()).then(|| Role::ALL[console.role_index]);
    let role_lines = role_lines(data, selected, area.height >= 23, usize::from(super::ui::pane("", false).inner(roles).width));
    frame.render_widget(Paragraph::new(role_lines).block(super::ui::pane("Roles", false)), roles);
    let task_lines = data.tasks.iter().flat_map(|task| {
        let diff = task.diff_stat.as_deref().and_then(|stat| serde_json::from_str::<DiffStat>(stat).ok())
            .map_or_else(String::new, |stat| {
                let files = stat.files.len();
                let lines = line_stat(&stat.stat).map_or_else(String::new, |lines| format!(" {lines}"));
                format!(" · {files} file{}{lines}", if files == 1 { "" } else { "s" })
            });
        let tries = if task.tries > 1 { format!(" · try {}", task.tries) } else { String::new() };
        // Wrapped lines hang under the title, not under the task number.
        let indent = task.ord.to_string().len() + 1;
        let text = format!("{} · {}{tries}{diff}", task.input.title, task.status);
        let width = usize::from(super::ui::pane("", false).inner(tasks).width).saturating_sub(indent).max(1);
        super::app::wrap_text(&text, width).into_iter().enumerate().map(move |(i, line)| {
            Line::raw(if i == 0 { format!("{} {line}", task.ord) } else { format!("{:indent$}{line}", "") })
        }).collect::<Vec<_>>()
    }).collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(task_lines).block(super::ui::pane("Tasks", false)), tasks);
    let tracking = data.tracker.branch.clone().unwrap_or_else(|| {
        data.tracker.roots.iter().map(|path| path.display().to_string()).collect::<Vec<_>>().join(", ")
    });
    let tracking = if tracking == data.row.cwd { String::new() } else { format!(" · {tracking}") };
    // The path keeps one line (its tail), so it never pushes the quota out of the pane.
    let width = usize::from(super::ui::pane("", false).inner(crew).width).max(2);
    let cwd = super::ui::tail_fit(&data.row.cwd, width);
    let changes = super::ui::head_fit(&format!("changes {}{}", data.row.changes, tracking), width);
    let mut text = format!("{cwd}\n{changes}\n{} · {tokens} tok · {}", data.row.approvals, data.elapsed());
    let used = data.roles.iter().filter_map(|role| role.agent).fold(Vec::new(), |mut used, agent| {
        if !used.contains(&agent) { used.push(agent); }
        used
    });
    let quotas = used.iter().filter_map(|agent| console.quotas.iter().find(|(quota, _)| quota == agent))
        .map(|(agent, quota)| format!("{} {quota}", agent.name())).collect::<Vec<_>>();
    if !console.quotas.is_empty() {
        text.push_str(&format!("\n5h {}", if quotas.is_empty() { "—".into() } else { quotas.join(" · ") }));
    }
    if let Some(old) = &data.continued {
        text.push_str(&format!("\ncontinues {}", old.chars().take(12).collect::<String>()));
    }
    frame.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }).block(super::ui::pane("Crew", false)), crew);
}

#[cfg(test)]
mod look_tests {
    #[test]
    fn fit_counts_display_cells() {
        assert_eq!(super::super::ui::tail_fit("/a/日本語", 6), "…本語");
        assert_eq!(super::super::ui::tail_fit("/ab", 5), "/ab");
        assert_eq!(super::super::ui::head_fit("changes 3 · /very/long", 10), "changes 3…");
        assert_eq!(super::super::ui::head_fit("日本語x", 4), "日…");
        // `#` + U+FE0F is one two-cell grapheme, as `wrap_line` measures it.
        let keycap = "#\u{fe0f}".repeat(6);
        assert_eq!(super::super::ui::tail_fit(&keycap, 5), format!("…{}", "#\u{fe0f}".repeat(2)));
        assert_eq!(super::super::ui::head_fit(&keycap, 5), format!("{}…", "#\u{fe0f}".repeat(2)));
    }

    #[test]
    fn line_stat_reads_the_git_summary() {
        assert_eq!(super::line_stat(" a | 3 ++-\n 2 files changed, 3 insertions(+), 1 deletion(-)\n").as_deref(), Some("+3 -1"));
        assert_eq!(super::line_stat(" 1 file changed, 2 deletions(-)").as_deref(), Some("+0 -2"));
        assert_eq!(super::line_stat(""), None);
    }
}
