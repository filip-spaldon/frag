//! TUI state and key handling. No terminal access here, so it is testable with an in-memory store.

use crate::bg;
use crate::cli::{self, Ctx};
use crate::ingest;
use crate::launch;
use super::{console::Console, crew_new::{self, CrewNew}, crew_host::CrewHost, crew_state::{self, CrewState}, theme};
use crate::model::{AgentKind, ItemKind, est_tokens, now_ms};
use crate::store::{ItemRow, SearchHit, SegmentRow, SessionFilter, SessionRow, SharedSessionCacheRow, SideRow, Visibility};
use crate::trash;
use crate::config::{AccessRole, KeyAction, RemoteWorkspaceCfg, format_key_event};
use crate::settings::{self, Tab};
use crate::usage::{self, UsageSnapshot};
use crate::workspace::{self, LivePushOutcome, PublishNoteInput, PullOrResumeOutcome, RemoteSessionTurn, TurnTimestamp};
use anyhow::{Context, Result, bail};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::widgets::TableState;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum View {
    Active,
    Archived,
    /// Active sessions that the curation rules hide (subagents, one-shot runs, ...).
    Hidden,
    Trashed,
}

impl View {
    /// The views in tab order.
    pub const ALL: [View; 4] = [View::Active, View::Archived, View::Hidden, View::Trashed];

    pub fn label(self) -> &'static str {
        match self {
            View::Active => "active",
            View::Archived => "archived",
            View::Hidden => "hidden",
            View::Trashed => "trashed",
        }
    }
    /// Tab name.
    pub fn title(self) -> &'static str {
        match self {
            View::Active => "Active",
            View::Archived => "Archived",
            View::Hidden => "Hidden",
            View::Trashed => "Trash",
        }
    }
    fn status(self) -> &'static str {
        match self {
            View::Hidden => "active",
            v => v.label(),
        }
    }
    fn visibility(self) -> Visibility {
        match self {
            View::Active => Visibility::Shown,
            View::Hidden => Visibility::Hidden,
            View::Archived | View::Trashed => Visibility::Any,
        }
    }
    fn next(self) -> Self {
        match self {
            View::Active => View::Archived,
            View::Archived => View::Hidden,
            View::Hidden => View::Trashed,
            View::Trashed => View::Active,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Filter {
    All,
    Agent(AgentKind),
    Cwd,
}

impl Filter {
    pub fn label(self) -> String {
        match self {
            Filter::All => "all sessions".into(),
            Filter::Agent(a) => format!("{} only", a.name()),
            Filter::Cwd => "this folder".into(),
        }
    }
    fn next(self, cfg: &crate::config::Config) -> Self {
        match self {
            Filter::Cwd => Filter::All,
            Filter::All => AgentKind::ALL.into_iter().find(|&a| cfg.agent_enabled(a)).map_or(Filter::Cwd, Filter::Agent),
            Filter::Agent(agent) => AgentKind::ALL.into_iter().skip(agent.index() + 1)
                .find(|&a| cfg.agent_enabled(a)).map_or(Filter::Cwd, Filter::Agent),
        }
    }
}

/// Columns the session list sorts by, left to right.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortCol {
    Session,
    Hidden,
    Agent,
    State,
    Folder,
    Prompts,
    Size,
    LastActive,
}

impl SortCol {
    const ALL: [SortCol; 8] =
        [SortCol::Session, SortCol::Hidden, SortCol::Agent, SortCol::State, SortCol::Folder, SortCol::Prompts, SortCol::Size, SortCol::LastActive];

    pub fn title(self) -> &'static str {
        match self {
            SortCol::Session => "Session",
            SortCol::Hidden => "Hidden because",
            SortCol::Agent => "Agent",
            SortCol::State => "State",
            SortCol::Folder => "Folder",
            SortCol::Prompts => "Turns",
            SortCol::Size => "Tokens",
            SortCol::LastActive => "Last active",
        }
    }

    /// Text sorts A to Z first; counts, sizes and times the largest or newest first.
    fn desc_first(self) -> bool {
        matches!(self, SortCol::Prompts | SortCol::Size | SortCol::LastActive)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sort {
    pub col: SortCol,
    pub desc: bool,
}

impl Default for Sort {
    fn default() -> Self {
        Sort { col: SortCol::LastActive, desc: true }
    }
}

/// A row in the main session list: either a local frag session or an unpulled remote snapshot.
#[derive(Clone, Debug)]
pub enum ListRow {
    Local {
        session: SessionRow,
        locked_by: Option<String>,
        lock_expires_at: Option<i64>,
    },
    Remote(SharedSessionCacheRow),
}

pub fn active_lock_actor(locked_by: Option<&str>, lock_expires_at: Option<i64>, now: i64) -> Option<&str> {
    let actor = locked_by?.trim();
    if actor.is_empty() {
        return None;
    }
    if lock_expires_at.is_some_and(|exp| exp <= now) {
        return None;
    }
    Some(actor)
}

fn parse_turn_ts_ms(ts: Option<&TurnTimestamp>) -> Option<i64> {
    match ts? {
        TurnTimestamp::Epoch(e) => Some(if *e < 10_000_000_000 { e * 1000 } else { *e }),
        TurnTimestamp::Iso(s) => chrono::DateTime::parse_from_rfc3339(s.trim())
            .ok()
            .map(|dt| dt.timestamp_millis()),
    }
}

pub fn parse_cached_turns(turns_json: &str) -> Vec<RemoteSessionTurn> {
    serde_json::from_str(turns_json).unwrap_or_default()
}

/// Sorts unified list rows; ties keep the most recently active first.
pub fn sort_list_rows(rows: &mut [ListRow], sort: Sort, ctx: &Ctx) {
    let active = |r: &ListRow| match r {
        ListRow::Local { session, .. } => session.last_activity_at.unwrap_or(session.updated_at),
        ListRow::Remote(snap) => snap.updated_at,
    };
    let text = |r: &ListRow| -> String {
        match (sort.col, r) {
            (SortCol::Session, ListRow::Local { session, .. }) => session.title.to_lowercase(),
            (SortCol::Session, ListRow::Remote(snap)) => snap.title.to_lowercase(),
            (SortCol::Hidden, ListRow::Local { session, .. }) => theme::hidden_label(session.hidden.as_deref().unwrap_or("")).to_lowercase(),
            (SortCol::Hidden, ListRow::Remote(_)) => String::new(),
            (SortCol::Agent, ListRow::Local { session, .. }) => theme::agents(&session.chain).iter().map(|x| x.content.to_lowercase()).collect(),
            (SortCol::Agent, ListRow::Remote(snap)) => snap.shared_by.to_lowercase(),
            (SortCol::Folder, ListRow::Local { session, .. }) => cli::home_rel(&ctx.paths, &session.cwd).to_lowercase(),
            (SortCol::Folder, ListRow::Remote(_)) => String::new(),
            _ => String::new(),
        }
    };
    rows.sort_by(|a, b| {
        let o = match sort.col {
            SortCol::Prompts => {
                let ta = match a {
                    ListRow::Local { session, .. } => session.turns,
                    ListRow::Remote(snap) => parse_cached_turns(&snap.turns_json).len() as i64,
                };
                let tb = match b {
                    ListRow::Local { session, .. } => session.turns,
                    ListRow::Remote(snap) => parse_cached_turns(&snap.turns_json).len() as i64,
                };
                ta.cmp(&tb)
            }
            SortCol::Size => {
                let sa = match a {
                    ListRow::Local { session, .. } => cli::size_tokens(&ctx.cfg, session),
                    ListRow::Remote(_) => 0,
                };
                let sb = match b {
                    ListRow::Local { session, .. } => cli::size_tokens(&ctx.cfg, session),
                    ListRow::Remote(_) => 0,
                };
                sa.cmp(&sb)
            }
            SortCol::LastActive => active(a).cmp(&active(b)),
            _ => text(a).cmp(&text(b)),
        };
        if sort.desc { o.reverse() } else { o }.then_with(|| active(b).cmp(&active(a)))
    });
}

/// Sorts the session list; ties keep the most recently active first.
fn sort_sessions(rows: &mut [SessionRow], sort: Sort, ctx: &Ctx, states: &HashMap<String, CrewState>) {
    let active = |s: &SessionRow| s.last_activity_at.unwrap_or(s.updated_at);
    let rank = |s: &SessionRow| states.get(&s.id).map_or(6, |state| state.rank);
    let text = |s: &SessionRow| -> String {
        match sort.col {
            SortCol::Session => s.title.to_lowercase(),
            SortCol::Hidden => theme::hidden_label(s.hidden.as_deref().unwrap_or("")).to_lowercase(),
            SortCol::Agent => theme::agents(&s.chain).iter().map(|x| x.content.to_lowercase()).collect(),
            SortCol::Folder => cli::home_rel(&ctx.paths, &s.cwd).to_lowercase(),
            _ => String::new(),
        }
    };
    rows.sort_by(|a, b| {
        let o = match sort.col {
            SortCol::State => rank(a).cmp(&rank(b)),
            SortCol::Prompts => a.turns.cmp(&b.turns),
            SortCol::Size => cli::size_tokens(&ctx.cfg, a).cmp(&cli::size_tokens(&ctx.cfg, b)),
            SortCol::LastActive => active(a).cmp(&active(b)),
            _ => text(a).cmp(&text(b)),
        };
        if sort.desc { o.reverse() } else { o }.then_with(|| active(b).cmp(&active(a)))
    });
}

pub struct Msg {
    pub text: String,
    pub err: bool,
}

/// Delete, archive and attach refuse a session whose agent runs in this window.
/// History of an old session put into the first Coordinator turn of the crew that continues it.
const CONTINUE_BUDGET: usize = 16 * 1024;
const BG_BLOCKED: &str = "session is running in bg — enter on it to return to its agent";

/// Something that needs the real terminal; the main loop suspends the TUI to run it.
#[derive(Clone, Debug)]
pub enum Pending {
    /// Resumes the last segment of a session.
    Resume { sid: String },
    New {
        agent: AgentKind,
        cwd: PathBuf,
        title: Option<String>,
        workspace: String,
        share_mode: String,
    },
    /// Opens a shared-layer file in `$VISUAL` / `$EDITOR`, then the settings again.
    Edit { path: PathBuf, tab: Tab, sel: usize, memory_filter: settings::MemoryFilter },
    CrewEdit { role: crate::crew::model::Role },
    /// Brings back the agent of a session that runs in the background.
    Attach { sid: String },
}

impl Pending {
    /// The session a launch opens, when known before it runs (a new session gets its id later).
    fn sid(&self) -> Option<&str> {
        match self {
            Pending::Resume { sid } | Pending::Attach { sid } => Some(sid),
            Pending::New { .. } | Pending::Edit { .. } | Pending::CrewEdit { .. } => None,
        }
    }
}

/// An agent launched from the TUI: its launch thread hosts it (`bg`) and sends the outcome
/// once the agent has exited and the session is synced.
pub struct BgAgent {
    pub link: Arc<bg::Link>,
    handle: Option<std::thread::JoinHandle<()>>,
    rx: mpsc::Receiver<Result<launch::LaunchOutcome>>,
    /// The list was reloaded once the agent started (a new session's row exists by then).
    announced: bool,
    /// Stop was requested (SIGTERM) at this time; SIGKILL follows after 3 s.
    pub stopping: Option<Instant>,
    /// SIGKILL was sent.
    killed: bool,
    /// Workspace of the agent's session, known once the agent started.
    pub workspace: Option<String>,
}

/// The agent the screen belongs to while it is not on the terminal: still starting (the event
/// loop attaches once it runs), or ended, its launch thread syncing the session.
enum Fg {
    Starting(Arc<bg::Link>),
    Syncing(Arc<bg::Link>),
}

impl Fg {
    fn link(&self) -> &Arc<bg::Link> {
        match self {
            Fg::Starting(l) | Fg::Syncing(l) => l,
        }
    }
}

/// Quit was confirmed with agents running.
#[derive(Clone, Copy)]
struct Quitting {
    /// When they were asked to stop (SIGTERM).
    since: Instant,
    /// The stragglers got SIGKILL.
    killed: bool,
    /// A second ctrl+c: quit at this time even if launch threads still sync.
    force_until: Option<Instant>,
}

impl BgAgent {
    /// `title (Agent)` for messages and the quit dialog.
    pub fn label(&self) -> String {
        let title = self.link.title();
        let title = if title.is_empty() { launch::PLACEHOLDER_TITLE.to_string() } else { title };
        match self.link.agent() {
            Some(a) => format!("{title} ({})", a.name()),
            None => title,
        }
    }
}

// ---------- settings ----------

/// `,`: the shared layer and every agent's MCP servers.
pub struct SettingsForm {
    pub tab: Tab,
    pub sel: usize,
    pub entries: Vec<settings::Entry>,
    /// A native MCP server waiting for a second `y` to be copied.
    pub copy: Option<usize>,
    pub memory_filter: settings::MemoryFilter,
    /// When `Some`, the next key press replaces this action's keybinding.
    pub capturing_key: Option<KeyAction>,
    /// Roles tab: a value being typed (a role default's model or effort, a preset's new name).
    pub editing: Option<(SettingsEdit, String)>,
    /// Roles tab: the preset row waiting for a second `x` to be deleted.
    pub confirm: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SettingsEdit {
    Model(crate::crew::model::Role),
    Effort(crate::crew::model::Role),
    Rename(String),
}

/// Live Gate 1 (`frag-privacy`) pre-flight status shown in the Publish dialog.
#[derive(Clone, Debug, Default)]
pub struct Gate1Status {
    pub clean: bool,
    pub findings_summary: Option<String>,
    pub redacted_count: usize,
    pub stripped_count: usize,
}

/// Confirmation modal for publishing a personal note/episode to a writable team workspace.
pub struct PublishForm {
    pub title: String,
    pub description: String,
    pub body: String,
    pub kind: String,
    pub tags: Vec<String>,
    pub projects: Vec<String>,
    pub workspaces: Vec<String>,
    pub ws_sel: usize,
    pub topics_input: String,
    pub redact: bool,
    /// `0` = Workspace selector (`←→`), `1` = Topics text input.
    pub field: usize,
    pub scan: Gate1Status,
    pub error: Option<String>,
    pub return_tab: Tab,
    pub return_sel: usize,
    pub return_filter: settings::MemoryFilter,
}

impl PublishForm {
    pub fn selected_workspace(&self) -> &str {
        self.workspaces
            .get(self.ws_sel)
            .map(String::as_str)
            .unwrap_or("")
    }

    pub fn parsed_topics(&self) -> Vec<String> {
        let mut out = Vec::new();
        for raw in self.topics_input.split(',') {
            let slug = crate::memory::slugify(raw);
            if !slug.is_empty() && !out.contains(&slug) {
                out.push(slug);
            }
        }
        out
    }

    pub fn to_input(&self, redact: bool) -> PublishNoteInput {
        PublishNoteInput {
            title: self.title.clone(),
            description: self.description.clone(),
            body: self.body.clone(),
            kind: self.kind.clone(),
            topics: self.parsed_topics(),
            tags: self.tags.clone(),
            projects: self.projects.clone(),
            supersedes: Vec::new(),
            redact,
        }
    }

    pub fn recompute_scan(&mut self, ctx: &Ctx) {
        let ws_name = self.selected_workspace();
        let meta = workspace::load_workspace_state(&ctx.paths, ws_name);
        let fw = workspace::build_firewall(&meta.extra_patterns, &ctx.cfg.memory.redact_patterns);
        match workspace::scan_note_gate1(&fw, &self.to_input(false)) {
            Ok((_, redacted, stripped)) => {
                self.scan = Gate1Status {
                    clean: true,
                    findings_summary: None,
                    redacted_count: redacted,
                    stripped_count: stripped,
                };
            }
            Err(err) => {
                let msg = err.to_string();
                let summary = msg
                    .strip_prefix("Gate 1 firewall blocked upload (strict mode): ")
                    .and_then(|s| s.strip_suffix("; remove secrets or pass --redact"))
                    .unwrap_or(&msg)
                    .to_string();
                let (redacted_count, stripped_count) =
                    match workspace::scan_note_gate1(&fw, &self.to_input(true)) {
                        Ok((_, r, s)) => (r, s),
                        Err(_) => (0, 0),
                    };
                self.scan = Gate1Status {
                    clean: false,
                    findings_summary: Some(summary),
                    redacted_count,
                    stripped_count,
                };
            }
        }
    }
}

impl SettingsForm {
    pub fn new(ctx: &Ctx, cwd: &str, tab: Tab, sel: usize) -> Self {
        Self::with_filter(ctx, cwd, tab, sel, settings::MemoryFilter::default())
    }

    pub fn with_filter(ctx: &Ctx, cwd: &str, tab: Tab, sel: usize, memory_filter: settings::MemoryFilter) -> Self {
        let mut f = SettingsForm { tab, sel, entries: Vec::new(), copy: None, memory_filter, capturing_key: None, editing: None, confirm: None };
        f.reload(ctx, cwd);
        f
    }

    fn reload(&mut self, ctx: &Ctx, cwd: &str) {
        self.entries = match self.tab {
            Tab::Memory => settings::memory_entries(&ctx.store, &ctx.paths, &ctx.cfg, self.memory_filter),
            Tab::Workspaces => settings::workspace_entries(&ctx.store, &ctx.paths, &ctx.cfg),
            _ => settings::entries(&ctx.paths, &ctx.cfg, self.tab, Path::new(cwd)),
        };
        self.sel = self.sel.min(self.entries.len().saturating_sub(1));
        self.copy = None;
        self.capturing_key = None;
        self.editing = None;
        self.confirm = None;
    }
}

// ---------- usage ----------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UsageTab {
    Overview,
    Agent(AgentKind),
}

impl UsageTab {
    pub fn all(cfg: &crate::config::Config) -> Vec<UsageTab> {
        let mut v = vec![UsageTab::Overview];
        for a in cfg.enabled_agents() {
            v.push(UsageTab::Agent(a));
        }
        v
    }

    pub fn title(self) -> &'static str {
        match self {
            UsageTab::Overview => "Overview",
            UsageTab::Agent(a) => a.name(),
        }
    }
}

pub struct UsageForm {
    pub tab: UsageTab,
    pub snapshot: UsageSnapshot,
    pub refreshing: bool,
    pub started: Instant,
    rx: Option<mpsc::Receiver<UsageSnapshot>>,
}

impl UsageForm {
    pub fn new(ctx: &Ctx) -> Self {
        let now = now_ms();
        let snapshot = usage::load_snapshot(&ctx.paths, &ctx.store, &ctx.cfg, now);
        let stale = snapshot.updated_at_ms == 0 || now.saturating_sub(snapshot.updated_at_ms) > usage::AUTO_REFRESH_AFTER_MS;
        let mut f = UsageForm {
            tab: UsageTab::Overview,
            snapshot,
            refreshing: false,
            started: Instant::now(),
            rx: None,
        };
        if stale && ctx.store.path().is_some() {
            f.trigger_refresh(ctx);
        }
        f
    }

    pub fn trigger_refresh(&mut self, ctx: &Ctx) {
        if self.refreshing {
            return;
        }
        let Some(reopened) = ctx.reopen() else { return };
        let Ok(bg_ctx) = reopened else { return };
        let (tx, rx) = mpsc::channel();
        self.refreshing = true;
        self.started = Instant::now();
        self.rx = Some(rx);
        std::thread::spawn(move || {
            let snap = usage::refresh_snapshot(&bg_ctx.paths, &bg_ctx.store, &bg_ctx.cfg, None);
            let _ = tx.send(snap);
        });
    }

    pub fn poll(&mut self) {
        let Some(rx) = &self.rx else { return };
        match rx.try_recv() {
            Ok(snap) => {
                self.snapshot = snap;
                self.refreshing = false;
                self.rx = None;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.refreshing = false;
                self.rx = None;
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }
}

// ---------- forms ----------

pub struct NewForm {
    pub agent: AgentKind,
    pub cwd: String,
    pub title: String,
    pub workspace: String,
    pub share_mode: String,
    pub can_share: bool,
    pub field: usize,
    pub error: Option<String>,
    /// The folder does not exist and the form asks whether to create it.
    pub create: bool,
}

/// Whether the folder of a new session can be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderState {
    Exists,
    Missing,
    NotDir,
    Empty,
}

/// The folder as typed, with `~` expanded and made absolute.
pub fn folder_path(home: &Path, raw: &str) -> Option<PathBuf> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let expanded = match raw.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{}{rest}", home.display()),
        _ => raw.to_string(),
    };
    std::path::absolute(expanded).ok()
}

