use super::{crew_card::{Card, Choice}, crew_chat::Chat, crew_diff::Diff, crew_input::Input,
    crew_state::{role_abbreviation, role_name, task_icon}, theme};
use crate::cli::Ctx;
use crate::crew::{changes::{DiffStat, Tracker}, config::{RoleConfig, Roles}, db, engine::Command, model::{Approvals, ContextUsage, Role, Task, TaskStatus}};
use crate::model::{AgentKind, now_ms};
use anyhow::Result;
use ratatui::{Frame, layout::{Constraint, Layout, Rect}, style::Style, text::{Line, Span}, widgets::{Borders, Paragraph}};
use serde::Deserialize;
use rusqlite::OptionalExtension;
use std::path::Path;

pub struct Console {
    pub sid: String,
    pub(super) external: bool,
    /// The crew belongs to a team workspace: its Chat is shown read-only (no input, cards, undo or role changes).
    team: bool,
    data: Overview,
    folder_branch: Option<String>,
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
    approval_index: usize,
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
    pause_role: Option<Role>,
    permission_wait: bool,
}

struct Plan {
    id: i64,
    first: i64,
    last: i64,
    ts: i64,
    version: i64,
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
    active: Option<Assignment>,
    #[serde(default)]
    queue: Vec<Assignment>,
}

#[derive(Deserialize)]
struct Assignment {
    role: Role,
    task: Option<i64>,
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
    activity: Option<String>,
}

