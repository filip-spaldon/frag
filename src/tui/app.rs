//! TUI state and key handling. No terminal access here, so it is testable with an in-memory store.

use crate::cli::{self, Ctx};
use crate::ingest;
use crate::launch;
use super::{crew_log::{CrewLog, NewCrew}, input::Input, theme};
use crate::open::{self, Launched, OpenPlan};
use crate::herdr::PaneAgent;
use super::open_dialog::OpenForm;
use crate::model::{AgentKind, ItemKind, est_tokens, now_ms};
use crate::store::{ItemRow, SearchHit, SegmentRow, SessionFilter, SessionRow, SharedSessionCacheRow, SideRow, Visibility};
use crate::trash;
use crate::config::{AccessRole, KeyAction, RemoteWorkspaceCfg, format_key_event};
use crate::crew::{self, db::Command};
use crate::crew::def::{COORDINATOR, CrewDef, MAX_ROLES, Mode};
use crate::settings::{self, Tab};
use crate::setup;
use super::role_form::{Ask, Field, NameForm, NewName, RoleForm};
use crate::herdr::Herdr;
use crate::host::{self, AttachEnd, DetachKey, HostInfo, HostKind, RunState};
use crate::live::{Live, Need, State};
use crate::running::{self, Place, Running};
use crate::usage::{self, AgentUsage};
use crate::sync;
use crate::workspace::{self, PublishNoteInput, PullOrResumeOutcome, ShareSessionOpts, TurnTimestamp};
use anyhow::{Context, Result};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::widgets::TableState;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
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
        TurnTimestamp::Epoch(e) => if *e < 10_000_000_000 { e.checked_mul(1000) } else { Some(*e) },
        TurnTimestamp::Iso(s) => chrono::DateTime::parse_from_rfc3339(s.trim())
            .ok()
            .map(|dt| dt.timestamp_millis()),
    }
}

fn remote_turn_kind(role: &str) -> ItemKind {
    if role.eq_ignore_ascii_case("user") {
        ItemKind::User
    } else if role.eq_ignore_ascii_case("tool") {
        ItemKind::Tool
    } else {
        ItemKind::Assistant
    }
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
                    ListRow::Remote(snap) => snap.snapshot().map_or(0, |turns| turns.len()) as i64,
                };
                let tb = match b {
                    ListRow::Local { session, .. } => session.turns,
                    ListRow::Remote(snap) => snap.snapshot().map_or(0, |turns| turns.len()) as i64,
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
fn sort_sessions(rows: &mut [SessionRow], sort: Sort, ctx: &Ctx) {
    let active = |s: &SessionRow| s.last_activity_at.unwrap_or(s.updated_at);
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

/// Something that needs the real terminal; the main loop suspends the TUI to run it.
#[derive(Clone, Debug)]
pub enum Pending {
    /// Starts the agent in a host, then attaches.
    Open(OpenPlan),
    /// The agent gets the terminal until the user comes back.
    Attach(Box<HostInfo>),
    /// Gives a crew a command, or only its process; `lost` names a command whose process went.
    Crew { session: String, command: Option<Command>, lost: Option<i64> },
    /// Starts a crew.
    NewCrew(NewCrew),
    /// Opens a shared-layer file in `$VISUAL` / `$EDITOR`, then the settings again.
    Edit { path: PathBuf, tab: Tab, sel: usize, memory_filter: settings::MemoryFilter },
}

// ---------- settings ----------

/// `,`: shared instructions, memory, workspaces, keybindings and frag's config.
pub struct SettingsForm {
    pub tab: Tab,
    pub sel: usize,
    pub entries: Vec<settings::Entry>,
    pub memory_filter: settings::MemoryFilter,
    /// When `Some`, the next key press replaces this action's keybinding.
    pub capturing_key: Option<KeyAction>,
    /// The open form of a crew role.
    pub role: Option<RoleForm>,
    /// The Crew step that waits for a yes.
    pub ask: Option<Ask>,
    /// The name being typed for a new role or crew.
    pub name: Option<NameForm>,
}

/// Live Gate 1 (`frag-privacy`) pre-flight status shown in the Publish dialog.
#[derive(Clone, Debug, Default)]
pub struct Gate1Status {
    pub clean: bool,
    pub findings_summary: Option<String>,
    pub redacted_count: usize,
    pub stripped_count: usize,
    /// The snapshot could not be built or is refused (not a Gate 1 finding); sharing is blocked.
    pub error: Option<String>,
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
    pub topics_input: Input,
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
                    error: None,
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
                    error: None,
                };
            }
        }
    }
}

impl SettingsForm {
    pub fn new(ctx: &Ctx, tab: Tab, sel: usize) -> Self {
        Self::with_filter(ctx, tab, sel, settings::MemoryFilter::default())
    }

    pub fn with_filter(ctx: &Ctx, tab: Tab, sel: usize, memory_filter: settings::MemoryFilter) -> Self {
        let mut f = SettingsForm { tab, sel, entries: Vec::new(), memory_filter, capturing_key: None, role: None, ask: None, name: None };
        f.reload(ctx);
        f
    }

    fn select(&mut self, row: impl Fn(&settings::Kind) -> bool) {
        if let Some(at) = self.entries.iter().position(|e| row(&e.kind)) {
            self.sel = at;
        }
    }

    pub(super) fn reload(&mut self, ctx: &Ctx) {
        self.entries = match self.tab {
            Tab::Memory => settings::memory_entries(&ctx.store, &ctx.paths, &ctx.cfg, self.memory_filter),
            Tab::Workspaces => settings::workspace_entries(&ctx.store, &ctx.paths, &ctx.cfg),
            _ => settings::entries(&ctx.paths, &ctx.cfg, self.tab),
        };
        self.sel = self.sel.min(self.entries.len().saturating_sub(1));
        self.capturing_key = None;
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
    /// Local stats per agent. The quotas are read from the live service when drawing.
    pub agents: Vec<AgentUsage>,
    pub started: Instant,
}

impl UsageForm {
    pub fn new(ctx: &Ctx) -> Self {
        let mut form = UsageForm { tab: UsageTab::Overview, agents: Vec::new(), started: Instant::now() };
        form.load_local(ctx);
        form
    }

    fn load_local(&mut self, ctx: &Ctx) {
        self.agents = ctx.cfg.enabled_agents().into_iter().map(|agent| usage::local_usage(&ctx.paths, &ctx.store, &ctx.cfg, agent)).collect();
    }

    /// The agents whose quota the open tab shows.
    pub fn shown(&self) -> Vec<AgentKind> {
        match self.tab {
            UsageTab::Overview => self.agents.iter().map(|a| a.agent).collect(),
            UsageTab::Agent(agent) => vec![agent],
        }
    }
}

// ---------- forms ----------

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

pub struct PullRemoteForm {
    pub ws_name: String,
    pub snap: SharedSessionCacheRow,
    pub agent: AgentKind,
    pub cwd: Input,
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
            cwd: cwd.into(),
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
        let mut opts = ShareSessionOpts {
            session: self.sid.clone(), workspace: ws_name.to_owned(), redact: false, dry_run: true,
        };
        match workspace::scan_local_snapshot_detailed(&ctx.store, &fw, &self.sid, &opts) {
            Ok(Ok(s)) => {
                *scan = Gate1Status {
                    clean: true,
                    findings_summary: None,
                    redacted_count: s.redacted_count,
                    stripped_count: s.stripped_count,
                    error: None,
                };
            }
            Ok(Err(blocked)) => {
                opts.redact = true;
                let (redacted_count, stripped_count) =
                    workspace::scan_local_snapshot(&ctx.store, &fw, &self.sid, &opts)
                        .map_or((0, 0), |s| (s.redacted_count, s.stripped_count));
                *scan = Gate1Status {
                    clean: false,
                    findings_summary: Some(blocked.join(", ")),
                    redacted_count,
                    stripped_count,
                    error: None,
                };
            }
            Err(error) => {
                *scan = Gate1Status { error: Some(format!("{error:#}")), ..Default::default() };
            }
        }
    }
}

pub struct RenameForm {
    pub sid: String,
    pub title: Input,
    pub error: Option<String>,
}

pub struct DeleteForm {
    pub sid: String,
    pub title: String,
    pub files: Vec<(AgentKind, PathBuf)>,
    pub warning: Vec<String>,
    pub native: bool,
    pub typed: Input,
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

/// The plan of `frag setup` to read, and one yes for all of it.
pub struct SetupForm {
    plan: setup::SetupPlan,
    pub lines: Vec<(setup::Mark, String)>,
    pub scroll: usize,
    /// Rows on a page and the last scroll position, as drawn.
    pub view: Cell<(usize, usize)>,
    pub error: Option<String>,
    /// Opened from Settings; `esc` leads back there.
    pub settings: bool,
}

impl SetupForm {
    fn new(ctx: &Ctx, settings: bool) -> Result<Self> {
        let agents = ctx.cfg.enabled_agents();
        let plan = setup::plan(&ctx.paths, &agents, false)?;
        let mut lines = setup::show(&ctx.paths, &plan);
        lines.extend(setup::notes(&ctx.paths, &agents).into_iter().map(|note| (setup::Mark::File, note)));
        Ok(SetupForm { plan, lines, scroll: 0, view: Cell::default(), error: None, settings })
    }