pub fn folder_state(home: &Path, raw: &str) -> FolderState {
    match folder_path(home, raw) {
        None => FolderState::Empty,
        Some(p) if p.is_dir() => FolderState::Exists,
        Some(p) if p.exists() => FolderState::NotDir,
        Some(_) => FolderState::Missing,
    }
}

impl NewForm {
    pub const FIELDS: usize = 3;
    pub fn field_count(&self) -> usize {
        if self.workspace == "personal" { Self::FIELDS } else { 4 }
    }
    pub(super) fn new(ctx: &Ctx, cwd: &str, workspace: &str) -> Self {
        let agent = AgentKind::ALL.into_iter().find(|&a| ctx.cfg.agent_enabled(a)).unwrap_or(AgentKind::Claude);
        let can_share = workspace != "personal"
            && ctx
                .cfg
                .workspaces
                .remote
                .iter()
                .find(|w| w.name == workspace)
                .is_some_and(|w| matches!(AccessRole::parse(&w.role), Some(AccessRole::Rw | AccessRole::Admin)));
        let share_mode = if can_share { "rw".to_string() } else { "private".to_string() };
        NewForm {
            agent,
            cwd: cwd.to_string(),
            title: String::new(),
            workspace: workspace.to_string(),
            share_mode,
            can_share,
            field: 0,
            error: None,
            create: false,
        }
    }
}

pub struct PullRemoteForm {
    pub ws_name: String,
    pub snap: SharedSessionCacheRow,
    pub agent: AgentKind,
    pub cwd: String,
    pub field: usize,
    pub acquire_rw_lock: bool,
    pub share_as_private: bool,
    pub error: Option<String>,
    pub create: bool,
}

impl PullRemoteForm {
    fn new(ctx: &Ctx, ws_name: &str, snap: SharedSessionCacheRow, cwd: &str, acquire_rw_lock: bool, share_as_private: bool) -> Self {
        let agent = AgentKind::ALL.into_iter().find(|&a| ctx.cfg.agent_enabled(a)).unwrap_or(AgentKind::Claude);
        PullRemoteForm {
            ws_name: ws_name.to_string(),
            snap,
            agent,
            cwd: cwd.to_string(),
            field: 0,
            acquire_rw_lock,
            share_as_private,
            error: None,
            create: false,
        }
    }
}

pub struct DivergenceForm {
    pub ws_name: String,
    pub snap_id: String,
    pub local_session_id: String,
    pub title: String,
    pub local_version: i64,
    pub remote_version: i64,
    pub agent: AgentKind,
    pub cwd: PathBuf,
    pub sel: usize,
    pub error: Option<String>,
}

pub enum ShareSessionMode {
    Share {
        workspaces: Vec<String>,
        ws_sel: usize,
        share_mode: String,
        redact: bool,
        field: usize,
        scan: Gate1Status,
    },
    Recovery {
        sel: usize,
        findings_summary: Option<String>,
    },
}

pub struct ShareSessionForm {
    pub sid: String,
    pub title: String,
    pub workspace: String,
    pub kind: ShareSessionMode,
    pub error: Option<String>,
}

impl ShareSessionForm {
    pub fn selected_workspace(&self) -> &str {
        match &self.kind {
            ShareSessionMode::Share { workspaces, ws_sel, .. } => {
                workspaces.get(*ws_sel).map(String::as_str).unwrap_or("")
            }
            ShareSessionMode::Recovery { .. } => &self.workspace,
        }
    }

    pub fn recompute_scan(&mut self, ctx: &Ctx) {
        let ShareSessionMode::Share { workspaces, ws_sel, scan, .. } = &mut self.kind else {
            return;
        };
        let ws_name = workspaces.get(*ws_sel).map(String::as_str).unwrap_or("");
        let meta = workspace::load_workspace_state(&ctx.paths, ws_name);
        let fw = workspace::build_firewall(&meta.extra_patterns, &ctx.cfg.memory.redact_patterns);
        let Ok((title, summary, turns)) = workspace::build_session_turns_from_store(&ctx.store, &self.sid, false) else {
            *scan = Gate1Status { clean: true, ..Default::default() };
            return;
        };
        match workspace::scan_session_gate1(&fw, &title, &summary, &[], &turns, false) {
            Ok(s) => {
                *scan = Gate1Status {
                    clean: true,
                    findings_summary: None,
                    redacted_count: s.redacted_count,
                    stripped_count: s.stripped_count,
                };
            }
            Err(err) => {
                let msg = err.to_string();
                let summary_msg = msg
                    .strip_prefix("Gate 1 firewall blocked session upload (strict mode): ")
                    .and_then(|s| s.strip_suffix("; remove secrets or pass --redact"))
                    .unwrap_or(&msg)
                    .to_string();
                let (redacted_count, stripped_count) =
                    match workspace::scan_session_gate1(&fw, &title, &summary, &[], &turns, true) {
                        Ok(s) => (s.redacted_count, s.stripped_count),
                        Err(_) => (0, 0),
                    };
                *scan = Gate1Status {
                    clean: false,
                    findings_summary: Some(summary_msg),
                    redacted_count,
                    stripped_count,
                };
            }
        }
    }
}

pub struct RenameForm {
    pub sid: String,
    pub title: String,
    pub error: Option<String>,
}

pub struct DeleteForm {
    pub sid: String,
    pub title: String,
    pub files: Vec<(AgentKind, PathBuf)>,
    pub warning: Vec<String>,
    pub native: bool,
    pub typed: String,
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum PickStage {
    Segment,
    Target,
}

pub struct PickForm {
    pub stage: PickStage,
    pub segs: Vec<SegmentRow>,
    pub seg_sel: usize,
    pub targets: Vec<SessionRow>,
    pub sel: usize,
}

pub enum Dialog {
    Settings(SettingsForm),
    Publish(PublishForm),
    Usage(Box<UsageForm>),
    New(NewForm),
    CrewNew(Box<CrewNew>),
    PullRemote(PullRemoteForm),
    Divergence(DivergenceForm),
    ShareSession(ShareSessionForm),
    Rename(RenameForm),
    Delete(DeleteForm),
    Pick(PickForm),
    Help,
    /// `q` while agents run in the background: stop them all and quit, or cancel.
    QuitRunning,
    /// Stop key on a `[bg]` session: stop that agent (its session syncs), or cancel.
    StopAgent { sid: String },
    /// Stop key on a crew row: stop that crew (it keeps its state), or cancel.
    StopCrew { sid: String },
}

enum Outcome {
    Keep,
    Close,
    Done,
}

// ---------- detail ----------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LineKind {
    /// Who speaks: `You  #3` or the agent, with the time on the right.
    Head,
    Text,
    /// A tool call or a compact summary.
    Marker,
    Output,
    /// The session continues in another segment.
    Rule,
    Blank,
}

/// How a part of a dialog line looks; `ui` maps it to a style.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tone {
    Plain,
    Bold,
    Accent,
    Line,
    Err,
    You,
    Agent(AgentKind),
    /// The `btw` label of a side question.
    Side,
}

#[derive(Clone, Debug)]
pub struct DLine {
    pub parts: Vec<(String, Tone)>,
    /// Right-aligned text: the time of a message.
    pub right: Option<String>,
    pub kind: LineKind,
    pub turn: i64,
}

impl DLine {
    fn new(kind: LineKind, turn: i64, parts: Vec<(String, Tone)>) -> Self {
        DLine { parts, right: None, kind, turn }
    }

    #[cfg(test)]
    pub fn text(&self) -> String {
        self.parts.iter().map(|(t, _)| t.as_str()).collect()
    }
}

pub struct Detail {
    pub session: SessionRow,
    pub segs: Vec<SegmentRow>,
    pub items: Vec<ItemRow>,
    /// Side questions (`/btw`, `/side`), shown after the turn they were asked in.
    pub sides: Vec<SideRow>,
    pub remote_snap: Option<SharedSessionCacheRow>,
    pub read_only_banner: Option<String>,
    pub show_tools: bool,
    pub lines: Vec<DLine>,
    pub built_width: usize,
    pub scroll: usize,
    pub jump: Option<i64>,
    pub view_h: usize,
}