impl Overview {
    fn load(ctx: &Ctx, sid: &str) -> Result<Self> {
        let conn = &ctx.store.conn;
        let row = db::crew(conn, sid)?;
        let tracker = serde_json::from_str(&row.tracker)?;
        let runtime = serde_json::from_str(&row.runtime)?;
        let runtime_value: serde_json::Value = serde_json::from_str(&row.runtime)?;
        let permission_wait = runtime_value["waiting"]["Permission"].is_object();
        // The latest pause event names the pause: a new HEAD pause is a new card, never armed by an old one.
        let pause: Option<(i64, Option<String>)> = conn.query_row(
            "SELECT id,role FROM crew_events WHERE session_id=?1 AND kind IN ('paused','driver_exit')
             AND id > COALESCE((SELECT MAX(id) FROM crew_events WHERE session_id=?1 AND kind='resumed'),0)
             ORDER BY id DESC LIMIT 1",
            [sid], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        let card = Card::load(conn, sid, &row.status, Path::new(&row.cwd), &runtime_value)?
            .or_else(|| Card::paused(&row.status, &runtime_value, pause.as_ref().map_or(0, |p| p.0)));
        let pause_role = pause.and_then(|(_, role)| role?.parse().ok());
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
                COALESCE(json_extract(payload_json,'$.last'),9223372036854775807),ts,
                (SELECT COUNT(*) FROM crew_events WHERE session_id=?1 AND kind='plan')
             FROM crew_events WHERE session_id=?1 AND kind='plan' ORDER BY id DESC LIMIT 1", [sid],
            |r| Ok(Plan { id: r.get(0)?, first: r.get(1)?, last: r.get(2)?, ts: r.get(3)?, version: r.get(4)? }),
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
                (SELECT CASE WHEN e.kind='handoff' AND e.text='crew_done' AND t.ord IS NOT NULL
                        THEN 'task ' || t.ord || CASE WHEN t.tries > 1 THEN ' try ' || t.tries ELSE '' END || ' done'
                        WHEN e.kind='handoff' THEN char(31) || e.text ELSE e.text END
                 FROM crew_events e LEFT JOIN crew_tasks t ON t.id=e.task_id AND t.session_id=e.session_id
                 WHERE e.session_id=r.session_id AND e.role=r.role
                    AND e.kind IN ('message','accepted','check_failed','handoff','snapshot_result') ORDER BY e.id DESC LIMIT 1),
                CASE WHEN r.status IN ('running','waiting') THEN
                    (SELECT group_concat(json_extract(s.payload_json,'$.name'), char(31)) FROM crew_events s
                     WHERE s.session_id=r.session_id AND s.role=r.role AND s.kind='subagent_start'
                       -- Only the current turn: a crashed earlier turn leaves unmatched starts behind.
                       AND s.id > COALESCE((SELECT MAX(t.id) FROM crew_events t WHERE t.session_id=r.session_id
                           AND t.role=r.role AND t.kind='turn'), 0)
                       AND NOT EXISTS(SELECT 1 FROM crew_events e WHERE e.session_id=s.session_id AND e.id>s.id
                           AND e.parent_id=s.id AND e.kind='tool_result')) END,
                (SELECT CASE WHEN e.kind='tool_start'
                        THEN COALESCE(json_extract(e.payload_json,'$.name'),'Tool') || char(31)
                            || COALESCE(json_extract(e.payload_json,'$.files[0].path'),e.text)
                        ELSE e.text END
                 FROM crew_events e WHERE e.session_id=r.session_id AND e.role=r.role
                    AND e.kind IN ('tool_start','file_change')
                    AND e.id > COALESCE((SELECT MAX(t.id) FROM crew_events t WHERE t.session_id=r.session_id
                        AND t.role=r.role AND t.kind='turn'),0)
                 ORDER BY e.id DESC LIMIT 1)
             FROM crew_roles r WHERE r.session_id=?1")?;
        let roles = statement.query_map([sid], |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get(3)?,
            r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get::<_, Option<String>>(8)?, r.get(9)?)))?
            .map(|r| -> Result<_> {
                let (name, status, tokens, subagents, native, turns, assignment, result, running, activity) = r?;
                let running = running.map_or_else(Vec::new, |names| names.split('\u{1f}').map(str::to_owned).collect());
                let role = name.parse()?;
                let spec = row.roles.get(&role).and_then(Option::as_ref);
                Ok(RoleState {
                    role, status, tokens, subagents, running, native, turns, assignment, result, activity,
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
        if row.status == "paused" {
            for role in &mut roles {
                if role.status == "running" { role.status = "waiting".into(); }
                role.running.clear();
            }
        }
        Ok(Self { title: ctx.store.session(sid)?.title, row, tracker, tasks, roles, runtime, plan, snapshot, branch_open, card, continued, worked_until, pause_role, permission_wait })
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
    fn elapsed_seconds(&self) -> i64 {
        let start = self.runtime.started_at.max(self.runtime.window_at);
        // A crew that waits for your answer does not work: its clock stands still until the answer.
        let end = if self.row.status == "running" { now_ms() } else { self.worked_until.unwrap_or(start) };
        end.saturating_sub(start).max(0) / 1000
    }

    fn elapsed(&self) -> String {
        let seconds = self.elapsed_seconds();
        if seconds < 60 { format!("{seconds} sec") } else { format!("{} min", seconds / 60) }
    }
}

impl Console {
    pub(super) fn open(ctx: &Ctx, sid: String, external: bool) -> Result<Self> {
        let mut chat = Chat::default();
        chat.refresh(ctx, &sid)?;
        let team = ctx.store.session(&sid)?.workspace != "personal";
        let mut data = Overview::load(ctx, &sid)?;
        if team { data.card = None; }
        let folder_branch = if team || data.tracker.branch.is_some() { None } else { folder_branch(&data.row.cwd) };
        Ok(Self { picker: false, approval_index: 0, dismissed: None, folder_branch,
            data, sid, external, team, panel: false, tab: Tab::Chat, chat,
            input: Input::default(), allow: None, armed: None, plan_scroll: 0, plan_max: Default::default(), pending: Vec::new(), diff: Diff::default(), role_index: 0, role_edit: None, subs: None, sub_names: Vec::new(), overwrite: None,
            quotas: Vec::new(),
        })
    }

    /// The agents of this crew's roles.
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
            self.diff.numbers = data.task_numbers();
            self.diff.refresh(&data.tracker)
        } else { Ok(()) };
        if data.card.as_ref().is_some_and(|card| self.data.card.as_ref().is_none_or(|old| old.id != card.id)) {
            // Allow is chosen on one card only, however the input looks.
            self.allow = None;
            if self.input.text().is_empty() { self.panel = false; }
        }
        if data.row.cwd != self.data.row.cwd && !self.team && data.tracker.branch.is_none() {
            self.folder_branch = folder_branch(&data.row.cwd);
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

    #[cfg(test)]
    pub(super) fn elapsed_seconds(&self) -> i64 { self.data.elapsed_seconds() }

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
                if card.is_approvals() {
                    match key.code {
                        KeyCode::Up => { self.approval_index = self.approval_index.saturating_sub(1); return Ok(None); }
                        KeyCode::Down => { self.approval_index = (self.approval_index + 1).min(2); return Ok(None); }
                        KeyCode::Enter => {
                            let choice = card.approval_choice(self.approval_index);
                            return self.card_choice(choice);
                        }
                        _ => {}
                    }
                }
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
                self.diff.numbers = self.data.task_numbers();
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
                self.approval_index = match self.data.row.approvals.as_str() { "ask" => 1, "bypass" => 2, _ => 0 };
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
    if area.is_empty() { return; }
    let narrow = area.width < 100 || area.height < 24;
    let bare = area.height < 14 || area.width < 24;
    let gap = u16::from(area.height >= 34);
    let margin = if area.width >= 100 && !narrow { 2 } else { u16::from(area.width >= 32) };
    let area = Rect::new(area.x + margin, area.y, area.width - 2 * margin, area.height);
    let summary_rows = if narrow && area.height >= 8 {
        if bare && console.panel && console.tab == Tab::Roles { u16::from(area.width < 40) } else { 2 }
    } else { 0 };
    let [header, _, summary, main, _, footer] = Layout::vertical([
        Constraint::Length(1), Constraint::Length(gap), Constraint::Length(summary_rows),
        Constraint::Min(0), Constraint::Length(gap), Constraint::Length(u16::from(area.height >= 3)),
    ]).areas(area);
    draw_header(frame, header, &console.data, narrow);
    if summary_rows > 0 { draw_summary(frame, summary, &console.data); }
    let right = if narrow { main } else {
        let [left, _, right] = Layout::horizontal([
            Constraint::Length(47), Constraint::Length(1), Constraint::Min(1),
        ]).areas(main);
        draw_sidebar(frame, left, console, gap);
        right
    };
    draw_right(frame, right, console, config, narrow, bare, gap);
    draw_footer(frame, footer, console, message);
}

fn draw_header(frame: &mut Frame, area: Rect, data: &Overview, narrow: bool) {
    let (state, style) = data.phase();
    let mut right = vec![Span::styled(format!(" {state} "), theme::filled(style))];
    if !narrow {
        right.extend([
            Span::styled(format!("   {} · {} tok · approvals ", data.elapsed(), data.tokens()), theme::dim()),
            Span::styled(data.row.approvals.clone(), approval_style(&data.row.approvals)),
            Span::styled("     esc", theme::key()), Span::raw(" Back"),
        ]);
    }
    let left = vec![Span::styled("◆ frag", theme::brand()), Span::raw("   "), Span::styled(data.title.clone(), theme::bold())];
    one(frame, area, aligned(left, right, usize::from(area.width)));
}

fn aligned(mut left: Vec<Span<'static>>, right: Vec<Span<'static>>, width: usize) -> Line<'static> {
    let right_width = right.iter().map(Span::width).sum::<usize>();
    let room = width.saturating_sub(right_width + usize::from(!right.is_empty()));
    let mut remaining = room;
    left.retain_mut(|span| {
        if remaining == 0 { return false; }
        if span.width() > remaining {
            span.content = super::ui::head_fit(&span.content, remaining).into();
        }
        remaining = remaining.saturating_sub(span.width());
        true
    });
    let left_width = left.iter().map(Span::width).sum::<usize>();
    if !right.is_empty() {
        left.push(Span::raw(" ".repeat(width.saturating_sub(left_width + right_width))));
        left.extend(right);
    }
    Line::from(left)
}

fn title(text: impl Into<String>, style: Style) -> Line<'static> {
    Line::from(vec![Span::raw("─"), Span::styled(format!(" {} ", text.into()), style.patch(theme::bold()))])
}

fn note(text: impl Into<String>) -> Line<'static> {
    super::ui::edge_spans(vec![Span::raw(text.into())])
}

fn chat_filter(console: &Console) -> String {
    let label = console.chat.label();
    label.strip_prefix("1 Chat (").and_then(|label| label.strip_suffix(')')).unwrap_or("all roles").into()
}

fn draw_right(frame: &mut Frame, area: Rect, console: &Console, config: &Path, narrow: bool, bare: bool, gap: u16) {
    let data = &console.data;
    let width = area.width.saturating_sub(if bare { 0 } else { 4 });
    let focused = !console.panel && !console.read_only();
    let prompt = if console.read_only() { "Message · Read-only" }
        else if data.card.as_ref().is_some_and(Card::takes_answer) { "Answer" } else { "Message" };
    let addressed = console.input.text().split_whitespace().next().and_then(|s| s.strip_prefix('@'))
        .and_then(|s| s.parse().ok()).or_else(|| data.card.as_ref().filter(|c| c.takes_answer()).map(|c| c.role));
    let target = role_name(addressed.unwrap_or(Role::Coordinator));
    let empty = console.input.text().is_empty();
    let input_prefix = if console.read_only() { if bare { prompt.into() } else { String::new() } }
        else if bare { format!("{prompt} › ") } else { "› ".into() };
    let placeholder = if console.read_only() { "" }
        else if prompt == "Answer" { "Type an answer" }
        else if width < 82 || narrow && width < 90 { "to Coordinator · @role · /command" }
        else { "Write to the Coordinator; @role for one role; / for commands such as /approvals" };
    let input_rows = super::crew_input::wrap(&format!("{input_prefix}{}",
        if empty { placeholder.into() } else { console.input.display(focused) }), usize::from(width));
    let border = if bare { 0 } else { 2 };
    let has_card = !console.team && (data.card.is_some() || console.role_edit.is_some()
        || console.tab == Tab::Diff && console.panel && console.diff.confirming());
    let card_gap = gap * u16::from(has_card);
    let reserve = gap + 1 + u16::from(has_card) * (card_gap + border.max(1) + 1);
    let input_max = area.height.saturating_sub(reserve + border).clamp(1, if bare { 2 } else { 4 });
    let input_lines = if bare && has_card { 1 } else { (input_rows.len() as u16).clamp(1, input_max) };
    let card = has_card.then(|| {
        let room = area.height.saturating_sub(reserve + border + input_lines);
        let cap = if bare { 1 } else { usize::from((room + 1).clamp(1, 5)) };
        console_card(console, width, bare, cap)
    }).flatten();
    let card_height = card.as_ref().map_or(0, |(_, _, _, rows)| rows.len() as u16 + border.max(1));
    let notice_height = u16::from(console.read_only());
    let [body, _, card_area, _, input] = Layout::vertical([
        Constraint::Min(0), Constraint::Length(card_gap), Constraint::Length(card_height),
        Constraint::Length(gap), Constraint::Length(border + input_lines),
    ]).areas(area);

    let tabs = [(Tab::Chat, "1 Chat"), (Tab::Plan, "2 Plan"), (Tab::Diff, "3 Diff"), (Tab::Roles, "4 Roles")];
    let mut tabs_line = if bare { Vec::new() } else { vec![Span::styled("─ ", theme::line())] };
    for (tab, label) in tabs {
        let label = if narrow && tab != Tab::Chat && tab != console.tab { &label[..1] } else { label };
        let available = tab != Tab::Plan || data.plan.is_some();
        let style = if tab == console.tab { theme::pill() } else if available { theme::plain() } else { theme::dim() };
        tabs_line.push(Span::styled(format!(" {label} "), style));
    }
    let body_note = match console.tab {
        Tab::Chat => format!("{} · f Filter", chat_filter(console)),
        Tab::Plan => "type in the Chat to change it".into(),
        Tab::Roles => "changes apply from the next turn".into(),
        Tab::Diff => match data.row.changes.as_str() {
            "snapshots" => format!("snapshots · {}", data.snapshot_count()),
            "git" => format!("git · {}", data.tracker.branch.as_deref().unwrap_or("—")),
            _ => "changes off".into(),
        },
    };
    let body_frame = super::ui::crew_pane(Line::from(tabs_line.clone()), theme::line());
    let body_frame = if console.tab == Tab::Roles && !bare && area.height < 14 {
        body_frame.borders(Borders::TOP | Borders::LEFT | Borders::RIGHT)
    } else { body_frame };
    let body_frame = if tabs_line.iter().map(Span::width).sum::<usize>() + note(&body_note).width() + 2
        <= usize::from(body.width) { body_frame.title(note(&body_note)) } else { body_frame };
    let inner = if bare || body.height < 2 {
        let [tabs_area, inner] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(body);
        let right = vec![Span::styled(body_note, theme::dim())];
        let width = usize::from(tabs_area.width);
        let right = if tabs_line.iter().chain(&right).map(Span::width).sum::<usize>() + 2 <= width { right } else { Vec::new() };
        one(frame, tabs_area, aligned(tabs_line, right, width));
        inner
    } else {
        let inner = body_frame.inner(body);
        frame.render_widget(body_frame, body);
        inner
    };
    let [notice, content] = Layout::vertical([Constraint::Length(notice_height), Constraint::Min(0)]).areas(inner);
    if console.team {
        one(frame, notice, Line::styled("Team workspace crew · read-only", theme::warn()));
    } else if console.external {
        one(frame, notice, Line::styled("Running in another frag process · read-only", theme::warn()));
    }
    if !content.is_empty() {
        match console.tab {
            Tab::Chat => console.chat.draw(frame, content, console.panel),
            Tab::Plan => draw_plan(frame, content, data, console.plan_scroll, &console.plan_max),
            Tab::Roles => draw_roles(frame, content, console, config),
            Tab::Diff => console.diff.draw(frame, content),
        }
    }

    if let Some((heading, detail, style, rows)) = card {
        if bare {
            let [head, content] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(card_area);
            one(frame, head, Line::styled(heading, style.patch(theme::bold())));
            frame.render_widget(Paragraph::new(rows), content);
        } else {
            let pane = super::ui::crew_pane(title(&heading, style), style);
            let pane = if title(heading, style).width() + note(&detail).width() + 2 <= usize::from(card_area.width)
                && !detail.is_empty() { pane.title(note(detail)) } else { pane };
            frame.render_widget(Paragraph::new(rows).block(pane), card_area);
        }
    }

    let mut input_pane = super::ui::crew_pane(title(prompt, theme::plain()), if focused { theme::accent() } else { theme::line() });
    if !console.read_only() && width >= 35 {
        input_pane = input_pane.title(note(format!("to {target}")))
            .title_bottom(note("alt+enter New line · ↑ History"));
    }
    let text_style = if empty || console.read_only() { theme::dim() } else { theme::plain() };
    let rows = super::crew_input::window(&input_rows, usize::from(input_lines));
    let mut rows = rows.split('\n').map(|row| Line::styled(row.to_owned(), text_style)).collect::<Vec<_>>();
    if let Some(first) = rows.first_mut()
        && let Some(text) = first.to_string().strip_prefix(&input_prefix) {
        *first = Line::from(vec![Span::styled(input_prefix, theme::key()), Span::styled(text.to_owned(), text_style)]);
    }
    let input_widget = Paragraph::new(rows);
    frame.render_widget(if bare { input_widget } else { input_widget.block(input_pane) }, input);
}

type CardView = (String, String, Style, Vec<Line<'static>>);

fn console_card(console: &Console, width: u16, bare: bool, cap: usize) -> Option<CardView> {
    if let Some((edit, text)) = &console.role_edit {
        let label = match edit { RoleEdit::Agent => "Agent", RoleEdit::Model => "Model", RoleEdit::Effort => "Effort",
            RoleEdit::Preset => "Preset name", RoleEdit::Bypass => "Bypass skips write approvals. Type bypass to confirm" };
        let role = role_name(Role::ALL[console.role_index]);
        let label = match edit {
            RoleEdit::Model | RoleEdit::Effort => format!("{label} · {role}"),
            _ => label.into(),
        };
        let rows = super::crew_input::wrap(&format!("{label} › {text}▏"), usize::from(width));
        let content = super::crew_input::window(&rows, cap);
        let rows = content.split('\n').map(|row| Line::raw(row.to_owned())).collect();
        return Some((label, String::new(), theme::accent(), rows));
    }
    if console.tab == Tab::Diff && console.panel && console.diff.confirming() {
        let hint = console.diff.hint(true, console.data.can_finish());
        return Some(("Confirm changes".into(), String::new(), theme::err(),
            super::ui::wrap_line(&Line::raw(hint), usize::from(width)).into_iter().take(cap).collect()));
    }
    let card = console.data.card.as_ref()?;
    let rows = card.lines(width, cap, console.allowing(), console.approval_index);
    let mut heading = card.title.clone();
    if bare {
        let detail = if card.description().is_empty() { &card.note } else { card.description() };
        if !detail.is_empty() {
            heading.push_str(" · ");
            heading.push_str(&detail.split_whitespace().collect::<Vec<_>>().join(" "));
        }
    }
    Some((heading, card.note.clone(), card.style(), rows))
}

fn draw_footer(frame: &mut Frame, area: Rect, console: &Console, message: Option<&str>) {
    if let Some(message) = message {
        one(frame, area, Line::styled(super::ui::head_fit(message, usize::from(area.width)), theme::warn()));
        return;
    }
    if !console.panel && !console.read_only() && console.role_edit.is_none()
        && console.data.card.is_none() && console.input.text().is_empty() && let Some(rate) = console.data.rate_text() {
        one(frame, area, Line::styled(super::ui::head_fit(&rate, usize::from(area.width)), theme::warn()));
        return;
    }
    let diff_hint;
    let keys = if console.role_edit.is_some() || (console.tab == Tab::Diff && console.panel && console.diff.confirming()) {
        vec![("enter", "Confirm", 0), ("esc", "Cancel", 0)]
    } else if console.read_only() && !console.panel {
        vec![("tab", "Panel", 0), ("esc", "Back", 0)]
    } else if !console.panel {
        if let Some(card) = console.data.card.as_ref().filter(|_| console.input.text().is_empty()) {
            card.footer()
        } else {
            vec![("enter", "Send", 0), ("@", "Role", 2), ("/", "Commands", 1), ("tab", "Panel", 0),
                ("esc", "Back (keeps running)", 0)]
        }
    } else if console.tab == Tab::Diff {
        diff_hint = console.diff.hint(!console.read_only(), console.data.can_finish());
        let mut keys = diff_hint.split(" · ").filter_map(|part| part.split_once(' '))
            .map(|(key, label)| (key, label, 2)).collect::<Vec<_>>();
        keys.extend([("1-4", "Tabs", 1), ("tab", "Input", 0), ("esc", "Back", 0)]);
        keys
    } else if console.tab == Tab::Roles && console.subs.is_some() {
        vec![("↑↓", "Subagent", 0), ("space", "Toggle", 0), ("esc", "Close", 0)]
    } else {
        let mut keys = match console.tab {
            Tab::Plan => vec![("↑↓", "Scroll", 1)],
            Tab::Roles if !console.read_only() => vec![("↑↓", "Role", 0), ("a m e o", "Change", 1),
                ("s", "Subagents", 2), ("p", "Prompt", 2), ("ctrl+s", "Preset", 2)],
            Tab::Roles => vec![("↑↓", "Role", 1)],
            Tab::Chat => vec![("↑↓", "Scroll", 1), ("enter", "Expand", 2), ("f", "Filter", 1), ("r", "Role", 2)],
            Tab::Diff => Vec::new(),
        };
        keys.push(("1-4", "Tabs", 1));
        if !console.read_only() && console.tab != Tab::Roles {
            if console.data.row.status == "running" { keys.push(("p", "Pause", 2)); }
            keys.push(("a m e o", "Change role", 2));
        }
        keys.extend([("tab", "Input", 0), ("esc", "Back", 0)]);
        keys
    };
    one(frame, area, Line::from(super::ui::fit_hints(&keys, usize::from(area.width))));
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

impl Overview {
    fn tokens(&self) -> String {
        crate::usage::fmt_tokens(self.runtime.tokens.min(i64::MAX as u64) as i64)
    }

    fn tasks_done(&self) -> usize {
        self.tasks.iter().filter(|task| matches!(task.status, TaskStatus::Accepted | TaskStatus::Skipped)).count()
    }

    fn assignment(&self) -> Option<&Assignment> {
        self.runtime.active.as_ref().or_else(|| self.runtime.queue.first())
    }

    fn active_task(&self) -> Option<&Task> {
        self.assignment().and_then(|a| self.tasks.iter().find(|t| Some(t.id) == a.task))
            .or_else(|| self.tasks.iter().find(|t| matches!(t.status, TaskStatus::Running | TaskStatus::Testing | TaskStatus::Reviewing)))
    }

    fn phase(&self) -> (String, Style) {
        let work = theme::accent();
        let warn = theme::warn();
        let current = self.assignment().map(|a| a.role)
            .or_else(|| self.roles.iter().find(|r| r.status == "running").map(|r| r.role));
        let task = self.active_task();
        let progress = |label| {
            let ord = task.or_else(|| self.tasks.iter().find(|t| t.status == TaskStatus::Pending)).map(|t| t.ord);
            ord.map_or_else(|| String::from(label), |n| format!("{label} {n}/{}", self.tasks.len()))
        };
        match self.row.status.as_str() {
            "waiting" => (if self.permission_wait { "! Approval" } else { "! Needs you" }.into(), warn),
            "paused" => {
                let role = if self.runtime.limit_pause {
                    (self.runtime.limits.len() == 1).then(|| self.runtime.limits.keys().next().copied()).flatten()
                } else { self.pause_role };
                (role.map_or_else(|| "Paused".into(), |r| format!("Paused · {}", role_name(r))), warn)
            }
            "done" => ("✓ Done".into(), theme::ok()),
            "stopped" => ("Stopped".into(), theme::dim()),
            "running" => (match (current, task.map(|t| t.status)) {
                (Some(Role::Planner), _) => "Planning".into(),
                (Some(Role::Executor), _) | (_, Some(TaskStatus::Running)) => progress("Executing"),
                (Some(Role::Tester), _) | (_, Some(TaskStatus::Testing)) => progress("Testing"),
                (Some(Role::Reviewer), _) | (_, Some(TaskStatus::Reviewing)) => progress("Reviewing"),
                _ if self.tasks_done() > 0 && !self.tasks.iter().any(|t| t.status == TaskStatus::Pending) => "Wrapping up".into(),
                _ => "Routing".into(),
            }, work),
            _ => ("New".into(), work),
        }
    }

    fn snapshot_count(&self) -> usize {
        self.tracker.tasks.values().map(|task| usize::from(task.before.is_some()) + usize::from(task.after.is_some())).sum()
    }

    fn role_state(&self, role: &RoleState) -> (String, Style) {
        if role.agent.is_none() { return ("off".into(), theme::dim()); }
        if self.runtime.limits.contains_key(&role.role) { return ("⏸ rate limit".into(), theme::warn()); }
        if let Some(card) = self.card.as_ref().filter(|c| c.role == role.role) {
            if card.takes_answer() { return ("? asks".into(), theme::warn()); }
            if card.is_permission() { return ("! approval".into(), theme::warn()); }
        }
        if role.status == "running" {
            let task = self.assignment().filter(|a| a.role == role.role).and_then(|a| a.task)
                .and_then(|id| self.tasks.iter().find(|task| task.id == id)).or_else(|| self.active_task());
            let text = if let Some(task) = task { format!("◐ task {}", task.ord) }
                else if role.role == Role::Planner { "◐ planning".into() } else { "◐ working".into() };
            return (text, theme::key());
        }
        if role.role == Role::Planner && let Some(plan) = &self.plan {
            return (format!("✓ plan v{}", plan.version), theme::ok());
        }
        let waiting = role.status == "waiting" || role.status == "paused"
            || matches!(self.row.status.as_str(), "running" | "waiting" | "paused") && role.role != Role::Coordinator;
        (if waiting { "waiting" } else { "idle" }.into(), theme::plain())
    }

    fn task_numbers(&self) -> std::collections::BTreeMap<crate::crew::model::TaskId, i64> {
        self.tasks.iter().map(|task| (task.id, task.ord)).collect()
    }

    fn role_activity(&self, role: &RoleState) -> String {
        if let Some(reset) = self.runtime.limits.get(&role.role) {
            return reset.map_or_else(|| "reset time unknown".into(),
                |at| format!("resets {}", crate::crew::engine::clock_text(at)));
        }
        if !role.running.is_empty() {
            return role.running.iter().map(|name| format!("▸ {name}")).collect::<Vec<_>>().join("  ");
        }
        if let Some(card) = self.card.as_ref().filter(|c| c.role == role.role)
            && (card.takes_answer() || card.is_permission()) {
            return card.description().into();
        }
        if role.role == Role::Planner && role.status != "running" && let Some(plan) = &self.plan {
            let count = self.tasks.iter().filter(|t| (plan.first..=plan.last).contains(&t.ord)).count();
            return format!("{count} {} · {}", plural(count, "task", "tasks"), crate::crew::engine::clock_text(plan.ts));
        }
        if role.status != "running" && matches!(role.role, Role::Tester | Role::Reviewer)
            && let Some((task, verdict)) = self.tasks.iter().rev().find_map(|task| {
                let check = if role.role == Role::Tester { &task.test } else { &task.review };
                let check = check.as_ref()?;
                let verdict = check.get("result").or_else(|| check.get("verdict"))?.as_str()?;
                Some((task.ord, verdict))
            }) {
            let result = match (role.role, verdict) {
                (Role::Tester, "pass") => "✓ passed",
                (Role::Reviewer, "accept") => "✓ accepted",
                (_, "fail") => "✗ failed",
                (_, "revise") => "↩ revise",
                _ => verdict,
            };
            return format!("task {task} {result}");
        }
        let text = if role.status == "running" { role.activity.as_ref().or(role.assignment.as_ref()) }
            else { role.result.as_ref().or(role.activity.as_ref()) };
        let Some(text) = text else {
            return match role.role {
                Role::Tester => "tries each task with changes",
                Role::Reviewer => "reads each task with changes",
                _ => "",
            }.into();
        };
        let text = match text.split_once('\u{1f}') {
            Some(("", handoff)) => handoff_text(handoff).to_owned(),
            Some((name, input)) => super::crew_chat::tool_summary(name, input),
            None => text.clone(),
        };
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }
}

/// What a role did last, for a crew tool that ended its turn.
fn handoff_text(tool: &str) -> &str {
    match tool {
        "crew_run" => "handed work on",
        "crew_set_tasks" => "set the tasks",
        "crew_submit_plan" => "sent the plan",
        "crew_task" => "changed a task",
        "crew_answer" => "answered a role",
        "crew_ask_user" => "asked you",
        "crew_done" => "done",
        "crew_test" => "tested the work",
        "crew_review" => "reviewed the work",
        other => other,
    }
}

fn approval_style(mode: &str) -> Style {
    if matches!(mode, "ask" | "bypass") { theme::warn().patch(theme::bold()) } else { theme::plain() }
}

fn plural<'a>(count: usize, one: &'a str, many: &'a str) -> &'a str {
    if count == 1 { one } else { many }
}

fn draw_summary(frame: &mut Frame, area: Rect, data: &Overview) {
    let [roles, tasks] = Layout::vertical([Constraint::Length(1); 2]).areas(area);
    let mut role_spans = vec![Span::styled("Roles ", theme::dim())];
    for role in &data.roles {
        let name = role_abbreviation(role.role, area.width < 62);
        if let Some(agent) = role.agent { role_spans.extend(theme::agent_codes(&[agent])); }
        let (state, style) = data.role_state(role);
        let short = match state.as_str() {
            "idle" if area.width < 62 => "○",
            "idle" | "off" => state.as_str(),
            "waiting" => "○",
            "! approval" | "? asks" => "!",
            "⏸ rate limit" => "⏸",
            _ => state.split_whitespace().next().unwrap_or(""),
        };
        role_spans.extend([Span::raw(format!(" {name} ")), Span::styled(short.to_owned(), style), Span::raw(if area.width < 62 { " " } else { "  " })]);
    }
    one(frame, roles, aligned(role_spans, Vec::new(), usize::from(roles.width)));
    let mut icons = vec![Span::styled("Tasks ", theme::dim())];
    for task in &data.tasks {
        let (icon, style) = task_icon(task.status);
        icons.push(Span::styled(format!("{icon}{} ", task.ord), style));
    }
    let tries = data.active_task().filter(|task| task.tries > 1).map_or_else(String::new, |task| format!("try {} · ", task.tries));
    let stats = vec![Span::styled(format!("{tries}{} · {}", data.tokens(), data.elapsed()), theme::dim())];
    one(frame, tasks, aligned(icons, stats, usize::from(tasks.width)));
}

/// Insertions and deletions from the summary line of a recorded git diff stat.
fn line_stat(stat: &str) -> Option<(u64, u64)> {
    let summary = stat.lines().last()?;
    let count = |word: &str| summary.split(',').find(|part| part.contains(word))
        .and_then(|part| part.split_whitespace().next()?.parse::<u64>().ok()).unwrap_or(0);
    summary.contains("changed").then(|| (count("insertion"), count("deletion")))
}

fn draw_sidebar(frame: &mut Frame, area: Rect, console: &Console, gap: u16) {
    let data = &console.data;
    let quota_rows = quota_rows(console, usize::from(area.width).saturating_sub(4 + FIELD));
    let crew_height = 8 + quota_rows.len() as u16 + u16::from(data.continued.is_some());
    let role_count = data.roles.len() as u16;
    let role_room = area.height.saturating_sub(crew_height + 2 * gap + 5);
    let role_height = (2 + 3 * role_count).min(role_room);
    let [roles, _, tasks, _, crew] = Layout::vertical([
        Constraint::Length(role_height), Constraint::Length(gap), Constraint::Min(0),
        Constraint::Length(gap), Constraint::Length(crew_height),
    ]).areas(area);
    let role_title = title("Roles", theme::plain());
    let mut pane = super::ui::crew_pane(role_title, theme::line());
    let changes = if console.read_only() { vec![] } else { vec![Span::styled("a m e o", theme::key()), Span::raw(" change · ")] };
    let hint = changes.into_iter().chain([Span::styled("4", theme::key()), Span::raw(" Roles")]).collect();
    pane = pane.title_bottom(super::ui::edge_spans(hint));
    let inner = pane.inner(roles);
    let width = usize::from(inner.width);
    let rows = usize::from(inner.height);
    let per_role = (rows / data.roles.len().max(1)).clamp(1, 3);
    let selected = Role::ALL[console.role_index];
    let last = data.roles.iter().position(|r| r.role == selected).unwrap_or(0) + 1;
    let start = last.saturating_sub(rows / per_role);
    let role_lines = data.roles.iter().skip(start).flat_map(|role| {
        let mark = if role.role == selected { "▌ " } else { "  " };
        let (state, style) = data.role_state(role);
        let mut lines = vec![aligned(
            vec![Span::styled(mark, theme::key()), Span::styled(role_name(role.role), theme::bold())],
            vec![Span::styled(state, style)], width,
        )];
        if per_role >= 2 {
            let tokens = if role.tokens == 0 { "—".into() } else { format!("{} tok", crate::usage::fmt_tokens(role.tokens)) };
            let mut profile = vec![Span::raw("  ")];
            if let Some(agent) = role.agent {
                profile.extend(theme::agent_codes(&[agent]));
                let room = width.saturating_sub(9 + Span::raw(&tokens).width() + Span::raw(&role.effort).width());
                profile.push(Span::raw(format!(" {}", super::ui::head_fit(&role.model, room))));
                if !role.effort.is_empty() {
                    profile.extend([Span::raw(" · "), Span::styled(role.effort.clone(), theme::effort(&role.effort))]);
                }
            }
            lines.push(aligned(profile, vec![Span::raw(tokens)], width));
        }
        if per_role >= 3 {
            lines.push(Line::styled(super::ui::head_fit(&format!("  {}", data.role_activity(role)), width), theme::dim()));
        }
        lines
    }).collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(role_lines).block(pane), roles);
    draw_tasks(frame, tasks, data);
    draw_crew(frame, crew, console, quota_rows);
}

fn draw_tasks(frame: &mut Frame, area: Rect, data: &Overview) {
    let pane = super::ui::crew_pane(title("Tasks", theme::plain()), theme::line());
    let pane = if data.tasks.is_empty() { pane } else {
        pane.title(note(format!("{} of {}", data.tasks_done(), data.tasks.len())))
    };
    let inner = pane.inner(area);
    let width = usize::from(inner.width);
    let height = usize::from(inner.height);
    let mut rows = Vec::new();
    if data.tasks.is_empty() {
        rows.extend(["No tasks yet. The Coordinator writes them,", "or the Planner when work needs a plan."]
            .map(|line| Line::styled(line, theme::dim())));
    }
    let current = data.active_task().and_then(|task| data.tasks.iter().position(|t| t.id == task.id)).unwrap_or(0);
    let start = current.saturating_add(1).saturating_sub(height);
    for (index, task) in data.tasks.iter().enumerate().skip(start).take(height) {
        let (icon, style) = task_icon(task.status);
        let prefix = format!("{icon} {}  ", task.ord);
        let mut suffix = Vec::new();
        if let Some((added, removed)) = task.diff_stat.as_deref().and_then(|s| serde_json::from_str::<DiffStat>(s).ok())
            .and_then(|s| line_stat(&s.stat)) {
            suffix.extend([Span::styled(format!("+{added}"), theme::ok()), Span::raw(" "), Span::styled(format!("−{removed}"), theme::err())]);
        }
        let tries = if task.tries > 1 { format!("  try {}", task.tries) } else { String::new() };
        let indent = Span::raw(&prefix).width();
        let available = width.saturating_sub(indent + tries.len() + suffix.iter().map(Span::width).sum::<usize>() + 1);
        let extra = height.saturating_sub(rows.len() + data.tasks.len().saturating_sub(index));
        let title_style = if matches!(task.status, TaskStatus::Running | TaskStatus::Testing | TaskStatus::Reviewing) {
            theme::bold()
        } else { theme::plain() };
        let mut wrapped = if extra > 0 {
            super::ui::wrap_line(&Line::raw(task.input.title.clone()), available)
        } else { Vec::new() };
        let first = if wrapped.len() > extra + 1 || wrapped.is_empty() {
            wrapped.clear();
            super::ui::head_fit(&task.input.title, available)
        } else { wrapped.remove(0).to_string() };
        rows.push(aligned(vec![Span::styled(prefix, style), Span::styled(first, title_style),
            Span::styled(tries, theme::dim())], suffix, width));
        rows.extend(wrapped.into_iter().map(|line| Line::styled(format!("{:indent$}{line}", ""), title_style)));
    }
    if rows.len() + 1 < height && !data.tasks.is_empty() {
        let tracking = match data.row.changes.as_str() {
            "snapshots" => Some("snapshot before and after each task"),
            "git" => Some("commit after each accepted task"),
            _ => None,
        };
        if let Some(tracking) = tracking {
            rows.push(Line::raw(""));
            rows.push(Line::styled(tracking, theme::dim()));
            if let Some(retried) = data.tasks.iter().rev().find(|t| t.tries > 1) {
                rows.push(Line::styled(format!("task {} went back {} {}",
                    retried.ord, retried.tries - 1, plural((retried.tries - 1) as usize, "time", "times")), theme::dim()));
            }
        }
    }
    frame.render_widget(Paragraph::new(rows).block(pane), area);
}

fn folder_branch(cwd: &str) -> Option<String> {
    let mut git = std::process::Command::new("git");
    for (key, _) in std::env::vars_os().filter(|(key, _)| key.as_encoded_bytes().starts_with(b"GIT_")) {
        git.env_remove(key);
    }
    let output = git.current_dir(cwd).args(["symbolic-ref", "-q", "--short", "HEAD"]).output().ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim_end().to_owned())
}

fn home_path(path: &Path) -> String {
    if let Some(home) = std::env::var_os("HOME") && let Ok(tail) = path.strip_prefix(home) {
        return Path::new("~").join(tail).display().to_string();
    }
    path.display().to_string()
}

/// Cells of the label column in the Crew pane.
const FIELD: usize = 10;

/// The 5h quota of the enabled agents, on as many lines as `width` needs.
fn quota_rows(console: &Console, width: usize) -> Vec<Vec<Span<'static>>> {
    let mut rows: Vec<Vec<Span>> = vec![Vec::new()];
    let mut used = 0;
    for (agent, quota) in &console.quotas {
        let high = quota.strip_suffix('%').and_then(|percent| percent.parse::<f64>().ok()).is_some_and(|percent| percent >= 90.);
        let mut spans = theme::agent_codes(&[*agent]);
        spans.push(Span::styled(format!(" {quota}"), if high { theme::err() } else { theme::plain() }));
        let cells = spans.iter().map(Span::width).sum::<usize>();
        if used > 0 && used + 2 + cells > width {
            rows.push(Vec::new());
            used = 0;
        }
        let row = rows.last_mut().unwrap();
        if used > 0 { row.push(Span::raw("  ")); used += 2; }
        row.extend(spans);
        used += cells;
    }
    rows
}