    pub fn is_empty(&self) -> bool {
        self.plan.is_empty()
    }
}

pub struct StopForm {
    pub name: String,
    pub agents: Vec<Running>,
}

pub enum Dialog {
    /// Asks before the agents of a row are stopped.
    Stop(StopForm),
    /// What works while the list closes.
    Quit(Vec<Running>),
    Open(Box<OpenForm>),
    Settings(SettingsForm),
    Setup(Box<SetupForm>),
    Publish(PublishForm),
    Usage(Box<UsageForm>),
    PullRemote(PullRemoteForm),
    Divergence(DivergenceForm),
    ShareSession(ShareSessionForm),
    Rename(RenameForm),
    Delete(DeleteForm),
    Pick(PickForm),
    Help,
    /// What a shared session sends, shown with a workspace's first one.
    ShareNotice(String),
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
    soft: bool,
    pub parts: Vec<(String, Tone)>,
    /// Right-aligned text: the time of a message.
    pub right: Option<String>,
    pub kind: LineKind,
    pub turn: i64,
}

impl DLine {
    fn new(kind: LineKind, turn: i64, parts: Vec<(String, Tone)>) -> Self {
        DLine { parts, right: None, kind, turn, soft: false }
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
    pub(super) document: std::sync::Arc<super::selection::Document>,
    pub built_width: usize,
    pub scroll: usize,
    pub jump: Option<i64>,
    pub view_h: usize,
}

fn wrapped_text(text: &str, width: usize) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    for raw in text.split_terminator('\n') {
        let line = ratatui::text::Line::raw(raw.replace('\t', "    "));
        let rows = super::ui::wrap_line(&line, width.max(8));
        let n = rows.len();
        out.extend(rows.into_iter().enumerate().map(|(i, row)| (row.to_string(), i + 1 < n)));
    }
    if out.is_empty() { out.push((String::new(), false)); }
    out
}

#[cfg(test)]
pub fn wrap_text(text: &str, width: usize) -> Vec<String> {
    wrapped_text(text, width).into_iter().map(|(row, _)| row.trim_end().to_owned()).collect()
}

fn message_rows(lines: &mut Vec<DLine>, text: &str, width: usize, turn: i64, tone: Tone) {
    for (row, soft) in wrapped_text(text, width) {
        let mut line = DLine::new(LineKind::Text, turn, vec![(format!("  {row}"), tone)]);
        line.soft = soft;
        lines.push(line);
    }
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
        message_rows(lines, &s.question, w - 2, s.turn, Tone::Bold);
        match &s.answer {
            Some(a) => {
                message_rows(lines, a, w - 2, s.turn, Tone::Plain);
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
                    message_rows(&mut lines, text, w - 2, it.turn, Tone::Plain);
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
                        let mut ls = wrapped_text(&cut, w.saturating_sub(6));
                        let more = ls.len() > 12 || out.chars().count() > 1500;
                        ls.truncate(12);
                        if more {
                            ls.push(("…(truncated)".into(), false));
                        }
                        for (l, soft) in ls {
                            let mut line = DLine::new(LineKind::Output, it.turn, vec![("    │ ".into(), gutter), (l, Tone::Plain)]);
                            line.soft = soft;
                            lines.push(line);
                        }
                    }
                }
                _ => {}
            }
        }
        side_lines(&mut lines, &mut sides, i64::MAX, w, &mut day, now);
        let mut document = super::selection::Document::default();
        for line in &lines {
            match line.kind {
                LineKind::Text => document.push(2, line.parts[0].0.strip_prefix("  ").unwrap_or(&line.parts[0].0), line.soft),
                LineKind::Output => document.push(6, &line.parts[1].0, line.soft),
                LineKind::Marker => {
                    let text: String = line.parts.iter().map(|p| p.0.as_str()).collect();
                    let body = text.trim_start_matches([' ', '▸', '▾']);
                    document.push((text.chars().count() - body.chars().count()) as isize, body, false);
                }
                _ => document.skip(),
            }
        }
        self.document = document.into();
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
    pub query: Input,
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
            query: Input::default(),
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
    Crew(Box<CrewLog>),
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

/// The row of an agent that frag has no session for yet.
/// frag can stop what its own host runs and no other window shows.
pub(super) fn pausable(r: &Running) -> bool {
    matches!(r.place, Place::Host(_)) && !r.attached
}

fn unlisted_row(r: &Running) -> SessionRow {
    let started = r.started_at.unwrap_or_else(now_ms);
    SessionRow {
        id: r.row_id(), title: r.title.clone(), cwd: r.cwd.to_string_lossy().into_owned(), origin: "frag".into(),
        status: "active".into(), created_at: started, updated_at: started, chain: vec![r.agent], last_activity_at: Some(started),
        dialog_chars: 0, marker_chars: 0, io_chars: 0, turns: 0, hidden: None, workspace: r.workspace.clone().unwrap_or_else(|| "personal".into()),
        share_mode: "private".into(), remote_snap_id: None, remote_version: 0, last_synced_item_id: 0,
        sync_status: String::new(), redact_on_push: false,
    }
}

/// What a herdr call on its own thread brought back.
pub(super) enum HerdrNews {
    Listed(i64, anyhow::Result<Vec<PaneAgent>>),
    Opened(anyhow::Result<open::Found>),
    Focused(anyhow::Result<()>),
    /// The tab of a crew.
    Crew(String, anyhow::Result<()>),
    /// herdr was told what the crew shown here does. Nobody waits for that; the next change is told again.
    Told,
}

/// frag's herdr calls: none of them holds up the screen.
struct HerdrCalls {
    tx: std::sync::mpsc::Sender<HerdrNews>,
    rx: std::sync::mpsc::Receiver<HerdrNews>,
    under_way: usize,
    listing: bool,
    asked: Instant,
    /// The last list herdr gave, and why the newest one is missing.
    tabs: running::Tabs,
    failed: Option<String>,
    /// The start that waits for herdr.
    opening: Option<open::Prepared>,
}

impl Default for HerdrCalls {
    fn default() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        HerdrCalls {
            tx, rx, under_way: 0, listing: false, asked: Instant::now(), tabs: Default::default(),
            failed: Some("herdr has not answered yet".into()), opening: None,
        }
    }
}

pub struct App {
    pub(super) mouse: super::mouse::Mouse,
    pub ctx: Ctx,
    /// Process-local active workspace (`"personal"` or a configured remote workspace name).
    pub workspace: String,
    pub view: View,
    pub filter: Filter,
    pub sort: Sort,
    pub sessions: Vec<SessionRow>,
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
    /// Live quotas and model catalogs; off until `tui::run` starts it.
    pub live: Live,
    /// The team sync; off until `tui::run` starts it.
    auto: Option<sync::Auto>,
    /// The agents of each session, the one used last first.
    pub agents: HashMap<String, Vec<AgentKind>>,
    /// Where background agents report their state; unset until `tui::run`.
    pub hosts: Option<PathBuf>,
    /// The herdr frag runs in; then agents open in its tabs. Unset until `tui::run`.
    pub herdr: Option<Herdr>,
    calls: HerdrCalls,
    /// The agents that run now.
    pub running: Vec<Running>,
    /// What the crews do, by their session.
    pub crews: HashMap<String, crew::db::State>,
    /// Sessions whose agent went while nobody looked, and whether it was done then.
    pub finished: HashMap<String, bool>,
    /// Why an agent did not stop, by the id of what runs it.
    pub stop_failed: HashMap<String, String>,
    /// Running items the user saw end or stopped; their host may still be indexing.
    ended: HashSet<String>,
    running_checked: Instant,
    indexed_at: Instant,
}

impl App {
    pub fn new(ctx: Ctx) -> Self {
        let cwd = std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        Self::with_cwd(ctx, cwd)
    }