pub fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(8);
    let mut out = Vec::new();
    for raw in text.lines() {
        let clean: String = raw
            .chars()
            .flat_map(|c| match c {
                '\t' => "    ".chars().collect::<Vec<_>>(),
                c if c.is_control() => vec![' '],
                c => vec![c],
            })
            .collect();
        let mut cur = String::new();
        let mut n = 0usize;
        for word in clean.split(' ') {
            let wl = word.chars().count();
            if n > 0 && n + 1 + wl > width {
                out.push(std::mem::take(&mut cur));
                n = 0;
            }
            if n > 0 {
                cur.push(' ');
                n += 1;
            }
            // Break words longer than the width.
            if wl > width {
                let chars: Vec<char> = word.chars().collect();
                let mut chunks = chars.chunks(width).peekable();
                while let Some(c) = chunks.next() {
                    let s: String = c.iter().collect();
                    if chunks.peek().is_some() {
                        out.push(std::mem::take(&mut cur) + &s);
                        n = 0;
                    } else {
                        cur.push_str(&s);
                        n += c.len();
                    }
                }
            } else {
                cur.push_str(word);
                n += wl;
            }
        }
        out.push(cur);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// Dialog lines of the side questions asked before turn `upto`: a `btw` head with the agent and
/// the time, the question, then the answer (or why there is none).
fn side_lines(
    lines: &mut Vec<DLine>,
    sides: &mut std::iter::Peekable<std::slice::Iter<'_, SideRow>>,
    upto: i64,
    w: usize,
    day: &mut Option<chrono::NaiveDate>,
    now: i64,
) {
    while let Some(s) = sides.next_if(|s| s.turn < upto) {
        if !lines.is_empty() {
            lines.push(DLine::new(LineKind::Blank, s.turn, Vec::new()));
        }
        let parts = vec![("btw".into(), Tone::Side), ("  ".into(), Tone::Plain), (s.agent.name().into(), Tone::Agent(s.agent))];
        let mut head = DLine::new(LineKind::Head, s.turn, parts);
        head.right = s.asked_at.map(|t| theme::head_time(t, day, now));
        lines.push(head);
        for l in wrap_text(&s.question, w - 2) {
            lines.push(DLine::new(LineKind::Text, s.turn, vec![(format!("  {l}"), Tone::Bold)]));
        }
        match &s.answer {
            Some(a) => {
                for l in wrap_text(a, w - 2) {
                    lines.push(DLine::new(LineKind::Text, s.turn, vec![(format!("  {l}"), Tone::Plain)]));
                }
            }
            None => {
                let why = if s.agent == AgentKind::Claude { "answer not saved by Claude Code" } else { "no answer recorded" };
                lines.push(DLine::new(LineKind::Text, s.turn, vec![(format!("  {why}"), Tone::Line)]));
            }
        }
    }
}

impl Detail {
    /// Builds the dialog lines for `width`; cheap when the width did not change.
    pub fn ensure_lines(&mut self, width: usize) {
        if self.built_width == width && !self.lines.is_empty() {
            return;
        }
        self.built_width = width;
        let w = width.max(12);
        let now = now_ms();
        let mut lines: Vec<DLine> = Vec::new();
        // Who spoke last: `Some(None)` is the user, `Some(Some(agent))` an agent.
        let mut speaker: Option<Option<AgentKind>> = None;
        let mut day = None;
        let mut seg: Option<&str> = None;
        let mut sides = self.sides.iter().peekable();
        for it in &self.items {
            if sides.peek().is_some_and(|s| s.turn < it.turn) {
                side_lines(&mut lines, &mut sides, it.turn, w, &mut day, now);
                speaker = None;
            }
            if seg.is_some_and(|s| s != it.segment_id)
                && let Some(rule) = self.continued(&it.segment_id, it.turn)
            {
                lines.push(DLine::new(LineKind::Blank, it.turn, Vec::new()));
                lines.push(rule);
                speaker = None;
            }
            seg = Some(&it.segment_id);
            let spoken = matches!(it.kind, ItemKind::User | ItemKind::Assistant | ItemKind::Tool | ItemKind::CompactSummary);
            let who = (it.kind != ItemKind::User).then_some(it.agent);
            if spoken && (it.kind == ItemKind::User || speaker != Some(who)) {
                if lines.last().is_some_and(|l| l.kind != LineKind::Rule) {
                    lines.push(DLine::new(LineKind::Blank, it.turn, Vec::new()));
                }
                let mut head = match who {
                    None => DLine::new(LineKind::Head, it.turn, vec![("You".into(), Tone::You), (format!("  #{}", it.turn), Tone::Plain)]),
                    Some(a) => DLine::new(LineKind::Head, it.turn, vec![(a.name().into(), Tone::Agent(a))]),
                };
                head.right = it.ts.map(|t| theme::head_time(t, &mut day, now));
                lines.push(head);
                speaker = Some(who);
            }
            let text = it.text.as_deref().unwrap_or("");
            match it.kind {
                ItemKind::User | ItemKind::Assistant => {
                    for l in wrap_text(text, w - 2) {
                        lines.push(DLine::new(LineKind::Text, it.turn, vec![(format!("  {l}"), Tone::Plain)]));
                    }
                }
                ItemKind::CompactSummary => lines.push(DLine::new(
                    LineKind::Marker,
                    it.turn,
                    vec![
                        ("  ▸ ".into(), Tone::Accent),
                        ("compact summary".into(), Tone::Bold),
                        (format!("  {} chars", text.chars().count()), Tone::Plain),
                    ],
                )),
                ItemKind::Tool => {
                    let marker: String = it
                        .marker
                        .as_deref()
                        .or(it.tool_name.as_deref())
                        .unwrap_or("tool")
                        .chars()
                        .map(|c| if c.is_control() { ' ' } else { c })
                        .collect();
                    let name = it.tool_name.clone().unwrap_or_else(|| marker.split_whitespace().next().unwrap_or("tool").to_string());
                    let args = marker.strip_prefix(name.as_str()).unwrap_or(&marker).trim().to_string();
                    let room = w.saturating_sub(6 + name.chars().count());
                    let parts = vec![("  ▸ ".into(), Tone::Accent), (name, Tone::Bold), (format!("  {}", cli::truncate(&args, room)), Tone::Plain)];
                    lines.push(DLine::new(LineKind::Marker, it.turn, parts));
                    if let Some(out) = it.tool_output.as_deref().filter(|o| self.show_tools && !o.is_empty()) {
                        let gutter = if it.tool_error == Some(true) { Tone::Err } else { Tone::Line };
                        let cut: String = out.chars().take(1500).collect();
                        let mut ls = wrap_text(&cut, w.saturating_sub(6));
                        let more = ls.len() > 12 || out.chars().count() > 1500;
                        ls.truncate(12);
                        if more {
                            ls.push("…(truncated)".into());
                        }
                        for l in ls {
                            lines.push(DLine::new(LineKind::Output, it.turn, vec![("    │ ".into(), gutter), (l, Tone::Plain)]));
                        }
                    }
                }
                _ => {}
            }
        }
        side_lines(&mut lines, &mut sides, i64::MAX, w, &mut day, now);
        self.lines = lines;
        if let Some(t) = self.jump.take() {
            let head = self.lines.iter().position(|l| l.turn >= t && l.kind == LineKind::Head);
            self.scroll = head.or_else(|| self.lines.iter().position(|l| l.turn >= t)).unwrap_or(0);
        }
    }

    /// The rule where segment `seg_id` continues the session: agent, model, effort, origin.
    fn continued(&self, seg_id: &str, turn: i64) -> Option<DLine> {
        let i = self.segs.iter().position(|g| g.id == seg_id)?;
        let g = &self.segs[i];
        let mut parts = vec![("Continued in ".to_string(), Tone::Accent), (g.agent.name().to_string(), Tone::Agent(g.agent))];
        let mut rest: Vec<String> = [g.model.clone(), g.effort.clone()].into_iter().flatten().collect();
        if g.origin == "transferred" {
            let from = g.transferred_from.as_ref().and_then(|f| self.segs.iter().find(|s| &s.id == f));
            let from = from.or_else(|| i.checked_sub(1).and_then(|p| self.segs.get(p)));
            rest.push(from.map_or("transferred".into(), |f| format!("transferred from {}", f.agent.name())));
        }
        parts.extend(rest.into_iter().map(|r| (format!(" · {r}"), Tone::Accent)));
        Some(DLine::new(LineKind::Rule, turn, parts))
    }

    fn max_scroll(&self) -> usize {
        self.lines.len().saturating_sub(self.view_h.max(1))
    }

    fn scroll_by(&mut self, d: isize) {
        let max = self.max_scroll() as isize;
        self.scroll = (self.scroll as isize + d).clamp(0, max.max(0)) as usize;
    }
}

pub struct Search {
    pub query: String,
    /// Grouped by session (`group_hits`), in display order.
    pub hits: Vec<SearchHit>,
    /// The sessions of the hits, for the group headers.
    pub sessions: HashMap<String, SessionRow>,
    /// Unpulled remote snapshots of `[remote]` hits, keyed by `hit.session_id` (`"remote:<id>"`).
    pub remote_snaps: HashMap<String, SharedSessionCacheRow>,
    pub sel: usize,
    /// First visible line of the result list.
    pub scroll: usize,
}

impl Search {
    fn new() -> Self {
        Search {
            query: String::new(),
            hits: Vec::new(),
            sessions: HashMap::new(),
            remote_snaps: HashMap::new(),
            sel: 0,
            scroll: 0,
        }
    }
}

/// How many matches the live search shows: the newest ones.
pub const SEARCH_LIMIT: usize = 200;

/// Groups search hits by session: the most recently active session first (`last_active`, or its
/// newest match), and inside a session the newest match first.
pub fn group_hits(hits: Vec<SearchHit>, last_active: impl Fn(&str) -> Option<i64>) -> Vec<SearchHit> {
    let mut groups: Vec<(Option<i64>, Vec<SearchHit>)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for h in hits {
        let i = *index.entry(h.session_id.clone()).or_insert_with(|| {
            groups.push((None, Vec::new()));
            groups.len() - 1
        });
        groups[i].1.push(h);
    }
    for (key, g) in &mut groups {
        g.sort_by(|a, b| b.ts.cmp(&a.ts).then(b.turn.cmp(&a.turn)).then(b.item_id.cmp(&a.item_id)));
        *key = last_active(&g[0].session_id).max(g[0].ts);
    }
    // Stable: sessions with the same time keep the order they came in.
    groups.sort_by_key(|g| std::cmp::Reverse(g.0));
    groups.into_iter().flat_map(|(_, g)| g).collect()
}

pub enum Screen {
    List,
    Detail(Box<Detail>),
    Console(Box<Console>),
}

struct WorkspaceOpen {
    workspace: String,
    snap_id: String,
    reservation: launch::ActiveSessionLock,
}

/// Gives the server lease of a pulled `rw` session back (if still held), then the reservation.
fn release_open(ctx: &Ctx, open: WorkspaceOpen) {
    if workspace::get_lock_lease(&ctx.paths, &open.workspace, &open.snap_id).ok().flatten().is_some() {
        let _ = workspace::unlock_session(&ctx.store, &ctx.paths, &ctx.cfg, &open.workspace, &open.snap_id, false);
    }
    drop(open.reservation);
}

pub struct App {
    pub ctx: Ctx,
    /// Process-local active workspace (`"personal"` or a configured remote workspace name).
    pub workspace: String,
    pub view: View,
    pub filter: Filter,
    pub sort: Sort,
    pub sessions: Vec<SessionRow>,
    pub(super) crew_states: HashMap<String, CrewState>,
    /// Unified rows for the current view/workspace (`Local` + unpulled `Remote` in remote workspaces).
    pub list_rows: Vec<ListRow>,
    /// Sessions per view (`View::ALL` order) under the current filter, for the tabs.
    pub counts: [usize; 4],
    pub sel: usize,
    pub table: TableState,
    pub screen: Screen,
    pub search: Option<Search>,
    /// The search a detail was opened from (`tab` on a match); `esc` goes back to it.
    pub search_back: Option<Search>,
    pub dialog: Option<Dialog>,
    pub msg: Option<Msg>,
    /// Shown instead of the message while a blocking step runs.
    pub busy: Option<String>,
    pub quit: bool,
    pub pending: Option<Pending>,
    pub want_refresh: bool,
    pub cwd: String,
    /// Sessions currently open in any live frag window on this machine (OS `flock`).
    pub active_sessions: std::collections::HashSet<String>,
    active_sessions_checked: Instant,
    workspace_open: Option<WorkspaceOpen>,
    /// Agents launched from this window that have not ended yet (attached or in the background).
    pub bg: Vec<BgAgent>,
    quitting: Option<Quitting>,
    fg: Option<Fg>,
    pub(super) crew_host: CrewHost,
    notifier: super::crew_notify::Notifier,
    pub(super) crew_mock: Option<crate::crew::driver::mock::Script>,
    crew_db_version: i64,
    /// Engine or DB changes not yet shown. They are applied at most every `CREW_RELOAD`.
    crew_stale: bool,
    crew_reloaded: Instant,
    /// The session list lags behind while the console is open and reloads when it closes.
    list_stale: bool,
    /// Unsent console input per crew, kept while the console is closed.
    drafts: HashMap<String, String>,
}

const CREW_RELOAD: Duration = Duration::from_millis(250);

impl App {
    pub fn refresh_agy_models(&mut self) {
        self.ctx.cfg.apply_last_used(&self.ctx.store, &self.ctx.paths);
    }

    pub fn new(ctx: Ctx) -> Self {
        let cwd = std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        Self::with_cwd(ctx, cwd)
    }

    pub fn with_cwd(ctx: Ctx, cwd: String) -> Self {
        let mut a = App {
            ctx,
            workspace: "personal".into(),
            view: View::Active,
            filter: Filter::All,
            sort: Sort::default(),
            sessions: Vec::new(),
            crew_states: HashMap::new(),
            list_rows: Vec::new(),
            counts: [0; 4],
            sel: 0,
            table: TableState::default(),
            screen: Screen::List,
            search_back: None,
            search: None,
            dialog: None,
            msg: None,
            busy: None,
            quit: false,
            pending: None,
            want_refresh: false,
            cwd,
            active_sessions: std::collections::HashSet::new(),
            active_sessions_checked: Instant::now(),
            workspace_open: None,
            bg: Vec::new(),
            quitting: None,
            fg: None,
            crew_host: CrewHost::default(),
            notifier: Default::default(),
            crew_mock: None,
            crew_db_version: -1,
            crew_stale: false,
            crew_reloaded: Instant::now().checked_sub(CREW_RELOAD).unwrap_or_else(Instant::now),
            list_stale: false,
            drafts: HashMap::new(),
        };
        a.reload();
        a
    }

    pub fn workspace_names(&self) -> Vec<String> {
        let mut out = vec!["personal".to_string()];
        for w in &self.ctx.cfg.workspaces.remote {
            out.push(w.name.clone());
        }
        out
    }

    pub fn is_remote_workspace(&self) -> bool {
        self.workspace != "personal"
    }

    pub fn active_remote_workspace(&self) -> Option<&RemoteWorkspaceCfg> {
        if self.workspace == "personal" {
            return None;
        }
        self.ctx
            .cfg
            .workspaces
            .remote
            .iter()
            .find(|w| w.name == self.workspace)
    }

    pub fn list_len(&self) -> usize {
        if self.workspace == "personal" {
            self.sessions.len()
        } else {
            self.list_rows.len()
        }
    }

    pub fn selected_list_row(&self) -> Option<&ListRow> {
        self.list_rows.get(self.sel)
    }

    pub fn selected_has_secret_blocked(&self) -> bool {
        self.selected()
            .is_some_and(|s| s.sync_status == "secret_blocked")
    }

    pub fn selected_can_share(&self) -> bool {
        let has_rw = self.ctx.cfg.workspaces.remote.iter().any(|w| {
            matches!(AccessRole::parse(&w.role), Some(AccessRole::Rw | AccessRole::Admin))
        });
        self.selected()
            .is_some_and(|s| s.status != "trashed" && s.share_mode == "private" && has_rw)
    }

    fn info(&mut self, t: impl Into<String>) {
        self.msg = Some(Msg { text: t.into(), err: false });
    }

    fn error(&mut self, t: impl Into<String>) {
        self.msg = Some(Msg { text: t.into(), err: true });
    }

    pub fn selected(&self) -> Option<&SessionRow> {
        if self.workspace == "personal" {
            self.sessions.get(self.sel)
        } else {
            match self.list_rows.get(self.sel) {
                Some(ListRow::Local { session, .. }) => Some(session),
                _ => None,
            }
        }
    }

    /// Reloads the list for the current workspace, view and filter, keeping selection by id.
    pub fn reload(&mut self) {
        #[derive(PartialEq, Eq)]
        enum SelKey {
            Local(String),
            Remote(String),
        }
        let keep = if self.workspace == "personal" {
            self.selected().map(|s| SelKey::Local(s.id.clone()))
        } else {
            match self.selected_list_row() {
                Some(ListRow::Local { session, .. }) => Some(SelKey::Local(session.id.clone())),
                Some(ListRow::Remote(snap)) => Some(SelKey::Remote(snap.id.clone())),
                None => None,
            }
        };

        self.refresh_active_sessions();
        let filter = |v: View| SessionFilter {
            agent: if let Filter::Agent(a) = self.filter { Some(a) } else { None },
            cwd_prefix: (self.filter == Filter::Cwd).then(|| self.cwd.clone()),
            statuses: vec![v.status().to_string()],
            visibility: v.visibility(),
            exclude_crew_roles: true,
            workspace: Some(self.workspace.clone()),
            ..Default::default()
        };

        let mut counts = if self.filter == Filter::All {
            self.ctx
                .store
                .view_counts_for_workspace(Some(&self.workspace))
                .unwrap_or([0; 4])
        } else {
            View::ALL.map(|v| self.ctx.store.count_sessions(&filter(v)).unwrap_or(0))
        };

        let local_rows = match self.ctx.store.list_sessions(&filter(self.view)) {
            Ok(rows) => rows,
            Err(e) => {
                self.error(format!("loading sessions: {e:#}"));
                return;
            }
        };

        self.crew_states = crew_state::load(&self.ctx.store.conn).unwrap_or_default();
        if self.workspace == "personal" {
            let mut rows = local_rows;
            sort_sessions(&mut rows, self.sort, &self.ctx, &self.crew_states);
            self.list_rows = rows
                .iter()
                .cloned()
                .map(|session| ListRow::Local {
                    session,
                    locked_by: None,
                    lock_expires_at: None,
                })
                .collect();
            self.sessions = rows;
            self.counts = counts;
            self.sel = keep
                .and_then(|k| match k {
                    SelKey::Local(id) => self.sessions.iter().position(|s| s.id == id),
                    SelKey::Remote(_) => None,
                })
                .unwrap_or(self.sel);
            self.sel = self.sel.min(self.sessions.len().saturating_sub(1));
        } else {
            let remote_cache = self
                .ctx
                .store
                .list_shared_sessions_cache(Some(&self.workspace))
                .unwrap_or_default();
            let cache_map: HashMap<String, SharedSessionCacheRow> = remote_cache
                .iter()
                .map(|r| (r.id.clone(), r.clone()))
                .collect();

            let linked_filter = SessionFilter {
                statuses: vec!["active".into(), "archived".into()],
                visibility: Visibility::Any,
                workspace: Some(self.workspace.clone()),
                ..Default::default()
            };
            let linked_snaps: HashSet<String> = self
                .ctx
                .store
                .list_sessions(&linked_filter)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|s| s.remote_snap_id)
                .collect();
            let unpulled: Vec<SharedSessionCacheRow> = if self.filter == Filter::All {
                remote_cache
                    .into_iter()
                    .filter(|r| !linked_snaps.contains(&r.id))
                    .collect()
            } else {
                Vec::new()
            };
            counts[0] += unpulled.len();

            let mut list_rows: Vec<ListRow> = local_rows
                .iter()
                .cloned()
                .map(|session| {
                    let cached = session
                        .remote_snap_id
                        .as_deref()
                        .and_then(|id| cache_map.get(id));
                    ListRow::Local {
                        session,
                        locked_by: cached.and_then(|c| c.locked_by.clone()),
                        lock_expires_at: cached.and_then(|c| c.lock_expires_at),
                    }
                })
                .collect();
            if self.view == View::Active && self.filter == Filter::All {
                list_rows.extend(unpulled.into_iter().map(ListRow::Remote));
            }
            sort_list_rows(&mut list_rows, self.sort, &self.ctx);
            let mut sorted_local = local_rows;
            sort_sessions(&mut sorted_local, self.sort, &self.ctx, &self.crew_states);
            self.sessions = sorted_local;
            self.list_rows = list_rows;
            self.counts = counts;
            self.sel = keep
                .and_then(|k| match k {
                    SelKey::Local(id) => self.list_rows.iter().position(|r| matches!(r, ListRow::Local { session, .. } if session.id == id)),
                    SelKey::Remote(id) => self.list_rows.iter().position(|r| matches!(r, ListRow::Remote(s) if s.id == id)),
                })
                .unwrap_or(self.sel);
            self.sel = self.sel.min(self.list_rows.len().saturating_sub(1));
        }
    }

    /// Incremental ingest and trash purge, without touching the terminal.
    pub fn refresh(&mut self) {
        match ingest::run(&self.ctx.store, &self.ctx.paths, &self.ctx.cfg, false) {
            Ok(r) => {
                self.ctx.cfg.apply_last_used(&self.ctx.store, &self.ctx.paths);
                if let Some(e) = r.errors.first() {
                    self.error(format!("index: {} error(s), first: {e}", r.errors.len()));
                }
            }
            Err(e) => self.error(format!("index failed: {e:#}")),
        }
        match trash::purge_expired(&self.ctx.store, &self.ctx.paths, &self.ctx.cfg) {
            Ok(n) if n > 0 => self.info(format!("purged {n} expired trashed session(s)")),
            Ok(_) => {}
            Err(e) => self.error(format!("trash purge failed: {e:#}")),
        }
        self.reload();
    }

    /// Refreshes local transcripts and syncs the active remote workspace (`R` in remote workspace).
    pub fn refresh_with_workspace_sync(&mut self) {
        self.refresh();
        if self.workspace == "personal" {
            return;
        }
        match workspace::sync_all_workspaces(
            &self.ctx.store,
            &self.ctx.paths,
            &self.ctx.cfg,
            Some(&self.workspace),
        ) {
            Ok(reports) => {
                self.reload();
                if let Some(r) = reports.first() {
                    let assets = if r.assets_updated { ", assets updated" } else { "" };
                    self.info(format!(
                        "synced {}: {} note(s), {} session(s){assets}",
                        r.workspace, r.notes_synced, r.sessions_synced
                    ));
                }
            }
            Err(e) => self.error(format!("sync failed: {e:#}")),
        }
    }

    /// Runs a launch in the real terminal (the caller has suspended the TUI), then refreshes.
    pub fn execute(&mut self, p: Pending) {
        if let Pending::Edit { path, tab, sel, memory_filter } = p {
            return self.edit(&path, tab, sel, memory_filter);
        }
        if let Pending::CrewEdit { role } = p {
            let path = self.ctx.paths.config_dir.join("roles").join(format!("{role}.md"));
            let result = (|| -> Result<bool> {
                crate::crew::prompts::load(&self.ctx.paths.config_dir, role)?;
                crate::config::backup_text(&path, &std::fs::read_to_string(&path)?)?;
                run_editor(&path)
            })();
            match result {
                Ok(true) => self.info(format!("saved {}", path.display())),
                Ok(false) => self.error("the editor exited with an error"),
                Err(error) => self.error(format!("{error:#}")),
            }
            return;
        }
        let res = Self::run_pending(&self.ctx, &p, None, self.workspace_reservation());
        self.apply_launch_outcome(res);
        self.refresh();
        self.reopen_detail_if_open();
    }

    /// Starts a launch on its own thread with the agent hosted in a PTY (`bg`); the caller
    /// attaches to the returned link. The thread owns the session lock and the workspace
    /// reservation until its exit sync is done, and releases the server lease if the launch
    /// did not.
    pub fn start_hosted(&mut self, p: Pending, termios: Option<crate::pty::SavedTermios>) -> Result<Arc<bg::Link>> {
        anyhow::ensure!(std::env::var_os("FRAG_CREW_MOCK_SCRIPT").is_none(), "native launch disabled in crew fixture mode");
        let ctx = self.ctx.reopen().context("an in-memory store cannot host an agent")??;
        let link = Arc::new(bg::Link::new());
        if let Some(sid) = p.sid() {
            link.set_sid(sid);
        }
        let agent = match &p {
            Pending::New { agent, .. } => Some(*agent),
            Pending::Resume { sid } => self.ctx.store.session(sid).ok().and_then(|s| s.chain.last().copied()),
            Pending::Edit { .. } | Pending::CrewEdit { .. } | Pending::Attach { .. } => None,
        };
        if let Some(a) = agent {
            link.set_agent(a);
        }
        let open = self.workspace_open.take();
        let (tx, rx) = mpsc::channel();
        let thread_link = link.clone();
        let handle = std::thread::Builder::new()
            .name("frag-agent".into())
            .spawn(move || {
                let _finish = bg::FinishOnDrop(thread_link.clone());
                let hooks = launch::PtyHooks { termios, link: thread_link };
                let res = Self::run_pending(&ctx, &p, Some(hooks), open.as_ref().map(|o| &o.reservation));
                if let Some(open) = open {
                    release_open(&ctx, open);
                }
                let _ = tx.send(res);
            })
            .context("starting the agent thread")?;
        self.bg.push(BgAgent { link: link.clone(), handle: Some(handle), rx, announced: false, stopping: None, killed: false, workspace: None });
        Ok(link)
    }

    /// Shows the agent once it runs: until then the TUI draws "starting …" and `esc` leaves it
    /// in the background. The event loop asks `take_attach` every turn.
    pub fn begin_attach(&mut self, link: Arc<bg::Link>) {
        self.fg = Some(Fg::Starting(link));
        self.busy = self.fg_status();
    }

    /// The agent to put on the terminal now: the one being started, once it runs.
    pub fn take_attach(&mut self) -> Option<Arc<bg::Link>> {
        let Some(Fg::Starting(link)) = &self.fg else { return None };
        let link = link.clone();
        match link.state() {
            bg::State::Starting => None,
            bg::State::Running => {
                self.fg = None;
                self.busy = None;
                Some(link)
            }
            bg::State::Exited => {
                self.attach_exited(link);
                None
            }
        }
    }

    /// The agent on the terminal exited: "syncing session…" until its launch thread is done.
    pub fn attach_exited(&mut self, link: Arc<bg::Link>) {
        self.fg = Some(Fg::Syncing(link));
        self.busy = self.fg_status();
    }

    fn fg_status(&self) -> Option<String> {
        Some(match self.fg.as_ref()? {
            Fg::Starting(l) => {
                let who = l.agent().map_or("the agent", |a| a.name());
                format!("starting {who}…   esc leaves it in bg")
            }
            Fg::Syncing(_) => "syncing session…".to_string(),
        })
    }

    /// Keys while an agent starts or its session syncs: `esc` stops waiting (the agent stays
    /// in the background), everything else is dropped so nothing reaches the agent by surprise.
    fn fg_key(&mut self, k: KeyEvent) {
        if k.code != KeyCode::Esc {
            return;
        }
        let Some(fg) = self.fg.take() else { return };
        self.busy = None;
        let label = self.bg.iter().find(|a| Arc::ptr_eq(&a.link, fg.link())).map(BgAgent::label).unwrap_or_default();
        self.reload();
        self.select_bg_row(fg.link());
        match fg {
            Fg::Starting(_) => self.info(format!("{label} is starting in bg — enter on [bg] to return")),
            Fg::Syncing(_) => self.info(format!("{label} ended; its session syncs in bg")),
        }
    }

    /// A registry entry without a launch thread; the sender plays the thread's outcome.
    #[cfg(test)]
    pub fn add_bg_for_test(&mut self, link: Arc<bg::Link>) -> mpsc::Sender<Result<launch::LaunchOutcome>> {
        let (tx, rx) = mpsc::channel();
        self.bg.push(BgAgent { link, handle: None, rx, announced: false, stopping: None, killed: false, workspace: None });
        tx
    }

    /// Every hosted agent, for resizes.
    pub fn bg_links(&self) -> Vec<Arc<bg::Link>> {
        self.bg.iter().map(|a| a.link.clone()).collect()
    }

    /// The agent of `sid` when it runs in this window.
    pub fn bg_link(&self, sid: &str) -> Option<Arc<bg::Link>> {
        self.bg.iter().find(|a| a.link.is_sid(sid)).map(|a| a.link.clone())
    }

    /// `Some(attention)` when `sid` runs in this window: `[bg]`, or `[bg !]` after a bell.
    pub fn bg_badge(&self, sid: &str) -> Option<bool> {
        self.bg.iter().find(|a| a.link.is_sid(sid)).map(|a| a.link.attention())
    }

    /// Background agents in the current workspace, and per other workspace (display name, count).
    pub fn bg_by_workspace(&self) -> (usize, Vec<(String, usize)>) {
        let mut here = 0;
        let mut others: Vec<(String, usize)> = Vec::new();
        for a in &self.bg {
            let ws = a.workspace.as_deref().map(str::trim).filter(|w| !w.is_empty()).unwrap_or("personal");
            let ws = if ws.eq_ignore_ascii_case("personal") { "personal" } else { ws };
            if a.workspace.is_none() || ws == self.workspace {
                here += 1;
                continue;
            }
            let name = if ws == "personal" { "Personal".to_string() } else { ws.to_string() };
            match others.iter_mut().find(|(n, _)| *n == name) {
                Some((_, c)) => *c += 1,
                None => others.push((name, 1)),
            }
        }
        (here, others)
    }

    fn is_bg(&self, sid: &str) -> bool {
        self.bg.iter().any(|a| a.link.is_sid(sid))
    }

    /// True while the agent of `sid` was asked to stop and has not ended yet.
    pub fn bg_stopping(&self, sid: &str) -> bool {
        self.bg.iter().any(|a| a.link.is_sid(sid) && a.stopping.is_some())
    }

    /// The Stop key on a `[bg]` session: asks first; on one already stopping, kills at once.
    fn request_stop(&mut self, sid: &str) {
        let Some(a) = self.bg.iter_mut().find(|a| a.link.is_sid(sid)) else { return };
        if a.stopping.is_none() {
            self.dialog = Some(Dialog::StopAgent { sid: sid.to_string() });
        } else if !a.killed {
            a.killed = true;
            bg::kill(&a.link);
            let label = a.label();
            self.info(format!("killing {label}…"));
        }
    }

    /// Confirmed stop: SIGTERM now, SIGKILL from `tick` after 3 s. The launch thread then syncs
    /// the session and `collect_bg` reports the end.
    pub fn stop_agent(&mut self, sid: &str) {
        let Some(a) = self.bg.iter_mut().find(|a| a.link.is_sid(sid)) else { return };
        if a.stopping.is_none() {
            a.stopping = Some(Instant::now());
            bg::stop(&a.link);
            let title = a.link.title();
            let title = if title.is_empty() { launch::PLACEHOLDER_TITLE.to_string() } else { title };
            self.info(format!("stopping {title}…"));
        }
    }

    /// SIGKILL for agents that ignored a single stop for 3 s.
    fn escalate_stops(&mut self) {
        for a in &mut self.bg {
            if !a.killed && a.stopping.is_some_and(|t| t.elapsed() >= Duration::from_secs(3)) {
                a.killed = true;
                bg::kill(&a.link);
            }
        }
    }

    /// The selected session when its agent runs in this window.
    fn selected_bg_sid(&self) -> Option<String> {
        self.selected().map(|s| s.id.clone()).filter(|id| self.is_bg(id))
    }

    /// After a detach: the list shows the session as `[bg]`, selected, so enter returns to it.
    pub fn detached(&mut self, link: &bg::Link) {
        let label = self.bg.iter().find(|a| std::ptr::eq(&*a.link, link)).map(BgAgent::label).unwrap_or_default();
        self.reload();
        self.select_bg_row(link);
        self.info(format!("{label} is running in bg — enter on [bg] to return"));
    }

    /// Puts the selection on the row of a background agent's session.
    fn select_bg_row(&mut self, link: &bg::Link) {
        let row = if self.workspace == "personal" {
            self.sessions.iter().position(|s| link.is_sid(&s.id))
        } else {
            self.list_rows.iter().position(|r| matches!(r, ListRow::Local { session, .. } if link.is_sid(&session.id)))
        };
        if let Some(i) = row {
            self.sel = i;
        }
    }

    /// Takes in agents that ended in the background. True when one did.
    fn collect_bg(&mut self) -> bool {
        let mut ended = false;
        let mut i = 0;
        while i < self.bg.len() {
            let res = match self.bg[i].rx.try_recv() {
                Ok(res) => res,
                Err(mpsc::TryRecvError::Empty) => {
                    i += 1;
                    continue;
                }
                Err(mpsc::TryRecvError::Disconnected) => Err(anyhow::anyhow!("the agent's launch thread ended unexpectedly")),
            };
            let mut a = self.bg.remove(i);
            if let Some(h) = a.handle.take() {
                let _ = h.join();
            }
            ended = true;
            if self.quitting.is_some() {
                continue;
            }
            if self.fg.as_ref().is_some_and(|fg| Arc::ptr_eq(fg.link(), &a.link)) {
                // The agent the screen waited for: report it like a foreground launch.
                self.fg = None;
                self.busy = None;
                self.outcome_message(res);
                continue;
            }
            let label = a.label();
            match res {
                Ok(out) if out.discarded => self.info(format!("{label} ended; nothing was said, so no session was kept")),
                Ok(out) if out.success => self.info(format!("{label} ended")),
                Ok(_) => self.error(format!("{label} exited with an error")),
                Err(e) => self.error(format!("{label}: {e:#}")),
            }
        }
        ended
    }

    /// Asks every hosted agent to stop; `tick` quits once their launch threads are done.
    fn stop_all_and_quit(&mut self) {
        for a in &self.bg {
            bg::stop(&a.link);
        }
        self.crew_host.request_pause(&self.ctx.store);
        self.quitting = Some(Quitting { since: Instant::now(), killed: false, force_until: None });
        self.busy = Some(self.quit_status());
    }

    /// A second ctrl+c while agents stop: SIGKILL now, quit within 3 s. A third quits at once.
    fn force_quit(&mut self) {
        let Some(q) = &mut self.quitting else { return };
        if q.force_until.is_some() {
            self.quit = true;
            return;
        }
        q.killed = true;
        q.force_until = Some(Instant::now() + Duration::from_secs(3));
        for a in &self.bg {
            bg::kill(&a.link);
        }
        self.busy = Some(self.quit_status());
    }

    fn quit_status(&self) -> String {
        let hint = if self.quitting.is_some_and(|q| q.force_until.is_some()) { "ctrl+c quits now" } else { "ctrl+c forces" };
        if let Some(a) = self.bg.iter().find(|a| a.link.state() == bg::State::Starting) {
            return format!("waiting for {} to start…   {hint}", a.label());
        }
        let n = self.bg.len();
        let crews = self.crew_host.running().len();
        if n == 0 {
            return format!("pausing {crews} crew{}, saving their state…   {hint}", if crews == 1 { "" } else { "s" });
        }
        format!("stopping {n} agent{}, syncing their sessions…   {hint}", if n == 1 { "" } else { "s" })
    }

    /// Shows how a launch ended. A reservation the TUI still holds belonged to a launch that
    /// never started (a hosted launch takes its reservation along); it is released here.
    pub fn apply_launch_outcome(&mut self, res: Result<launch::LaunchOutcome>) {
        self.release_workspace_open();
        self.outcome_message(res);
    }

    fn outcome_message(&mut self, res: Result<launch::LaunchOutcome>) {
        match res {
            Ok(out) if out.discarded => self.info("nothing was said, so no session was kept"),
            Ok(out) if out.success => self.info("back from the agent"),
            Ok(_) => self.error("the agent exited with an error"),
            Err(e) => self.error(format!("{e:#}")),
        }
    }

    pub fn reopen_detail_if_open(&mut self) {
        if let Screen::Detail(d) = &self.screen {
            if d.remote_snap.is_some() {
                return;
            }
            let id = d.session.id.clone();
            let banner = d.read_only_banner.clone();
            self.open_detail_with_banner(&id, None, banner);
        }
    }

    fn run_pending(
        ctx: &Ctx,
        p: &Pending,
        pty: Option<launch::PtyHooks>,
        reservation: Option<&launch::ActiveSessionLock>,
    ) -> Result<launch::LaunchOutcome> {
        match p {
            Pending::Resume { sid } => launch::with_session_lock(ctx, sid, reservation, || {
                cli::resume_last_locked(ctx, sid, None, None, None, pty)
            }),
            Pending::New { agent, cwd, title, workspace, share_mode } => {
                let (sid, spec) = if workspace == "personal" && share_mode == "private" {
                    cli::new_spec(ctx, *agent, None, None, cwd.clone(), title.as_deref(), None)?
                } else {
                    cli::new_spec_in(
                        ctx,
                        *agent,
                        None,
                        None,
                        cwd.clone(),
                        title.as_deref(),
                        None,
                        workspace,
                        Some(share_mode.as_str()),
                    )?
                };
                cli::finish_quiet(ctx, &sid, launch::launch_with_pty(ctx, &spec, pty, reservation))
            }
            Pending::Edit { .. } | Pending::CrewEdit { .. } => unreachable!("handled by execute"),
            Pending::Attach { .. } => unreachable!("handled by the event loop"),
        }
    }

    // ---------- keys ----------

    pub fn on_key(&mut self, k: KeyEvent) {
        if k.kind == KeyEventKind::Release {
            return;
        }
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            if self.quitting.is_some() {
                self.force_quit();
            } else {
                // Stop waiting for an agent to start or sync; the quit dialog lists it.
                if self.fg.take().is_some() {
                    self.busy = None;
                }
                self.request_quit();
            }
            return;
        }
        if self.quitting.is_some() {
            return;
        }
        if self.fg.is_some() {
            return self.fg_key(k);
        }
        self.msg = None;
        if self.dialog.is_some() {
            self.dialog_key(k);
        } else if self.search.is_some() {
            self.search_key(k);
        } else if matches!(self.screen, Screen::Console(_)) {
            self.console_key(k);
        } else if matches!(self.screen, Screen::Detail(_)) {
            self.detail_key(k);
        } else {
            self.list_key(k);
        }
        if self.dialog.is_none() && self.pending.is_none() {
            self.release_workspace_open();
        }
    }

    /// Quits, or first asks what to do with agents that still run.
    fn request_quit(&mut self) {
        if self.bg.is_empty() && !self.crew_host.is_running() {
            self.quit = true;
        } else {
            self.dialog = Some(Dialog::QuitRunning);
        }
    }

    fn list_key(&mut self, k: KeyEvent) {
        let n = self.list_len();
        let keys = &self.ctx.cfg.keys;
        if keys.matches(KeyAction::Quit, k) {
            self.request_quit();
            return;
        }
        if keys.matches(KeyAction::Help, k) {
            self.dialog = Some(Dialog::Help);
            return;
        }
        if keys.matches(KeyAction::Stop, k)
            && let Some(sid) = self.selected_bg_sid()
        {
            // Only on a [bg] row; elsewhere `k` still moves up.
            self.request_stop(&sid);
            return;
        }
        if keys.matches(KeyAction::Stop, k)
            && let Some(sid) = self.selected().map(|s| s.id.clone()).filter(|sid| self.crew_states.contains_key(sid))
        {
            // Only on a crew row; elsewhere `k` still moves up.
            if self.crew_host.contains(&sid) {
                self.dialog = Some(Dialog::StopCrew { sid });
            } else {
                self.info("this crew is not running in this window");
            }
            return;
        }
        if keys.matches(KeyAction::Settings, k) {
            self.dialog = Some(Dialog::Settings(SettingsForm::new(&self.ctx, &self.cwd, Tab::Instructions, 0)));
            return;
        }
        if keys.matches(KeyAction::Usage, k) {
            self.dialog = Some(Dialog::Usage(Box::new(UsageForm::new(&self.ctx))));
            return;
        }
        if keys.matches(KeyAction::Workspace, k) {
            self.cycle_workspace();
            return;
        }
        if keys.matches(KeyAction::Share, k) {
            self.open_share_session();
            return;
        }
        if keys.matches(KeyAction::New, k) {
            if self.workspace == "personal" {
                match CrewNew::new(&self.ctx, &self.cwd) {
                    Ok(form) => self.dialog = Some(Dialog::CrewNew(Box::new(form))),
                    Err(error) => self.error(format!("{error:#}")),
                }
            } else if std::env::var_os("FRAG_CREW_MOCK_SCRIPT").is_none() {
                self.dialog = Some(Dialog::New(NewForm::new(&self.ctx, &self.cwd, &self.workspace)));
            }
            return;
        }
        if keys.matches(KeyAction::Rename, k) {
            self.open_rename();
            return;
        }
        if keys.matches(KeyAction::Search, k) {
            self.search = Some(Search::new());
            return;
        }
        if keys.matches(KeyAction::Filter, k) {
            self.filter = self.filter.next(&self.ctx.cfg);
            self.reload();
            return;
        }
        if keys.matches(KeyAction::View, k)
            || (!k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) && k.code == KeyCode::Char('A') && keys.get(KeyAction::View) == "tab")
        {
            self.view = self.view.next();
            if self.sort.col == SortCol::Hidden && self.view != View::Hidden {
                self.sort = Sort::default();
            }
            self.sel = 0;
            self.reload();
            return;
        }
        if keys.matches(KeyAction::Sort, k) {
            let remote = self.is_remote_workspace();
            let cols: Vec<SortCol> = SortCol::ALL
                .into_iter()
                .filter(|c| {
                    (*c != SortCol::Hidden || self.view == View::Hidden)
                        && (if remote { !matches!(c, SortCol::State | SortCol::Folder | SortCol::Prompts | SortCol::Size) }
                            else { *c != SortCol::Agent })
                })
                .collect();
            let i = cols.iter().position(|c| *c == self.sort.col).map_or(0, |i| (i + 1) % cols.len());
            self.sort = Sort { col: cols[i], desc: cols[i].desc_first() };
            self.resort();
            return;
        }
        if keys.matches(KeyAction::SortDir, k) {
            self.sort.desc = !self.sort.desc;
            self.resort();
            return;
        }
        if keys.matches(KeyAction::Details, k) {
            self.open_selected_detail();
            return;
        }
        if keys.matches(KeyAction::Archive, k) {
            self.set_status("archived");
            return;
        }
        if keys.matches(KeyAction::Reopen, k) {
            self.reopen_selected();
            return;
        }
        if keys.matches(KeyAction::Delete, k) {
            self.open_delete();
            return;
        }
        if keys.matches(KeyAction::Pick, k) {
            self.open_pick();
            return;
        }
        if keys.matches(KeyAction::Refresh, k) {
            self.want_refresh = true;
            return;
        }
        if k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
            return;
        }
        match k.code {
            KeyCode::Down | KeyCode::Char('j') => self.sel = (self.sel + 1).min(n.saturating_sub(1)),
            KeyCode::Up | KeyCode::Char('k') => self.sel = self.sel.saturating_sub(1),
            KeyCode::PageDown => self.sel = (self.sel + 10).min(n.saturating_sub(1)),
            KeyCode::PageUp => self.sel = self.sel.saturating_sub(10),
            KeyCode::Char('g') | KeyCode::Home => self.sel = 0,
            KeyCode::Char('G') | KeyCode::End => self.sel = n.saturating_sub(1),
            KeyCode::Enter => self.act_open(),
            KeyCode::Char('o') if self.workspace == "personal" => self.act_resume(),
            _ => {}
        }
    }

    fn cycle_workspace(&mut self) {
        if self.ctx.cfg.workspaces.remote.is_empty() {
            self.info("no remote workspaces configured (run `frag workspace join`)");
            return;
        }
        let names = self.workspace_names();
        let idx = names.iter().position(|w| w == &self.workspace).unwrap_or(0);
        self.workspace = names[(idx + 1) % names.len()].clone();
        if self.is_remote_workspace() && matches!(self.sort.col, SortCol::Folder | SortCol::Prompts | SortCol::Size) {
            self.sort = Sort::default();
        }
        self.sel = 0;
        self.table = TableState::default();
        self.search = None;
        self.search_back = None;
        self.reload();
    }

    /// Sorts the loaded list again, keeping the selected row.
    fn resort(&mut self) {
        if self.workspace == "personal" {
            let keep = self.selected().map(|s| s.id.clone());
            let mut rows = std::mem::take(&mut self.sessions);
            sort_sessions(&mut rows, self.sort, &self.ctx, &self.crew_states);
            self.sessions = rows;
            self.sel = keep.and_then(|id| self.sessions.iter().position(|s| s.id == id)).unwrap_or(0);
        } else {
            #[derive(PartialEq, Eq)]
            enum Keep {
                Local(String),
                Remote(String),
            }
            let keep = match self.selected_list_row() {
                Some(ListRow::Local { session, .. }) => Some(Keep::Local(session.id.clone())),
                Some(ListRow::Remote(s)) => Some(Keep::Remote(s.id.clone())),
                None => None,
            };
            let mut rows = std::mem::take(&mut self.list_rows);
            sort_list_rows(&mut rows, self.sort, &self.ctx);
            self.list_rows = rows;
            self.sel = keep
                .and_then(|k| match k {
                    Keep::Local(id) => self.list_rows.iter().position(|r| matches!(r, ListRow::Local { session, .. } if session.id == id)),
                    Keep::Remote(id) => self.list_rows.iter().position(|r| matches!(r, ListRow::Remote(s) if s.id == id)),
                })
                .unwrap_or(0);
        }
        self.info(format!("sorted by {} {}", self.sort.col.title(), if self.sort.desc { "▼" } else { "▲" }));
    }

    fn act_open(&mut self) {
        if let Some(sid) = self.selected().filter(|row| self.crew_states.contains_key(&row.id)).map(|row| row.id.clone()) {
            if let Err(error) = self.open_console(sid) { self.error(format!("{error:#}")); }
            return;
        }
        if self.workspace == "personal" {
            match self.selected().map(|s| s.id.clone()) {
                // A native agent still running here: back to it. Any other old session continues as a crew.
                Some(sid) if !self.is_bg(&sid) => {
                    if let Err(error) = self.continue_as_crew(&sid) { self.error(format!("{error:#}")); }
                }
                _ => self.act_resume(),
            }
            return;
        }
        let Some(row) = self.selected_list_row().cloned() else { return };
        match row {
            ListRow::Local { session, .. } if self.is_crew_kind(&session.id) => self.open_team_crew(&session.id),
            ListRow::Local { session, .. } => self.open_local_session(&session),
            ListRow::Remote(snap) => match self.ctx.store.session_by_remote_snap(&self.workspace, &snap.id) {
                Ok(Some(local)) if self.is_crew_kind(&local.id) => self.open_team_crew(&local.id),
                _ => self.open_remote_row(&snap),
            },
        }
    }

    /// Whether the session is a crew or a crew role session (`sessions.kind`).
    fn is_crew_kind(&self, sid: &str) -> bool {
        self.ctx.store.conn.query_row("SELECT kind IN ('crew','role') FROM sessions WHERE id=?1", [sid], |r| r.get(0)).unwrap_or(false)
    }

    /// A crew row of a team workspace opens read-only. With its crew data here it is the console
    /// (Chat only, no input, cards, undo or role changes). A row that came from a snapshot has
    /// no crew data: frag has no crew snapshot format yet (events, tasks, roles and their
    /// transcripts stay local and are not scanned by frag-privacy), so only its turns show.
    fn open_team_crew(&mut self, sid: &str) {
        if self.crew_states.contains_key(sid) {
            if let Err(error) = self.open_console(sid.to_owned()) { self.error(format!("{error:#}")); }
        } else {
            self.open_detail_with_banner(sid, None, Some("crew session from a team workspace — read-only: its crew data (tasks, roles, events) is local to its owner and not shared yet".into()));
        }
    }

    fn open_selected_detail(&mut self) {
        if self.workspace == "personal" {
            if let Some(id) = self.selected().map(|s| s.id.clone()) {
                self.open_detail(&id, None);
            }
            return;
        }
        let Some(row) = self.selected_list_row().cloned() else { return };
        match row {
            ListRow::Local { session, locked_by, lock_expires_at } => {
                let my_actor = workspace::load_workspace_state(&self.ctx.paths, &self.workspace).actor;
                let locker = active_lock_actor(locked_by.as_deref(), lock_expires_at, now_ms());
                let locked_by_other = locker.is_some_and(|h| my_actor.as_deref().is_none_or(|me| me != h));
                let banner = if locked_by_other {
                    Some(format!("locked by @{} — read-only", locker.unwrap_or("another user")))
                } else {
                    None
                };
                self.open_detail_with_banner(&session.id, None, banner);
            }
            ListRow::Remote(snap) => {
                let banner = self.remote_preview_banner(&snap);
                self.open_remote_detail(&snap, None, banner);
            }
        }
    }

    fn remote_preview_banner(&self, snap: &SharedSessionCacheRow) -> String {
        let my_actor = workspace::load_workspace_state(&self.ctx.paths, &snap.workspace).actor;
        let locker = active_lock_actor(snap.locked_by.as_deref(), snap.lock_expires_at, now_ms());
        let can_write = self
            .ctx
            .cfg
            .workspaces
            .remote
            .iter()
            .find(|w| w.name == snap.workspace)
            .is_some_and(|w| matches!(AccessRole::parse(&w.role), Some(AccessRole::Rw | AccessRole::Admin)));
        if let Some(holder) = locker.filter(|h| my_actor.as_deref().is_none_or(|me| me != *h)) {
            format!("locked by @{holder} — read-only (press f to fork private)")
        } else if snap.access_mode == "ro" {
            "read-only (ro) — press f to fork a private local copy".to_string()
        } else if can_write {
            "remote rw preview — press Enter on list to lock & edit, or f to fork privately".to_string()
        } else {
            "read-only workspace role — press f to fork a private local copy".to_string()
        }
    }

    fn open_local_session(&mut self, s: &SessionRow) {
        if self.is_bg(&s.id) {
            self.pending = Some(Pending::Attach { sid: s.id.clone() });
            return;
        }
        if s.status == "trashed" {
            return self.error("session is in the trash; press r to restore it first");
        }
        if launch::is_session_active(&self.ctx.paths, &s.id) {
            self.active_sessions.insert(s.id.clone());
            return self.error("session is already open in another frag window");
        }
        if self.workspace != "personal"
            && s.share_mode == "rw"
            && let Some(snap_id) = s.remote_snap_id.as_deref()
        {
            let agent = s
                .chain
                .last()
                .copied()
                .or_else(|| AgentKind::ALL.into_iter().find(|&a| self.ctx.cfg.agent_enabled(a)))
                .unwrap_or(AgentKind::Claude);
            let cwd = if s.cwd.trim().is_empty() {
                PathBuf::from(&self.cwd)
            } else {
                PathBuf::from(&s.cwd)
            };
            match self.pull_workspace_session(
                &s.workspace,
                snap_id,
                agent,
                &cwd,
                true,
                false,
            ) {
                Ok(PullOrResumeOutcome::Ready {
                    session_id,
                    fast_forwarded,
                    remote_version,
                    ..
                }) => {
                    if fast_forwarded {
                        self.reload();
                        self.info(format!("fast-forwarded to v{remote_version}"));
                    }
                    match self.ctx.store.session(&session_id) {
                        Ok(target) => self.resume_session(&target),
                        Err(e) => self.error(format!("{e:#}")),
                    }
                }
                Ok(PullOrResumeOutcome::LockedByOther { locked_by, .. }) => {
                    self.open_detail_with_banner(
                        &s.id,
                        None,
                        Some(format!("locked by @{locked_by} — read-only")),
                    );
                }
                Ok(PullOrResumeOutcome::Diverged { local_session_id, local_version, remote_version }) => {
                    self.dialog = Some(Dialog::Divergence(DivergenceForm {
                        ws_name: self.workspace.clone(),
                        snap_id: snap_id.to_string(),
                        local_session_id,
                        title: s.title.clone(),
                        local_version,
                        remote_version,
                        agent,
                        cwd,
                        sel: 0,
                        error: None,
                    }));
                }
                Err(e) => self.error(format!("remote sync failed: {e:#}")),
            }
            return;
        }
        self.resume_session(s);
    }

    fn open_remote_row(&mut self, snap: &SharedSessionCacheRow) {
        if let Ok(Some(local)) = self.ctx.store.session_by_remote_snap(&self.workspace, &snap.id)
            && self.is_bg(&local.id)
        {
            self.pending = Some(Pending::Attach { sid: local.id });
            return;
        }
        if launch::is_workspace_session_active(&self.ctx.paths, &self.workspace, &snap.id) {
            return self.error("session is already open in another frag window");
        }
        if let Ok(Some(local)) = self.ctx.store.session_by_remote_snap(&self.workspace, &snap.id)
            && launch::is_session_active(&self.ctx.paths, &local.id)
        {
            self.active_sessions.insert(local.id);
            return self.error("session is already open in another frag window");
        }
        let can_write = self
            .active_remote_workspace()
            .is_some_and(|w| matches!(AccessRole::parse(&w.role), Some(AccessRole::Rw | AccessRole::Admin)));
        let my_actor = workspace::load_workspace_state(&self.ctx.paths, &self.workspace).actor;
        let locker = active_lock_actor(snap.locked_by.as_deref(), snap.lock_expires_at, now_ms());
        let locked_by_other = locker.is_some_and(|h| my_actor.as_deref().is_none_or(|me| me != h));
        if snap.access_mode == "rw" && can_write && !locked_by_other {
            self.dialog = Some(Dialog::PullRemote(PullRemoteForm::new(
                &self.ctx,
                &self.workspace,
                snap.clone(),
                &self.cwd,
                true,
                false,
            )));
        } else {
            let banner = self.remote_preview_banner(snap);
            self.open_remote_detail(snap, None, banner);
        }
    }

    fn open_share_session(&mut self) {
        if self.workspace != "personal"
            && matches!(self.selected_list_row(), Some(ListRow::Remote(_)))
        {
            self.info("remote session is already shared; press enter to open or fork");
            return;
        }
        let Some(s) = self.selected().cloned() else { return };
        if s.status == "trashed" {
            self.error("session is in the trash; press r to restore it first");
            return;
        }
        if self.crew_states.contains_key(&s.id) {
            self.error("crews stay local: sharing a crew to a team workspace is not supported yet");
            return;
        }
        if s.sync_status == "secret_blocked" {
            let findings_summary = {
                let meta = workspace::load_workspace_state(&self.ctx.paths, &s.workspace);
                let fw = workspace::build_firewall(&meta.extra_patterns, &self.ctx.cfg.memory.redact_patterns);
                let existing_cache = s
                    .remote_snap_id
                    .as_deref()
                    .and_then(|id| self.ctx.store.get_shared_session_cache(id).ok().flatten());
                let include_tools = existing_cache.as_ref().is_some_and(|c| c.tools_included);
                let topics: Vec<String> = existing_cache
                    .as_ref()
                    .and_then(|c| serde_json::from_str(&c.topics_json).ok())
                    .unwrap_or_default();
                workspace::build_session_turns_from_store(&self.ctx.store, &s.id, include_tools)
                    .ok()
                    .and_then(|(title, summary, turns)| {
                        workspace::scan_session_gate1_detailed(&fw, &title, &summary, &topics, &turns, false)
                            .ok()
                            .and_then(Result::err)
                    })
                    .filter(|findings| !findings.is_empty())
                    .map(|findings| findings.join(", "))
            };
            self.dialog = Some(Dialog::ShareSession(ShareSessionForm {
                sid: s.id,
                title: s.title,
                workspace: s.workspace,
                kind: ShareSessionMode::Recovery { sel: 0, findings_summary },
                error: None,
            }));
            return;
        }
        if s.share_mode != "private" {
            if s.sync_status == "conflict" {
                self.info("sync conflict: press enter to pull latest or keep private fork");
            } else {
                self.info(format!("already shared in {} ({})", s.workspace, s.share_mode));
            }
            return;
        }
        let workspaces: Vec<String> = self
            .ctx
            .cfg
            .workspaces
            .remote
            .iter()
            .filter(|w| matches!(AccessRole::parse(&w.role), Some(AccessRole::Rw | AccessRole::Admin)))
            .map(|w| w.name.clone())
            .collect();
        if workspaces.is_empty() {
            self.error("no rw team workspace configured (run `frag workspace join`)");
            return;
        }
        let ws_sel = workspaces.iter().position(|w| w == &self.workspace).unwrap_or(0);
        let mut form = ShareSessionForm {
            sid: s.id,
            title: s.title,
            workspace: workspaces[ws_sel].clone(),
            kind: ShareSessionMode::Share {
                workspaces,
                ws_sel,
                share_mode: "rw".into(),
                redact: false,
                field: 0,
                scan: Gate1Status::default(),
            },
            error: None,
        };
        form.recompute_scan(&self.ctx);
        self.dialog = Some(Dialog::ShareSession(form));
    }

    fn act_resume(&mut self) {
        let Some(s) = self.selected().cloned() else { return };
        self.resume_session(&s);
    }

    fn workspace_reservation(&self) -> Option<&launch::ActiveSessionLock> {
        self.workspace_open.as_ref().map(|open| &open.reservation)
    }

    fn release_workspace_open(&mut self) {
        if let Some(open) = self.workspace_open.take() {
            release_open(&self.ctx, open);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn pull_workspace_session(
        &mut self,
        ws: &str,
        snap_id: &str,
        agent: AgentKind,
        cwd: &Path,
        acquire_rw_lock: bool,
        force_replace_local: bool,
    ) -> Result<PullOrResumeOutcome> {
        // Reserve the snapshot before reading or requesting its cached remote lease.
        let reservation = launch::ActiveSessionLock::try_acquire_workspace(&self.ctx.paths, ws, snap_id)?;
        let outcome = workspace::pull_or_fast_forward_session(
            &self.ctx.store, &self.ctx.paths, &self.ctx.cfg, ws, snap_id, agent, cwd,
            acquire_rw_lock, force_replace_local,
        )?;
        if matches!(&outcome, PullOrResumeOutcome::Ready { acquired_lock: true, .. }) {
            self.workspace_open = Some(WorkspaceOpen {
                workspace: ws.to_string(),
                snap_id: snap_id.to_string(),
                reservation,
            });
        }
        Ok(outcome)
    }

    /// `enter` on a session (the list, or a search match): resume its last segment.
    fn resume_session(&mut self, s: &SessionRow) {
        if self.is_bg(&s.id) {
            self.pending = Some(Pending::Attach { sid: s.id.clone() });
            return;
        }
        if s.status == "trashed" {
            return self.error("session is in the trash; press r to restore it first");
        }
        if launch::is_session_active(&self.ctx.paths, &s.id) {
            self.active_sessions.insert(s.id.clone());
            return self.error("session is already open in another frag window");
        }
        if s.chain.is_empty() {
            return self.error("session has no segments");
        }
        self.pending = Some(Pending::Resume { sid: s.id.clone() });
    }

    fn open_rename(&mut self) {
        let Some(s) = self.selected() else { return };
        self.dialog = Some(Dialog::Rename(RenameForm {
            sid: s.id.clone(),
            title: s.title.clone(),
            error: None,
        }));
    }

    fn open_delete(&mut self) {
        let Some(s) = self.selected() else { return };
        if self.is_bg(&s.id) {
            return self.error(BG_BLOCKED);
        }
        if s.status == "trashed" {
            return self.error("already in the trash; r restores it, the trash purges itself later");
        }
        let (id, title) = (s.id.clone(), s.title.clone());
        let files = trash::native_files(&self.ctx.store, &id).unwrap_or_default();
        let warning = trash::native_warning(&self.ctx.paths, &self.ctx.cfg, &id, &files);
        self.dialog = Some(Dialog::Delete(DeleteForm { sid: id, title, files, warning, native: false, typed: String::new() }));
    }

    fn open_pick(&mut self) {
        let Some(s) = self.selected() else { return };
        if self.is_bg(&s.id) {
            return self.error(BG_BLOCKED);
        }
        let from = s.id.clone();
        let segs = self.ctx.store.session_segments(&from).unwrap_or_default();
        if segs.is_empty() {
            return self.error("session has no segments");
        }
        let mut targets = Vec::new();
        for st in ["active", "archived"] {
            if let Ok(r) = self.ctx.store.list_sessions(&SessionFilter {
                statuses: vec![st.into()],
                workspace: Some(self.workspace.clone()),
                ..Default::default()
            }) {
                targets.extend(r.into_iter().filter(|t| t.id != from));
            }
        }
        if targets.is_empty() {
            return self.error("no other session to attach to");
        }
        let stage = if segs.len() > 1 { PickStage::Segment } else { PickStage::Target };
        self.dialog = Some(Dialog::Pick(PickForm { stage, segs, seg_sel: 0, targets, sel: 0 }));
    }

    fn set_status(&mut self, status: &str) {
        let Some(s) = self.selected() else { return };
        if s.status == status {
            return;
        }
        if self.is_bg(&s.id) {
            return self.error(BG_BLOCKED);
        }
        let id = s.id.clone();
        match self.ctx.store.set_status(&id, status) {
            Ok(()) => {
                self.info(format!("{} -> {status}", cli::short(&id)));
                self.reload();
            }
            Err(e) => self.error(format!("{e:#}")),
        }
    }

    fn reopen_selected(&mut self) {
        let Some(s) = self.selected() else { return };
        if s.status == "active" && s.hidden.is_none() {
            return;
        }
        let id = s.id.clone();
        match trash::reopen(&self.ctx.store, &self.ctx.paths, &id) {
            Ok(r) if !r.kept.is_empty() => self.error(format!(
                "{} -> active, {} restored; {} kept in the trash, path taken: {}",
                cli::short(&id),
                r.moved,
                r.kept.len(),
                r.kept[0].display()
            )),
            Ok(r) if r.moved > 0 => self.info(format!("{} -> active, {} native file(s) restored", cli::short(&id), r.moved)),
            Ok(_) => self.info(format!("{} -> active", cli::short(&id))),
            Err(e) => self.error(format!("{e:#}")),
        }
        self.reload();
    }

    pub fn open_detail(&mut self, sid: &str, jump: Option<i64>) {
        self.open_detail_with_banner(sid, jump, None);
    }

    pub fn open_detail_with_banner(&mut self, sid: &str, jump: Option<i64>, read_only_banner: Option<String>) {
        let built = (|| -> Result<Detail> {
            let session = self.ctx.store.session(sid)?;
            let segs = self.ctx.store.session_segments(sid)?;
            let items = self.ctx.store.session_items(sid, false)?;
            let sides = self.ctx.store.side_questions(sid)?;
            Ok(Detail {
                session,
                segs,
                items,
                sides,
                remote_snap: None,
                read_only_banner,
                show_tools: false,
                lines: Vec::new(),
                built_width: 0,
                scroll: 0,
                jump,
                view_h: 20,
            })
        })();
        match built {
            Ok(mut d) => {
                // Keep the scroll position when reopening the same session after a launch.
                if let Screen::Detail(old) = &self.screen
                    && old.remote_snap.is_none()
                    && old.session.id == sid
                    && jump.is_none()
                {
                    d.scroll = old.scroll;
                    d.show_tools = old.show_tools;
                    if d.show_tools
                        && let Ok(items) = self.ctx.store.session_items(sid, true)
                    {
                        d.items = items;
                    }
                }
                if self.search.is_some() {
                    self.search_back = self.search.take();
                }
                self.screen = Screen::Detail(Box::new(d));
            }
            Err(e) => self.error(format!("{e:#}")),
        }
    }

    pub fn open_remote_detail(&mut self, snap: &SharedSessionCacheRow, jump: Option<i64>, banner: String) {
        let turns = parse_cached_turns(&snap.turns_json);
        let mut items = Vec::with_capacity(turns.len());
        let mut turn_no = 0i64;
        let mut dialog_chars = 0i64;
        for (idx, t) in turns.iter().enumerate() {
            let kind = if t.role.eq_ignore_ascii_case("user") {
                turn_no += 1;
                ItemKind::User
            } else if t.role.eq_ignore_ascii_case("tool") {
                ItemKind::Tool
            } else {
                ItemKind::Assistant
            };
            let cur_turn = turn_no.max(1);
            let chars = t.text.chars().count() as i64;
            if matches!(kind, ItemKind::User | ItemKind::Assistant) {
                dialog_chars += chars;
            }
            items.push(ItemRow {
                id: idx as i64 + 1,
                segment_id: format!("remote:{}", snap.id),
                agent: AgentKind::Claude,
                turn: cur_turn,
                kind,
                text: (kind != ItemKind::Tool).then(|| t.text.clone()),
                tool_name: (kind == ItemKind::Tool).then(|| "tool".to_string()),
                tool_call_id: None,
                marker: (kind == ItemKind::Tool).then(|| "tool".to_string()),
                tool_input: None,
                tool_output: (kind == ItemKind::Tool).then(|| t.text.clone()),
                tool_error: None,
                chars,
                io_chars: 0,
                ts: parse_turn_ts_ms(t.ts.as_ref()).or(Some(snap.updated_at)),
            });
        }
        let session = SessionRow {
            id: snap.id.clone(),
            title: snap.title.clone(),
            cwd: format!("ws:{}", snap.workspace),
            origin: "remote".into(),
            status: "active".into(),
            created_at: snap.updated_at,
            updated_at: snap.updated_at,
            chain: Vec::new(),
            last_activity_at: Some(snap.updated_at),
            dialog_chars,
            marker_chars: 0,
            io_chars: 0,
            turns: turn_no,
            hidden: None,
            workspace: snap.workspace.clone(),
            share_mode: snap.access_mode.clone(),
            remote_snap_id: Some(snap.id.clone()),
            remote_version: snap.version,
            last_synced_item_id: 0,
            sync_status: String::new(),
            redact_on_push: false,
        };
        if self.search.is_some() {
            self.search_back = self.search.take();
        }
        self.screen = Screen::Detail(Box::new(Detail {
            session,
            segs: Vec::new(),
            items,
            sides: Vec::new(),
            remote_snap: Some(snap.clone()),
            read_only_banner: Some(banner),
            show_tools: false,
            lines: Vec::new(),
            built_width: 0,
            scroll: 0,
            jump,
            view_h: 20,
        }));
    }

    fn detail_key(&mut self, k: KeyEvent) {
        if k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
            return;
        }
        if let Screen::Detail(d) = &self.screen
            && self.ctx.cfg.keys.matches(KeyAction::Stop, k)
            && self.is_bg(&d.session.id)
        {
            let sid = d.session.id.clone();
            self.request_stop(&sid);
            return;
        }
        let Screen::Detail(d) = &mut self.screen else { return };
        let page = d.view_h.saturating_sub(1).max(1) as isize;
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.screen = Screen::List;
                self.search = self.search_back.take();
            }
            KeyCode::Down | KeyCode::Char('j') => d.scroll_by(1),
            KeyCode::Up | KeyCode::Char('k') => d.scroll_by(-1),
            KeyCode::PageDown | KeyCode::Char(' ') => d.scroll_by(page),
            KeyCode::PageUp => d.scroll_by(-page),
            KeyCode::Char('g') | KeyCode::Home => d.scroll = 0,
            KeyCode::Char('G') | KeyCode::End => d.scroll = d.max_scroll(),
            KeyCode::Char('o') => {
                if d.remote_snap.is_some() {
                    d.show_tools = !d.show_tools;
                    d.lines.clear();
                } else {
                    d.show_tools = !d.show_tools;
                    let id = d.session.id.clone();
                    match self.ctx.store.session_items(&id, d.show_tools) {
                        Ok(items) => {
                            d.items = items;
                            d.lines.clear();
                        }
                        Err(e) => {
                            d.show_tools = !d.show_tools;
                            let m = format!("{e:#}");
                            self.error(m);
                        }
                    }
                }
            }
            KeyCode::Char('f') if d.remote_snap.is_some() => {
                let snap = d.remote_snap.clone().unwrap();
                let ws_name = snap.workspace.clone();
                self.dialog = Some(Dialog::PullRemote(PullRemoteForm::new(
                    &self.ctx,
                    &ws_name,
                    snap,
                    &self.cwd,
                    false,
                    true,
                )));
            }
            KeyCode::Enter => {
                if d.remote_snap.is_some() || d.read_only_banner.is_some() {
                    let msg = d
                        .read_only_banner
                        .clone()
                        .unwrap_or_else(|| "read-only session".into());
                    self.info(msg);
                } else {
                    let id = d.session.id.clone();
                    self.select_session(&id);
                    self.act_open();
                }
            }
            KeyCode::Char('e') => {
                if d.remote_snap.is_some() {
                    self.info("remote session is not pulled locally yet; press f to fork");
                } else {
                    let id = d.session.id.clone();
                    self.select_session(&id);
                    self.open_rename();
                }
            }
            _ => {}
        }
    }

    /// Makes `id` the selected list row (when visible) so list actions apply to it.
    fn select_session(&mut self, id: &str) {
        if self.workspace == "personal" {
            if let Some(i) = self.sessions.iter().position(|s| s.id == id) {
                self.sel = i;
            } else if let Ok(s) = self.ctx.store.session(id) {
                self.sessions.insert(0, s);
                self.sel = 0;
            }
        } else if let Some(i) = self
            .list_rows
            .iter()
            .position(|r| matches!(r, ListRow::Local { session, .. } if session.id == id))
        {
            self.sel = i;
        } else if let Ok(s) = self.ctx.store.session(id) {
            self.list_rows.insert(
                0,
                ListRow::Local {
                    session: s,
                    locked_by: None,
                    lock_expires_at: None,
                },
            );
            self.sel = 0;
        }
    }

    // ---------- search ----------

    fn run_search(&mut self) {
        let Some(s) = &self.search else { return };
        let q = s.query.clone();
        match self
            .ctx
            .store
            .search_newest_in_workspace(&q, Some(&self.workspace), SEARCH_LIMIT, self.view == View::Hidden)
        {
            Ok(mut hits) => {
                let mut sessions: HashMap<String, SessionRow> = HashMap::new();
                for h in &hits {
                    if !sessions.contains_key(&h.session_id)
                        && let Ok(row) = self.ctx.store.session(&h.session_id)
                    {
                        sessions.insert(h.session_id.clone(), row);
                    }
                }
                let mut remote_snaps: HashMap<String, SharedSessionCacheRow> = HashMap::new();
                if self.workspace != "personal" && !q.trim().is_empty() {
                    let terms: Vec<String> = q.split_whitespace().map(|t| t.to_lowercase()).collect();
                    let linked_filter = SessionFilter {
                        statuses: vec!["active".into(), "archived".into()],
                        visibility: Visibility::Any,
                        workspace: Some(self.workspace.clone()),
                        ..Default::default()
                    };
                    let linked_snaps: HashSet<String> = self
                        .ctx
                        .store
                        .list_sessions(&linked_filter)
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|row| row.remote_snap_id)
                        .collect();
                    let cached = self
                        .ctx
                        .store
                        .list_shared_sessions_cache(Some(&self.workspace))
                        .unwrap_or_default();
                    for row in cached {
                        if linked_snaps.contains(&row.id) {
                            continue;
                        }
                        let remote_sid = format!("remote:{}", row.id);
                        let turns = parse_cached_turns(&row.turns_json);
                        let mut turn_no = 0i64;
                        let mut matched_turns = 0usize;
                        for (idx, t) in turns.iter().enumerate() {
                            if t.role.eq_ignore_ascii_case("user") {
                                turn_no += 1;
                            }
                            if !t.role.eq_ignore_ascii_case("user") && !t.role.eq_ignore_ascii_case("assistant") {
                                continue;
                            }
                            let lower = t.text.to_lowercase();
                            if terms.iter().all(|term| lower.contains(term.as_str())) {
                                matched_turns += 1;
                                let kind = if t.role.eq_ignore_ascii_case("user") {
                                    ItemKind::User
                                } else {
                                    ItemKind::Assistant
                                };
                                hits.push(SearchHit {
                                    item_id: -(idx as i64 + 1),
                                    session_id: remote_sid.clone(),
                                    session_title: row.title.clone(),
                                    segment_id: remote_sid.clone(),
                                    turn: turn_no.max(1),
                                    kind,
                                    snippet: highlight_snippet(&t.text, &terms),
                                    agent: AgentKind::Claude,
                                    tool_name: None,
                                    ts: parse_turn_ts_ms(t.ts.as_ref()).or(Some(row.updated_at)),
                                });
                            }
                        }
                        if matched_turns == 0 {
                            let title_lower = row.title.to_lowercase();
                            let summary_lower = row.summary.to_lowercase();
                            if terms
                                .iter()
                                .all(|term| title_lower.contains(term.as_str()) || summary_lower.contains(term.as_str()))
                            {
                                let basis = if row.summary.trim().is_empty() {
                                    &row.title
                                } else {
                                    &row.summary
                                };
                                hits.push(SearchHit {
                                    item_id: -1,
                                    session_id: remote_sid.clone(),
                                    session_title: row.title.clone(),
                                    segment_id: remote_sid.clone(),
                                    turn: 1,
                                    kind: ItemKind::User,
                                    snippet: highlight_snippet(basis, &terms),
                                    agent: AgentKind::Claude,
                                    tool_name: None,
                                    ts: Some(row.updated_at),
                                });
                            }
                        }
                        if matched_turns > 0 || hits.last().is_some_and(|h| h.session_id == remote_sid) {
                            remote_snaps.insert(remote_sid, row);
                        }
                    }
                }
                let hits = group_hits(hits, |sid| {
                    sessions
                        .get(sid)
                        .and_then(|s| s.last_activity_at)
                        .or_else(|| remote_snaps.get(sid).map(|r| r.updated_at))
                });
                if let Some(s) = &mut self.search {
                    s.hits = hits;
                    s.sessions = sessions;
                    s.remote_snaps = remote_snaps;
                    s.sel = 0;
                    s.scroll = 0;
                }
            }
            Err(e) => self.error(format!("search: {e:#}")),
        }
    }

    fn search_key(&mut self, k: KeyEvent) {
        let Some(s) = &mut self.search else { return };
        let n = s.hits.len();
        match k.code {
            KeyCode::Esc => self.search = None,
            KeyCode::Down => s.sel = (s.sel + 1).min(n.saturating_sub(1)),
            KeyCode::Up => s.sel = s.sel.saturating_sub(1),
            KeyCode::PageDown => s.sel = (s.sel + 10).min(n.saturating_sub(1)),
            KeyCode::PageUp => s.sel = s.sel.saturating_sub(10),
            KeyCode::Backspace => {
                s.query.pop();
                self.run_search();
            }
            KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => {
                s.query.push(c);
                self.run_search();
            }
            // Continue the match's session; the search stays behind a dialog that is cancelled.
            KeyCode::Enter => {
                let Some(h) = s.hits.get(s.sel).cloned() else { return };
                if let Some(snap) = s.remote_snaps.get(&h.session_id).cloned() {
                    self.open_remote_row(&snap);
                } else {
                    match self.ctx.store.session(&h.session_id) {
                        Ok(row) => self.open_local_session(&row),
                        Err(e) => self.error(format!("{e:#}")),
                    }
                }
            }
            KeyCode::Tab => {
                let Some(h) = s.hits.get(s.sel).cloned() else { return };
                let remote = s.remote_snaps.get(&h.session_id).cloned();
                self.search_back = self.search.take();
                if let Some(snap) = remote {
                    let banner = self.remote_preview_banner(&snap);
                    self.open_remote_detail(&snap, Some(h.turn), banner);
                } else {
                    // `Store::search` already returns session-global turns.
                    self.open_detail(&h.session_id, Some(h.turn));
                }
            }
            _ => {}
        }
    }

    // ---------- dialogs ----------

    fn dialog_key(&mut self, k: KeyEvent) {
        let mut d = match self.dialog.take() {
            Some(Dialog::Settings(f)) => return self.settings_key(f, k),
            Some(Dialog::Publish(f)) => return self.publish_key(f, k),
            Some(Dialog::Usage(f)) => return self.usage_key(f, k),
            Some(Dialog::CrewNew(f)) => return self.crew_new_key(f, k),
            Some(Dialog::QuitRunning) => {
                match k.code {
                    KeyCode::Char('k') | KeyCode::Char('K') => self.stop_all_and_quit(),
                    KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('q') => {}
                    _ => self.dialog = Some(Dialog::QuitRunning),
                }
                return;
            }
            Some(d) => d,
            None => return,
        };
        let out = match &mut d {
            Dialog::Settings(_) | Dialog::Publish(_) | Dialog::Usage(_) | Dialog::QuitRunning | Dialog::CrewNew(_) => Outcome::Keep,
            Dialog::Help => {
                if matches!(k.code, KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('?') | KeyCode::Enter) {
                    Outcome::Close
                } else {
                    Outcome::Keep
                }
            }
            Dialog::New(f) => new_key(f, k, &self.ctx),
            Dialog::PullRemote(f) => pull_remote_key(f, k, &self.ctx),
            Dialog::Divergence(f) => divergence_key(f, k),
            Dialog::ShareSession(f) => share_session_key(f, k, &self.ctx),
            Dialog::Rename(f) => rename_key(f, k),
            Dialog::Delete(f) => delete_key(f, k),
            Dialog::Pick(f) => pick_key(f, k),
            Dialog::StopAgent { .. } | Dialog::StopCrew { .. } => match k.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => Outcome::Done,
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => Outcome::Close,
                _ => Outcome::Keep,
            },
        };
        match out {
            Outcome::Keep => self.dialog = Some(d),
            Outcome::Close => {}
            Outcome::Done => self.confirm(d),
        }
    }

    fn save_crew_preset(&mut self, name: &str, roles: &crate::crew::config::Roles) -> Result<()> {
        crate::config::save_crew_preset(&self.ctx.paths, name, roles)?;
        self.ctx.cfg.crew.presets = crate::config::Config::load(&self.ctx.paths)?.crew.presets;
        Ok(())
    }

    fn crew_source(&self) -> Result<crate::crew::driver::DriverSource> {
        use crate::crew::driver::{DriverSource, RealFactory};
        if let Some(script) = &self.crew_mock {
            Ok(DriverSource::Mock(script.clone()))
        } else if let Some(path) = std::env::var_os("FRAG_CREW_MOCK_SCRIPT") {
            Ok(DriverSource::Mock(crate::crew::cli::script(Path::new(&path))?))
        } else {
            Ok(DriverSource::Real(Box::new(RealFactory)))
        }
    }

    /// Crews that paused for a rate limit with a known reset keep waiting for it: host them
    /// again, so a restarted frag resumes them at the reset time (or at once when it passed).
    pub(super) fn resume_rate_limited(&mut self) {
        let ids: Vec<String> = self.ctx.store.conn.prepare(
            "SELECT c.session_id FROM crews c JOIN sessions s ON s.id=c.session_id
             WHERE c.status='paused' AND s.status='active' AND s.workspace='personal' AND json_extract(c.runtime_json,'$.limit_pause')=1
               AND NOT EXISTS(SELECT 1 FROM json_each(c.runtime_json,'$.limits') WHERE value IS NULL)")
            .and_then(|mut statement| statement.query_map([], |row| row.get(0))?.collect())
            .unwrap_or_default();
        for sid in ids {
            if self.crew_host.contains(&sid) || launch::is_session_active(&self.ctx.paths, &sid) { continue; }
            let Ok(source) = self.crew_source() else { continue };
            if let Err(error) = self.crew_host.resume(&self.ctx, &sid, source) {
                self.error(format!("Crew {sid}: {error:#}"));
            }
        }
    }

    fn console_key(&mut self, key: KeyEvent) {
        let Screen::Console(console) = &mut self.screen else { return };
        if key.code == KeyCode::Esc {
            if !console.cancel() {
                let draft = console.draft().to_owned();
                let sid = console.sid.clone();
                if draft.trim().is_empty() { self.drafts.remove(&sid); } else { self.drafts.insert(sid, draft); }
                self.screen = Screen::List;
            }
            return;
        }
        let result = console.key(&self.ctx, key);
        let sid = console.sid.clone();
        let result = result.and_then(|command| {
            use super::console::Action;
            match command {
                Some(Action::Command(command)) => {
                    let source = self.crew_source()?;
                    Ok(Some(self.crew_host.submit(&self.ctx, &sid, source, command, None)?))
                }
                Some(Action::Reply(command, id)) => {
                    let source = self.crew_source()?;
                    Ok(Some(self.crew_host.submit(&self.ctx, &sid, source, command, Some(id))?))
                }
                Some(Action::Edit(role)) => {
                    self.pending = Some(Pending::CrewEdit { role });
                    Ok(None)
                }
                Some(Action::Save(name, roles)) => {
                    self.save_crew_preset(&name, &roles)?;
                    self.info(format!("Saved preset {name}"));
                    Ok(None)
                }
                None => Ok(None),
            }
        });
        match result {
            Ok(Some(request)) => {
                if let Screen::Console(console) = &mut self.screen { console.submitted(request); }
            }
            Ok(None) => {}
            Err(error) => self.error(format!("{error:#}")),
        }
    }

    /// A new crew seeded from an old session's history in frag's DB (no native resume). The old
    /// session and its native files are only read; the crew names it in a `continued` event.
    pub(super) fn continue_as_crew(&mut self, old: &str) -> Result<()> {
        use crate::crew::{db::{self, EventInput}, engine::{Engine, NewCrew}, transcript};
        let session = self.ctx.store.session(old)?;
        let history = transcript::history_seed(&self.ctx.store.conn, old, CONTINUE_BUDGET)?
            .context("this session has no history to continue")?;
        let goal = format!("Continue the earlier session {old} (\"{}\") as a crew. It has no native resume: its history from frag's \
            database follows. Read it, then continue the work; ask the user when the next step is unclear.\n\n{history}", session.title);
        let folder = folder_path(&self.ctx.paths.home, &session.cwd).context("the session's folder is unknown")?;
        let title = format!("Continue: {}", session.title);
        let engine = Engine::create(crate::store::Store::open(&self.ctx.paths.db)?, self.ctx.paths.clone(), self.ctx.cfg.crew.clone(),
            self.crew_source()?, NewCrew { title: &title, goal: &goal, folder: &folder, preset: "default",
            extra: &[], bypass_confirmation: None })?;
        let sid = engine.id().to_owned();
        let mut engine = engine;
        // The goal card keeps a short goal; a restarted Coordinator gets the history from the crew's context.
        let prepared = engine.set_context(&history).and_then(|()| db::event(&self.ctx.store.conn, &sid, EventInput {
            kind: "continued", role: None, task: None, parent: None,
            text: &format!("Continues session {old}"), payload: serde_json::json!({"session": old}) }).map(drop));
        if let Err(error) = prepared {
            drop(engine);
            self.discard_crew(&sid);
            return Err(error);
        }
        self.host_new_crew(engine)?;
        self.reload();
        self.select_session(&sid);
        self.open_console(sid)
    }

    /// Hosts a crew that was just created. One that cannot start would stay `running` with no engine,
    /// so it is removed again.
    fn host_new_crew(&mut self, engine: crate::crew::engine::Engine) -> Result<()> {
        let sid = engine.id().to_owned();
        self.crew_host.start(engine, crate::crew::engine::Command::Run).inspect_err(|_| self.discard_crew(&sid))
    }

    fn discard_crew(&self, sid: &str) {
        let _ = self.ctx.store.conn.execute("DELETE FROM sessions WHERE id=?1 OR parent_id=?1", [sid]);
    }

    fn open_console(&mut self, sid: String) -> Result<()> {
        let external = !self.crew_host.contains(&sid) && launch::is_session_active(&self.ctx.paths, &sid);
        let mut console = Console::open(&self.ctx, sid.clone(), external)?;
        if let Some(draft) = self.drafts.remove(&sid) { console.restore_draft(&draft); }
        self.screen = Screen::Console(Box::new(console));
        Ok(())
    }

    fn crew_new_key(&mut self, mut form: Box<CrewNew>, key: KeyEvent) {
        let result = (|| -> Result<bool> {
            match form.key(&self.ctx, key)? {
                crew_new::Action::Cancel => return Ok(true),
                crew_new::Action::Keep => {}
                crew_new::Action::Save(name) => {
                    self.save_crew_preset(&name, &form.roles)?;
                    form.saved(name);
                }
                action @ (crew_new::Action::Start | crew_new::Action::StartBypass) => {
                    use crate::crew::engine::{Engine, NewCrew};
                    let folder = form.folder(&self.ctx)?;
                    let mut cfg = self.ctx.cfg.crew.clone();
                    cfg.changes = form.changes;
                    cfg.approvals = form.approvals;
                    cfg.questions = form.questions;
                    let engine = Engine::create_with_roles(crate::store::Store::open(&self.ctx.paths.db)?,
                        self.ctx.paths.clone(), cfg, form.source(), NewCrew {
                            title: form.title.trim(), goal: "", folder: &folder, preset: &form.preset,
                            extra: &form.extra(&self.ctx, &folder),
                            bypass_confirmation: matches!(action, crew_new::Action::StartBypass).then_some("bypass"),
                        }, form.roles.clone())?;
                    let sid = engine.id().to_owned();
                    self.host_new_crew(engine)?;
                    self.crew_mock = form.mock_script.clone();
                    self.reload();
                    self.select_session(&sid);
                    self.open_console(sid)?;
                    return Ok(true);
                }
            }
            Ok(false)
        })();
        if let Err(error) = &result {
            form.error = Some(format!("{error:#}"));
        }
        if !matches!(result, Ok(true)) {
            self.dialog = Some(Dialog::CrewNew(form));
        }
    }

    fn confirm(&mut self, d: Dialog) {
        match d {
            Dialog::New(mut f) => {
                let home = self.ctx.paths.home.clone();
                if folder_state(&home, &f.cwd) == FolderState::Missing {
                    if !f.create {
                        f.create = true;
                        self.dialog = Some(Dialog::New(f));
                        return;
                    }
                    f.create = false;
                    if let Some(p) = folder_path(&home, &f.cwd)
                        && let Err(e) = std::fs::create_dir_all(&p)
                    {
                        f.error = Some(format!("creating {}: {e}", p.display()));
                        self.dialog = Some(Dialog::New(f));
                        return;
                    }
                }
                match self.new_pending(&f) {
                    Ok(p) => self.pending = Some(p),
                    Err(e) => {
                        f.error = Some(format!("{e:#}"));
                        self.dialog = Some(Dialog::New(f));
                    }
                }
            }
            Dialog::PullRemote(mut f) => {
                let home = self.ctx.paths.home.clone();
                if folder_state(&home, &f.cwd) == FolderState::Missing {
                    if !f.create {
                        f.create = true;
                        self.dialog = Some(Dialog::PullRemote(f));
                        return;
                    }
                    f.create = false;
                    if let Some(p) = folder_path(&home, &f.cwd)
                        && let Err(e) = std::fs::create_dir_all(&p)
                    {
                        f.error = Some(format!("creating {}: {e}", p.display()));
                        self.dialog = Some(Dialog::PullRemote(f));
                        return;
                    }
                }
                let cwd = match folder_path(&home, &f.cwd).and_then(|p| p.canonicalize().ok()) {
                    Some(p) if p.is_dir() => p,
                    _ => {
                        f.error = Some("enter a valid folder".into());
                        self.dialog = Some(Dialog::PullRemote(f));
                        return;
                    }
                };
                match self.pull_workspace_session(
                    &f.ws_name,
                    &f.snap.id,
                    f.agent,
                    &cwd,
                    f.acquire_rw_lock,
                    false,
                ) {
                    Ok(PullOrResumeOutcome::Ready { session_id, .. }) => {
                        if f.share_as_private {
                            let _ = self.ctx.store.set_session_workspace_sync(&session_id, "private", None, 0, 0);
                        }
                        self.screen = Screen::List;
                        self.search = None;
                        self.search_back = None;
                        self.reload();
                        self.select_session(&session_id);
                        self.pending = Some(Pending::Resume { sid: session_id });
                    }
                    Ok(PullOrResumeOutcome::LockedByOther { locked_by, .. }) => {
                        let banner = format!("locked by @{locked_by} — read-only (press f to fork private)");
                        self.open_remote_detail(&f.snap, None, banner);
                    }
                    Ok(PullOrResumeOutcome::Diverged { local_session_id, local_version, remote_version }) => {
                        self.dialog = Some(Dialog::Divergence(DivergenceForm {
                            ws_name: f.ws_name,
                            snap_id: f.snap.id,
                            local_session_id,
                            title: f.snap.title,
                            local_version,
                            remote_version,
                            agent: f.agent,
                            cwd,
                            sel: 0,
                            error: None,
                        }));
                    }
                    Err(e) => {
                        f.error = Some(format!("{e:#}"));
                        self.dialog = Some(Dialog::PullRemote(f));
                    }
                }
            }
            Dialog::Divergence(mut f) => {
                if f.sel == 0 {
                    match self.pull_workspace_session(
                        &f.ws_name,
                        &f.snap_id,
                        f.agent,
                        &f.cwd,
                        true,
                        true,
                    ) {
                        Ok(PullOrResumeOutcome::Ready { session_id, .. }) => {
                            self.reload();
                            self.select_session(&session_id);
                            self.info("pulled latest remote & archived local");
                            match self.ctx.store.session(&session_id) {
                                Ok(row) => self.resume_session(&row),
                                Err(e) => self.error(format!("{e:#}")),
                            }
                        }
                        Ok(PullOrResumeOutcome::LockedByOther { locked_by, .. }) => {
                            self.open_detail_with_banner(
                                &f.local_session_id,
                                None,
                                Some(format!("locked by @{locked_by} — read-only")),
                            );
                        }
                        Ok(PullOrResumeOutcome::Diverged { .. }) => {
                            f.error = Some("session still diverged".into());
                            self.dialog = Some(Dialog::Divergence(f));
                        }
                        Err(e) => {
                            f.error = Some(format!("{e:#}"));
                            self.dialog = Some(Dialog::Divergence(f));
                        }
                    }
                } else {
                    let _snapshot = match launch::ActiveSessionLock::try_acquire_workspace(
                        &self.ctx.paths, &f.ws_name, &f.snap_id,
                    ) {
                        Ok(guard) => guard,
                        Err(e) => {
                            f.error = Some(format!("{e:#}"));
                            self.dialog = Some(Dialog::Divergence(f));
                            return;
                        }
                    };
                    let local = match launch::ActiveSessionLock::try_acquire(&self.ctx.paths, &f.local_session_id) {
                        Ok(guard) => guard,
                        Err(e) => {
                            f.error = Some(format!("{e:#}"));
                            self.dialog = Some(Dialog::Divergence(f));
                            return;
                        }
                    };
                    if let Err(e) = self
                        .ctx
                        .store
                        .set_session_workspace_sync(&f.local_session_id, "private", None, 0, 0)
                        .and_then(|_| self.ctx.store.set_session_sync_status(&f.local_session_id, ""))
                    {
                        f.error = Some(format!("{e:#}"));
                        self.dialog = Some(Dialog::Divergence(f));
                        return;
                    }
                    self.reload();
                    drop(local);
                    self.info("kept local as private fork");
                    if let Ok(row) = self.ctx.store.session(&f.local_session_id) {
                        self.resume_session(&row);
                    }
                }
            }
            Dialog::ShareSession(mut f) => {
                let locks = (|| {
                    let local = launch::ActiveSessionLock::try_acquire(&self.ctx.paths, &f.sid)?;
                    let row = self.ctx.store.session(&f.sid)?;
                    let shared = row.remote_snap_id.as_deref().map(|snap| {
                        let guard = launch::ActiveSessionLock::try_acquire_workspace(&self.ctx.paths, &row.workspace, snap)?;
                        launch::check_workspace_links(&self.ctx.store, &self.ctx.paths, &row.workspace, snap, Some(&f.sid))?;
                        Ok::<_, anyhow::Error>(guard)
                    }).transpose()?;
                    Ok::<_, anyhow::Error>((local, shared))
                })();
                let _locks = match locks {
                    Ok(guards) => guards,
                    Err(e) => {
                        f.error = Some(format!("{e:#}"));
                        self.dialog = Some(Dialog::ShareSession(f));
                        return;
                    }
                };
                match &f.kind {
                    ShareSessionMode::Recovery { sel, .. } => {
                        if *sel == 0 {
                            if let Err(e) = self
                                .ctx
                                .store
                                .set_session_redact_on_push(&f.sid, true)
                                .and_then(|_| self.ctx.store.set_session_sync_status(&f.sid, ""))
                            {
                                f.error = Some(format!("{e:#}"));
                                self.dialog = Some(Dialog::ShareSession(f));
                                return;
                            }
                            self.finish_share_sync(&f.sid, true);
                        } else {
                            if let Err(e) = self
                                .ctx
                                .store
                                .set_session_workspace_sync(&f.sid, "private", None, 0, 0)
                                .and_then(|_| self.ctx.store.set_session_sync_status(&f.sid, ""))
                            {
                                f.error = Some(format!("{e:#}"));
                                self.dialog = Some(Dialog::ShareSession(f));
                                return;
                            }
                            self.reload();
                            self.info("session downgraded to private");
                        }
                    }
                    ShareSessionMode::Share { workspaces, ws_sel, share_mode, redact, scan, .. } => {
                        if !scan.clean && !*redact {
                            f.error = Some("Gate 1 blocked upload: press x to enable Redact secrets".into());
                            self.dialog = Some(Dialog::ShareSession(f));
                            return;
                        }
                        let Some(ws_name) = workspaces.get(*ws_sel).cloned() else {
                            f.error = Some("no writable workspace selected".into());
                            self.dialog = Some(Dialog::ShareSession(f));
                            return;
                        };
                        let mode = share_mode.clone();
                        let redact = *redact;
                        if let Err(e) = self
                            .ctx
                            .store
                            .set_session_workspace(&f.sid, &ws_name, &mode)
                            .and_then(|_| self.ctx.store.set_session_redact_on_push(&f.sid, redact))
                            .and_then(|_| self.ctx.store.set_session_sync_status(&f.sid, ""))
                        {
                            f.error = Some(format!("{e:#}"));
                            self.dialog = Some(Dialog::ShareSession(f));
                            return;
                        }
                        self.finish_share_sync(&f.sid, false);
                    }
                }
            }
            Dialog::Rename(mut f) => match self.ctx.store.rename_session(&f.sid, &f.title) {
                Ok(clean) => {
                    self.reload();
                    self.select_session(&f.sid);
                    if let Screen::Detail(d) = &mut self.screen
                        && d.session.id == f.sid
                    {
                        d.session.title = clean.clone();
                    }
                    self.info(format!("renamed to {clean}"));
                }
                Err(e) => {
                    f.error = Some(format!("{e:#}"));
                    self.dialog = Some(Dialog::Rename(f));
                }
            }
            Dialog::Delete(f) => {
                let res = if f.native {
                    trash::trash_native(&self.ctx.store, &self.ctx.paths, &f.sid, &f.files).map(|n| format!("trashed, {n} native file(s) moved"))
                } else {
                    self.ctx.store.set_status(&f.sid, "trashed").map(|_| "trashed (native transcripts untouched)".to_string())
                };
                match res {
                    Ok(m) => self.info(format!("{} {m}", cli::short(&f.sid))),
                    Err(e) => self.error(format!("{e:#}")),
                }
                self.reload();
            }
            Dialog::Pick(f) => {
                let seg = &f.segs[f.seg_sel.min(f.segs.len() - 1)];
                let target = &f.targets[f.sel.min(f.targets.len() - 1)];
                match self.ctx.store.attach_segment(&seg.id, &target.id) {
                    Ok(()) => self.info(format!("attached {} to {}", seg.id, cli::short(&target.id))),
                    Err(e) => self.error(format!("{e:#}")),
                }
                self.reload();
            }
            Dialog::StopAgent { sid } => self.stop_agent(&sid),
            Dialog::StopCrew { sid } => match crate::crew::engine::enqueue_user(&self.ctx.store, &sid, crate::crew::engine::Command::Stop, None) {
                Ok(_) => self.info("stopping the crew…"),
                Err(error) => self.error(format!("{error:#}")),
            },
            Dialog::Help | Dialog::QuitRunning | Dialog::Settings(_) | Dialog::Publish(_) | Dialog::Usage(_) | Dialog::CrewNew(_) => {}
        }
    }

    fn usage_key(&mut self, mut f: Box<UsageForm>, k: KeyEvent) {
        if k.code == KeyCode::Esc || k.code == KeyCode::Char('q') || self.ctx.cfg.keys.matches(KeyAction::Usage, k) {
            return;
        }
        if k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
            self.dialog = Some(Dialog::Usage(f));
            return;
        }
        let tabs = UsageTab::all(&self.ctx.cfg);
        let tab_at = |d: isize| {
            let i = tabs.iter().position(|t| *t == f.tab).unwrap_or(0) as isize;
            tabs[(i + d).rem_euclid(tabs.len() as isize) as usize]
        };
        match k.code {
            KeyCode::Right | KeyCode::Tab | KeyCode::Char('l') => f.tab = tab_at(1),
            KeyCode::Left | KeyCode::BackTab | KeyCode::Char('h') => f.tab = tab_at(-1),
            KeyCode::Char(c @ ('1'..='4')) => {
                let idx = (c as u8 - b'1') as usize;
                if let Some(&t) = tabs.get(idx) {
                    f.tab = t;
                }
            }
            KeyCode::Char('r') | KeyCode::Char('R') => {
                f.trigger_refresh(&self.ctx);
                if f.refreshing {
                    self.info("refreshing live quotas…");
                }
            }
            _ => {}
        }
        self.dialog = Some(Dialog::Usage(f));
    }

    /// The default spec of a crew role as `default` shows it.
    fn crew_default(&self, role: crate::crew::model::Role) -> crate::crew::config::RoleConfig {
        self.ctx.cfg.crew.preset("default").ok().and_then(|roles| roles.get(&role).cloned().flatten())
            .unwrap_or_else(|| crew_new::agent_defaults(&self.ctx, AgentKind::Claude))
    }

    /// Settings, Roles tab: a role default or a preset changes, `config.toml` is backed up first.
    fn roles_tab_apply(&mut self, f: &mut SettingsForm, change: impl FnOnce(&mut Self) -> anyhow::Result<String>) -> bool {
        match change(self).and_then(|message| { self.reload_config()?; Ok(message) }) {
            Ok(message) => {
                f.reload(&self.ctx, &self.cwd);
                self.info(message);
                true
            }
            Err(err) => {
                self.error(format!("{err:#}"));
                false
            }
        }
    }

    fn settings_edit_key(&mut self, f: &mut SettingsForm, edit: SettingsEdit, mut text: String, k: KeyEvent) {
        use crate::crew::config::RoleConfig;
        match k.code {
            KeyCode::Esc => {}
            KeyCode::Enter if !text.trim().is_empty() => {
                let value = text.trim().to_owned();
                let again = edit.clone();
                if self.roles_tab_apply(f, |app| {
                    let paths = app.ctx.paths.clone();
                    Ok(match edit {
                        SettingsEdit::Model(role) | SettingsEdit::Effort(role) => {
                            let mut spec: RoleConfig = app.crew_default(role);
                            if matches!(edit, SettingsEdit::Model(_)) { spec.model = value; } else { spec.effort = value; }
                            crate::config::save_crew_role_default(&paths, role, Some(&spec))?;
                            format!("{role} default: {} {} {}", spec.agent.name(), spec.model, spec.effort)
                        }
                        SettingsEdit::Rename(old) => {
                            crate::config::rename_crew_preset(&paths, &old, &value)?;
                            format!("preset {old} renamed to {value}")
                        }
                    })
                }) { return; }
                f.editing = Some((again, text));
            }
            _ => {
                text_edit(&mut text, k);
                f.editing = Some((edit, text));
            }
        }
    }

    fn settings_key(&mut self, mut f: SettingsForm, k: KeyEvent) {
        if let Some((edit, text)) = f.editing.take() {
            self.settings_edit_key(&mut f, edit, text, k);
            self.dialog = Some(Dialog::Settings(f));
            return;
        }
        if let Some(action) = f.capturing_key {
            if k.code == KeyCode::Esc {
                f.capturing_key = None;
                self.info("cancelled");
            } else if action == KeyAction::Detach && detach_spec_from_event(k).is_none() {
                self.error("detach key must be ctrl+<letter> (not c, h, i, j, m), ctrl+] or ctrl+\\");
            } else if let Some(spec) = if action == KeyAction::Detach { detach_spec_from_event(k) } else { format_key_event(k) } {
                match settings::set_keybind(&self.ctx.paths, &mut self.ctx.cfg, action, Some(&spec)) {
                    Ok(()) => {
                        f.capturing_key = None;
                        f.reload(&self.ctx, &self.cwd);
                        self.info(format!("{} bound to {spec}", action.title()));
                    }
                    Err(err) => {
                        f.capturing_key = None;
                        self.error(format!("{err:#}"));
                    }
                }
            } else {
                self.error("unsupported key (use a letter, punctuation, tab, f1-f12, or ctrl+/alt+)");
            }
            self.dialog = Some(Dialog::Settings(f));
            return;
        }
        if k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
            self.dialog = Some(Dialog::Settings(f));
            return;
        }
        if self.ctx.cfg.keys.matches(KeyAction::Settings, k) {
            return;
        }
        let n = f.entries.len();
        let tab_at = |d: isize| {
            let i = Tab::ALL.iter().position(|t| *t == f.tab).unwrap_or(0) as isize;
            Tab::ALL[(i + d).rem_euclid(Tab::ALL.len() as isize) as usize]
        };
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char(',') => return,
            KeyCode::Right | KeyCode::Tab | KeyCode::Char('l') => {
                f.tab = tab_at(1);
                f.sel = 0;
                f.reload(&self.ctx, &self.cwd);
            }
            KeyCode::Left | KeyCode::BackTab | KeyCode::Char('h') => {
                f.tab = tab_at(-1);
                f.sel = 0;
                f.reload(&self.ctx, &self.cwd);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                f.sel = (f.sel + 1).min(n.saturating_sub(1));
                f.copy = None;
                f.confirm = None;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                f.sel = f.sel.saturating_sub(1);
                f.copy = None;
                f.confirm = None;
            }
            KeyCode::Char('a' | 'm' | 'e') | KeyCode::Enter | KeyCode::Char('x' | 'r')
                if f.tab == Tab::Roles && f.entries.get(f.sel).is_some_and(|e| matches!(e.kind, settings::Kind::CrewRole(_) | settings::Kind::CrewPreset(_))) =>
            {
                let kind = f.entries[f.sel].kind.clone();
                match (kind, k.code) {
                    (settings::Kind::CrewRole(role), KeyCode::Char('a')) => {
                        let next = AgentKind::ALL[(self.crew_default(role).agent.index() + 1) % AgentKind::ALL.len()];
                        self.roles_tab_apply(&mut f, |app| {
                            let mut spec = crew_new::agent_defaults(&app.ctx, next);
                            // No default model or effort for the agent yet: the built-in crew default of it.
                            if spec.model.is_empty() || spec.effort.is_empty() {
                                let builtin = crate::crew::config::CrewConfig::default().preset("default")?.into_values().flatten()
                                    .find(|own| own.agent == next);
                                if let Some(own) = builtin {
                                    if spec.model.is_empty() { spec.model = own.model; }
                                    if spec.effort.is_empty() { spec.effort = own.effort; }
                                }
                            }
                            crate::config::save_crew_role_default(&app.ctx.paths, role, Some(&spec))?;
                            Ok(format!("{role} default: {} {} {}", spec.agent.name(), spec.model, spec.effort))
                        });
                    }
                    (settings::Kind::CrewRole(role), KeyCode::Char('m') | KeyCode::Enter) => f.editing = Some((SettingsEdit::Model(role), String::new())),
                    (settings::Kind::CrewRole(role), KeyCode::Char('e')) => f.editing = Some((SettingsEdit::Effort(role), String::new())),
                    (settings::Kind::CrewRole(role), KeyCode::Char('x')) => {
                        self.roles_tab_apply(&mut f, |app| {
                            crate::config::save_crew_role_default(&app.ctx.paths, role, None)?;
                            Ok(format!("{role} default back to the built-in one"))
                        });
                    }
                    (settings::Kind::CrewPreset(name), KeyCode::Char('r') | KeyCode::Enter) => f.editing = Some((SettingsEdit::Rename(name.clone()), name)),
                    (settings::Kind::CrewPreset(name), KeyCode::Char('x')) if f.confirm == Some(f.sel) => {
                        self.roles_tab_apply(&mut f, |app| {
                            crate::config::delete_crew_preset(&app.ctx.paths, &name)?;
                            Ok(format!("preset {name} deleted"))
                        });
                    }
                    (settings::Kind::CrewPreset(_), KeyCode::Char('x')) => f.confirm = Some(f.sel),
                    _ => self.info("a Agent · m Model · e Effort · x Reset for a default; r Rename · x Delete for a preset"),
                }
            }
            KeyCode::Enter | KeyCode::Char('e') => match f.entries.get(f.sel) {
                Some(e) if matches!(e.kind, settings::Kind::Keybind { .. }) => {
                    if let settings::Kind::Keybind { action, .. } = e.kind {
                        f.capturing_key = Some(action);
                    }
                }
                Some(e) if e.path.is_some() => {
                    self.pending = Some(Pending::Edit {
                        path: e.path.clone().unwrap(),
                        tab: f.tab,
                        sel: f.sel,
                        memory_filter: f.memory_filter,
                    });
                    return;
                }
                Some(e) if matches!(e.kind, settings::Kind::Memory { .. }) => {
                    self.info("remote team note: read-only local cache");
                }
                Some(e) if matches!(e.kind, settings::Kind::Workspace { .. }) => {
                    self.info("workspace cache: press R to sync");
                }
                Some(_) => self.error("an agent's own server: frag does not change it; y copies it for every agent"),
                None => {}
            },
            KeyCode::Char('x') | KeyCode::Backspace if f.tab == Tab::Keys => {
                if let Some(settings::Kind::Keybind { action, .. }) = f.entries.get(f.sel).map(|e| e.kind.clone()) {
                    match settings::set_keybind(&self.ctx.paths, &mut self.ctx.cfg, action, None) {
                        Ok(()) => {
                            f.reload(&self.ctx, &self.cwd);
                            self.info(format!("{} reset to default ({})", action.title(), action.default_key()));
                        }
                        Err(err) => self.error(format!("{err:#}")),
                    }
                }
            }
            KeyCode::Char('f') if f.tab == Tab::Memory => {
                f.memory_filter = f.memory_filter.next();
                f.sel = 0;
                f.reload(&self.ctx, &self.cwd);
                self.info(format!("memory filter: {}", f.memory_filter.label()));
            }
            KeyCode::Char('p') if f.tab == Tab::Memory => {
                if let Some(settings::Kind::Memory { rel_path, pinned, workspace, .. }) = f.entries.get(f.sel).map(|e| e.kind.clone()) {
                    if workspace != "personal" {
                        self.info("remote team note: read-only locally");
                    } else {
                        let sig = if pinned { "unpin" } else { "pin" };
                        match crate::memory::index::apply_feedback(&self.ctx.store, &self.ctx.paths, &self.ctx.cfg, &rel_path, sig) {
                            Ok(msg) => {
                                f.reload(&self.ctx, &self.cwd);
                                if let Some(pos) = f.entries.iter().position(|e| {
                                    matches!(&e.kind, settings::Kind::Memory { rel_path: rp, .. } if rp == &rel_path)
                                }) {
                                    f.sel = pos;
                                }
                                self.info(msg);
                            }
                            Err(err) => self.error(format!("{err:#}")),
                        }
                    }
                }
            }
            KeyCode::Char('P') if f.tab == Tab::Memory => {
                match f.entries.get(f.sel).map(|e| e.kind.clone()) {
                    Some(settings::Kind::Memory { workspace, .. }) if workspace != "personal" => {
                        self.info("remote team note: already in team workspace");
                    }
                    Some(settings::Kind::Memory { rel_path, is_episode: true, .. }) => {
                        match crate::memory::index::promote_episode(&self.ctx.store, &self.ctx.paths, &self.ctx.cfg, &rel_path) {
                            Ok(res) => {
                                f.reload(&self.ctx, &self.cwd);
                                self.info(format!("promoted to {}", res.rel_path));
                            }
                            Err(err) => self.error(format!("{err:#}")),
                        }
                    }
                    Some(settings::Kind::Memory { is_episode: false, .. }) => {
                        self.info("already in curated memory");
                    }
                    _ => {}
                }
            }
            KeyCode::Char('x') if f.tab == Tab::Memory => {
                if let Some(settings::Kind::Memory { rel_path, archived, workspace, .. }) = f.entries.get(f.sel).map(|e| e.kind.clone()) {
                    if workspace != "personal" {
                        self.info("remote team note: read-only locally");
                    } else {
                        let sig = if archived { "restore" } else { "archive" };
                        match crate::memory::index::apply_feedback(&self.ctx.store, &self.ctx.paths, &self.ctx.cfg, &rel_path, sig) {
                            Ok(msg) => {
                                f.reload(&self.ctx, &self.cwd);
                                self.info(msg);
                            }
                            Err(err) => self.error(format!("{err:#}")),
                        }
                    }
                }
            }
            KeyCode::Char('S') if f.tab == Tab::Memory => {
                if let Some(settings::Kind::Memory { rel_path, workspace, .. }) = f.entries.get(f.sel).map(|e| e.kind.clone()) {
                    if workspace != "personal" {
                        self.info("select a personal note to publish");
                    } else {
                        let workspaces: Vec<String> = self
                            .ctx
                            .cfg
                            .workspaces
                            .remote
                            .iter()
                            .filter(|w| matches!(AccessRole::parse(&w.role), Some(AccessRole::Rw | AccessRole::Admin)))
                            .map(|w| w.name.clone())
                            .collect();
                        if workspaces.is_empty() {
                            self.error("no rw team workspace configured (run `frag workspace join`)");
                        } else {
                            match crate::memory::index::read_note(&self.ctx.store, &self.ctx.paths, &self.ctx.cfg, &rel_path, false) {
                                Ok(detail) => {
                                    let title = if detail.hit.title.trim().is_empty() {
                                        rel_path.clone()
                                    } else {
                                        detail.hit.title.clone()
                                    };
                                    let mut projects = detail.projects;
                                    if let Some(p) = detail.hit.scope.strip_prefix("project:")
                                        && !projects.iter().any(|x| x.eq_ignore_ascii_case(p))
                                    {
                                        projects.push(p.to_string());
                                    }
                                    let topics_input = detail.topics.join(", ");
                                    let mut pub_form = PublishForm {
                                        title,
                                        description: detail.hit.description,
                                        body: detail.body,
                                        kind: detail.hit.kind,
                                        tags: detail.tags,
                                        projects,
                                        workspaces,
                                        ws_sel: 0,
                                        topics_input,
                                        redact: false,
                                        field: 0,
                                        scan: Gate1Status::default(),
                                        error: None,
                                        return_tab: f.tab,
                                        return_sel: f.sel,
                                        return_filter: f.memory_filter,
                                    };
                                    pub_form.recompute_scan(&self.ctx);
                                    self.dialog = Some(Dialog::Publish(pub_form));
                                    return;
                                }
                                Err(err) => self.error(format!("{err:#}")),
                            }
                        }
                    }
                }
            }
            KeyCode::Char('R') if f.tab == Tab::Memory || f.tab == Tab::Workspaces => {
                if self.ctx.cfg.workspaces.remote.is_empty() {
                    self.info("no remote workspaces configured (run `frag workspace join`)");
                } else {
                    let target = if f.tab == Tab::Workspaces {
                        f.entries.get(f.sel).and_then(|e| match &e.kind {
                            settings::Kind::Workspace { name, .. } => Some(name.as_str()),
                            _ => None,
                        })
                    } else {
                        None
                    };
                    match workspace::sync_all_workspaces(&self.ctx.store, &self.ctx.paths, &self.ctx.cfg, target) {
                        Ok(reports) => {
                            f.reload(&self.ctx, &self.cwd);
                            self.reload();
                            if reports.len() == 1 {
                                let r = &reports[0];
                                let assets = if r.assets_updated { ", assets updated" } else { "" };
                                self.info(format!(
                                    "synced {}: {} note(s), {} session(s){assets}",
                                    r.workspace, r.notes_synced, r.sessions_synced
                                ));
                            } else {
                                let notes: usize = reports.iter().map(|r| r.notes_synced).sum();
                                let sessions: usize = reports.iter().map(|r| r.sessions_synced).sum();
                                self.info(format!(
                                    "synced {} workspace(s): {notes} note(s), {sessions} session(s)",
                                    reports.len()
                                ));
                            }
                        }
                        Err(err) => self.error(format!("sync failed: {err:#}")),
                    }
                }
            }
            KeyCode::Char(c @ ('1' | '2' | '3')) => {
                let i = (c as u8 - b'1') as usize;
                let agent = AgentKind::ALL[i];
                if let Some(e) = f.entries.get(f.sel).cloned() {
                    match settings::toggle(&self.ctx.paths, &e, agent).and_then(|_| self.reload_config()) {
                        Ok(()) => {
                            f.reload(&self.ctx, &self.cwd);
                            let on = f.entries.get(f.sel).and_then(|e| e.scope).is_some_and(|s| s[i]);
                            self.info(format!("{} {} {}", e.name, if on { "on for" } else { "off for" }, agent.name()));
                        }
                        Err(err) => self.error(format!("{err:#}")),
                    }
                }
            }
            KeyCode::Char('y') => match f.entries.get(f.sel).map(|e| e.kind.clone()) {
                Some(settings::Kind::NativeMcp(agent, name)) if f.copy == Some(f.sel) => {
                    match settings::copy_native(&self.ctx.paths, agent, &name, Path::new(&self.cwd)) {
                        Ok(()) => {
                            f.reload(&self.ctx, &self.cwd);
                            self.info(format!("{name} is shared now: every agent gets it at launch (mcp.toml; its values in mcp.local.toml)"));
                        }
                        Err(err) => self.error(format!("{err:#}")),
                    }
                    f.copy = None;
                }
                // The first y asks.
                Some(settings::Kind::NativeMcp(..)) => f.copy = Some(f.sel),
                _ => self.error("y copies an agent's own MCP server; pick one in the MCP tab"),
            },
            _ => {}
        }
        self.dialog = Some(Dialog::Settings(f));
    }

    fn publish_key(&mut self, mut f: PublishForm, k: KeyEvent) {
        match k.code {
            KeyCode::Esc => {
                self.dialog = Some(Dialog::Settings(SettingsForm::with_filter(
                    &self.ctx,
                    &self.cwd,
                    f.return_tab,
                    f.return_sel,
                    f.return_filter,
                )));
                return;
            }
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Up | KeyCode::Down => {
                f.field = 1 - f.field;
            }
            KeyCode::Left if f.field == 0 => {
                if !f.workspaces.is_empty() {
                    f.ws_sel = (f.ws_sel + f.workspaces.len() - 1) % f.workspaces.len();
                    f.error = None;
                    f.recompute_scan(&self.ctx);
                }
            }
            KeyCode::Right if f.field == 0 => {
                if !f.workspaces.is_empty() {
                    f.ws_sel = (f.ws_sel + 1) % f.workspaces.len();
                    f.error = None;
                    f.recompute_scan(&self.ctx);
                }
            }
            KeyCode::Char('x') if f.field != 1 || k.modifiers.contains(KeyModifiers::CONTROL) => {
                f.redact = !f.redact;
                f.error = None;
                f.recompute_scan(&self.ctx);
            }
            KeyCode::Char('u') if f.field == 1 && k.modifiers.contains(KeyModifiers::CONTROL) => {
                f.topics_input.clear();
                f.error = None;
                f.recompute_scan(&self.ctx);
            }
            KeyCode::Backspace if f.field == 1 => {
                f.topics_input.pop();
                f.error = None;
                f.recompute_scan(&self.ctx);
            }
            KeyCode::Char(c)
                if f.field == 1
                    && !k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !c.is_control() =>
            {
                f.topics_input.push(c);
                f.error = None;
                f.recompute_scan(&self.ctx);
            }
            KeyCode::Enter => {
                let ws_name = f.selected_workspace().to_string();
                let input = f.to_input(f.redact);
                match workspace::publish_note(
                    &self.ctx.store,
                    &self.ctx.paths,
                    &self.ctx.cfg,
                    &ws_name,
                    input,
                    false,
                ) {
                    Ok(out) => {
                        let note_id = out.note.as_ref().map(|n| n.id.as_str()).unwrap_or("note");
                        self.info(format!(
                            "published {note_id} to {ws_name} (redacted={})",
                            out.redacted_count
                        ));
                        self.dialog = Some(Dialog::Settings(SettingsForm::with_filter(
                            &self.ctx,
                            &self.cwd,
                            f.return_tab,
                            f.return_sel,
                            f.return_filter,
                        )));
                        return;
                    }
                    Err(err) => {
                        f.error = Some(format!("{err:#}"));
                    }
                }
            }
            _ => {}
        }
        self.dialog = Some(Dialog::Publish(f));
    }

    /// Loads `config.toml` again and regenerates what the agents get.
    pub(super) fn reload_config(&mut self) -> Result<()> {
        self.ctx.cfg = crate::config::Config::load(&self.ctx.paths)?;
        crate::render::render(&self.ctx.paths, &self.ctx.cfg)?;
        Ok(())
    }

    /// Runs the editor on a shared-layer file (a missing MCP file starts from its template).
    fn edit(&mut self, path: &Path, tab: Tab, sel: usize, memory_filter: settings::MemoryFilter) {
        let res = (|| -> Result<bool> {
            settings::ensure_file(&self.ctx.paths, path)?;
            run_editor(path)
        })();
        match res.and_then(|ok| self.reload_config().map(|_| ok)) {
            Ok(true) => self.info(format!("saved {}", path.display())),
            Ok(false) => self.error("the editor exited with an error"),
            Err(e) => self.error(format!("{e:#}")),
        }
        self.dialog = Some(Dialog::Settings(SettingsForm::with_filter(&self.ctx, &self.cwd, tab, sel, memory_filter)));
    }

    fn refresh_active_sessions(&mut self) {
        self.active_sessions = launch::active_session_ids(&self.ctx.paths);
        self.active_sessions_checked = Instant::now();
    }

    /// Polls running agents and dialogs. Returns true while the screen animates.
    pub fn tick(&mut self) -> bool {
        let (crew_changed, completed) = self.crew_host.poll();
        if crew_changed && let Err(error) = self.notifier.observe(&self.ctx.store.conn, self.ctx.cfg.crew.notify) {
            self.error(format!("notifications: {error:#}"));
        }
        let version = self.ctx.store.conn.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
            .unwrap_or(self.crew_db_version);
        let db_changed = version != self.crew_db_version;
        self.crew_db_version = version;
        self.crew_stale |= crew_changed || db_changed;
        let due = self.crew_stale && self.crew_reloaded.elapsed() >= CREW_RELOAD;
        if due { self.crew_stale = false; self.crew_reloaded = Instant::now(); }
        let in_console = matches!(self.screen, Screen::Console(_));
        // The list is only reloaded while it can be seen; it catches up when the console closes.
        if (due && !in_console) || (!in_console && self.list_stale) {
            self.list_stale = false;
            self.reload();
        } else if due {
            self.list_stale = true;
        }
        if let Screen::Console(console) = &mut self.screen {
            console.external = !self.crew_host.contains(&console.sid) && launch::is_session_active(&self.ctx.paths, &console.sid);
            let mut problem = None;
            if due {
                if let Err(error) = console.refresh(&self.ctx) { problem = Some(format!("{error:#}")); }
                console.pending.retain(|id| {
                    use crate::crew::db;
                    match db::inbox_result(&self.ctx.store.conn, &console.sid, *id) {
                        Ok((status, _)) if matches!(status.as_str(), "pending" | "taken") => true,
                        Ok((status, reason)) if status != "applied" => {
                            problem = reason.and_then(|text| serde_json::from_str::<String>(&text).ok()).or(Some(status));
                            false
                        }
                        Err(error) => { problem = Some(format!("{error:#}")); false }
                        _ => false,
                    }
                });
            }
            if let Some(error) = problem { self.error(error); }
        }
        for (sid, result) in completed {
            if let Err(error) = result {
                self.error(format!("Crew {sid}: {error:#}"));
            }
        }
        if self.active_sessions_checked.elapsed() >= Duration::from_secs(2) {
            self.refresh_active_sessions();
        }
        if self.collect_bg() && self.quitting.is_none() {
            // The launch thread synced the session: show what it left.
            if self.workspace == "personal" {
                self.want_refresh = true;
            } else {
                self.reload();
            }
            self.reopen_detail_if_open();
        }
        self.escalate_stops();
        if let Some(q) = self.quitting {
            if (self.bg.is_empty() && !self.crew_host.is_running()) || q.force_until.is_some_and(|t| Instant::now() >= t) {
                self.quit = true;
            } else if !q.killed && q.since.elapsed() >= Duration::from_secs(3) {
                for a in &self.bg {
                    bg::kill(&a.link);
                }
                self.quitting = Some(Quitting { killed: true, ..q });
            }
            self.busy = Some(self.quit_status());
            return true;
        }
        // A new session's row exists once its agent started: show it (as [bg]).
        let mut started = false;
        for a in &mut self.bg {
            if !a.announced && a.link.state() != bg::State::Starting {
                a.announced = true;
                started = true;
                a.workspace = a.link.sid().and_then(|sid| self.ctx.store.session(&sid).ok()).map(|s| s.workspace);
            }
        }
        if started {
            self.reload();
        }
        if self.fg.is_some() {
            self.busy = self.fg_status();
            return true;
        }
        match &mut self.dialog {
            Some(Dialog::Usage(f)) => {
                f.poll();
                f.refreshing
            }
            _ => self.crew_host.is_running(),
        }
    }

    /// Releases the workspace reservation and stops hosted agents before quitting.
    pub fn shutdown(&mut self) {
        self.crew_host.shutdown(&self.ctx.store);
        self.release_workspace_open();
        // Never leave an agent behind: stop each, SIGKILL after 3 s, and give the launch threads
        // 2 s more for their exit sync. Bounded: this runs after a forced quit too.
        if !self.bg.is_empty() {
            for a in &self.bg {
                bg::stop(&a.link);
            }
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(3) && self.bg.iter().any(|a| a.link.state() != bg::State::Exited) {
                std::thread::sleep(Duration::from_millis(50));
            }
            for a in &self.bg {
                bg::kill(&a.link);
            }
            let t = Instant::now();
            let running = |a: &BgAgent| a.handle.as_ref().is_some_and(|h| !h.is_finished());
            while t.elapsed() < Duration::from_secs(2) && self.bg.iter().any(running) {
                std::thread::sleep(Duration::from_millis(50));
            }
            for mut a in self.bg.drain(..) {
                if let Some(h) = a.handle.take().filter(|h| h.is_finished()) {
                    let _ = h.join();
                }
            }
        }
    }

    fn finish_share_sync(&mut self, sid: &str, recovery: bool) {
        match workspace::sync_local_shared_session(&self.ctx.store, &self.ctx.paths, &self.ctx.cfg, sid) {
            Ok(LivePushOutcome::Pushed { snap_id, version, created }) => {
                let verb = if created { "shared" } else { "synced" };
                let suffix = if recovery { " with redact-on-push" } else { "" };
                self.info(format!("{verb} {} (v{version}){suffix}", cli::short(&snap_id)));
            }
            Ok(LivePushOutcome::UpToDate) => {
                self.info(if recovery {
                    "redact-on-push enabled; session is up to date"
                } else {
                    "session shared; up to date"
                });
            }
            Ok(LivePushOutcome::SecretBlocked { findings }) => {
                self.error(format!("secret_blocked: {}", findings.join(", ")));
            }
            Ok(LivePushOutcome::Conflict { remote_version, locked_by }) => {
                let by = locked_by.unwrap_or_else(|| "another user".into());
                self.error(format!("sync conflict at v{remote_version} (locked by @{by})"));
            }
            Ok(LivePushOutcome::SkippedPrivate) => {
                self.info("session is private");
            }
            Err(e) => {
                let prefix = if recovery { "redact-on-push enabled; sync failed" } else { "shared locally; sync failed" };
                self.error(format!("{prefix}: {e:#}"));
            }
        }
        self.reload();
    }

    fn new_pending(&self, f: &NewForm) -> Result<Pending> {
        let Some(path) = folder_path(&self.ctx.paths.home, &f.cwd) else { bail!("enter a folder") };
        let cwd = path.canonicalize().with_context(|| format!("folder {}", path.display()))?;
        if !cwd.is_dir() {
            bail!("{} is not a folder", cwd.display());
        }
        let title = f.title.trim();
        Ok(Pending::New {
            agent: f.agent,
            cwd,
            title: (!title.is_empty()).then(|| title.to_string()),
            workspace: f.workspace.clone(),
            share_mode: f.share_mode.clone(),
        })
    }

    // ---------- derived data for the UI ----------

    /// Estimated tokens of a session: dialog text, tool markers, tool I/O.
    pub fn tokens(&self, s: &SessionRow) -> (i64, i64, i64) {
        let cpt = s.chain.last().map(|a| self.ctx.cfg.agent(*a).chars_per_token).unwrap_or(3.0);
        (est_tokens(s.dialog_chars, cpt), est_tokens(s.marker_chars, cpt), est_tokens(s.io_chars, cpt))
    }
}