fn draw_crew(frame: &mut Frame, area: Rect, console: &Console, quotas: Vec<Vec<Span<'static>>>) {
    let data = &console.data;
    let pane = super::ui::crew_pane(title("Crew", theme::plain()), theme::line());
    let width = usize::from(pane.inner(area).width);
    let branch = data.tracker.branch.as_deref().or(console.folder_branch.as_deref());
    let branch_note = branch.map_or_else(String::new, |b| format!(" · {b}"));
    let folder = super::ui::tail_fit(&home_path(Path::new(&data.row.cwd)), width.saturating_sub(FIELD + Span::raw(&branch_note).width()).max(1));
    let changes = match data.row.changes.as_str() {
        "snapshots" => format!("snapshots · {} taken", data.snapshot_count()),
        "git" => {
            let commits = data.tracker.tasks.values().filter(|t| t.accepted && t.after.is_some() && t.after != t.before).count();
            format!("git{branch_note} · {commits} {}", plural(commits, "commit", "commits"))
        }
        _ => "off".into(),
    };
    let tracked = if data.tracker.roots.is_empty() { "—".into() } else {
        data.tracker.roots.iter().filter(|path| **path != data.tracker.cwd)
            .fold("folder".to_owned(), |text, path| format!("{text} + {}", home_path(path)))
    };
    let field = |key, value: Vec<_>| aligned(
        std::iter::once(Span::styled(format!("{key:<FIELD$}"), theme::dim())).chain(value).collect(), Vec::new(), width);
    let mut rows = vec![
        field("Folder", vec![Span::raw(format!("{folder}{branch_note}"))]),
        field("Changes", vec![Span::raw(changes)]),
        field("Tracked", vec![Span::raw(tracked)]),
        field("Approvals", vec![Span::styled(data.row.approvals.clone(), approval_style(&data.row.approvals)), Span::styled("   /approvals", theme::dim())]),
        field("Tokens", vec![Span::raw(data.tokens()), Span::styled("  without cache reads", theme::dim())]),
        field("Time", vec![Span::raw(data.elapsed())]),
    ];
    rows.extend(quotas.into_iter().enumerate().map(|(i, quota)| field(if i == 0 { "Quota 5h" } else { "" }, quota)));
    if let Some(old) = &data.continued {
        rows.push(field("Continues", vec![Span::raw(old.chars().take(12).collect::<String>())]));
    }
    frame.render_widget(Paragraph::new(rows).block(pane), area);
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
        assert_eq!(super::line_stat(" a | 3 ++-\n 2 files changed, 3 insertions(+), 1 deletion(-)\n"), Some((3, 1)));
        assert_eq!(super::line_stat(" 1 file changed, 2 deletions(-)"), Some((0, 2)));
        assert_eq!(super::line_stat(""), None);
    }
}
