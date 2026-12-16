use super::{crew_card::{Card, Choice, View as CardViewState}, crew_chat::Chat, crew_diff::Diff, crew_input::{self, Cursor, Input, Wrapped},
    crew_picker::{self as live_picker, AgentHint, Picker}, crew_state::{role_abbreviation, role_name, task_icon}, theme};
use crate::cli::Ctx;
use crate::crew::{changes::{DiffStat, Tracker}, config::{RoleConfig, Roles}, db, engine::{Command, TurnUsage}, model::{Approvals, ContextUsage, Role, Task, TaskId, TaskStatus}};
use crate::live::{Live, ModelInfo, State};
use crate::model::{AgentKind, now_ms};
use anyhow::Result;
use ratatui::{Frame, layout::{Constraint, Layout, Rect}, style::Style, text::{Line, Span}, widgets::{Borders, Paragraph}};
use serde::Deserialize;
use rusqlite::OptionalExtension;
use std::{cell::Cell, collections::{BTreeMap, BTreeSet}, path::Path};

#[path = "console_mouse.rs"]
mod pointer;
pub(super) use pointer::{Pane, Pointer};
use super::mouse::{self, Target};

#[path = "crew_tabs.rs"]
mod crew_tabs;

#[path = "crew_message.rs"]
mod message;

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
    answer: Option<(i64, Input)>,
    question_command: Option<Input>,
    message: message::Message,
    permission_selected: bool,
    card_offset: usize,
    card_view: Cell<CardViewState>,
    card_text: std::cell::RefCell<std::sync::Arc<super::selection::Document>>,
    option_review: Cell<(i64, usize, [usize; 10])>,
    permission_choice: usize,
    /// A destructive card option pressed once (card id, key, option): the same key again confirms it,
    /// only while it still names the same option (a refreshed HEAD card maps `2` to another action).
    armed: Option<(i64, crossterm::event::KeyCode, String)>,
    plan_view: crew_tabs::PlanView,
    roles_view: crew_tabs::RolesView,
    pub(super) pending: Vec<i64>,
    role_index: usize,
    role_edit: Option<(RoleEdit, Input)>,
    /// Subagent picker of the selected role (`s` in the Roles tab): the cursor.
    subs: Option<usize>,
    /// The open agent, model or effort picker and its role.
    choose: Option<(Role, Picker, Option<RoleConfig>)>,
    /// A role change that waits for the models of its agent.
    asking: Option<(Role, Want, Option<RoleConfig>)>,
    /// What the enabled agents offer now, set by `App::tick_live`.
    catalogs: std::collections::BTreeMap<AgentKind, State<Vec<ModelInfo>>>,
    /// The saved model and effort of each enabled agent.
    defaults: std::collections::BTreeMap<AgentKind, RoleConfig>,
    sub_names: Vec<String>,
    /// A preset name the user was warned about; enter on the same name overwrites it.
    overwrite: Option<String>,
    /// The quota of each enabled agent, set by `App::tick` from the live service.
    pub(super) quotas: super::crew_quota::Quotas,
    picker_quotas: super::crew_quota::Quotas,
    rate_quota: Option<(Role, String)>,
    /// The `/approvals` picker card is open.
    picker: bool,
    approval_index: usize,
    /// A console card the user chose to wait on (rate limit) or already answered (permission): hidden while it stays the same.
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
    /// Ask this agent for its models again.
    Retry(AgentKind),
}

#[derive(Clone, Copy)]
enum RoleEdit { Preset, Bypass, Rename, Undo(crate::crew::model::TaskId, i64), Fix, Steer, Resume }

/// A role change that needs the catalog of the role's agent.
enum Want {
    Agent(AgentKind),
    /// Turn the role on with this spec.
    On(RoleConfig),
}

/// The catalog of an agent that is not enabled, or of a team crew, which shows stored names.
static NO_CATALOG: State<Vec<ModelInfo>> = State::Unavailable(String::new());

#[derive(Default)]
struct Usage {
    roles: BTreeMap<Role, RoleUsage>,
    tasks: BTreeMap<Option<TaskId>, TaskUsage>,
}

#[derive(Default)]
struct RoleUsage {
    tokens: TurnUsage,
    turns: usize,
}

#[derive(Default)]
struct TaskUsage {
    ord: Option<i64>,
    tokens: TurnUsage,
    roles: BTreeMap<Role, TurnUsage>,
}