fn run_editor(path: &Path) -> Result<bool> {
    let ed = std::env::var("VISUAL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| std::env::var("EDITOR").ok().filter(|v| !v.trim().is_empty()))
        .unwrap_or_else(|| "vi".into());
    let mut parts = ed.split_whitespace();
    let bin = parts.next().unwrap_or("vi");
    let st = std::process::Command::new(bin).args(parts).arg(path).status().with_context(|| format!("starting {bin}"))?;
    Ok(st.success())
}

pub(super) fn text_edit(s: &mut String, k: KeyEvent) -> bool {
    match k.code {
        KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => {
            s.push(c);
            true
        }
        KeyCode::Backspace => {
            s.pop();
            true
        }
        _ => false,
    }
}

pub(super) fn nav(field: &mut usize, n: usize, k: KeyEvent) -> bool {
    match k.code {
        KeyCode::Tab | KeyCode::Down => *field = (*field + 1) % n,
        KeyCode::BackTab | KeyCode::Up => *field = (*field + n - 1) % n,
        _ => return false,
    }
    true
}

fn cycle_agent(ctx: &Ctx, current: AgentKind, step: i32) -> AgentKind {
    let count = AgentKind::ALL.len() as i32;
    (1..=count)
        .map(|n| AgentKind::ALL[(current.index() as i32 + step * n).rem_euclid(count) as usize])
        .find(|&agent| ctx.cfg.agent_enabled(agent))
        .unwrap_or(current)
}

fn highlight_snippet(text: &str, terms: &[String]) -> String {
    let flat: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let chars: Vec<char> = flat.chars().collect();
    let mut match_range: Option<(usize, usize)> = None;
    if let Some(first) = terms.first().filter(|t| !t.is_empty()) {
        let needle: Vec<char> = first.chars().collect();
        'outer: for i in 0..chars.len() {
            if i + needle.len() > chars.len() {
                break;
            }
            let mut matched = true;
            for (j, &nc) in needle.iter().enumerate() {
                if !chars[i + j].to_lowercase().eq(nc.to_lowercase()) {
                    matched = false;
                    break;
                }
            }
            if matched {
                match_range = Some((i, i + needle.len()));
                break 'outer;
            }
        }
    }
    let (m_start, m_end) = match_range.unwrap_or((0, 0));
    let win_start = m_start.saturating_sub(24);
    let win_end = (m_end + 48).min(chars.len()).max((win_start + 72).min(chars.len()));
    let mut out = String::new();
    if win_start > 0 {
        out.push('…');
    }
    for (idx, &c) in chars[win_start..win_end].iter().enumerate() {
        let abs = win_start + idx;
        if match_range.is_some() && abs == m_start {
            out.push('«');
        }
        out.push(c);
        if match_range.is_some() && abs + 1 == m_end {
            out.push('»');
        }
    }
    if win_end < chars.len() {
        out.push('…');
    }
    out
}