    pub fn with_cwd(ctx: Ctx, cwd: String) -> Self {
        let msg = ctx.cfg.crew_notice().map(|text| Msg { text: text.into(), err: false });
        let mut a = App {
            mouse: Default::default(),
            ctx,
            workspace: "personal".into(),
            view: View::Active,
            filter: Filter::All,
            sort: Sort::default(),
            sessions: Vec::new(),
            list_rows: Vec::new(),
            counts: [0; 4],
            sel: 0,
            table: TableState::default(),
            screen: Screen::List,
            search_back: None,
            search: None,
            dialog: None,
            msg,
            busy: None,
            quit: false,
            pending: None,
            want_refresh: false,
            cwd,
            active_sessions: std::collections::HashSet::new(),
            active_sessions_checked: Instant::now(),
            workspace_open: None,
            live: Live::off(),
            auto: None,
            agents: HashMap::new(),
            hosts: None,
            herdr: None,
            calls: Default::default(),
            running: Vec::new(),
            crews: HashMap::new(),
            finished: HashMap::new(),
            stop_failed: HashMap::new(),
            ended: HashSet::new(),
            running_checked: Instant::now(),
            indexed_at: Instant::now(),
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

    pub fn selected_is_shared(&self) -> bool {
        self.selected()
            .is_some_and(|s| s.status != "trashed" && s.workspace != "personal" && s.share_mode != "private")
    }

    pub fn selected_can_share(&self) -> bool {
        let has_rw = self.ctx.cfg.workspaces.remote.iter().any(|w| {
            matches!(AccessRole::parse(&w.role), Some(AccessRole::Rw | AccessRole::Admin))
        });
        self.selected()
            .is_some_and(|s| s.status != "trashed" && s.share_mode == "private" && has_rw)
    }

    pub(super) fn info(&mut self, t: impl Into<String>) {
        self.msg = Some(Msg { text: t.into(), err: false });
    }

    pub(super) fn error(&mut self, t: impl Into<String>) {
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
        if let Screen::Detail(d) = &mut self.screen
            && d.remote_snap.is_none()
            && let Ok(session) = self.ctx.store.session(&d.session.id)
        {
            d.session = session;
        }
        match self.ctx.store.agents_by_use() {
            Ok(agents) => self.agents = agents,
            Err(e) => self.error(format!("{e:#}")),
        }
        let filter = |v: View| SessionFilter {
            agent: if let Filter::Agent(a) = self.filter { Some(a) } else { None },
            cwd_prefix: (self.filter == Filter::Cwd).then(|| self.cwd.clone()),
            statuses: vec![v.status().to_string()],
            visibility: v.visibility(),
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
            Ok(mut rows) => {
                // What runs stays in reach, also when the curation rules would hide it.
                if self.view == View::Active {
                    let shown: HashSet<&str> = rows.iter().map(|s| s.id.as_str()).collect();
                    let hidden = SessionFilter { visibility: Visibility::Any, ..filter(View::Active) };
                    let running: Vec<SessionRow> = self.ctx.store.list_sessions(&hidden).unwrap_or_default().into_iter()
                        .filter(|s| !shown.contains(s.id.as_str()) && self.running.iter().any(|r| r.session.as_ref() == Some(&s.id)))
                        .collect();
                    counts[0] += running.len();
                    rows.extend(running);
                }
                rows
            }
            Err(e) => {
                self.error(format!("loading sessions: {e:#}"));
                return;
            }
        };

        let mut local_rows = local_rows;
        // An agent frag has no session for yet gets a row of its own, so that it can be reached.
        if self.view == View::Active {
            let new: Vec<SessionRow> = self.running.iter()
                .filter(|r| r.session.is_none() && r.workspace.as_deref().unwrap_or("personal") == self.workspace)
                .filter(|r| match self.filter {
                    Filter::All => true,
                    Filter::Agent(agent) => r.agent == agent,
                    Filter::Cwd => r.cwd.starts_with(&self.cwd),
                })
                .map(unlisted_row)
                .collect();
            for r in &self.running {
                if r.session.is_none() {
                    self.agents.insert(r.row_id(), vec![r.agent]);
                }
            }
            counts[0] += new.len();
            local_rows.extend(new);
        }

        if self.workspace == "personal" {
            let mut rows = local_rows;
            sort_sessions(&mut rows, self.sort, &self.ctx);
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
                    SelKey::Local(id) => {
                        // A row of a new agent turns into its session.
                        let id = self.running.iter().find(|r| format!("new:{}", r.id()) == id).map_or(id, Running::row_id);
                        self.sessions.iter().position(|s| s.id == id)
                    }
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
            sort_sessions(&mut sorted_local, self.sort, &self.ctx);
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
        self.indexed_at = Instant::now();
        match trash::purge_expired(&self.ctx.store, &self.ctx.paths, &self.ctx.cfg) {
            Ok(n) if n > 0 => self.info(format!("purged {n} expired trashed session(s)")),
            Ok(_) => {}
            Err(e) => self.error(format!("trash purge failed: {e:#}")),
        }
        self.poll_running();
        self.reload();
        self.offer_share_notice();
    }

    /// Refreshes local transcripts and syncs the active remote workspace (`R` in remote workspace).
    pub fn refresh_with_workspace_sync(&mut self) {
        self.refresh();
        if self.workspace == "personal" {
            self.nudge_sync();
            return;
        }
        match workspace::sync_all_workspaces(
            &self.ctx.store,
            &self.ctx.paths,
            &self.ctx.cfg,
            Some(&self.workspace),
        ) {
            Ok(reports) => {
                let queue = sync::flush_now(&self.ctx.store, &self.ctx.paths, &self.ctx.cfg, &self.workspace);
                self.reload();
                if let Some(r) = reports.first() {
                    let assets = if r.assets_updated { ", assets updated" } else { "" };
                    let summary = format!(
                        "synced {}: {} note(s), {} session(s){assets}",
                        r.workspace, r.notes_synced, r.sessions_synced
                    );
                    match queue {
                        Ok(q) if q.stopped.is_some() => self.error(q.stopped.unwrap()),
                        Ok(q) if !q.problems.is_empty() => self.error(format!("{summary}; {}", q.problems.join("; "))),
                        Ok(_) => self.info(summary),
                        Err(e) => self.error(format!("{summary}; queue failed: {e:#}")),
                    }
                }
            }
            Err(e) => {
                let _ = sync::flush_now(&self.ctx.store, &self.ctx.paths, &self.ctx.cfg, &self.workspace);
                self.reload();
                self.error(format!("sync failed: {e:#}"));
            }
        }
    }

    /// Does what a key asked for. Only the editor and an attached agent take the terminal.
    pub fn execute(&mut self, p: Pending) {
        match p {
            Pending::Edit { path, tab, sel, memory_filter } => self.edit(&path, tab, sel, memory_filter),
            Pending::Open(plan) => self.start_agent(&plan),
            Pending::Attach(host) => self.show_agent(&host),
            Pending::Crew { session, command, lost } => self.tell_crew(session, command, lost),
            Pending::NewCrew(new) => self.new_crew(new),
        }
    }

    /// Starts the agent in a herdr tab, or in a host that is then attached.
    fn start_agent(&mut self, plan: &OpenPlan) {
        if self.calls.opening.is_some() {
            return self.error("another agent is still starting");
        }
        // Before the start: a wrong key would leave no way back.
        let prepared = DetachKey::of(&self.ctx.cfg)
            .and_then(|_| open::prepare(&self.ctx.paths, &self.ctx.store, plan, self.herdr.is_some()));
        match prepared {
            Ok(prepared) => match prepared.request.clone() {
                Some(request) => {
                    self.calls.opening = Some(prepared);
                    self.info("starting a herdr tab…");
                    self.call_herdr(move |herdr| HerdrNews::Opened(request.run(herdr)));
                }
                None => self.finish_start(prepared, None),
            },
            Err(e) => self.error(format!("{e:#}")),
        }
    }

    fn finish_start(&mut self, prepared: open::Prepared, found: Option<anyhow::Result<open::Found>>) {
        let agent = prepared.plan.agent;
        let hosts = self.hosts.clone();
        let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
        let launched = open::finish(&self.ctx.paths, &self.ctx.store, &self.ctx.cfg, prepared, found, (rows, cols), |args, cwd| {
            host::spawn(&hosts.context("there is no folder for background agents")?, args, cwd)
        });
        match launched {
            Ok(Launched::Host(host, None)) => self.pending = Some(Pending::Attach(Box::new(host))),
            Ok(Launched::Host(host, Some(why))) => {
                // The line has to be read: nothing takes the screen.
                self.refresh();
                if let Some(row) = self.running.iter().find(|r| r.id() == host.id).map(Running::row_id)
                    && let Some(i) = self.sessions.iter().position(|s| s.id == row)
                {
                    self.sel = i;
                }
                self.info(why);
            }
            Ok(Launched::Tab(tab)) => {
                self.refresh();
                self.info(format!("{} runs in a herdr tab", agent.name()));
                self.focus_tab(tab.tab);
                self.list_tabs();
            }
            Err(e) => self.error(format!("{e:#}")),
        }
    }

    // ---------- herdr ----------

    pub(super) fn call_herdr(&mut self, call: impl FnOnce(&Herdr) -> HerdrNews + Send + 'static) {
        let Some(herdr) = self.herdr.clone() else { return };
        let tx = self.calls.tx.clone();
        self.calls.under_way += 1;
        // Nobody is left to tell once the app is gone.
        std::thread::spawn(move || {
            let _ = tx.send(call(&herdr));
        });
    }

    /// Asks herdr what its panes hold.
    pub(super) fn list_tabs(&mut self) {
        if self.calls.listing || self.herdr.is_none() {
            return;
        }
        self.calls.listing = true;
        self.calls.asked = Instant::now();
        let asked_at = now_ms();
        self.call_herdr(move |herdr| HerdrNews::Listed(asked_at, herdr.agents()));
    }

    fn focus_tab(&mut self, tab: String) {
        self.call_herdr(move |herdr| HerdrNews::Focused(herdr.focus(&tab)));
    }

    fn take_herdr(&mut self) {
        while let Ok(news) = self.calls.rx.try_recv() {
            self.herdr_news(news);
        }
    }

    fn herdr_news(&mut self, news: HerdrNews) {
        self.calls.under_way -= 1;
        match news {
            HerdrNews::Listed(asked_at, list) => {
                self.calls.listing = false;
                match list {
                    Ok(list) => (self.calls.tabs, self.calls.failed) = (running::Tabs { list, asked_at }, None),
                    Err(e) => self.calls.failed = Some(format!("{e:#}")),
                }
                self.follow_running();
            }
            HerdrNews::Opened(found) => {
                if let Some(prepared) = self.calls.opening.take() {
                    self.finish_start(prepared, Some(found));
                }
            }
            HerdrNews::Focused(Err(e)) => self.error(format!("{e:#}")),
            HerdrNews::Focused(Ok(())) => {}
            HerdrNews::Crew(session, Err(e)) => {
                self.show_crew(&session, false);
                self.error(format!("no herdr tab: {e:#}"));
            }
            HerdrNews::Crew(_, Ok(())) => self.info("the crew is in its herdr tab"),
            HerdrNews::Told => {}
        }
    }

    /// Waits for every herdr call under way, as the event loop would take their news.
    #[cfg(test)]
    pub(super) fn settle(&mut self) {
        while self.calls.under_way > 0 {
            let news = self.calls.rx.recv_timeout(Duration::from_secs(60)).expect("herdr call");
            self.herdr_news(news);
        }
    }

    /// A fresh answer of herdr, waited for.
    #[cfg(test)]
    pub(super) fn herdr_answers(&mut self) {
        self.settle();
        self.list_tabs();
        self.settle();
    }

    /// The agent has the terminal until the detach key or its end; afterwards what it wrote joins
    /// the index.
    fn show_agent(&mut self, host: &HostInfo) {
        let ended = DetachKey::of(&self.ctx.cfg).and_then(|key| host::attach(host, key));
        self.came_back(host, ended);
    }

    pub(super) fn came_back(&mut self, host: &HostInfo, ended: anyhow::Result<AttachEnd>) {
        if matches!(ended, Ok(AttachEnd::Exited(..))) {
            self.forget(&host.id);
        }
        self.refresh();
        self.nudge_sync();
        let row = self.running.iter().find(|r| r.id() == host.id).map(Running::row_id).or_else(|| host.session.clone());
        if let Some(i) = self.sessions.iter().position(|s| Some(&s.id) == row.as_ref()) {
            self.sel = i;
        }
        let agent = host.agent.map_or("the program", |a| a.name());
        match ended {
            Ok(AttachEnd::Detached | AttachEnd::Exited(Some(0), _)) => {}
            Ok(AttachEnd::Replaced) => self.info(format!("another window took {agent} over")),
            // One line: the last one the agent wrote is its reason.
            Ok(AttachEnd::Exited(code, text)) => {
                let last = text.lines().rev().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
                self.error(AttachEnd::exit_message(agent, code, last).replace('\n', ": "));
            }
            Err(e) => self.error(format!("{e:#}")),
        }
    }

    // ---------- background agents ----------

    /// Asks what runs now. True when the list has to change.
    pub(super) fn poll_running(&mut self) -> bool {
        match self.ask_running() {
            Ok(changed) => changed,
            Err(e) => {
                self.error(format!("background agents: {e:#}"));
                false
            }
        }
    }

    /// `poll_running` for who must not act without an answer.
    fn ask_running(&mut self) -> anyhow::Result<bool> {
        let changed = self.update_running()?;
        match &self.calls.failed {
            Some(why) if self.herdr.is_some() => anyhow::bail!("{why}"),
            _ => Ok(changed),
        }
    }

    /// The hosts as they are now, and herdr's tabs as it last listed them.
    fn update_running(&mut self) -> anyhow::Result<bool> {
        self.running_checked = Instant::now();
        let tabs = self.herdr.is_some().then_some(&self.calls.tabs);
        let mut now = running::collect(&self.ctx.store, self.hosts.as_deref(), tabs)?;
        now.retain(|r| !self.ended.contains(r.id()));
        for gone in &self.running {
            if let Some(sid) = &gone.session
                && gone.crew.is_none()
                && !now.iter().any(|r| r.id() == gone.id())
            {
                // A host that went without saying its agent ended was stopped or lost.
                *self.finished.entry(sid.clone()).or_default() |=
                    gone.state == Some(RunState::Done) || matches!(gone.place, Place::Tab(_));
            }
        }
        for sid in now.iter().filter_map(|r| r.session.as_ref()) {
            self.finished.remove(sid);
        }
        let seen = |r: &Running| (r.row_id(), r.id().to_string(), r.state, r.attached);
        let crews = crew::db::states(&self.ctx.store.conn)?;
        let changed = !now.iter().map(seen).eq(self.running.iter().map(seen)) || crews != self.crews;
        (self.running, self.crews) = (now, crews);
        Ok(changed)
    }

    fn forget(&mut self, id: &str) {
        self.ended.insert(id.to_string());
        self.running.retain(|r| r.id() != id);
    }

    /// The agents of a row, the one the user wants to see first.
    pub(super) fn running_in(&self, row: &str) -> Vec<&Running> {
        let mut here: Vec<&Running> = self.running.iter().filter(|r| r.row_id() == row).collect();
        here.sort_by_key(|r| r.urgency());
        here
    }

    /// What the State column says about a row.
    pub(super) fn state_word(&self, row: &str) -> &'static str {
        if let Some(r) = self.running_in(row).first() {
            if self.stop_failed.contains_key(r.id()) { "stop failed" } else { r.word() }
        } else if let Some(&done) = self.finished.get(row) {
            if done { "done in the background" } else { "stopped" }
        } else if let Some(word) = self.crews.get(row).map(|&state| crew::cli::word(state, false)).filter(|word| !matches!(*word, "idle" | "done")) {
            word
        } else if self.active_sessions.contains(row) {
            "open in another window"
        } else {
            ""
        }
    }

    pub(super) fn switch_to(&mut self, place: &Place) {
        match place {
            Place::Tab(tab) => self.focus_tab(tab.tab.clone()),
            Place::Host(HostInfo { kind: HostKind::Crew, session: Some(session), .. }) => self.open_crew(session),
            Place::Host(host) => self.pending = Some(Pending::Attach(Box::new(host.clone()))),
        }
    }

    fn ask_stop(&mut self) {
        let Some(s) = self.selected() else { return };
        let (row, name) = (s.id.clone(), s.title.clone());
        self.poll_running();
        let here = self.running_in(&row);
        let agents: Vec<Running> = here.iter().filter(|r| matches!(r.place, Place::Host(_))).map(|&r| r.clone()).collect();
        if agents.is_empty() {
            let why = here.first().map_or("no agent runs here".into(), |r| format!("{} runs in a herdr tab; close it there", r.agent.name()));
            return self.info(why);
        }
        self.dialog = Some(Dialog::Stop(StopForm { name, agents }));
    }

    /// Ends what the hosts run, all at once: each may take some seconds.
    fn stop_agents(&mut self, agents: &[Running]) {
        let dir = self.hosts.clone().unwrap_or_default();
        let stopped: Vec<(String, Option<String>)> = std::thread::scope(|scope| {
            let stops: Vec<_> = agents.iter().filter_map(|r| match &r.place {
                Place::Host(host) => Some((r.id(), r.who(), scope.spawn(|| host::stop(&dir, host)))),
                Place::Tab(_) => None,
            }).collect();
            stops.into_iter().map(|(id, who, stop)| {
                let why = match stop.join() {
                    Ok(Ok(())) => None,
                    Ok(Err(e)) => Some(format!("{who} did not stop: {e:#}")),
                    Err(_) => Some(format!("{who} did not stop")),
                };
                (id.to_string(), why)
            }).collect()
        });
        let mut failed = None;
        for (id, why) in stopped {
            match why {
                // It stays in the list, with its reason.
                Some(why) => {
                    failed.get_or_insert_with(|| why.clone());
                    self.stop_failed.insert(id, why);
                }
                None => {
                    self.stop_failed.remove(&id);
                    self.forget(&id);
                }
            }
        }
        self.refresh();
        match failed {
            Some(e) => self.error(e),
            None => self.info("stopped"),
        }
    }

    /// Closes the list; what works goes on, and frag says so first.
    fn ask_quit(&mut self) {
        if self.calls.opening.is_some() {
            return self.info("still starting a herdr tab; try again in a moment");
        }
        self.poll_running();
        let mut busy: Vec<Running> = self.running.iter().filter(|r| r.busy()).cloned().collect();
        // Under the name the list has for it.
        for r in &mut busy {
            if let Some(session) = self.sessions.iter().find(|s| r.session.as_ref() == Some(&s.id)) {
                r.title = session.title.clone();
            }
        }
        match busy.is_empty() {
            true => self.quit = true,
            false => self.dialog = Some(Dialog::Quit(busy)),
        }
    }

    // ---------- keys ----------

    pub fn on_key(&mut self, k: KeyEvent) {
        if k.kind == KeyEventKind::Release {
            return;
        }
        self.mouse.clipboard.dismiss();
        if k.code == KeyCode::Esc && self.mouse.selection.clear() { return; }
        if matches!(self.mouse.selection.offset, Some((super::selection::Region::Preview, _))) {
            self.mouse.selection.offset = None;
        }
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        self.msg = None;
        if self.dialog.is_some() {
            self.dialog_key(k);
        } else if self.search.is_some() {
            self.search_key(k);
        } else if matches!(self.screen, Screen::Detail(_)) {
            self.detail_key(k);
        } else if matches!(self.screen, Screen::Crew(_)) {
            self.crew_key(k);
        } else {
            self.list_key(k);
        }
        if self.dialog.is_none() && self.pending.is_none() {
            self.release_workspace_open();
        }
    }

    pub(super) fn on_paste(&mut self, text: &str) {
        match &mut self.dialog {
            Some(Dialog::Open(form)) => {
                if let Some(input) = form.input() && input.paste(text) { form.error = None; }
            }
            Some(Dialog::Settings(SettingsForm { role: Some(form), .. })) if form.field == Field::Job => form.paste(text),
            Some(Dialog::Settings(SettingsForm { name: Some(form), .. })) => _ = form.input.paste(text.trim()),
            Some(Dialog::Publish(form)) if form.field == 1 => {
                if form.topics_input.paste(text) {
                    form.error = None;
                    form.recompute_scan(&self.ctx);
                }
            }
            Some(Dialog::PullRemote(form)) if form.field == 1 && !form.create => {
                if form.cwd.paste(text) { form.error = None; }
            }
            Some(Dialog::Rename(form)) => {
                if form.title.paste(text) { form.error = None; }
            }
            Some(Dialog::Delete(form)) if form.native => { form.typed.paste(text); }
            None => {
                self.msg = None;
                if let Some(search) = &mut self.search
                    && search.query.paste(text)
                {
                    self.run_search();
                } else if let Screen::Crew(log) = &mut self.screen {
                    log.input.paste(text);
                }
            }
            _ => {}
        }
    }

    pub(super) fn change_view(&mut self, view: View) {
        self.view = view;
        if self.sort.col == SortCol::Hidden && self.view != View::Hidden {
            self.sort = Sort::default();
        }
        self.sel = 0;
        self.reload();
    }

    fn list_key(&mut self, k: KeyEvent) {
        let n = self.list_len();
        let keys = &self.ctx.cfg.keys;
        if keys.matches(KeyAction::Quit, k) {
            self.ask_quit();
            return;
        }
        if keys.matches(KeyAction::Stop, k) {
            self.ask_stop();
            return;
        }
        // A row of a new agent is no session yet: it can only be opened and stopped.
        const NEEDS_SESSION: [KeyAction; 7] = [KeyAction::Rename, KeyAction::Share, KeyAction::Details,
            KeyAction::Archive, KeyAction::Reopen, KeyAction::Delete, KeyAction::Pick];
        if self.selected().is_some_and(|s| s.id.starts_with("new:"))
            && NEEDS_SESSION.iter().any(|&a| keys.matches(a, k))
        {
            return self.info("this agent has written nothing yet; open it or stop it");
        }
        if keys.matches(KeyAction::Help, k) {
            self.dialog = Some(Dialog::Help);
            return;
        }
        if keys.matches(KeyAction::Settings, k) {
            self.dialog = Some(Dialog::Settings(SettingsForm::new(&self.ctx, Tab::Instructions, 0)));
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
        if keys.matches(KeyAction::Rename, k) {
            self.open_rename();
            return;
        }
        if keys.matches(KeyAction::New, k) {
            self.open_dialog(None);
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
            self.change_view(self.view.next());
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
            sort_sessions(&mut rows, self.sort, &self.ctx);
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
        if self.workspace == "personal" {
            if let Some(session) = self.selected().cloned() { self.open_local_session(&session); }
            return;
        }
        let Some(row) = self.selected_list_row().cloned() else { return };
        match row {
            ListRow::Local { session, .. } => self.open_local_session(&session),
            ListRow::Remote(snap) => self.open_remote_row(&snap),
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
            "remote rw preview — press Enter on list to pull, or f to fork privately".to_string()
        } else {
            "read-only workspace role — press f to fork a private local copy".to_string()
        }
    }


    fn open_local_session(&mut self, s: &SessionRow) {
        if s.status == "trashed" {
            return self.error("session is in the trash; press r to restore it first");
        }
        self.poll_running();
        // One agent runs it: switch to that. With two, the dialog asks which.
        if let [r] = self.running_in(&s.id)[..] {
            let place = r.place.clone();
            self.finished.remove(&s.id);
            return self.switch_to(&place);
        }
        self.finished.remove(&s.id);
        // A row of a new agent that has just ended.
        if s.id.starts_with("new:") {
            return self.refresh();
        }
        if self.crews.contains_key(&s.id) && self.running_in(&s.id).is_empty() {
            return self.open_crew(&s.id);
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
                        Ok(target) => self.open_detail(&target.id, None),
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
        self.open_dialog(Some(&s.id));
    }

    fn open_remote_row(&mut self, snap: &SharedSessionCacheRow) {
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
        if s.sync_status == "secret_blocked" {
            let findings_summary = sync::blocked_reason(&self.ctx.store, &s.workspace, &s.id)
                .ok()
                .flatten()
                .filter(|r| !r.trim().is_empty())
                .or_else(|| {
                    let meta = workspace::load_workspace_state(&self.ctx.paths, &s.workspace);
                    let fw = workspace::build_firewall(&meta.extra_patterns, &self.ctx.cfg.memory.redact_patterns);
                    let home = self.ctx.paths.home.to_string_lossy();
                    workspace::build_session_turns_from_store(&self.ctx.store, &s.id)
                        .ok()
                        .and_then(|(mut title, mut summary, mut turns)| {
                            for text in [&mut title, &mut summary].into_iter().chain(turns.iter_mut().map(|t| &mut t.text)) {
                                *text = sync::shorten_home(text, &home);
                            }
                            workspace::scan_session_gate1_detailed(&fw, &title, &summary, &turns, false)
                                .ok()
                                .and_then(Result::err)
                        })
                        .filter(|findings| !findings.is_empty())
                        .map(|findings| findings.join(", "))
                });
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
            // Sharing less needs no question.
            match sync::make_private(&self.ctx.store, &s.id) {
                Ok(()) => {
                    self.nudge_sync();
                    self.reload();
                    self.info(format!("session is private; {} removes its copy", s.workspace));
                }
                Err(e) => self.error(format!("making the session private: {e:#}")),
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
        // A private session of a team goes back to that team unless the user picks another.
        let ws_sel = [&s.workspace, &self.workspace]
            .into_iter()
            .find_map(|name| workspaces.iter().position(|w| w == name))
            .unwrap_or(0);
        let mut form = ShareSessionForm {
            sid: s.id,
            title: s.title,
            workspace: workspaces[ws_sel].clone(),
            kind: ShareSessionMode::Share {
                workspaces,
                ws_sel,
                redact: false,
                field: 0,
                scan: Gate1Status::default(),
            },
            error: None,
        };
        form.recompute_scan(&self.ctx);
        self.dialog = Some(Dialog::ShareSession(form));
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

    fn open_rename(&mut self) {
        let Some(s) = self.selected() else { return };
        self.dialog = Some(Dialog::Rename(RenameForm {
            sid: s.id.clone(),
            title: s.title.as_str().into(),
            error: None,
        }));
    }

    fn open_delete(&mut self) {
        let Some(s) = self.selected() else { return };
        if s.status == "trashed" {
            return self.error("already in the trash; r restores it, the trash purges itself later");
        }
        let (id, title) = (s.id.clone(), s.title.clone());
        if let Err(e) = self.ask_running().and_then(|_| running::refuse(&self.running, &id)) {
            return self.error(format!("{e:#}"));
        }
        let files = trash::native_files(&self.ctx.store, &id).unwrap_or_default();
        let mut warning = trash::native_warning(&self.ctx.paths, &self.ctx.cfg, &id, &files);
        if self.herdr.is_none() {
            warning.extend(AgentKind::ALL.into_iter().filter_map(|agent| running::tab_warning(&self.ctx.store, &id, agent).ok().flatten()));
        }
        self.dialog = Some(Dialog::Delete(DeleteForm { sid: id, title, files, warning, native: false, typed: Input::default() }));
    }

    fn open_pick(&mut self) {
        let Some(s) = self.selected() else { return };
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
            Ok(r) if r.moved > 0 => self.info(format!("{} -> active, {} transcript file(s) restored", cli::short(&id), r.moved)),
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
                document: Default::default(),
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
        let turns = snap.snapshot().unwrap_or_default();
        let mut items = Vec::with_capacity(turns.len());
        let mut turn_no = 0i64;
        let mut dialog_chars = 0i64;
        for (idx, t) in turns.iter().enumerate() {
            let kind = remote_turn_kind(&t.role);
            if kind == ItemKind::User {
                turn_no += 1;
            }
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
                marker: (kind == ItemKind::Tool).then(|| "tool".to_string()),
                tool_input: None,
                tool_output: (kind == ItemKind::Tool).then(|| t.text.clone()),
                tool_error: None,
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
            document: Default::default(),
            built_width: 0,
            scroll: 0,
            jump,
            view_h: 20,
        }));
    }

    fn detail_key(&mut self, k: KeyEvent) {
        if k.code == KeyCode::Enter
            && let Screen::Detail(d) = &self.screen
            && d.remote_snap.is_none()
            && d.session.share_mode != "rw"
        {
            let session = d.session.clone();
            self.poll_running();
            // From the history the user chooses: a running agent is one of the rows.
            if self.running_in(&session.id).is_empty() {
                return self.open_local_session(&session);
            }
            return self.open_dialog(Some(&session.id));
        }
        if k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
            return;
        }
        if self.ctx.cfg.keys.matches(KeyAction::Share, k)
            && let Screen::Detail(d) = &self.screen
            && d.remote_snap.is_none()
        {
            let id = d.session.id.clone();
            self.select_session(&id);
            self.open_share_session();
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
    pub(super) fn select_session(&mut self, id: &str) {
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
        let q = s.query.text();
        match self
            .ctx
            .store
            .search_newest_in_workspace(q, Some(&self.workspace), SEARCH_LIMIT, self.view == View::Hidden)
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
                        let turns = row.snapshot().unwrap_or_default();
                        let mut turn_no = 0i64;
                        let mut matched_turns = 0usize;
                        for (idx, t) in turns.iter().enumerate() {
                            let kind = remote_turn_kind(&t.role);
                            if kind == ItemKind::User {
                                turn_no += 1;
                            }
                            if kind == ItemKind::Tool {
                                continue;
                            }
                            let lower = t.text.to_lowercase();
                            if terms.iter().all(|term| lower.contains(term.as_str())) {
                                matched_turns += 1;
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
            // Open the matching session.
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
            _ => { if s.query.key_line(k) { self.run_search(); } }
        }
    }

    // ---------- dialogs ----------

    fn dialog_key(&mut self, k: KeyEvent) {
        let mut d = match self.dialog.take() {
            Some(Dialog::Open(f)) => return self.open_key(f, k),
            Some(Dialog::Settings(f)) => return self.settings_key(f, k),
            Some(Dialog::Publish(f)) => return self.publish_key(f, k),
            Some(Dialog::Usage(f)) => return self.usage_key(f, k),
            Some(Dialog::Setup(f)) => return self.setup_key(f, k),
            Some(Dialog::Stop(f)) => {
                return match k.code {
                    KeyCode::Enter | KeyCode::Char('y') => self.stop_agents(&f.agents),
                    KeyCode::Esc | KeyCode::Char('n' | 'q') => {}
                    _ => self.dialog = Some(Dialog::Stop(f)),
                };
            }
            Some(Dialog::Quit(busy)) => {
                return match k.code {
                    KeyCode::Enter => self.quit = true,
                    KeyCode::Char('k') if busy.iter().any(pausable) => {
                        let pause: Vec<Running> = busy.iter().filter(|r| pausable(r)).cloned().collect();
                        self.stop_agents(&pause);
                        // One that does not stop stays on the screen.
                        self.quit = !self.msg.as_ref().is_some_and(|m| m.err);
                    }
                    KeyCode::Esc => {}
                    _ => self.dialog = Some(Dialog::Quit(busy)),
                };
            }
            Some(d) => d,
            None => return,
        };
        let out = match &mut d {
            Dialog::Open(_) | Dialog::Settings(_) | Dialog::Publish(_) | Dialog::Usage(_) | Dialog::Setup(_)
                | Dialog::Stop(_) | Dialog::Quit(_) => Outcome::Keep,
            Dialog::Help => {
                if matches!(k.code, KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('?') | KeyCode::Enter) {
                    Outcome::Close
                } else {
                    Outcome::Keep
                }
            }
            Dialog::ShareNotice(ws) => {
                if matches!(k.code, KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter) {
                    if let Err(e) = workspace::mark_share_notice_seen(&self.ctx.paths, ws) {
                        self.error(format!("{e:#}"));
                    }
                    Outcome::Close
                } else {
                    Outcome::Keep
                }
            }
            Dialog::PullRemote(f) => pull_remote_key(f, k, &self.ctx),
            Dialog::Divergence(f) => divergence_key(f, k),
            Dialog::ShareSession(f) => share_session_key(f, k, &self.ctx),
            Dialog::Rename(f) => rename_key(f, k),
            Dialog::Delete(f) => delete_key(f, k),
            Dialog::Pick(f) => pick_key(f, k),
        };
        match out {
            Outcome::Keep => self.dialog = Some(d),
            Outcome::Close => {}
            Outcome::Done => self.confirm(d),
        }
    }

    fn confirm(&mut self, d: Dialog) {
        match d {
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
                        match self.ctx.store.session(&session_id) {
                            Ok(row) => self.open_detail(&row.id, None),
                            Err(e) => self.error(format!("{e:#}")),
                        }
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
                                Ok(row) => self.open_detail(&row.id, None),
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
                        self.open_detail(&row.id, None);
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
                            self.finish_share_sync(&f.sid, &f.workspace, true);
                        } else {
                            if let Err(e) = sync::make_private(&self.ctx.store, &f.sid) {
                                f.error = Some(format!("{e:#}"));
                                self.dialog = Some(Dialog::ShareSession(f));
                                return;
                            }
                            self.nudge_sync();
                            self.reload();
                            self.info("session downgraded to private");
                        }
                    }
                    ShareSessionMode::Share { workspaces, ws_sel, redact, scan, .. } => {
                        if let Some(error) = &scan.error {
                            f.error = Some(format!("cannot share: {error}"));
                            self.dialog = Some(Dialog::ShareSession(f));
                            return;
                        }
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
                        let redact = *redact;
                        if let Err(e) = self
                            .ctx
                            .store
                            .set_session_workspace(&f.sid, &ws_name, "ro")
                            // Asked for by name: it goes even if the list hides it.
                            .and_then(|_| self.ctx.store.set_keep(&f.sid))
                            .and_then(|_| self.ctx.store.set_session_redact_on_push(&f.sid, redact))
                            .and_then(|_| self.ctx.store.set_session_sync_status(&f.sid, ""))
                        {
                            f.error = Some(format!("{e:#}"));
                            self.dialog = Some(Dialog::ShareSession(f));
                            return;
                        }
                        self.finish_share_sync(&f.sid, &ws_name, false);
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
                let res = self.ask_running().and_then(|_| {
                    if self.herdr.is_some() {
                        running::refuse_unseen(&self.ctx.store, &f.sid, self.calls.tabs.asked_at)?;
                    }
                    Ok(())
                }).and_then(|()| if f.native {
                    let tabs = self.herdr.is_some().then_some(&self.calls.tabs);
                    trash::trash_native(&self.ctx.store, &self.ctx.paths, &f.sid, &f.files,
                        || running::collect(&self.ctx.store, self.hosts.as_deref(), tabs))
                        .map(|n| format!("trashed, {n} transcript file(s) moved"))
                } else {
                    running::refuse(&self.running, &f.sid)
                        .and_then(|()| self.ctx.store.set_status(&f.sid, "trashed"))
                        .map(|_| "trashed (transcripts untouched)".to_string())
                });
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
            Dialog::Open(_) | Dialog::Help | Dialog::ShareNotice(_) | Dialog::Settings(_) | Dialog::Publish(_) | Dialog::Usage(_) | Dialog::Setup(_)
                | Dialog::Stop(_) | Dialog::Quit(_) => {}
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
                f.load_local(&self.ctx);
                if self.live.hurry_quota(&f.shown()) { self.info("refreshing live quotas…"); }
                else { self.info("quotas are asked at most every 5 minutes"); }
            }
            _ => {}
        }
        self.dialog = Some(Dialog::Usage(f));
    }

    /// Offers `frag setup` on the first start, once, when there is something to set up.
    pub fn offer_setup(&mut self) {
        if self.ctx.store.setup_offered().unwrap_or(true) {
            return;
        }
        match SetupForm::new(&self.ctx, false) {
            Ok(f) if f.is_empty() => {}
            Ok(f) => self.dialog = Some(Dialog::Setup(Box::new(f))),
            Err(e) => self.error(format!("setup: {e:#}")),
        }
    }

    fn setup_key(&mut self, mut f: Box<SetupForm>, k: KeyEvent) {
        self.mouse.selection.offset = None;
        let (page, max) = f.view.get();
        match k.code {
            KeyCode::Down | KeyCode::Char('j') => f.scroll = (f.scroll + 1).min(max),
            KeyCode::Up | KeyCode::Char('k') => f.scroll = f.scroll.saturating_sub(1),
            KeyCode::PageDown => f.scroll = (f.scroll + page).min(max),
            KeyCode::PageUp => f.scroll = f.scroll.saturating_sub(page),
            KeyCode::Home | KeyCode::Char('g') => f.scroll = 0,
            KeyCode::End | KeyCode::Char('G') => f.scroll = max,
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('n') => return self.close_setup(&f),
            // Not `enter`: on the first start the dialog comes up where `enter` opens a session.
            KeyCode::Char('y') if !f.is_empty() => match setup::apply(&self.ctx.paths, &f.plan) {
                Ok(()) => {
                    self.info(setup::done(false));
                    return self.close_setup(&f);
                }
                Err(e) => {
                    let error = format!("{e:#}. This is the plan as of now.");
                    match SetupForm::new(&self.ctx, f.settings) {
                        Ok(new) => *f = SetupForm { error: Some(error), ..new },
                        Err(e) => f.error = Some(format!("{e:#}")),
                    }
                }
            },
            _ => {}
        }
        self.dialog = Some(Dialog::Setup(f));
    }

    fn close_setup(&mut self, f: &SetupForm) {
        if f.settings {
            self.dialog = Some(Dialog::Settings(SettingsForm::new(&self.ctx, Tab::Config, 1)));
        }
        if let Err(e) = self.ctx.store.set_setup_offered() {
            self.error(format!("{e:#}"));
        }
    }

    fn settings_key(&mut self, mut f: SettingsForm, k: KeyEvent) {
        if let Some(action) = f.capturing_key {
            if k.code == KeyCode::Esc {
                f.capturing_key = None;
                self.info("cancelled");
            } else if let Some(spec) = format_key_event(k) {
                match settings::set_keybind(&self.ctx.paths, &mut self.ctx.cfg, action, Some(&spec)) {
                    Ok(()) => {
                        f.capturing_key = None;
                        f.reload(&self.ctx);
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
        if f.role.is_some() {
            self.role_key(&mut f, k);
            self.dialog = Some(Dialog::Settings(f));
            return;
        }
        if f.name.is_some() {
            self.name_key(&mut f, k);
            self.dialog = Some(Dialog::Settings(f));
            return;
        }
        if k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
            self.dialog = Some(Dialog::Settings(f));
            return;
        }
        if let Some(ask) = f.ask.take() {
            self.answer(&mut f, ask, k.code);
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
            KeyCode::Char('m') if f.tab == Tab::Crew => self.next_mode(&mut f),
            KeyCode::Char('n') if f.tab == Tab::Crew => self.name_role(&mut f),
            KeyCode::Char('c') if f.tab == Tab::Crew => self.name_copy(&mut f),
            KeyCode::Char('x') if f.tab == Tab::Crew => self.ask_removal(&mut f),
            KeyCode::Char('x') if f.tab == Tab::Workspaces => self.ask_workspace_removal(&mut f),
            KeyCode::Enter | KeyCode::Char('e') if matches!(f.entries.get(f.sel).map(|e| &e.kind), Some(settings::Kind::CrewRole { .. })) => {
                self.open_role(&mut f);
            }
            KeyCode::Char('m') if f.tab == Tab::Config => {
                let enabled = !self.ctx.cfg.frag.mouse;
                match crate::config::set_mouse(&self.ctx.paths, enabled) {
                    Ok(()) => self.ctx.cfg.frag.mouse = enabled,
                    Err(error) => self.error(format!("{error:#}")),
                }
            }
            KeyCode::Right | KeyCode::Tab | KeyCode::Char('l') => {
                f.tab = tab_at(1);
                f.sel = 0;
                f.reload(&self.ctx);
            }
            KeyCode::Left | KeyCode::BackTab | KeyCode::Char('h') => {
                f.tab = tab_at(-1);
                f.sel = 0;
                f.reload(&self.ctx);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                f.sel = (f.sel + 1).min(n.saturating_sub(1));
            }
            KeyCode::Up | KeyCode::Char('k') => {
                f.sel = f.sel.saturating_sub(1);
            }
            KeyCode::Enter | KeyCode::Char('e') => match f.entries.get(f.sel) {
                Some(e) if matches!(e.kind, settings::Kind::Keybind { .. }) => {
                    if let settings::Kind::Keybind { action, .. } = e.kind {
                        f.capturing_key = Some(action);
                    }
                }
                Some(e) if e.kind == settings::Kind::Setup => match SetupForm::new(&self.ctx, true) {
                    Ok(form) => {
                        self.dialog = Some(Dialog::Setup(Box::new(form)));
                        return;
                    }
                    Err(e) => self.error(format!("setup: {e:#}")),
                },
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
                Some(_) | None => {}
            },
            KeyCode::Char('x') | KeyCode::Backspace if f.tab == Tab::Keys => {
                if let Some(settings::Kind::Keybind { action, .. }) = f.entries.get(f.sel).map(|e| e.kind.clone()) {
                    match settings::set_keybind(&self.ctx.paths, &mut self.ctx.cfg, action, None) {
                        Ok(()) => {
                            f.reload(&self.ctx);
                            self.info(format!("{} reset to default ({})", action.title(), action.default_key()));
                        }
                        Err(err) => self.error(format!("{err:#}")),
                    }
                }
            }
            KeyCode::Char('f') if f.tab == Tab::Memory => {
                f.memory_filter = f.memory_filter.next();
                f.sel = 0;
                f.reload(&self.ctx);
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
                                f.reload(&self.ctx);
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
                                f.reload(&self.ctx);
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
                                f.reload(&self.ctx);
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
                                    let topics_input = detail.topics.join(", ").into();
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
                            let mut problems = Vec::new();
                            for r in &reports {
                                match sync::flush_now(&self.ctx.store, &self.ctx.paths, &self.ctx.cfg, &r.workspace) {
                                    Ok(q) => problems.extend(q.stopped.into_iter().chain(q.problems)),
                                    Err(err) => problems.push(format!("{}: {err:#}", r.workspace)),
                                }
                            }
                            f.reload(&self.ctx);
                            self.reload();
                            let summary = if reports.len() == 1 {
                                let r = &reports[0];
                                let assets = if r.assets_updated { ", assets updated" } else { "" };
                                format!(
                                    "synced {}: {} note(s), {} session(s){assets}",
                                    r.workspace, r.notes_synced, r.sessions_synced
                                )
                            } else {
                                let notes: usize = reports.iter().map(|r| r.notes_synced).sum();
                                let sessions: usize = reports.iter().map(|r| r.sessions_synced).sum();
                                format!(
                                    "synced {} workspace(s): {notes} note(s), {sessions} session(s)",
                                    reports.len()
                                )
                            };
                            if problems.is_empty() {
                                self.info(summary);
                            } else {
                                self.error(format!("{summary}; {}", problems.join("; ")));
                            }
                        }
                        Err(err) => self.error(format!("sync failed: {err:#}")),
                    }
                }
            }
            _ => {}
        }
        self.dialog = Some(Dialog::Settings(f));
    }

    fn next_mode(&mut self, f: &mut SettingsForm) {
        let Some(settings::Kind::Crew { crew } | settings::Kind::CrewRole { crew, .. }) = f.entries.get(f.sel).map(|e| e.kind.clone()) else { return };
        match CrewDef::load(&self.ctx.cfg, &crew) {
            Ok(def) => {
                let at = Mode::ALL.iter().position(|m| *m == def.mode).unwrap_or(0);
                match Mode::ALL[(at + 1) % Mode::ALL.len()] {
                    Mode::Bypass => f.ask = Some(Ask::Bypass(crew)),
                    mode => self.set_mode(f, &crew, mode),
                }
            }
            Err(error) => self.error(format!("{error:#}")),
        }
    }

    fn set_mode(&mut self, f: &mut SettingsForm, crew: &str, mode: Mode) {
        match self.change_crew(crew, |def| {
            def.mode = mode;
            Ok(())
        }) {
            Ok(()) => {
                f.reload(&self.ctx);
                self.info(format!("{crew}: mode {}", mode.as_str()));
            }
            Err(error) => self.error(format!("{error:#}")),
        }
    }

    /// Changes the crew as `config.toml` has it now and saves it.
    fn change_crew(&mut self, crew: &str, change: impl FnOnce(&mut CrewDef) -> Result<()>) -> Result<()> {
        self.reload_config()?;
        let mut def = CrewDef::load(&self.ctx.cfg, crew)?;
        change(&mut def)?;
        crate::config::save_crew(&self.ctx.paths, crew, &def)?;
        self.reload_config()
    }

    fn name_role(&mut self, f: &mut SettingsForm) {
        let Some(settings::Kind::Crew { crew }) = f.entries.get(f.sel).map(|e| e.kind.clone()) else { return };
        match CrewDef::load(&self.ctx.cfg, &crew) {
            Ok(def) if def.roles.len() >= MAX_ROLES => self.error(format!("a crew has at most {MAX_ROLES} roles")),
            Ok(def) => f.name = Some(NameForm::new(NewName::Role(crew), def.roles.into_keys().collect())),
            Err(error) => self.error(format!("{error:#}")),
        }
    }

    fn name_copy(&mut self, f: &mut SettingsForm) {
        let Some(settings::Kind::Crew { crew }) = f.entries.get(f.sel).map(|e| e.kind.clone()) else { return };
        match CrewDef::load(&self.ctx.cfg, &crew) {
            Ok(_) => f.name = Some(NameForm::new(NewName::Copy(crew), CrewDef::names(&self.ctx.cfg))),
            Err(error) => self.error(format!("{error:#}")),
        }
    }

    fn name_key(&mut self, f: &mut SettingsForm, k: KeyEvent) {
        let Some(mut form) = f.name.take() else { return };
        match k.code {
            KeyCode::Esc => return,
            KeyCode::Enter if form.problem().is_none() => {
                let name = form.input.text().to_string();
                match form.what {
                    NewName::Role(crew) => f.role = Some(RoleForm::added(crew, name)),
                    NewName::Copy(from) => self.copy_crew(f, &from, &name),
                }
                return;
            }
            _ => _ = form.input.key_line(k),
        }
        f.name = Some(form);
    }

    fn copy_crew(&mut self, f: &mut SettingsForm, from: &str, name: &str) {
        let copy = |app: &mut Self| -> Result<()> {
            app.reload_config()?;
            anyhow::ensure!(!CrewDef::names(&app.ctx.cfg).iter().any(|taken| taken == name), "crew '{name}' exists already");
            let def = CrewDef::load(&app.ctx.cfg, from)?;
            crate::config::save_crew(&app.ctx.paths, name, &def)?;
            app.reload_config()
        };
        match copy(self) {
            Ok(()) => {
                f.reload(&self.ctx);
                f.select(|kind| matches!(kind, settings::Kind::Crew { crew } if crew == name));
                self.info(format!("copied {from} to {name}"));
            }
            Err(error) => self.error(format!("{error:#}")),
        }
    }

    fn ask_workspace_removal(&mut self, f: &mut SettingsForm) {
        if let Some(settings::Kind::Workspace { name, .. }) = f.entries.get(f.sel).map(|e| e.kind.clone()) {
            let pending_removals = sync::pending_removals(&self.ctx.store, &name).unwrap_or(0);
            f.ask = Some(Ask::RemoveWorkspace { name, pending_removals });
        }
    }

    fn ask_removal(&mut self, f: &mut SettingsForm) {
        match f.entries.get(f.sel).map(|e| e.kind.clone()) {
            Some(settings::Kind::CrewRole { role, .. }) if role == COORDINATOR => self.error("the coordinator cannot be removed"),
            Some(settings::Kind::CrewRole { crew, role }) => f.ask = Some(Ask::RemoveRole { crew, role }),
            Some(settings::Kind::Crew { crew }) if self.ctx.cfg.crews.contains_key(&crew) => f.ask = Some(Ask::RemoveCrew(crew)),
            Some(settings::Kind::Crew { .. }) => self.info("default is the built-in crew; there is nothing to remove"),
            _ => {}
        }
    }

    /// `y` does what was asked; for Bypass `n` goes on to the next mode.
    fn answer(&mut self, f: &mut SettingsForm, ask: Ask, key: KeyCode) {
        match (ask, key) {
            (Ask::Bypass(crew), KeyCode::Char('y')) => self.set_mode(f, &crew, Mode::Bypass),
            (Ask::Bypass(crew), KeyCode::Char('n')) => self.set_mode(f, &crew, Mode::Ask),
            (Ask::RemoveRole { crew, role }, KeyCode::Char('y')) => {
                let removed = self.change_crew(&crew, |def| {
                    def.roles.remove(&role).with_context(|| format!("crew '{crew}' has no role '{role}' now"))?;
                    Ok(())
                });
                match removed {
                    Ok(()) => {
                        f.reload(&self.ctx);
                        self.info(format!("removed {role} from crew {crew}"));
                    }
                    Err(error) => self.error(format!("{error:#}")),
                }
            }
            (Ask::RemoveCrew(crew), KeyCode::Char('y')) => {
                match crate::config::remove_crew(&self.ctx.paths, &crew).and_then(|()| self.reload_config()) {
                    Ok(()) => {
                        f.reload(&self.ctx);
                        self.info(if crew == "default" {
                            "removed [crews.default]: the built-in crew is back".to_string()
                        } else {
                            format!("removed crew {crew}")
                        });
                    }
                    Err(error) => self.error(format!("{error:#}")),
                }
            }
            (Ask::RemoveWorkspace { name, .. }, KeyCode::Char('y')) => {
                match workspace::remove_workspace(&self.ctx.store, &self.ctx.paths, &self.ctx.cfg, &name)
                    .and_then(|()| self.reload_config())
                {
                    Ok(()) => {
                        if self.workspace == name {
                            self.workspace = "personal".into();
                        }
                        f.reload(&self.ctx);
                        self.reload();
                        self.info(format!("left {name}; sessions already shared stay with the team"));
                    }
                    Err(error) => self.error(format!("{error:#}")),
                }
            }
            _ => {}
        }
    }

    fn open_role(&mut self, f: &mut SettingsForm) {
        let Some(settings::Kind::CrewRole { crew, role }) = f.entries.get(f.sel).map(|e| e.kind.clone()) else { return };
        match CrewDef::load(&self.ctx.cfg, &crew) {
            Ok(mut def) => {
                if let Some(def) = def.roles.remove(&role) {
                    f.role = Some(RoleForm::new(crew, role, def));
                }
            }
            Err(error) => self.error(format!("{error:#}")),
        }
    }

    fn role_key(&mut self, f: &mut SettingsForm, k: KeyEvent) {
        let Some(mut form) = f.role.take() else { return };
        match k.code {
            KeyCode::Esc => return,
            // `alt+enter` is a line break in the job.
            KeyCode::Enter if !k.modifiers.contains(KeyModifiers::ALT) => {
                let (name, role, original) = (form.role.clone(), form.result(), form.original.clone());
                let saved = self.change_crew(&form.crew, |def| {
                    anyhow::ensure!(def.roles.get(&name) == original.as_ref(),
                        "config.toml changed this role meanwhile; esc and open it again");
                    def.roles.insert(name.clone(), role);
                    Ok(())
                });
                match saved {
                    Ok(()) => {
                        f.reload(&self.ctx);
                        f.select(|kind| matches!(kind, settings::Kind::CrewRole { crew, role } if *crew == form.crew && *role == form.role));
                        self.info(format!("saved {} of crew {}", form.role, form.crew));
                        return;
                    }
                    Err(error) => form.error = Some(format!("{}", error.root_cause())),
                }
            }
            _ => form.key(k, &self.ctx.cfg.enabled_agents(), self.live.models(form.agent())),
        }
        f.role = Some(form);
    }

    fn publish_key(&mut self, mut f: PublishForm, k: KeyEvent) {
        match k.code {
            KeyCode::Esc => {
                self.dialog = Some(Dialog::Settings(SettingsForm::with_filter(
                    &self.ctx,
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
            _ => {
                if f.field == 1 && f.topics_input.key_line(k) {
                    f.error = None;
                    f.recompute_scan(&self.ctx);
                }
            }
        }
        self.dialog = Some(Dialog::Publish(f));
    }

    /// Loads `config.toml` again.
    pub(super) fn reload_config(&mut self) -> Result<()> {
        self.ctx.cfg = crate::config::Config::load(&self.ctx.paths)?;
        Ok(())
    }

    /// Runs the editor on a frag config or memory file.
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
        self.dialog = Some(Dialog::Settings(SettingsForm::with_filter(&self.ctx, tab, sel, memory_filter)));
    }

    fn refresh_active_sessions(&mut self) {
        self.active_sessions = launch::active_session_ids(&self.ctx.paths);
        self.active_sessions_checked = Instant::now();
    }

    /// Updates active-session markers and live usage. Returns true while usage is refreshing.
    pub fn tick(&mut self) -> bool {
        if self.active_sessions_checked.elapsed() >= Duration::from_secs(2) {
            self.refresh_active_sessions();
            // Also after another dialog was in the way.
            self.offer_share_notice();
        }
        self.take_herdr();
        // herdr is asked through a program of its own: less often.
        if self.calls.asked.elapsed() >= Duration::from_secs(2) {
            self.list_tabs();
        }
        if self.running_checked.elapsed() >= Duration::from_secs(1) {
            self.follow_running();
        }
        self.tick_crew();
        self.tick_live(now_ms());
        self.take_sync_news();
        match &self.dialog {
            Some(Dialog::Usage(form)) => self.live.refreshing(&form.shown()),
            _ => self.calls.opening.is_some(),
        }
    }

    /// Keeps the list with what runs: an end, or an agent without a session yet, needs the index.
    pub(super) fn follow_running(&mut self) {
        let before: Vec<String> = self.running.iter().map(|r| r.id().to_string()).collect();
        // Nobody asked: a herdr that gives no answer is told when something is to be done.
        let Ok(changed) = self.update_running() else { return };
        let gone = before.iter().any(|id| !self.running.iter().any(|r| r.id() == id));
        let unlisted = self.running.iter().any(|r| r.session.is_none());
        if gone || (unlisted && self.indexed_at.elapsed() >= Duration::from_secs(5)) {
            self.refresh();
        } else if changed {
            self.reload();
        }
    }

    /// Tells the live service what is shown and gives the open screen its current numbers.
    pub(super) fn tick_live(&mut self, now: i64) {
        let enabled = self.ctx.cfg.enabled_agents();
        let mut need = Need::default();
        if let Some(Dialog::Usage(f)) = &self.dialog {
            need.quota.extend(f.shown());
        }
        // Agy saves its model as a label: ask for the models once to know the id.
        let agy = AgentKind::Agy;
        let label = &self.ctx.cfg.agents.agy.default_model;
        if enabled.contains(&agy) && !label.is_empty() && !crate::adapters::valid_model(label)
            && !matches!(self.live.models(agy), State::Ready(..))
        {
            need.models.push(agy);
        }
        if let Some(Dialog::Settings(SettingsForm { role: Some(form), .. })) = &self.dialog {
            need.models.push(form.agent());
        }
        need.quota.retain(|agent| enabled.contains(agent));
        self.live.tick(&self.ctx.paths, &self.ctx.cfg, &need, now);
        if let State::Ready(models, _) = self.live.models(agy) {
            self.ctx.cfg.resolve_agy_label(models);
        }
    }

    /// Releases the workspace reservation before quitting.
    pub fn shutdown(&mut self) {
        self.mouse.clipboard.shutdown();
        if let (Screen::Crew(_), Some(herdr)) = (&self.screen, &self.herdr) {
            let _ = herdr.release_crew(now_ms());
        }
        self.release_workspace_open();
    }

    /// Queues the upload; the background thread does the network.
    fn finish_share_sync(&mut self, sid: &str, ws: &str, recovery: bool) {
        match sync::want(&self.ctx.store, ws, sync::Kind::Session, sid, sync::Want::Shared) {
            Ok(()) => {
                self.nudge_sync();
                self.info(if recovery {
                    "redact-on-push enabled; uploading in the background".to_string()
                } else {
                    format!("session shared with {ws}; uploading in the background")
                });
            }
            Err(e) => self.error(format!("queueing the upload: {e:#}")),
        }
        self.reload();
        self.offer_share_notice();
    }

    /// Opens the notice of a workspace that has its first shared session.
    fn offer_share_notice(&mut self) {
        if self.dialog.is_some() {
            return;
        }
        let unseen = self.ctx.cfg.workspaces.remote.iter().map(|w| &w.name).find(|ws| {
            sync::any_shared(&self.ctx.store, ws).unwrap_or(false) && !workspace::share_notice_seen(&self.ctx.paths, ws)
        });
        self.dialog = unseen.cloned().map(Dialog::ShareNotice);
    }

    /// Starts the automatic team sync. It runs on its own thread for as long as the app.
    pub fn start_sync(&mut self) {
        self.auto = Some(sync::spawn(self.ctx.paths.clone(), sync::Scope::All));
    }

    fn nudge_sync(&self) {
        if let Some(auto) = &self.auto {
            auto.nudge();
        }
    }

    /// Takes over what the background sync changed and found.
    fn take_sync_news(&mut self) {
        while let Some(news) = self.auto.as_ref().and_then(sync::Auto::news) {
            if news.changed {
                self.reload();
                self.offer_share_notice();
            }
            if let Some(problem) = news.problems.first() {
                self.error(problem.clone());
            }
        }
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
            f.cwd.key_line(k);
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
        ShareSessionMode::Share { workspaces, ws_sel, redact, field, .. } => {
            match k.code {
                KeyCode::Esc | KeyCode::Char('q') => Outcome::Close,
                KeyCode::Enter => Outcome::Done,
                KeyCode::Char('x') => {
                    *redact = !*redact;
                    Outcome::Keep
                }
                _ if nav(field, 2, k) => Outcome::Keep,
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
                        1 => {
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
            if f.title.key_line(k) {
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
            if !f.native || f.typed.text() == "yes" {
                Outcome::Done
            } else {
                Outcome::Keep
            }
        }
        _ => {
            if f.native {
                f.typed.key_line(k);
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