impl Usage {
    fn load(conn: &rusqlite::Connection, sid: &str) -> Result<Self> {
        let mut usage = Self::default();
        let mut turns = BTreeSet::new();
        let mut statement = conn.prepare("SELECT role,task_id,COALESCE(parent_id,id),
            json_extract(payload_json,'$.task_ord'),payload_json FROM crew_events
            WHERE session_id=?1 AND kind='turn_usage'")?;
        let mut rows = statement.query([sid])?;
        while let Some(row) = rows.next()? {
            let role: Role = row.get::<_, String>(0)?.parse()?;
            let tokens: TurnUsage = serde_json::from_str(&row.get::<_, String>(4)?)?;
            let totals = usage.roles.entry(role).or_default();
            totals.tokens.merge(tokens);
            // A driver can still report usage while draining an already closed turn.
            if turns.insert((role, row.get::<_, i64>(2)?)) { totals.turns += 1; }
            let task = usage.tasks.entry(row.get(1)?).or_default();
            task.ord = task.ord.or(row.get(3)?);
            task.tokens.merge(tokens);
            task.roles.entry(role).or_default().merge(tokens);
        }
        Ok(usage)
    }
}

struct Overview {
    usage: Usage,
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
    pause_reason: Option<String>,
    fresh_context_pct: u8,
    permission_wait: bool,
}

struct Plan {
    id: i64,
    first: i64,
    last: i64,
    ts: i64,
    version: i64,
    agent: Option<AgentKind>,
    model: Option<String>,
    effort: Option<String>,
    turn: Option<i64>,
    checks: Option<(bool, bool)>,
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
    config: crate::crew::config::CrewConfig,
    #[serde(default)]
    role_context: std::collections::BTreeMap<Role, ContextUsage>,
    /// Roles that hit a usage limit: reset time in ms, or null when the agent gave none.
    #[serde(default)]
    limits: std::collections::BTreeMap<Role, Option<i64>>,
    #[serde(default)]
    limit_pause: bool,
    #[serde(default)]
    goal: String,
    #[serde(default)]
    routing: crate::crew::model::Routing,
    /// How hard each task is.
    #[serde(default)]
    levels: std::collections::BTreeMap<i64, crate::crew::model::Level>,
    active: Option<Assignment>,
    #[serde(default)]
    queue: Vec<Assignment>,
}

#[derive(Deserialize)]
struct Assignment {
    #[serde(default)]
    key: Option<String>,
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
        let fresh_context_pct = runtime_value["config"]["fresh_context_pct"].as_u64()
            .and_then(|value| u8::try_from(value).ok())
            .unwrap_or_else(|| crate::crew::config::CrewConfig::default().fresh_context_pct);
        let permission_wait = runtime_value["waiting"]["Permission"].is_object();
        // The latest pause event names the pause: a new HEAD pause is a new card, never armed by an old one.
        let pause = db::current_pause(conn, sid)?;
        let card = Card::load(conn, sid, &row.status, Path::new(&row.cwd), &ctx.paths.home, &runtime_value)?
            .or_else(|| Card::paused(&row.status, &runtime_value, pause.as_ref().map_or(0, |p| p.id)));
        let (pause_role, pause_reason) = pause.map_or((None, None), |pause| (pause.role, Some(pause.reason)));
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
                    ('answer','resumed','permission_answer','permission_cancelled','permission_denied','permission_bypassed','turn'))
                ORDER BY w.id DESC LIMIT 1),
            (SELECT MAX(ts) FROM crew_events WHERE session_id=?1
                AND kind IN ('message','cost','paused','stopped','question','ask_user','permission')))",
            rusqlite::params![sid, start], |r| r.get(0))?;
        let plan = conn.query_row(
            "SELECT p.id,COALESCE(json_extract(p.payload_json,'$.first'),1),
                COALESCE(json_extract(p.payload_json,'$.last'),9223372036854775807),p.ts,
                (SELECT COUNT(*) FROM crew_events WHERE session_id=?1 AND kind='plan'),
                json_extract(t.payload_json,'$.agent'),
                COALESCE(
                    (SELECT json_extract(m.payload_json,'$.model') FROM crew_events m
                     WHERE m.session_id=p.session_id AND m.parent_id=t.id AND m.kind='role_model'
                     ORDER BY m.id DESC LIMIT 1),
                    json_extract(t.payload_json,'$.model')),
                json_extract(t.payload_json,'$.effort'),t.id,
                json_extract(p.payload_json,'$.test'),json_extract(p.payload_json,'$.review')
             FROM crew_events p LEFT JOIN crew_events t ON t.id=COALESCE(p.parent_id,
                (SELECT id FROM crew_events WHERE session_id=?1 AND kind='turn' AND role='planner'
                 AND id<p.id ORDER BY id DESC LIMIT 1))
             AND t.session_id=p.session_id AND t.kind='turn' AND t.role='planner'
             WHERE p.session_id=?1 AND p.kind='plan' ORDER BY p.id DESC LIMIT 1", [sid],
            |r| Ok(Plan { id: r.get(0)?, first: r.get(1)?, last: r.get(2)?, ts: r.get(3)?, version: r.get(4)?,
                agent: r.get::<_, Option<String>>(5)?.as_deref().and_then(AgentKind::parse),
                model: r.get(6)?, effort: r.get(7)?, turn: r.get(8)?,
                checks: r.get::<_, Option<bool>>(9)?.zip(r.get::<_, Option<bool>>(10)?) }),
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
                r.native_id,
                (SELECT COUNT(*) FROM crew_events WHERE session_id=r.session_id AND role=r.role AND kind='turn'
                    AND id>=COALESCE((SELECT MAX(parent_id) FROM crew_events WHERE session_id=r.session_id
                        AND role=r.role AND kind IN ('fresh_session','driver_start')),0)
                    AND id>COALESCE((SELECT id FROM crew_events WHERE session_id=r.session_id AND role=r.role
                        AND kind='turn' AND json_extract(payload_json,'$.agent')<>r.agent ORDER BY id DESC LIMIT 1),0)),
                (SELECT text FROM crew_events WHERE session_id=r.session_id AND role=r.role AND kind='turn' ORDER BY id DESC LIMIT 1),
                (SELECT CASE WHEN e.kind='handoff' AND e.text='crew_done' AND t.ord IS NOT NULL
                        THEN 'task ' || t.ord || CASE WHEN t.tries > 1 THEN ' try ' || t.tries ELSE '' END || ' done'
                        WHEN e.kind='handoff' AND e.text='crew_run' AND json_extract(i.payload_json,'$.role')='planner'
                        THEN 'routed: plan first' || COALESCE(' · ' || json_extract(i.payload_json,'$.instruction'),'')
                        WHEN e.kind='handoff' THEN char(31) || e.text ELSE e.text END
                 FROM crew_events e LEFT JOIN crew_tasks t ON t.id=e.task_id AND t.session_id=e.session_id
                 LEFT JOIN crew_inbox i ON e.kind='handoff' AND i.id=json_extract(e.payload_json,'$') AND i.session_id=e.session_id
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
            r.get(4)?, r.get(5)?, r.get(6)?, r.get::<_, Option<String>>(7)?, r.get(8)?)))?
            .map(|r| -> Result<_> {
                let (name, status, tokens, native, turns, assignment, result, running, activity) = r?;
                let running = running.map_or_else(Vec::new, |names| names.split('\u{1f}').map(str::to_owned).collect());
                let role = name.parse()?;
                let spec = row.roles.get(&role).and_then(Option::as_ref);
                Ok(RoleState {
                    role, status, tokens, running, native, turns, assignment, result, activity,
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
        let usage = Usage::load(conn, sid)?;
        Ok(Self { usage, title: ctx.store.session(sid)?.title, row, tracker, tasks, roles, runtime, plan, snapshot, branch_open, card, continued, worked_until, pause_role, pause_reason, fresh_context_pct, permission_wait })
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
        let team = ctx.store.session(&sid)?.workspace != "personal";
        let mut data = Overview::load(ctx, &sid)?;
        chat.refresh(ctx, &sid, &data.tracker)?;
        if team { data.card = None; }
        let folder_branch = if team || data.tracker.branch.is_some() { None } else { folder_branch(&data.row.cwd) };
        let mut console = Self { picker: false, approval_index: 0, dismissed: None, folder_branch,
            data, sid, external, team, panel: false, tab: Tab::Chat, chat,
            input: Input::default(), answer: None, question_command: None, message: Default::default(), permission_selected: false, card_offset: 0, card_view: Default::default(), card_text: Default::default(), option_review: Default::default(), permission_choice: 0, armed: None, plan_view: Default::default(), roles_view: Default::default(), pending: Vec::new(), diff: Diff::default(), role_index: 0, role_edit: None, subs: None, choose: None, asking: None, catalogs: Default::default(), defaults: Default::default(), sub_names: Vec::new(), overwrite: None,
            quotas: Vec::new(), picker_quotas: Vec::new(), rate_quota: None,
        };
        console.local_card();
        Ok(console)
    }

    /// Whether the console resolves its model names. A team crew keeps the names its owner stored.
    pub(super) fn shows_models(&self) -> bool { !self.team }

    /// The agents whose quota is on the screen: those of the roles, and every one while a picker is open.
    pub(super) fn quota_agents(&self, enabled: &[AgentKind]) -> Vec<AgentKind> {
        if self.choose.is_some() { enabled.to_vec() } else { self.data.agents() }
    }

    /// Takes what the live service knows now.
    pub(super) fn set_live(&mut self, ctx: &Ctx, live: &Live) {
        self.picker_quotas = live.quotas(&ctx.cfg);
        self.quotas.clone_from(&self.picker_quotas);
        if let Some((_, state)) = self.quotas.iter_mut().find(|(agent, _)| *agent == AgentKind::Agy) {
            *state = live.crew_agy();
        }
        self.rate_quota = self.data.card.as_ref().filter(|card| card.is_rate()).and_then(|card| {
            let agent = self.data.row.roles.get(&card.role)?.as_ref()?.agent;
            let State::Ready(quota, _) = live.quota(agent) else { return None };
            let reset = self.data.runtime.limits.get(&card.role).copied().flatten();
            let window = quota.limits.iter().find(|win| reset.is_some() && win.resets_at_ms == reset)
                .or_else(|| quota.limits.iter().find(|win| win.percent >= 1.0))
                .or_else(|| quota.limits.iter().find(|win| win.label.to_lowercase().contains("5h")))?;
            let label = if window.label.to_lowercase().contains("5h") { "5h" } else { &window.label };
            Some((card.role, format!("{label} {:.0}%", window.percent * 100.0)))
        });
        if self.read_only() { (self.choose, self.asking) = (None, None); }
        if self.team { return; }
        let enabled = ctx.cfg.enabled_agents();
        self.defaults = enabled.iter().map(|&agent| (agent, super::crew_new::agent_defaults(ctx, agent))).collect();
        let count = self.catalogs.len();
        self.catalogs.retain(|agent, _| enabled.contains(agent));
        let mut changed = self.catalogs.len() != count;
        for agent in enabled {
            let state = live.models(agent);
            if self.catalogs.get(&agent) != Some(state) {
                self.catalogs.insert(agent, state.clone());
                changed = true;
            }
        }
        if changed {
            self.chat.invalidate();
            self.chat.names = self.catalogs.iter().filter_map(|(agent, state)| match state {
                State::Ready(models, _) => Some((agent, models)),
                _ => None,
            }).flat_map(|(agent, models)| models.iter()
                .map(|model| ((*agent, model.id.clone()), live_picker::model_name(model).to_owned()))).collect();
        }
    }

    /// The role change that waited for a catalog, once the catalog is known.
    pub(super) fn asked(&mut self) -> Result<Option<Action>> {
        let Some((role, want, original)) = self.asking.take() else { return Ok(None) };
        self.change(role, want, original)
    }

    fn catalog(&self, agent: AgentKind) -> &State<Vec<ModelInfo>> { self.catalogs.get(&agent).unwrap_or(&NO_CATALOG) }

    /// How a role's model and effort are shown: the live name, or the stored one while it is unknown.
    fn role_model(&self, role: &RoleState) -> (String, String, Style) {
        let Some(agent) = role.agent else { return Default::default() };
        let (model, effort, style) = live_picker::shown_model(self.catalog(agent), &role.model, &role.effort);
        // The stored effort is what the agent gets.
        (model, if role.effort.is_empty() { effort } else { role.effort.clone() }, style)
    }

    /// The live name of a model a past turn used, or the name the turn recorded.
    fn resolved(&self, agent: AgentKind, model: &str) -> String {
        self.chat.names.get(&(agent, model.to_owned())).cloned().unwrap_or_else(|| model.to_owned())
    }

    /// The model and effort `agent` starts with: its own default, else the saved one, else the first.
    fn live_default(&self, agent: AgentKind, models: &[ModelInfo]) -> Result<(String, String)> {
        use anyhow::Context;
        let saved = self.defaults.get(&agent);
        let saved_model = saved.and_then(|spec| live_picker::find_model(models, &spec.model));
        let model = models.iter().find(|model| model.default).or(saved_model).or(models.first())
            .with_context(|| format!("{} offers no models", agent.name()))?;
        let effort = saved.filter(|spec| !spec.model.is_empty() && saved_model.is_some_and(|saved| saved.id == model.id)).map_or("", |spec| &spec.effort);
        Ok((model.id.clone(), live_picker::valid_effort(model, effort).to_owned()))
    }

    fn agent_hints(&self, role: Role) -> Vec<AgentHint> {
        let spec = |role: Role| self.data.row.roles.get(&role).and_then(Option::as_ref);
        self.defaults.iter().map(|(&agent, saved)| {
            let current = self.data.roles.iter().find(|state| state.role == role && state.agent == Some(agent));
            let (model, effort) = match (current, self.catalog(agent)) {
                (Some(state), _) => { let (model, effort, _) = self.role_model(state); (model, effort) }
                (None, State::Ready(models, _)) => self.live_default(agent, models)
                    .map_or_else(|_| Default::default(), |(model, effort)| (self.resolved(agent, &model), effort)),
                (None, State::Loading) => (live_picker::asking(agent), String::new()),
                (None, State::Unavailable(_)) => (saved.model.clone(), saved.effort.clone()),
            };
            let limit = self.data.runtime.limits.iter().find(|(limited, _)| spec(**limited).is_some_and(|spec| spec.agent == agent));
            AgentHint {
                agent,
                profile: [model, effort].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" · "),
                same_vendor: matches!(role, Role::Tester | Role::Reviewer) && spec(Role::Executor).is_some_and(|spec| spec.agent == agent),
                limit: limit.map(|(_, reset)| reset.map_or_else(|| "rate limited · reset time unknown".into(),
                    |at| format!("rate limited until {}", crate::crew::engine::clock_text(at)))),
            }
        }).collect()
    }

    fn with_picker<T>(&self, role: Role, agent: AgentKind, run: impl FnOnce(live_picker::Data<'_>) -> T) -> T {
        let agents = self.defaults.keys().copied().collect::<Vec<_>>();
        run(live_picker::Data { catalog: self.catalog(agent), agents: &agents, quotas: &self.picker_quotas, hints: &self.agent_hints(role) })
    }

    fn picker_key(&mut self, key: crossterm::event::KeyEvent) -> Result<Option<Action>> {
        let Some((role, mut picker, original)) = self.choose.take() else { return Ok(None) };
        anyhow::ensure!(!self.read_only(), "crew is read-only");
        let agent = picker.agent();
        match self.with_picker(role, agent, |data| picker.key(key, data)) {
            live_picker::Action::Keep => self.choose = Some((role, picker, original)),
            live_picker::Action::Cancel => {}
            live_picker::Action::Retry(agent) => {
                self.choose = Some((role, picker, original));
                return Ok(Some(Action::Retry(agent)));
            }
            live_picker::Action::Apply(choice) => {
                let current = self.role_spec(role).ok();
                anyhow::ensure!(current == original,
                    "{} changed while choosing; reopen the picker", role_name(role));
                let mut spec = current.filter(|spec| spec.agent == agent).or_else(|| self.defaults.get(&agent).cloned())
                    .ok_or_else(|| anyhow::anyhow!("{} is disabled", agent.name()))?;
                match choice {
                    live_picker::Choice::Agent(new) if new == agent => return Ok(None),
                    live_picker::Choice::Agent(new) => return self.change(role, Want::Agent(new), original),
                    live_picker::Choice::Model { id, effort } => (spec.model, spec.effort) = (id, effort),
                    live_picker::Choice::Effort(effort) => {
                        if spec.model.is_empty() && let State::Ready(models, _) = self.catalog(agent)
                            && let Some(model) = live_picker::find_model(models, "")
                        {
                            spec.model.clone_from(&model.id);
                        }
                        spec.effort = effort;
                    }
                }
                return Ok(Some(picked_role(role, spec, original.as_ref())));
            }
        }
        Ok(None)
    }

    /// Switches agents or enables a role using its catalog once available.
    fn change(&mut self, role: Role, want: Want, original: Option<RoleConfig>) -> Result<Option<Action>> {
        anyhow::ensure!(!self.read_only(), "crew is read-only");
        let mut spec = match &want {
            Want::On(spec) => spec.clone(),
            Want::Agent(agent) => self.defaults.get(agent).cloned().unwrap_or_else(||
                RoleConfig { agent: *agent, model: String::new(), effort: String::new(), subagents: Vec::new() }),
        };
        match self.catalog(spec.agent) {
            State::Loading => {
                self.asking = Some((role, want, original));
                return Ok(None);
            }
            catalog if live_picker::can_retry(catalog) => {
                let picker = Picker::new(live_picker::Kind::Model, role_name(role), spec.agent, &spec.model, &spec.effort);
                self.choose = Some((role, picker, original));
                return Ok(None);
            }
            State::Unavailable(_) => unreachable!(),
            State::Ready(models, _) => {
                if matches!(want, Want::On(_)) && let Some(model) = live_picker::find_model(models, &spec.model) {
                    spec.effort = live_picker::valid_effort(model, &spec.effort).into();
                    if spec.model.is_empty() { spec.model.clone_from(&model.id); }
                } else {
                    (spec.model, spec.effort) = self.live_default(spec.agent, models)?;
                }
            }
        }
        Ok(Some(picked_role(role, spec, original.as_ref())))
    }

    pub(super) fn refresh(&mut self, ctx: &Ctx) -> Result<()> {
        let data = Overview::load(ctx, &self.sid)?;
        if data.plan.as_ref().is_some_and(|plan| self.data.plan.as_ref().is_none_or(|old| old.id != plan.id)) {
            self.tab = Tab::Plan;
            self.diff.close_live();
            self.plan_view = Default::default();
        }
        if self.tab == Tab::Diff && data.snapshot.is_none() {
            let turn_changed = data.runtime.active.as_ref().and_then(|turn| turn.key.as_ref())
                != self.data.runtime.active.as_ref().and_then(|turn| turn.key.as_ref());
            let tasks_changed = self.diff.set_running(self.running_tasks(&data), turn_changed);
            if tasks_changed || turn_changed || data.row.tracker != self.data.row.tracker || data.row.cwd != self.data.row.cwd {
                self.diff.numbers = data.task_numbers();
                self.diff.refresh(&self.sid, &data.tracker);
            }
        }
        if data.card != self.dismissed
            && data.card.as_ref().is_some_and(|card| self.data.card.as_ref().is_none_or(|old| old.id != card.id))
        {
            self.reset_card_view();
            if self.input.text().is_empty() || data.card.as_ref().is_some_and(Card::takes_answer) { self.panel = false; }
        }
        if data.row.cwd != self.data.row.cwd && !self.team && data.tracker.branch.is_none() {
            self.folder_branch = folder_branch(&data.row.cwd);
        }
        if data.row.tracker != self.data.row.tracker { self.chat.tracker_changed(); }
        self.data = data;
        self.local_card();
        if self.tab == Tab::Roles { self.roles_view.load(ctx, &self.sid, self.team)?; }
        self.chat.refresh(ctx, &self.sid, &self.data.tracker)
    }

    /// Cards the console keeps itself: a dismissed rate-limit card stays hidden, the approvals picker stays open.
    fn local_card(&mut self) {
        if self.dismissed.is_some() && self.data.card != self.dismissed { self.dismissed = None; }
        if self.dismissed.is_some() { self.data.card = None; }
        if self.picker && self.data.card.is_none() { self.data.card = Some(Card::approvals(&self.data.row.approvals)); }
        if self.team { self.data.card = None; }
        let answer = self.data.card.as_ref().filter(|card| card.takes_answer()).map(|card| card.id);
        if self.answer.as_ref().map(|(id, _)| *id) != answer {
            self.answer = answer.map(|id| (id, Input::default()));
            self.question_command = None;
            self.cancel_message_menu();
        }
        // A confirmation is armed on the card shown now; a later card with the same id starts unarmed.
        if self.armed.as_ref().is_some_and(|(id, ..)| self.data.card.as_ref().is_none_or(|card| card.id != *id)) {
            self.armed = None;
        }
    }

    fn reset_card_view(&mut self) {
        self.card_offset = 0;
        self.card_view.set(CardViewState::default());
        self.option_review.set(Default::default());
        self.permission_choice = 0;
        self.permission_selected = false;
    }

    #[cfg(test)]
    pub(super) fn start_approval_capture(&mut self) {
        self.reset_card_view();
    }

    fn active_input(&self) -> &Input {
        self.question_command.as_ref().or_else(|| self.answer.as_ref().map(|(_, answer)| answer)).unwrap_or(&self.input)
    }

    fn scroll_card(&mut self, key: crossterm::event::KeyCode) {
        use crossterm::event::KeyCode;
        let view = self.card_view.get();
        if self.data.card.as_ref().is_none_or(|card| card.id != view.id) { return; }
        // Move at most one visible page so permission review cannot skip a row.
        let step = if matches!(key, KeyCode::PageUp | KeyCode::PageDown) {
            view.visible_end.saturating_sub(view.offset).max(1)
        } else { 1 };
        let offset = if matches!(key, KeyCode::Up | KeyCode::PageUp) {
            self.card_offset.saturating_sub(step)
        } else {
            self.card_offset.saturating_add(step).min(view.end)
        };
        if offset != self.card_offset {
            self.card_offset = offset;
            self.card_view.set(CardViewState { options: 0, ..view });
        }
    }

    fn close_picker(&mut self) -> bool {
        if !std::mem::take(&mut self.picker) { return false; }
        if self.data.card.as_ref().is_some_and(Card::is_approvals) { self.data.card = None; }
        true
    }

    /// Opens the picker that changes a role's agent, model or effort.
    fn open_picker(&mut self, role: Role, kind: live_picker::Kind) -> Result<()> {
        let spec = self.role_spec(role)?;
        anyhow::ensure!(matches!(kind, live_picker::Kind::Agent) || self.defaults.contains_key(&spec.agent),
            "{} is disabled; choose an enabled agent with a", spec.agent.name());
        self.role_index = Role::ALL.iter().position(|candidate| *candidate == role).unwrap_or(0);
        let picker = Picker::new(kind, role_name(role), spec.agent, &spec.model, &spec.effort)
            .with_catalog(self.catalog(spec.agent));
        self.choose = Some((role, picker, Some(spec)));
        Ok(())
    }

    /// A slash command can prefilter the picker. Enter always selects a live row.
    fn open_filtered_picker(&mut self, role: Role, mut kind: live_picker::Kind, value: &str) -> Result<()> {
        let spec = self.role_spec(role)?;
        let mut filter = value;
        let mut notice = None;
        if matches!(kind, live_picker::Kind::Agent) && !value.is_empty()
            && !self.defaults.keys().any(|agent| agent.name().to_lowercase().contains(&value.to_lowercase())
                || agent.as_str().contains(&value.to_lowercase()))
        {
            notice = Some(format!("{value} is not an enabled agent"));
        }
        if let State::Ready(models, _) = self.catalog(spec.agent) {
            match kind {
                live_picker::Kind::Model if !value.is_empty() && live_picker::find_model(models, value).is_none() => {
                    notice = Some(format!("{value} is not offered by {}", spec.agent.name()));
                }
                live_picker::Kind::Effort => match live_picker::find_model(models, &spec.model) {
                    Some(model) if !value.is_empty() && !model.efforts.iter().any(|effort| effort == value) => {
                        notice = Some(format!("{value} is not an effort of {}", live_picker::model_name(model)));
                    }
                    None => {
                        kind = live_picker::Kind::Model;
                        filter = "";
                        notice = Some(format!("{} is not offered by {}; choose a model first", spec.model, spec.agent.name()));
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        self.open_picker(role, kind)?;
        self.choose = self.choose.take().map(|(role, picker, spec)| (role, picker.filtered(filter, notice), spec));
        Ok(())
    }

    /// Only the active local Executor turn has uncaptured changes to read.
    fn running_tasks(&self, data: &Overview) -> std::collections::BTreeSet<crate::crew::model::TaskId> {
        if self.team || data.snapshot.is_some() || data.row.status != "running" {
            return Default::default();
        }
        data.runtime.active.as_ref().filter(|turn| turn.role == Role::Executor).and_then(|turn| turn.task)
            .filter(|task| data.tracker.tasks.get(task).is_some_and(|change| !change.accepted))
            .into_iter().collect()
    }

    /// Keeps the running task's changes current while the Diff tab is open.
    pub(super) fn poll_diff(&mut self, data: &std::path::Path) -> bool {
        if self.tab != Tab::Diff || self.data.snapshot.is_some() { return false; }
        if self.diff.set_running(self.running_tasks(&self.data), false) { self.diff.refresh(&self.sid, &self.data.tracker); }
        self.diff.poll(&self.data.tracker, data, std::time::Instant::now());
        self.diff.reading()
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
            Choice::Model(role) => self.open_picker(role, live_picker::Kind::Model)?,
            Choice::Agent(role) => self.open_picker(role, live_picker::Kind::Agent)?,
            Choice::Bypass => {
                self.close_picker();
                self.role_edit = Some((RoleEdit::Bypass, Input::default()));
            }
        }
        Ok(None)
    }

    pub(super) fn draft(&self) -> &str { self.input.text() }
    pub(super) fn take_draft_images(&mut self) -> Vec<crate::crew::images::Draft> {
        std::mem::take(&mut self.message.images)
    }
    pub(super) fn restore_draft_images(&mut self, images: Vec<crate::crew::images::Draft>) {
        self.message.images = images;
    }

    pub(super) fn restore_draft(&mut self, text: &str) { self.input.set(text); }

    #[cfg(test)]
    pub(super) fn elapsed_seconds(&self) -> i64 { self.data.elapsed_seconds() }

    /// A picker is open or a role change waits for a catalog: it has the keys and the card area.
    fn choosing(&self) -> bool { self.choose.is_some() || self.asking.is_some() }

    fn read_only(&self) -> bool { self.external || self.team }

    /// Whether a printable key goes to a text field. Editors can overlay the panel.
    pub(super) fn typing(&self) -> bool {
        if let Some((_, picker, _)) = &self.choose { return picker.filtering(); }
        if self.asking.is_some() || self.read_only() { return false; }
        if self.role_edit.is_some() { return true; }
        if self.panel || self.choosing_message_option() { return false; }
        self.question_command.is_some() || self.answer.is_some()
            || !self.data.card.as_ref().is_some_and(|card| card.is_permission() || self.input.text().is_empty())
    }

    fn choose_approval(&mut self, index: usize) {
        self.approval_index = index.min(2);
        self.card_offset = 0;
        self.card_view.set(CardViewState::default());
    }

    fn pause(&self) -> Option<Action> {
        (!self.read_only()).then_some(Action::Command(Command::Pause))
    }

    fn permission_reply(&self, card: &Card, choice: usize) -> Option<Action> {
        if self.read_only() || !card.is_permission() || choice >= card.permission_choices().len() { return None; }
        let command = match choice {
            0 => Command::Permission(false),
            1 => Command::Permission(true),
            2 => Command::AlwaysPermission,
            _ => return None,
        };
        Some(Action::Reply(command, card.id))
    }

    pub(super) fn key(&mut self, ctx: &Ctx, key: crossterm::event::KeyEvent) -> Result<Option<Action>> {
        use crossterm::event::{KeyCode, KeyModifiers};
        let armed = self.armed.take();
        if self.tab == Tab::Chat && key.code == KeyCode::Char('o') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.chat.toggle_expand_all();
            return Ok(None);
        }
        if self.choose.is_some() { return self.picker_key(key); }
        // Only esc (`cancel`) ends the short wait for a catalog.
        if self.asking.is_some() { return Ok(None); }
        if let Some((edit, mut text)) = self.role_edit.take() {
            if key.code == KeyCode::Enter && !text.trim().is_empty() {
                anyhow::ensure!(!self.read_only(), "crew is read-only");
                if matches!(edit, RoleEdit::Preset) {
                    if ctx.cfg.crew.presets.contains_key(text.text()) && self.overwrite.as_deref() != Some(text.text()) {
                        let name = text.text().to_owned();
                        self.overwrite = Some(name.clone());
                        self.role_edit = Some((edit, text));
                        anyhow::bail!("preset {name} exists: press enter again to overwrite it");
                    }
                    return Ok(Some(Action::Save(text.into_text(), self.data.row.roles.clone())));
                }
                let command = match edit {
                    RoleEdit::Preset => unreachable!(),
                    RoleEdit::Bypass if text.text() == "bypass" => Command::Approvals(Approvals::Bypass, Some(text.into_text())),
                    RoleEdit::Undo(task, _) if text.text() == "undo" => Command::Undo(task, None, text.into_text()),
                    RoleEdit::Bypass | RoleEdit::Undo(..) => {
                        let token = if matches!(edit, RoleEdit::Bypass) { "bypass" } else { "undo" };
                        self.role_edit = Some((edit, text));
                        anyhow::bail!("type {token} to confirm");
                    }
                    RoleEdit::Rename => Command::Rename(text.into_text()),
                    RoleEdit::Fix => Command::Message(format!("Fix request: {}", text.text())),
                    RoleEdit::Steer => Command::Steer(text.into_text()),
                    RoleEdit::Resume => Command::ResumeWith(text.into_text()),
                };
                return Ok(Some(Action::Command(command)));
            }
            text.key_line(key);
            self.role_edit = Some((edit, text));
            return Ok(None);
        }
        if self.subs.is_some() && self.panel && self.tab == Tab::Roles {
            return self.subagent_key(ctx, key);
        }
        let (handled, action) = self.message_key(ctx, key)?;
        if handled { return Ok(action); }
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            if key.code == KeyCode::Tab && !self.panel && !self.read_only() && self.answer.is_none() && self.input.complete() { return Ok(None); }
            self.cancel_message_menu();
            self.panel = !self.panel;
            return Ok(None);
        }
        if !self.panel {
            if self.tab == Tab::Chat && self.data.card.is_none() && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
                self.chat.key(ctx, &self.sid, key.code)?;
                return Ok(None);
            }
            if self.read_only() { return Ok(None); }
            if self.answer.is_some() && key.code == KeyCode::F(4) {
                self.question_command = self.question_command.is_none().then(Input::default);
                self.cancel_message_menu();
                return Ok(None);
            }
            if let Some(command) = &mut self.question_command {
                if key.code == KeyCode::Enter && !key.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) {
                    if command.text().trim().is_empty() { return Ok(None); }
                    anyhow::ensure!(command.text().trim_start().starts_with('/'), "Enter a slash command or press F4 to answer");
                    return self.input_command(ctx);
                }
                command.key(key);
                self.update_message_menu();
                return Ok(None);
            }
            if let Some(card) = self.data.card.as_ref()
                && (matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
                    || matches!(key.code, KeyCode::Up | KeyCode::Down) && (card.is_permission()
                        || card.takes_answer() && self.active_input().text().is_empty()))
            {
                self.scroll_card(key.code);
                return Ok(None);
            }
            if let Some(card) = self.data.card.as_ref().filter(|card| card.is_permission() || self.active_input().text().is_empty()) {
                if card.is_approvals() {
                    match key.code {
                        KeyCode::Char(d @ ('1'..='3')) if !key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) => {
                            self.choose_approval((d as usize) - ('1' as usize));
                            return Ok(None);
                        }
                        KeyCode::Up => { self.choose_approval(self.approval_index.saturating_sub(1)); return Ok(None); }
                        KeyCode::Down => { self.choose_approval(self.approval_index + 1); return Ok(None); }
                        KeyCode::Enter => {
                            let view = self.card_view.get();
                            if view.id != card.id || view.options & (1 << self.approval_index) == 0 { return Ok(None); }
                            let choice = card.approval_choice(self.approval_index);
                            return self.card_choice(choice);
                        }
                        _ => {}
                    }
                }
                let view = self.card_view.get();
                let visible = if view.id == card.id { view.options } else { 0 };
                if let Some(command) = card.key(key, visible) { return Ok(Some(Action::Reply(command, card.id))); }
                if card.takes_answer() && card.key(key, u16::MAX).is_some() { return Ok(None); }
                if let Some(choice) = card.choice(key) {
                    if let Some(option) = card.confirms(key) && armed != Some((card.id, key.code, option.to_owned())) {
                        self.armed = Some((card.id, key.code, option.to_owned()));
                        anyhow::bail!("press {} again to {option}", key.code);
                    }
                    return self.card_choice(choice);
                }
                if card.is_permission() {
                    match key.code {
                        KeyCode::Left => { self.permission_choice = self.permission_choice.saturating_sub(1); self.permission_selected = true; return Ok(None); }
                        KeyCode::Right if card.permission_choices().len() == 1 => return Ok(None),
                        KeyCode::Right => {
                            self.permission_choice = (self.permission_choice + 1).min(card.permission_choices().len() - 1);
                            return Ok(None);
                        }
                        KeyCode::Enter if (self.input.text().is_empty() && self.message.images.is_empty())
                            || self.permission_selected || self.permission_choice > 0 => {
                            if view.id != card.id || view.permission_choice != Some(self.permission_choice) { return Ok(None); }
                            return Ok(self.permission_reply(card, self.permission_choice));
                        }
                        _ => {}
                    }
                }
            }
            if let Some((id, answer)) = &mut self.answer {
                if key.code == KeyCode::Enter && !key.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) {
                    let text = answer.text();
                    return Ok((!text.trim().is_empty()).then(|| Action::Reply(Command::Answer(text.into()), *id)));
                }
                answer.key(key);
                return Ok(None);
            }
            if key.code == KeyCode::Enter && !key.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT)
                && (!self.input.text().trim().is_empty() || !self.message.images.is_empty())
            {
                return self.input_command(ctx);
            }
            if key.code == KeyCode::Backspace && self.input.before_cursor().is_empty() && self.message.images.pop().is_some() {
                return Ok(None);
            }
            self.input.key(key);
            self.update_message_menu();
            return Ok(None);
        }
        if self.tab == Tab::Diff && self.diff.confirming() {
            return self.diff.key(&self.data.tracker, key, !self.read_only(), self.data.can_finish()).map(|cmd| cmd.map(Action::Command));
        }
        match key.code {
            KeyCode::Char('1') => { self.tab = Tab::Chat; self.diff.close_live(); }
            KeyCode::Char('2') => { self.tab = Tab::Plan; self.diff.close_live(); }
            KeyCode::Char('3') => {
                self.diff.numbers = self.data.task_numbers();
                if let Some(snapshot) = &self.data.snapshot {
                    self.diff.refresh_snapshot(&self.data.tracker, &snapshot.patches);
                } else {
                    self.diff.set_running(self.running_tasks(&self.data), self.tab != Tab::Diff);
                    self.diff.refresh(&self.sid, &self.data.tracker);
                }
                self.tab = Tab::Diff;
            }
            KeyCode::Char('4') => {
                self.roles_view.load(ctx, &self.sid, self.team)?;
                self.tab = Tab::Roles;
                self.diff.close_live();
            }
            KeyCode::Char('p') if self.tab != Tab::Roles => return Ok(self.pause()),
            // The Roles panel in the sidebar: `r` selects a role, `a m e o` change it from any tab.
            KeyCode::Char('r') if self.tab != Tab::Roles => self.role_index = (self.role_index + 1) % Role::ALL.len(),
            KeyCode::Char('R') if self.tab != Tab::Roles =>
                self.role_index = (self.role_index + Role::ALL.len() - 1) % Role::ALL.len(),
            KeyCode::Char('a' | 'm' | 'e' | 'o') if self.tab != Tab::Roles
                && !(self.tab == Tab::Diff && key.code == KeyCode::Char('m') && self.data.can_finish()) =>
                return self.role_key(ctx, key),
            key if self.tab == Tab::Chat => self.chat.key(ctx, &self.sid, key)?,
            key if self.tab == Tab::Plan => self.plan_view.key(key),
            _ if self.tab == Tab::Diff =>
                return self.diff.key(&self.data.tracker, key, !self.read_only(), self.data.can_finish()).map(|cmd| cmd.map(Action::Command)),
            _ if self.tab == Tab::Roles => return self.role_key(ctx, key),
            _ => {}
        }
        Ok(None)
    }

    fn input_command(&mut self, ctx: &Ctx) -> Result<Option<Action>> {
        use anyhow::{Context, ensure};
        let text = self.active_input().text().to_owned();
        let Some(command) = text.trim().strip_prefix('/') else {
            let text = if self.tab == Tab::Plan { format!("Plan change: {text}") } else { text };
            let command = if self.message.images.is_empty() { Command::Message(text) } else {
                Command::ImageMessage(text, self.message.images.iter().map(|draft| draft.image.clone()).collect())
            };
            return Ok(Some(Action::Command(command)));
        };
        let (name, args) = command.split_once(char::is_whitespace).map_or((command, ""), |(name, args)| (name, args.trim()));
        let no_args = || ensure_args_empty(args);
        let command = match name {
            "pause" | "stop" | "changes" | "questions" | "preset" | "role" | "subagents"
            | "rename" | "undo" => { no_args()?; return self.open_message_command(ctx, name); }
            "routing" | "steer" | "fix" | "resume" if args.is_empty() => return self.open_message_command(ctx, name),
            "resume" => Command::ResumeWith(args.into()),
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
                self.reset_card_view();
                self.approval_index = match self.data.row.approvals.as_str() { "ask" => 1, "bypass" => 2, _ => 0 };
                self.local_card();
                // The picker takes digits: the command leaves the input.
                self.input.remember();
                return Ok(None);
            }
            "approvals" => {
                let approvals: Approvals = args.parse().context("usage /approvals auto|bypass|ask")?;
                if approvals == Approvals::Bypass {
                    self.role_edit = Some((RoleEdit::Bypass, Input::default()));
                    return Ok(None);
                }
                Command::Approvals(approvals, None)
            }
            "routing" => Command::Routing(args.parse().ok()
                .with_context(|| format!("usage /routing auto|fixed (now {})", self.data.runtime.routing))?),
            "model" | "effort" | "agent" => {
                let (first, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
                let target = first.trim_start_matches('@').parse::<Role>().ok();
                let limited = self.data.runtime.limits.keys().next().copied().unwrap_or(Role::Executor);
                let role = target.unwrap_or(if self.tab == Tab::Roles { Role::ALL[self.role_index] } else { limited });
                let value = if target.is_some() { rest.trim() } else { args };
                let kind = match name { "model" => live_picker::Kind::Model, "effort" => live_picker::Kind::Effort, _ => live_picker::Kind::Agent };
                self.open_filtered_picker(role, kind, value)?;
                if self.question_command.take().is_none() { self.input.remember(); }
                return Ok(None);
            }
            _ => anyhow::bail!("unknown command /{name}"),
        };
        Ok(Some(Action::Command(command)))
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

    fn toggle_role(&mut self, ctx: &Ctx, role: Role) -> Result<Option<Action>> {
        use anyhow::Context;
        anyhow::ensure!(!role.required(), "{role} is required");
        if self.role_spec(role).is_ok() { return Ok(Some(Action::Command(Command::SetRole(role, None)))); }
        let preset = ctx.cfg.crew.preset(&self.data.row.preset).or_else(|_| ctx.cfg.crew.preset("default"))?;
        let want = match preset[&role].clone().filter(|spec| self.defaults.contains_key(&spec.agent)) {
            Some(spec) => Want::On(spec),
            None => Want::Agent(*self.defaults.keys().next().context("enable an agent first")?),
        };
        self.change(role, want, None)
    }

    fn role_key(&mut self, ctx: &Ctx, key: crossterm::event::KeyEvent) -> Result<Option<Action>> {
        use crossterm::event::{KeyCode, KeyModifiers};
        match key.code {
            KeyCode::Up | KeyCode::Down => {
                self.role_index = if key.code == KeyCode::Up { self.role_index.saturating_sub(1) }
                    else { (self.role_index + 1).min(Role::ALL.len() - 1) };
                self.roles_view.reset_scroll();
            }
            KeyCode::PageUp | KeyCode::PageDown => self.roles_view.scroll(key.code),
            _ if self.read_only() => {}
            _ => {
                let role = Role::ALL[self.role_index];
                return Ok(match key.code {
                    KeyCode::Char('o') => {
                        return self.toggle_role(ctx, role);
                    }
                    KeyCode::Char(c @ ('a' | 'm' | 'e')) => {
                        self.open_picker(role, match c {
                            'a' => live_picker::Kind::Agent, 'm' => live_picker::Kind::Model, _ => live_picker::Kind::Effort,
                        })?;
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
                        self.role_edit = Some((RoleEdit::Preset, Input::default()));
                        None
                    }
                    _ => None,
                });
            }
        }
        Ok(None)
    }

    pub(super) fn paste(&mut self, ctx: &Ctx, text: &str) -> Result<()> {
        if self.read_only() || self.asking.is_some() { return Ok(()); }
        self.armed = None;
        if let Some((_, picker, _)) = &mut self.choose {
            picker.paste(text);
        } else if let Some((_, input)) = &mut self.role_edit {
            input.paste(text, false);
        } else if !self.panel {
            if self.answer.is_none() && self.question_command.is_none() && self.paste_image_path(ctx, text)? { return Ok(()); }
            let input = self.question_command.as_mut()
                .or_else(|| self.answer.as_mut().map(|(_, answer)| answer)).unwrap_or(&mut self.input);
            input.paste(text, true);
            if self.answer.is_none() || self.question_command.is_some() { self.update_message_menu(); }
        } else if self.tab == Tab::Diff {
            self.diff.paste(text);
        }
        Ok(())
    }

    pub(super) fn cancel(&mut self) -> bool { self.cancel_message_menu() || self.cancel_clipboard() || self.choose.take().is_some() || self.asking.take().is_some() || self.role_edit.take().is_some() || self.close_picker() || self.subs.take().is_some() || self.diff.cancel() }

    pub(super) fn submitted(&mut self, request: i64) {
        self.pending.push(request);
        if !self.panel && self.question_command.take().is_none() { self.input.remember(); }
    }

    pub(super) fn submitted_images(&mut self) {
        for draft in self.message.images.drain(..) { draft.keep(); }
    }

    pub(super) fn submitted_reply(&mut self, request: i64) {
        self.pending.push(request);
        if let Some((_, answer)) = &mut self.answer { *answer = Input::default(); }
        if self.data.card.as_ref().is_some_and(Card::is_permission) {
            self.dismissed = self.data.card.take();
            self.card_view.set(CardViewState::default());
        }
        self.permission_choice = 0;
        self.permission_selected = false;
    }

}