fn cycle_share_mode(cur: &str, step: i32) -> String {
    const MODES: [&str; 3] = ["rw", "ro", "private"];
    let i = MODES.iter().position(|&m| m == cur).unwrap_or(0) as i32;
    MODES[(i + step).rem_euclid(MODES.len() as i32) as usize].to_string()
}

fn new_key(f: &mut NewForm, k: KeyEvent, ctx: &Ctx) -> Outcome {
    f.error = None;
    if f.create {
        return match k.code {
            KeyCode::Char('y') | KeyCode::Enter => Outcome::Done,
            KeyCode::Char('n') | KeyCode::Esc => {
                f.create = false;
                Outcome::Keep
            }
            _ => Outcome::Keep,
        };
    }
    match k.code {
        KeyCode::Esc => return Outcome::Close,
        KeyCode::Enter => return Outcome::Done,
        _ => {}
    }
    let n_fields = f.field_count();
    if nav(&mut f.field, n_fields, k) {
        return Outcome::Keep;
    }
    let step = match k.code {
        KeyCode::Left => -1,
        KeyCode::Right => 1,
        _ => 0,
    };
    match f.field {
        0 if step != 0 => {
            f.agent = cycle_agent(ctx, f.agent, step);
        }
        1 => {
            text_edit(&mut f.cwd, k);
        }
        2 => {
            text_edit(&mut f.title, k);
        }
        3 if step != 0 && f.can_share => {
            f.share_mode = cycle_share_mode(&f.share_mode, step);
        }
        _ => {}
    }
    Outcome::Keep
}

fn pull_remote_key(f: &mut PullRemoteForm, k: KeyEvent, ctx: &Ctx) -> Outcome {
    f.error = None;
    if f.create {
        return match k.code {
            KeyCode::Char('y') | KeyCode::Enter => Outcome::Done,
            KeyCode::Char('n') | KeyCode::Esc => {
                f.create = false;
                Outcome::Keep
            }
            _ => Outcome::Keep,
        };
    }
    match k.code {
        KeyCode::Esc => return Outcome::Close,
        KeyCode::Enter => return Outcome::Done,
        _ => {}
    }
    if nav(&mut f.field, 2, k) {
        return Outcome::Keep;
    }
    let step = match k.code {
        KeyCode::Left => -1,
        KeyCode::Right => 1,
        _ => 0,
    };
    match f.field {
        0 if step != 0 => {
            f.agent = cycle_agent(ctx, f.agent, step);
        }
        1 => {
            text_edit(&mut f.cwd, k);
        }
        _ => {}
    }
    Outcome::Keep
}

fn divergence_key(f: &mut DivergenceForm, k: KeyEvent) -> Outcome {
    match k.code {
        KeyCode::Esc | KeyCode::Char('q') => Outcome::Close,
        KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab | KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
            f.sel = 1 - f.sel;
            f.error = None;
            Outcome::Keep
        }
        KeyCode::Enter => Outcome::Done,
        _ => Outcome::Keep,
    }
}