fn picked_role(role: Role, spec: RoleConfig, original: Option<&RoleConfig>) -> Action {
    Action::Command(Command::PickedRole(role, spec, original.cloned()))
}

fn ensure_args_empty(args: &str) -> Result<()> {
    anyhow::ensure!(args.is_empty(), "this command takes no arguments");
    Ok(())
}

fn one(frame: &mut Frame, rect: Rect, text: impl Into<Line<'static>>) {
    frame.render_widget(Paragraph::new(text.into()), rect);
}

pub(super) fn draw(frame: &mut Frame, console: &Console, message: Option<&str>, visible: bool) {
    let area = frame.area();
    console.card_view.set(CardViewState::default());
    if area.is_empty() { return; }
    let narrow = area.width < 100 || area.height < 24;
    let bare = area.height < 14 || area.width < 24;
    let gap = u16::from(area.height >= 34);
    let margin = if area.width >= 100 && !narrow { 2 } else { u16::from(area.width >= 32) };
    let area = Rect::new(area.x + margin, area.y, area.width - 2 * margin, area.height);
    let summary = if narrow && area.height >= 8 { summary_lines(console, area, bare) } else { Vec::new() };
    let [header, _, overview, main, _, footer] = Layout::vertical([
        Constraint::Length(u16::from(area.height > 1)), Constraint::Length(gap), Constraint::Length(summary.len() as u16),
        Constraint::Min(0), Constraint::Length(gap), Constraint::Length(1),
    ]).areas(area);
    draw_header(frame, header, &console.data, narrow);
    if !narrow {
        mouse::hit(mouse::part(header, usize::from(header.width).saturating_sub(8), 8),
            Target::Key(crossterm::event::KeyCode::Esc.into()));
    }
    if !summary.is_empty() { frame.render_widget(Paragraph::new(summary), overview); }
    let right = if narrow { main } else {
        let [left, _, right] = Layout::horizontal([
            Constraint::Length(47), Constraint::Length(1), Constraint::Min(1),
        ]).areas(main);
        draw_sidebar(frame, left, console, gap);
        right
    };
    draw_right(frame, right, console, narrow, bare, gap, visible);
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

fn has_console_card(console: &Console) -> bool {
    !console.team && (console.data.card.is_some() || console.role_edit.is_some() || console.choosing() || console.message_menu_open()
        || console.tab == Tab::Diff && ((console.panel && console.diff.confirming()) || console.data.can_finish()))
}

fn draw_right(frame: &mut Frame, area: Rect, console: &Console, narrow: bool, bare: bool, gap: u16, visible: bool) {
    let data = &console.data;
    let width = area.width.saturating_sub(if bare { 0 } else { 4 });
    let focused = !console.panel && !console.read_only() && !console.choosing() && console.role_edit.is_none();
    let input = console.active_input();
    let prompt = if console.read_only() { "Message · Read-only" }
        else if console.question_command.is_some() { "Command" }
        else if data.card.as_ref().is_some_and(Card::takes_answer) { "Answer" } else { "Message" };
    let addressed = input.text().split_whitespace().next().and_then(|s| s.strip_prefix('@'))
        .and_then(|s| s.parse().ok()).or_else(|| data.card.as_ref().filter(|c| c.takes_answer()).map(|c| c.role));
    let target = role_name(addressed.unwrap_or(Role::Coordinator));
    let images = if prompt == "Message" { console.image_labels() } else { String::new() };
    let empty = input.text().is_empty() && images.is_empty();
    let mut input_prefix = if console.read_only() { if bare { prompt.to_owned() } else { String::new() } }
        else if bare { format!("{prompt} › ") } else { "› ".into() };
    if !images.is_empty() { input_prefix.push_str(&format!("{images} ")); }
    let placeholder = if console.read_only() || !images.is_empty() { "" }
        else if prompt == "Answer" { "Type an answer" }
        else if prompt == "Command" { "/command · F4 Answer" }
        else if width < 82 || narrow && width < 90 { "to Coordinator · @role · /command" }
        else { "Write to the Coordinator; @role for one role; / for commands such as /approvals" };
    let text_style = if empty || console.read_only() { theme::dim() } else { theme::plain() };
    let input_rows = Wrapped::new(input, &input_prefix, placeholder, usize::from(width), text_style, focused && visible);
    let border = if bare { 0 } else { 2 };
    let has_card = has_console_card(console);
    let card_gap = gap * u16::from(has_card);
    let reserve = gap + 1 + u16::from(has_card) * (card_gap + border.max(1) + 1);
    let input_max = area.height.saturating_sub(reserve + border).clamp(1, if bare { 2 } else { 4 });
    let input_lines = if bare && has_card { 1 } else { (input_rows.len() as u16).clamp(1, input_max) };
    let card = has_card.then(|| {
        let room = area.height.saturating_sub(reserve + border + input_lines);
        // A list of choices or a long approval takes more rows where the terminal has them.
        let tall = console.choose.is_some() || data.card.as_ref().is_some_and(Card::is_permission);
        let most = if tall { (area.height / 3).clamp(5, 12) } else { 5 };
        let cap = usize::from((room + if bare { 2 } else { 1 }).clamp(1, if bare { 2 } else { most }));
        console_card(console, width, bare, cap)
    }).flatten();
    let card_height = card.as_ref().map_or(0, |(_, _, _, rows, _)| rows.len() as u16 + border.max(1));
    let notice_height = u16::from(console.read_only());
    let [body, _, card_area, _, input] = Layout::vertical([
        Constraint::Min(0), Constraint::Length(card_gap), Constraint::Length(card_height),
        Constraint::Length(gap), Constraint::Length(border + input_lines),
    ]).areas(area);

    let tabs = [(Tab::Chat, "1 Chat"), (Tab::Plan, "2 Plan"), (Tab::Diff, "3 Diff"), (Tab::Roles, "4 Roles")];
    let mut tabs_line = if bare { Vec::new() } else { vec![Span::styled("─ ", theme::line())] };
    let mut x = usize::from(!bare && body.height >= 2) + usize::from(!bare) * 2;
    for (tab, label) in tabs {
        let label = if narrow && tab != Tab::Chat && tab != console.tab { &label[..1] } else { label };
        let available = tab != Tab::Plan || data.plan.is_some();
        let style = if tab == console.tab { theme::pill() } else if available { theme::plain() } else { theme::dim() };
        mouse::hit(mouse::part(mouse::row(body, 0), x, label.len() + 2), Target::Console(Pointer::Tab(label.as_bytes()[0] as char)));
        x += label.len() + 2;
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
        mouse::hit(content, Target::Console(Pointer::Panel));
        mouse::hit(content, Target::Scroll(Pane::Body));
        match console.tab {
            Tab::Chat => console.chat.draw(frame, content, console.panel),
            Tab::Plan => console.plan_view.draw(frame, content, data, &console.chat, |agent, model| console.resolved(agent, model)),
            Tab::Roles => crew_tabs::draw_roles(frame, content, console),
            Tab::Diff => console.diff.draw(frame, content),
        }
    }

    if let Some((mut heading, mut detail, mut style, mut rows, mut cursor)) = card {
        let actual = usize::from(card_area.height.saturating_sub(border.max(1)));
        if actual < rows.len() && let Some(view) = console_card(console, width, bare, actual) {
            (heading, detail, style, rows, cursor) = view;
        }
        let mut view = console.card_view.get();
        if visible && data.card.as_ref().is_some_and(|card| card.takes_answer() && card.id == view.id) {
            let (id, width, reviewed) = console.option_review.get();
            let mut reviewed = if id == view.id && width == view.width { reviewed } else { [0; 10] };
            for (index, (start, end)) in view.option_rows.into_iter().enumerate()
                .filter_map(|(index, range)| range.map(|range| (index, range)))
            {
                let read = &mut reviewed[index];
                if view.offset <= (*read).max(start) { *read = (*read).max(view.visible_end.min(end)); }
                if *read == end { view.options |= 1 << index; }
            }
            console.option_review.set((view.id, view.width, reviewed));
        }
        if !visible || card_area.height < border.max(1) { view.permission_choice = None; }
        console.card_view.set(view);
        if let Some(i) = view.permission_choice && view.buttons[i].is_none()
            && let Some(card) = data.card.as_ref().filter(|card| card.id == view.id && card.is_permission())
        {
            let action = card.permission_choices()[i];
            if heading.starts_with(action) {
                let x = if bare { 0 } else { 3 };
                mouse::hit(mouse::part(mouse::row(card_area, 0), x, action.len()), Target::Console(Pointer::Permission(i)));
            }
        }
        let content = if bare {
            let [head, content] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(card_area);
            one(frame, head, Line::styled(heading, style.patch(theme::bold())));
            console.card_controls(content, &rows, cursor);
            frame.render_widget(Paragraph::new(rows), content);
            content
        } else {
            let pane = super::ui::crew_pane(title(&heading, style), style);
            let pane = if title(heading, style).width() + note(&detail).width() + 2 <= usize::from(card_area.width)
                && !detail.is_empty() { pane.title(note(detail)) } else { pane };
            let content = pane.inner(card_area);
            console.card_controls(content, &rows, cursor);
            frame.render_widget(Paragraph::new(rows).block(pane), card_area);
            content
        };
        if visible && let Some((column, row)) = cursor {
            crew_input::place_cursor(frame, content, Some(column), row);
        }
    }

    let mut input_pane = super::ui::crew_pane(title(prompt, theme::plain()), if focused { theme::accent() } else { theme::line() });
    if !console.read_only() && width >= 35 {
        input_pane = input_pane.title(note(format!("to {target}")))
            .title_bottom(note("alt+enter New line · ↑ History"));
    }
    let input = if bare { input } else {
        let inner = input_pane.inner(input);
        frame.render_widget(input_pane, input);
        inner
    };
    if !console.read_only() && !console.choosing() && console.role_edit.is_none() && !console.diff.confirming() {
        input_rows.controls(input);
    }
    input_rows.draw(frame, input);
}

type CardView = (String, String, Style, Vec<Line<'static>>, Cursor);

fn console_card(console: &Console, width: u16, bare: bool, cap: usize) -> Option<CardView> {
    if let Some((role, picker, _)) = &console.choose {
        let (mut heading, note, rows, cursor) = console.with_picker(*role, picker.agent(), |data| picker.card(&data, usize::from(width), cap));
        if bare && !note.is_empty() { heading = format!("{heading} · {note}"); }
        return Some((heading, note, theme::accent(), rows, cursor.map(|column| (column, 0))));
    }
    if let Some((role, want, _)) = &console.asking {
        let agent = match want {
            Want::Agent(agent) => Some(*agent),
            Want::On(spec) => Some(spec.agent),
        };
        return Some((format!("Change {}", role_name(*role)), String::new(), theme::accent(),
            vec![Line::styled(agent.map_or_else(String::new, live_picker::asking), theme::dim())], None));
    }
    if let Some(card) = console.message_card(usize::from(width), cap) { return Some(card); }
    if let Some((edit, text)) = &console.role_edit {
        let label = match edit {
            RoleEdit::Preset => "Preset name".into(),
            RoleEdit::Bypass => "Bypass skips write approvals. Type bypass to confirm".into(),
            RoleEdit::Rename => "Session title".into(),
            RoleEdit::Undo(_, number) => format!("Undo task {number} · type undo"),
            RoleEdit::Fix => "Fix request".into(),
            RoleEdit::Steer => "Direction for the active turn".into(),
            RoleEdit::Resume => "Resume with message to Coordinator".into(),
        };
        let prefix = if matches!(edit, RoleEdit::Bypass) { "Type bypass › ".to_owned() } else { format!("{label} › ") };
        let (line, cursor) = text.line(Line::raw(prefix), usize::from(width), theme::plain(), true);
        return Some((label, String::new(), theme::accent(), vec![line], cursor.map(|column| (column, 0))));
    }
    if console.tab == Tab::Diff && console.panel && console.diff.confirming() {
        let (heading, rows, cursor) = console.diff.confirmation(&console.data.tracker, usize::from(width), cap)?;
        return Some((heading, String::new(), theme::err(), rows, cursor));
    }
    if console.tab == Tab::Diff && console.data.can_finish() {
        let tracker = console.data.tracker.git_tracker()?;
        let branch = tracker.branch.as_deref().unwrap_or("—");
        let summary = console.diff.branch_summary().map_or_else(
            || tracker.base.as_ref().map_or_else(|| "reading…".into(), |base| format!("base {base} · reading…")),
            str::to_owned);
        let paths = tracker.tasks.values().flat_map(|task| &task.protected).collect::<std::collections::BTreeSet<_>>();
        let width = usize::from(width);
        let wrap = |text| super::ui::wrap_line(&Line::raw(text), width);
        let mut rows = if console.diff.branch_scroll == 0 {
            let mut rows = wrap(format!("{summary} · untracked files stay"));
            for path in &paths { rows.extend(wrap(super::crew_diff::protected_notice(path))); }
            if tracker.tasks.values().any(|task| task.edited.iter().any(|path| !path.starts_with(&tracker.cwd))) {
                rows.extend(wrap("Edits outside the repo stay in place.".to_owned()));
            }
            rows
        } else {
            paths.into_iter().nth(console.diff.branch_scroll - 1).map_or_else(Vec::new,
                |path| wrap(super::crew_diff::protected_notice(path)))
        };
        rows.truncate(cap);
        return Some((format!("Session branch · {branch}"), String::new(), theme::accent(), rows, None));
    }
    let card = console.data.card.as_ref()?;
    let mut rate = None;
    if card.is_rate() {
        let agent = console.data.row.roles.get(&card.role).and_then(Option::as_ref).map(|spec| spec.agent);
        let quota = console.rate_quota.as_ref().filter(|(role, _)| *role == card.role).map(|(_, quota)| quota.as_str());
        let task = console.data.runtime.queue.iter().find(|turn| turn.role == card.role).and_then(|turn| turn.task)
            .and_then(|id| console.data.tasks.iter().find(|task| task.id == id));
        rate = Some(card.with_rate_context(agent, quota, task.map(|task| (task.ord, task.tries))));
    }
    let card = rate.as_ref().unwrap_or(card);
    let index = if card.is_approvals() { console.approval_index } else { console.permission_choice };
    let narrow_rate = card.is_rate() && !bare
        && title(&card.title, card.style()).width() + note(&card.note).width() + 2 > usize::from(width);
    let concise_rate = narrow_rate.then(|| card.with_rate_summary_in_body());
    let card = concise_rate.as_ref().unwrap_or(card);
    let (rows, mut view, document) = card.lines(width, cap, console.card_offset, index);
    console.card_text.replace(document.into());
    let mut heading = card.title.clone();
    if card.is_permission() {
        let action = card.permission_choices()[index];
        if cap < 2 { heading = format!("{action} · {heading}"); }
        if action.len() + usize::from(!bare && cap < 2) * 2 <= usize::from(width) {
            view.permission_choice = Some(index);
        }
    }
    console.card_view.set(view);
    let mut note = card.note.clone();
    if view.end > 0 && !card.is_approvals() {
        let progress = if card.is_permission() && view.total > 0 {
            format!("{}-{}/{} · ↑↓ Scroll", view.offset + 1, view.visible_end, view.total)
        } else {
            format!("{} · ↑↓ Read", if view.offset < view.end { "more" } else { "end" })
        };
        note = if note.is_empty() { progress } else { format!("{progress} · {note}") };
    }
    if bare && !note.is_empty() { heading.push_str(&format!(" · {note}")); }
    Some((heading, note, card.style(), rows, None))
}

fn draw_footer(frame: &mut Frame, area: Rect, console: &Console, message: Option<&str>) {
    let width = usize::from(area.width);
    let help = if console.typing() { "F1" } else { "?" };
    let tail = footer_end(width, "Back", help);
    let room = width.saturating_sub(tail.width() + 1);
    let rate = (!console.panel && !console.read_only() && console.role_edit.is_none() && !console.choosing()
        && console.data.card.is_none() && console.input.text().is_empty()).then(|| console.data.rate_text()).flatten();
    if let Some(message) = message.or(rate.as_deref()) {
        let text = Span::styled(super::ui::head_fit(message, room), theme::warn());
        mouse::hints(mouse::part(area, width.saturating_sub(tail.width()), tail.width()), &tail);
        one(frame, area, aligned(vec![text], tail.spans, width));
        return;
    }
    let keys = if let Some((role, picker, _)) = &console.choose {
        console.with_picker(*role, picker.agent(), |data| picker.hints(&data)).into_iter().map(|(key, label)| {
            let label = if width < 64 { match key { "↑↓" if label == "Choose" => "Pick", "enter" => "OK", _ => label } }
                else { label };
            (key, label, 0)
        }).collect()
    } else if console.message_menu_open() {
        vec![("↑↓", "Choose", 0), ("enter", "Select", 0), ("esc", "Close", 0)]
    } else if console.asking.is_some() {
        vec![("esc", "Cancel", 0)]
    } else if console.role_edit.is_some() || (console.tab == Tab::Diff && console.panel && console.diff.confirming()) {
        vec![("enter", "Confirm", 0), ("esc", "Cancel", 0)]
    } else if console.read_only() && !console.panel {
        vec![("tab", "Panel", 0), ("esc", "Back", 0)]
    } else if !console.panel {
        if console.question_command.is_some() {
            vec![("enter", "Send command", 0), ("F4", "Answer", 0), ("tab", "Panel", 2)]
        } else if let Some(card) = console.data.card.as_ref().filter(|card| card.is_permission() || console.active_input().text().is_empty()) {
            let mut keys = card.footer();
            if width < 64 {
                for (key, label, _) in &mut keys {
                    *label = match (*key, *label) {
                        ("←→", _) => "Pick", ("enter", "Confirm" | "Apply") => "OK",
                        ("enter", "Send answer") => "Answer", ("F4", "Command") => "Cmd", _ => *label,
                    };
                    if *key == "pgup/dn" { *key = "Pg↑↓"; }
                }
            }
            if card.is_permission() && card.permission_choices().len() == 1 {
                keys.retain(|(key, ..)| *key != "←→");
                if let Some((_, label, _)) = keys.iter_mut().find(|(key, ..)| *key == "enter") { *label = "Deny"; }
            }
            keys
        } else if console.answer.is_some() {
            vec![("enter", "Send answer", 0), ("F4", "Command", 1), ("tab", "Panel", 2)]
        } else {
            let mut keys = vec![("enter", "Send", 0), ("@", "Role", 2), ("/", "Commands", 1)];
            if console.data.row.status == "running" { keys.push(("/pause", "Pause", 2)); }
            keys.extend([("tab", "Panel", 0), ("esc", "Back (keeps running)", 0)]);
            keys
        }
    } else if console.tab == Tab::Diff {
        let mut keys = vec![("↑↓", "Select", 2), ("PgUp/PgDn", "Patch", 2), ("←→", "Scroll", 2)];
        if !console.read_only() {
            if console.data.can_finish() {
                keys.splice(..0, [("m", "Merge", 0), ("k", "Keep", 0), ("d", "Discard", 0)]);
                if console.data.tracker.git_tracker().is_some_and(|git| git.tasks.values().any(|task| !task.protected.is_empty())) {
                    keys.push(("[]", "Protected", 0));
                }
            }
            keys.push(("u", "Undo", 2));
        }
        let back_rank = u8::from(console.data.can_finish());
        keys.extend([("1-4", "Tabs", 1), ("tab", "Input", 1), ("esc", "Back", back_rank)]);
        keys
    } else if console.tab == Tab::Roles && console.subs.is_some() {
        vec![("↑↓", "Subagent", 0), ("space", "Toggle", 0), ("esc", "Close", 0)]
    } else {
        let mut keys = match console.tab {
            Tab::Plan => vec![("↑↓", "Scroll", 1), ("pgup/pgdn", "Page", 2), ("[/]", "Task", 2), ("enter", "Fold/expand", 2)],
            Tab::Roles if !console.read_only() => vec![("↑↓", "Role", 0), ("a m e o", "Change", 1),
                ("s", "Subagents", 2), ("p", "Prompt", 2), ("ctrl+s", "Preset", 2)],
            Tab::Roles => vec![("↑↓", "Role", 1)],
            Tab::Chat => vec![("↑↓", "Scroll", 1), ("enter", "Fold/expand", 2), ("f", "Filter", 1), ("r", "Role", 2)],
            Tab::Diff => Vec::new(),
        };
        if console.tab == Tab::Roles && console.roles_view.can_scroll() { keys.push(("pgup/pgdn", "Details", 2)); }
        keys.push(("1-4", "Tabs", 1));
        if !console.read_only() && console.tab != Tab::Roles {
            if console.data.row.status == "running" { keys.push(("p", "Pause", 2)); }
            keys.push(("a m e o", "Change role", 2));
        }
        keys.extend([("tab", "Input", 0), ("esc", "Back", 0)]);
        keys
    };
    let esc = keys.iter().find(|(key, ..)| *key == "esc").map_or("Back", |(_, label, _)| *label);
    let esc = esc.split_whitespace().next().unwrap_or("Back");
    let keys = keys.into_iter().filter(|(key, ..)| *key != "esc").map(|(key, label, rank)| (key, label, rank + 1)).collect::<Vec<_>>();
    let tail = footer_end(width, esc, help);
    let hints = super::ui::fit_hints(&keys, width.saturating_sub(tail.width() + 1));
    let line = aligned(hints, tail.spans, width);
    let permission = (!console.panel && !console.choosing() && console.role_edit.is_none()
        && !console.message_menu_open() && console.question_command.is_none()
        && console.data.card.as_ref().is_some_and(Card::is_permission)).then_some(console.permission_choice);
    mouse::footer(area, &line, permission);
    one(frame, area, line);
}

fn footer_end(width: usize, escape: &str, help: &str) -> Line<'static> {
    let gap = if width < 64 { " " } else { "  " };
    let full = live_picker::key_line(&[("esc", escape), (help, "Keys")], gap);
    if full.width() <= width { return full; }
    let esc = &"esc "[..width.saturating_sub(help.len()).min(4)];
    Line::styled(format!("{esc}{help}"), theme::key())
}

impl Overview {
    fn tokens(&self) -> String {
        crate::usage::fmt_tokens(self.runtime.tokens.min(i64::MAX as u64) as i64)
    }

    /// The agents of the enabled roles, each once.
    fn agents(&self) -> Vec<AgentKind> {
        AgentKind::ALL.into_iter().filter(|agent| self.roles.iter().any(|role| role.agent == Some(*agent))).collect()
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
        if role.role == Role::Coordinator && self.card.as_ref().is_some_and(|card| card.forward_reason.is_some()) {
            return ("! asks you".into(), theme::warn());
        }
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
        let waiting = (self.tasks.is_empty() || self.tasks_done() < self.tasks.len())
            && (matches!(role.status.as_str(), "waiting" | "paused")
                || matches!(self.row.status.as_str(), "running" | "waiting" | "paused") && role.role != Role::Coordinator);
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
        if role.role == Role::Coordinator
            && let Some(reason) = self.card.as_ref().and_then(|card| card.forward_reason.as_deref()) {
            return reason.into();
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
                (Role::Reviewer, "accept" | "pass") => "✓ accepted",
                (_, "fail") => "✗ failed",
                (_, "revise") => "↩ revise",
                _ => verdict,
            };
            return format!("task {task} {result}");
        }
        if role.role == Role::Executor && role.status != "running" {
            if !self.tasks.is_empty() && self.tasks_done() == self.tasks.len() { return "all tasks done".into(); }
            if self.runtime.active.as_ref().is_none_or(|assignment| assignment.task.is_none()) {
                if let Some(task) = self.tasks.iter().find(|task| task.status == TaskStatus::Pending) {
                    return format!("task {} is next", task.ord);
                }
                if self.tasks.is_empty() { return "no task yet".into(); }
            }
        }
        let text = if role.status == "running" { role.activity.as_ref().or(role.assignment.as_ref()) }
            else { role.result.as_ref().or(role.activity.as_ref()) };
        let Some(text) = text else {
            return match role.role {
                Role::Tester => "runs verification checks",
                Role::Reviewer => "reviews changes and reports findings",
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

fn summary_lines(console: &Console, area: Rect, bare: bool) -> Vec<Line<'static>> {
    let data = &console.data;
    let width = usize::from(area.width);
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
    let roles = aligned(role_spans, Vec::new(), width);
    if bare && console.panel && console.tab == Tab::Roles {
        return if area.width < 40 { vec![roles] } else { Vec::new() };
    }
    let mut icons = vec![Span::styled("Tasks ", theme::dim())];
    for task in &data.tasks {
        let (icon, style) = task_icon(task.status);
        icons.push(Span::styled(format!("{icon}{} ", task.ord), style));
    }
    let active = data.active_task();
    let level = active.and_then(|task| data.runtime.levels.get(&task.id)).map_or_else(String::new, |level| format!("{level} · "));
    let tries = active.filter(|task| task.tries > 1).map_or_else(String::new, |task| format!("try {} · ", task.tries));
    let stats = vec![Span::styled(format!("{level}{tries}{} · {}", data.tokens(), data.elapsed()), theme::dim())];
    let mut quotas = if data.agents().contains(&AgentKind::Agy) {
        super::crew_quota::table(&[AgentKind::Agy], &console.quotas, width, 1).0
    } else { Vec::new() };
    if bare && let [line] = quotas.as_slice()
        && icons.iter().chain(&stats).map(Span::width).sum::<usize>() + line.width() + 3 <= width
    {
        icons.push(Span::raw("  "));
        icons.extend(line.spans.clone());
        quotas.clear();
    } else if bare && has_console_card(console) {
        // Keep the existing height for pickers, requests and confirmations.
        quotas.clear();
    }
    // Reserve header, footer and three rows for tabs, content and input.
    let room = usize::from(area.height).saturating_sub(5 + quotas.len());
    let mut lines = Vec::new();
    if room >= 2 { lines.push(roles); }
    if room >= 1 { lines.push(aligned(icons, stats, width)); }
    lines.extend(quotas);
    lines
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
    let width = usize::from(area.width.saturating_sub(4));
    let agents = data.agents();
    let shown = console.quotas.iter().filter(|(agent, _)| agents.contains(agent)).count();
    let facts = 8 + u16::from(data.continued.is_some());
    let on = data.roles.iter().filter(|role| role.agent.is_some()).count();
    let off = data.roles.len() - on;
    // What the roles can take beside a quota line per agent and three tasks.
    let room = area.height.saturating_sub(facts + shown as u16 + 2 * gap + 5);
    // The last activity of each role is the first thing to go.
    let activity = usize::from(room) >= 2 + 3 * on + off;
    let role_height = ((2 + on * if activity { 3 } else { 2 } + off) as u16).min(room);
    let (quotas, legend) = super::crew_quota::table(&agents, &console.quotas, width, shown + usize::from(room - role_height));
    let [roles, _, tasks, _, crew] = Layout::vertical([
        Constraint::Length(role_height), Constraint::Length(gap), Constraint::Min(0),
        Constraint::Length(gap), Constraint::Length(facts + quotas.len() as u16),
    ]).areas(area);
    let mut pane = super::ui::crew_pane(title("Roles", theme::plain()), theme::line());
    let changes = if console.read_only() { vec![] } else { vec![Span::styled("a m e o", theme::key()), Span::raw(" change · ")] };
    let hint = changes.into_iter().chain([Span::styled("4", theme::key()), Span::raw(" Roles")]).collect();
    pane = pane.title_bottom(super::ui::edge_spans(hint));
    let rows = usize::from(pane.inner(roles).height);
    let selected = data.roles.iter().position(|role| role.role == Role::ALL[console.role_index]).unwrap_or(0);
    let mut blocks = data.roles.iter().enumerate().map(|(i, role)| role_block(console, role, i == selected, activity, width)).collect::<Vec<_>>();
    // Keep the whole block of the selected role in view.
    let start = (0..selected).find(|&start| blocks[start..=selected].iter().map(Vec::len).sum::<usize>() <= rows).unwrap_or(selected);
    let mut y = 0;
    mouse::hit(roles, Target::Scroll(Pane::Roles));
    for (i, block) in blocks.iter().enumerate().skip(start) {
        if let Some(at) = Role::ALL.iter().position(|r| *r == data.roles[i].role) {
            for dy in 0..block.len() {
                mouse::hit(mouse::row(pane.inner(roles), y + dy), Target::Console(Pointer::Role(at)));
            }
        }
        y += block.len();
    }
    let lines = blocks.drain(start..).flatten().collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines).block(pane), roles);
    draw_tasks(frame, tasks, console);
    draw_crew(frame, crew, console, quotas, legend);
}

/// A role in the Roles pane: a bar in its agent's color, the name with its state at the end of a
/// thin rule, the profile and, with `activity`, what it did last. An off role is one dim line.
fn role_block(console: &Console, role: &RoleState, selected: bool, activity: bool, width: usize) -> Vec<Line<'static>> {
    let data = &console.data;
    let (state, state_style) = data.role_state(role);
    let name = role_name(role.role);
    let rule = width.saturating_sub(4 + Span::raw(name).width() + Span::raw(&state).width());
    let name_style = if selected { theme::selected() } else if role.agent.is_some() { theme::bold() } else { theme::dim() };
    let head = |bar: Span<'static>| Line::from(vec![bar, Span::raw(" "), Span::styled(name, name_style),
        Span::styled(format!(" {} ", "─".repeat(rule)), theme::line()), Span::styled(state.clone(), state_style)]);
    let Some(agent) = role.agent else { return vec![head(Span::raw(" "))] };
    let bar = Span::styled("▌", theme::agent(agent));
    let mut lines = vec![head(bar.clone())];
    let tokens = if role.tokens == 0 { "—".into() } else { format!("{} tok", crate::usage::fmt_tokens(role.tokens)) };
    let (model, effort, style) = console.role_model(role);
    let room = width.saturating_sub(9 + Span::raw(&tokens).width() + Span::raw(&effort).width());
    let mut profile = vec![bar.clone(), Span::raw(" ")];
    profile.extend(theme::agent_codes(&[agent]));
    profile.extend([Span::raw(" "), Span::styled(super::ui::head_fit(&model, room), style)]);
    if !effort.is_empty() {
        profile.extend([Span::raw(" · "), Span::styled(effort.clone(), theme::effort(&effort))]);
    }
    lines.push(aligned(profile, vec![Span::raw(tokens)], width));
    if activity {
        let text = super::ui::head_fit(&data.role_activity(role), width.saturating_sub(2));
        lines.push(Line::from(vec![bar, Span::raw(" "), Span::styled(text, theme::dim())]));
    }
    lines
}