fn share_session_key(f: &mut ShareSessionForm, k: KeyEvent, ctx: &Ctx) -> Outcome {
    f.error = None;
    let mut recompute = false;
    let out = match &mut f.kind {
        ShareSessionMode::Recovery { sel, .. } => match k.code {
            KeyCode::Esc | KeyCode::Char('q') => Outcome::Close,
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab | KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => {
                *sel = 1 - *sel;
                Outcome::Keep
            }
            KeyCode::Enter => Outcome::Done,
            _ => Outcome::Keep,
        },
        ShareSessionMode::Share { workspaces, ws_sel, share_mode, redact, field, .. } => {
            match k.code {
                KeyCode::Esc | KeyCode::Char('q') => Outcome::Close,
                KeyCode::Enter => Outcome::Done,
                KeyCode::Char('x') => {
                    *redact = !*redact;
                    Outcome::Keep
                }
                _ if nav(field, 3, k) => Outcome::Keep,
                KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') => {
                    let step = match k.code {
                        KeyCode::Left => -1i32,
                        _ => 1i32,
                    };
                    match *field {
                        0 if !workspaces.is_empty() && k.code != KeyCode::Char(' ') => {
                            let n = workspaces.len() as i32;
                            *ws_sel = ((*ws_sel as i32 + step).rem_euclid(n)) as usize;
                            recompute = true;
                        }
                        1 if k.code != KeyCode::Char(' ') => {
                            *share_mode = if share_mode == "rw" { "ro".into() } else { "rw".into() };
                        }
                        2 => {
                            *redact = !*redact;
                        }
                        _ => {}
                    }
                    Outcome::Keep
                }
                _ => Outcome::Keep,
            }
        }
    };
    if recompute {
        f.recompute_scan(ctx);
    }
    out
}

fn rename_key(f: &mut RenameForm, k: KeyEvent) -> Outcome {
    match k.code {
        KeyCode::Esc => Outcome::Close,
        KeyCode::Enter => Outcome::Done,
        KeyCode::Char('u') if k.modifiers.contains(KeyModifiers::CONTROL) => {
            f.title.clear();
            f.error = None;
            Outcome::Keep
        }
        _ => {
            if text_edit(&mut f.title, k) {
                f.error = None;
            }
            Outcome::Keep
        }
    }
}

fn delete_key(f: &mut DeleteForm, k: KeyEvent) -> Outcome {
    match k.code {
        KeyCode::Esc => Outcome::Close,
        KeyCode::Tab => {
            f.native = !f.native;
            f.typed.clear();
            Outcome::Keep
        }
        KeyCode::Enter => {
            if !f.native || f.typed == "yes" {
                Outcome::Done
            } else {
                Outcome::Keep
            }
        }
        _ => {
            if f.native {
                text_edit(&mut f.typed, k);
            } else if k.code == KeyCode::Char('y') {
                return Outcome::Done;
            } else if k.code == KeyCode::Char('n') || k.code == KeyCode::Char('q') {
                return Outcome::Close;
            }
            Outcome::Keep
        }
    }
}

fn pick_key(f: &mut PickForm, k: KeyEvent) -> Outcome {
    let (sel, n) = match f.stage {
        PickStage::Segment => (&mut f.seg_sel, f.segs.len()),
        PickStage::Target => (&mut f.sel, f.targets.len()),
    };
    match k.code {
        KeyCode::Esc | KeyCode::Char('q') => Outcome::Close,
        KeyCode::Down | KeyCode::Char('j') => {
            *sel = (*sel + 1).min(n.saturating_sub(1));
            Outcome::Keep
        }
        KeyCode::Up | KeyCode::Char('k') => {
            *sel = sel.saturating_sub(1);
            Outcome::Keep
        }
        KeyCode::Enter => match f.stage {
            PickStage::Segment => {
                f.stage = PickStage::Target;
                Outcome::Keep
            }
            PickStage::Target => Outcome::Done,
        },
        _ => Outcome::Keep,
    }
}

/// Detach key spec for a captured key event. Legacy ctrl+] / ctrl+\ arrive from crossterm as
/// ctrl+5 / ctrl+4 (bytes 0x1d / 0x1c); the kitty protocol reports the symbols themselves.
fn detach_spec_from_event(k: KeyEvent) -> Option<String> {
    if k.modifiers != KeyModifiers::CONTROL {
        return None;
    }
    match k.code {
        KeyCode::Char('5' | ']') => Some("ctrl+]".into()),
        KeyCode::Char('4' | '\\') => Some("ctrl+\\".into()),
        KeyCode::Char(c) if c.is_ascii_alphabetic() => Some(format!("ctrl+{}", c.to_ascii_lowercase())),
        _ => None,
    }
}