fn draw_tasks(frame: &mut Frame, area: Rect, console: &Console) {
    let data = &console.data;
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
        let live_stat = (console.tab == Tab::Diff).then(|| console.diff.live_stat(task.id)).flatten();
        if let Some((added, removed)) = live_stat.or_else(|| task.diff_stat.as_deref()
            .and_then(|s| serde_json::from_str::<DiffStat>(s).ok()).and_then(|s| line_stat(&s.stat))) {
            suffix.extend([Span::styled(format!("+{added}"), theme::ok()), Span::raw(" "), Span::styled(format!("−{removed}"), theme::err())]);
        }
        let mut tries = if task.tries > 1 { format!("  try {}", task.tries) } else { String::new() };
        // The level gives way to the title in a narrow pane.
        if width >= 30 && let Some(level) = data.runtime.levels.get(&task.id) { tries.push_str(&format!("  {level}")); }
        let indent = Span::raw(&prefix).width();
        let available = width.saturating_sub(indent + tries.len() + suffix.iter().map(Span::width).sum::<usize>() + 1);
        let extra = height.saturating_sub(rows.len() + data.tasks.len().saturating_sub(index));
        let title_style = if data.active_task().is_some_and(|active| active.id == task.id)
            || matches!(task.status, TaskStatus::Running | TaskStatus::Testing | TaskStatus::Reviewing) {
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

fn draw_crew(frame: &mut Frame, area: Rect, console: &Console, quotas: Vec<Line<'static>>, legend: &'static str) {
    let data = &console.data;
    let pane = super::ui::crew_pane(title("Crew", theme::plain()), theme::line());
    let pane = if legend.is_empty() { pane } else { pane.title_bottom(note(legend)) };
    let width = usize::from(pane.inner(area).width);
    let branch = data.tracker.git_tracker().and_then(|git| git.branch.as_deref()).or(console.folder_branch.as_deref());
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
    let tracked = if data.row.changes == "off" { "nothing is tracked".into() } else if data.tracker.roots.is_empty() { "—".into() } else {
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
    if let Some(old) = &data.continued {
        rows.push(field("Continues", vec![Span::raw(old.chars().take(12).collect::<String>())]));
    }
    rows.extend(quotas);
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
