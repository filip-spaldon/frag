//! TUI state and key handling. No terminal access here, so it is testable with an in-memory store.

use crate::cli::{self, Ctx};
use crate::ingest;
use crate::launch;
use super::{crew_window::{CrewCalls, CrewWindow, NewCrew}, input::Input, theme};
use crate::open::{self, Launched, OpenPlan};
use crate::herdr::PaneAgent;
use super::open_dialog::OpenForm;
use crate::model::{AgentKind, ItemKind, est_tokens, now_ms};
use crate::store::{ItemRow, SearchHit, SegmentRow, SessionFilter, SessionRow, SharedSessionCacheRow, SideRow, Store, Visibility};
use crate::trash;
use crate::config::{AccessRole, Config, KeyAction, Paths, format_key_event};
use crate::crew;
use crate::crew::def::{COORDINATOR, CrewDef, MAX_ROLES, Mode};
use crate::settings::{self, Tab};
use crate::setup;
use super::role_form::{Ask, Field, NameForm, NewName, RoleForm};
use crate::herdr::Herdr;
use crate::herdr_app::{self, HerdrApp};
use crate::host::{self, AttachEnd, DetachKey, HostInfo, HostKind, RunState};
use crate::live::{Live, Need, State};
use crate::running::{self, Place, Running};
use crate::usage::{self, AgentUsage};
use crate::sync;
use crate::teammate;
use crate::workspace::{self, PublishNoteInput, ShareSessionOpts, TurnTimestamp};
use anyhow::{Context, Result};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::widgets::TableState;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}, mpsc::{Receiver, TryRecvError}};
use std::thread::JoinHandle;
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
    Folder,
    Prompts,
    Size,
    LastActive,
}

impl SortCol {
    const ALL: [SortCol; 7] =
        [SortCol::Session, SortCol::Hidden, SortCol::Agent, SortCol::Folder, SortCol::Prompts, SortCol::Size, SortCol::LastActive];

    pub fn title(self) -> &'static str {
        match self {
            SortCol::Session => "Session",
            SortCol::Hidden => "Hidden because",
            SortCol::Agent => "Agents",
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

/// A row in the main session list: either a local frag session or one a teammate shared.
#[derive(Clone, Debug)]
pub enum ListRow {
    Local(SessionRow),
    Remote(SharedSessionCacheRow),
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
pub fn sort_list_rows(rows: &mut [ListRow], sort: Sort, ctx: &Ctx, crews: &HashMap<String, String>, agents: &HashMap<String, Vec<AgentKind>>) {
    let active = |r: &ListRow| match r {
        ListRow::Local(session) => session.last_activity_at.unwrap_or(session.updated_at),
        ListRow::Remote(snap) => snap.updated_at,
    };
    let text = |r: &ListRow| -> String {
        match (sort.col, r) {
            (SortCol::Session, ListRow::Local(session)) => session.title.to_lowercase(),
            (SortCol::Session, ListRow::Remote(snap)) => snap.title.to_lowercase(),
            (SortCol::Hidden, ListRow::Local(session)) => theme::hidden_label(session.hidden.as_deref().unwrap_or("")).to_lowercase(),
            (SortCol::Hidden, ListRow::Remote(_)) => String::new(),
            (SortCol::Agent, ListRow::Local(session)) => agents_key(session, crews, agents),
            (SortCol::Agent, ListRow::Remote(snap)) => snap.shared_by.to_lowercase(),
            (SortCol::Folder, ListRow::Local(session)) => cli::home_rel(&ctx.paths, &session.cwd).to_lowercase(),
            (SortCol::Folder, ListRow::Remote(_)) => String::new(),
            _ => String::new(),
        }
    };
    rows.sort_by(|a, b| {
        let o = match sort.col {
            SortCol::Prompts => {
                let ta = match a {
                    ListRow::Local(session) => session.turns,
                    ListRow::Remote(snap) => snap.snapshot().map_or(0, |turns| turns.len()) as i64,
                };
                let tb = match b {
                    ListRow::Local(session) => session.turns,
                    ListRow::Remote(snap) => snap.snapshot().map_or(0, |turns| turns.len()) as i64,
                };
                ta.cmp(&tb)
            }
            SortCol::Size => {
                let sa = match a {
                    ListRow::Local(session) => cli::size_tokens(&ctx.cfg, session),
                    ListRow::Remote(_) => 0,
                };
                let sb = match b {
                    ListRow::Local(session) => cli::size_tokens(&ctx.cfg, session),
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

/// Sessions of the same agents stand together: Claude's first, one with a crew after those without.
fn agents_key(session: &SessionRow, crews: &HashMap<String, String>, agents: &HashMap<String, Vec<AgentKind>>) -> String {
    let own = agents.get(&session.id);
    let used = AgentKind::ALL.iter().filter(|agent| own.is_some_and(|own| own.contains(agent))).map(|agent| agent.index().to_string());
    used.chain(crews.contains_key(&session.id).then(|| "9".to_string())).collect()
}

/// Sorts the session list; ties keep the most recently active first.
fn sort_sessions(rows: &mut [SessionRow], sort: Sort, ctx: &Ctx, crews: &HashMap<String, String>, agents: &HashMap<String, Vec<AgentKind>>) {
    let active = |s: &SessionRow| s.last_activity_at.unwrap_or(s.updated_at);
    let text = |s: &SessionRow| -> String {
        match sort.col {
            SortCol::Session => s.title.to_lowercase(),
            SortCol::Hidden => theme::hidden_label(s.hidden.as_deref().unwrap_or("")).to_lowercase(),
            SortCol::Agent => agents_key(s, crews, agents),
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

pub(super) const STILL_REACHING: &str = "still reaching a crew; try again in a moment";
pub(super) const STILL_SENDING: &str = "still reaching the session; try again in a moment";
const STARTING: &str = "starting the agent…";

/// Something that needs the real terminal; the main loop suspends the TUI to run it.
#[derive(Clone, Debug)]
pub enum Pending {
    /// Starts the agent in a host, then attaches.
    Open(OpenPlan),
    /// The agent gets the terminal until the user comes back.
    Attach(Box<HostInfo>),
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

    fn select_role(&mut self, form: &RoleForm) {
        if form.btw { return self.select(|kind| *kind == settings::Kind::Btw); }
        if form.solo.is_some() { return self.select(|kind| matches!(kind, settings::Kind::SoloAgent { role, .. } if *role == form.role)); }
        self.select(|kind| matches!(kind, settings::Kind::CrewRole { crew, role, .. } if *crew == form.crew && *role == form.role));
    }

    pub(super) fn reload(&mut self, ctx: &Ctx) {
        self.entries = match self.tab {
            Tab::Memory => settings::memory_entries(&ctx.store, &ctx.paths, &ctx.cfg, self.memory_filter),
            Tab::Workspaces => settings::workspace_entries(&ctx.store, &ctx.paths, &ctx.cfg),
            _ => settings::entries(&ctx.paths, &ctx.cfg, self.tab),
        };
        self.sel = self.sel.min(self.entries.len().saturating_sub(1));
        // What was asked belongs to the rows before.
        (self.capturing_key, self.ask, self.name) = (None, None, None);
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
    // Sessions of `~/app/` belong to `~/app`.
    std::path::absolute(expanded).ok().map(|path| path.components().collect())
}

pub fn folder_state(home: &Path, raw: &str) -> FolderState {
    match folder_path(home, raw) {
        None => FolderState::Empty,
        Some(p) if p.is_dir() => FolderState::Exists,
        Some(p) if p.exists() => FolderState::NotDir,
        Some(_) => FolderState::Missing,
    }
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
    destinations: std::collections::BTreeMap<String, sync::Destination>,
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

    pub(crate) fn selected_destination(&self) -> Option<&sync::Destination> {
        self.destinations.get(self.selected_workspace())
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
        match workspace::scan_local_snapshot_detailed(&ctx.store, &fw, &self.sid, &ctx.paths.home, &opts) {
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
                    workspace::scan_local_snapshot(&ctx.store, &fw, &self.sid, &ctx.paths.home, &opts)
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
    pub files: Vec<trash::NativeFile>,
    pub warning: Vec<String>,
    pub native: bool,
    pub typed: Input,
    pub scroll: usize,
    /// Rows on a page and the last scroll position, as drawn.
    pub view: Cell<(usize, usize)>,
    /// All of the list was in sight.
    pub read: Cell<bool>,
}

impl DeleteForm {
    /// Some of what `enter` would move was never in sight.
    pub fn unread(&self) -> bool { !self.read.get() }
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
                    None => DLine::new(LineKind::Head, it.turn, vec![(it.author.clone().unwrap_or_else(|| "You".into()), Tone::You), (format!("  #{}", it.turn), Tone::Plain)]),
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

    /// The rule where segment `seg_id` continues the session: agent, model, effort.
    fn continued(&self, seg_id: &str, turn: i64) -> Option<DLine> {
        let g = self.segs.iter().find(|g| g.id == seg_id)?;
        let mut parts = vec![("Continued in ".to_string(), Tone::Accent), (g.agent.name().to_string(), Tone::Agent(g.agent))];
        let rest = [g.model.clone(), g.effort.clone()].into_iter().flatten();
        parts.extend(rest.map(|r| (format!(" · {r}"), Tone::Accent)));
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
    Crew(Box<CrewWindow>),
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
        share_mode: "private".into(), shared_here: false, remote_snap_id: None,
        sync_status: String::new(), redact_on_push: false, held: None,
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
    /// Which tabs have the label they were to get: the pane, the label, and whether it is there now.
    Labelled(Vec<(String, String, anyhow::Result<bool>)>),
    /// A segment went to another session, or not.
    Moved(anyhow::Result<String>),
    /// herdr-app shows an agent or a crew, called so, in its tab.
    Shown(String),
    /// It does not: this window shows it.
    Here(Box<HostInfo>),
    CrewHere(String),
}

/// How a message begins that says why the agents that run are not listed.
const NOT_LISTED: &str = "background agents: ";

/// What is said while a tab of herdr-app opens.
const OPENING: &str = "opening its tab…";
/// What is said of an agent or a crew that runs and cannot be shown now.
const READY: &str = "is ready: enter on its row opens it";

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
    /// herdr has answered, or failed to: before that nothing is wrong.
    heard: bool,
    /// What herdr-app is asked to show in a tab.
    showing: Option<String>,
    /// The label the tab of a pane was last to get, and the one frag knows it got.
    labels: HashMap<String, (Option<String>, Option<String>)>,
    /// The start that waits for herdr.
    opening: Option<open::Prepared>,
}

impl Default for HerdrCalls {
    fn default() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        HerdrCalls {
            tx, rx, under_way: 0, listing: false, asked: Instant::now(), tabs: Default::default(),
            failed: Some("herdr has not answered yet".into()), heard: false, showing: None, labels: HashMap::new(), opening: None,
        }
    }
}

struct HostStart {
    agent: AgentKind,
    result: std::sync::mpsc::Receiver<Result<Launched>>,
}

/// An agent that is being stopped, on a thread of its own: it can take a minute.
struct Stop {
    who: &'static str,
    worker: JoinHandle<Result<()>>,
}

/// What opens in a session when all that rested in it has ended.
struct AfterStop {
    ids: Vec<String>,
    /// None opens the crew.
    plan: Option<OpenPlan>,
    form: Box<OpenForm>,
}

/// What follows when the last stop is done and nothing else is open.
#[derive(Clone, Copy, PartialEq)]
enum Leave {
    /// The user has seen what goes on.
    Close,
    Ask,
}

struct PublishCall {
    cancelled: Arc<AtomicBool>,
    worker: Option<JoinHandle<Result<String>>>,
}

impl Drop for PublishCall {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// How the key or click that is handled now came.
#[derive(Clone, Copy)]
pub(super) struct Press {
    /// No other key came with it: it is no part of a text.
    pub alone: bool,
    /// It is no older than this. None: it has just come.
    pub since: Option<Instant>,
}

pub struct App {
    pub(super) mouse: super::mouse::Mouse,
    pub(super) press: Press,
    pub ctx: Ctx,
    /// Process-local active workspace (`"personal"` or a configured remote workspace name).
    pub workspace: String,
    pub view: View,
    pub filter: Filter,
    pub sort: Sort,
    pub sessions: Vec<SessionRow>,
    /// Unified rows for the current view/workspace (`Local` + theirs `Remote` in remote workspaces).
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
    pub cwd: String,
    /// Sessions currently open in any live frag window on this machine (OS `flock`).
    pub active_sessions: std::collections::HashSet<String>,
    active_sessions_checked: Instant,
    /// Live quotas and model catalogs; off until `tui::run` starts it.
    pub live: Live,
    /// The team sync; off until `tui::run` starts it.
    auto: Option<sync::Auto>,
    publishing: Option<PublishCall>,
    /// The agents of each session, the one used last first.
    pub agents: HashMap<String, Vec<AgentKind>>,
    /// Where background agents report their state; unset until `tui::run`.
    pub hosts: Option<PathBuf>,
    /// The herdr frag runs in; then agents open in its tabs. Unset until `tui::run`.
    pub herdr: Option<Herdr>,
    /// The herdr-app frag runs in; then its tabs show the agents. Unset until `tui::run`.
    pub herdr_app: Option<HerdrApp>,
    /// The title and the state this window gave its terminal in herdr-app.
    told: Option<(String, Option<RunState>)>,
    calls: HerdrCalls,
    host_start: Option<HostStart>,
    /// What the open dialog waits for.
    pub(super) reading: Option<super::open_dialog::Reading>,
    pub(super) branch: Option<super::open_dialog::BranchOf>,
    /// The folders for the list of a new session, first without their branches.
    pub(super) recents: Option<std::sync::mpsc::Receiver<Vec<super::folder_names::Recent>>>,
    pub(super) indexing: Option<Indexing>,
    /// The agents that run now.
    pub running: Vec<Running>,
    /// What the crews do, by their session.
    pub crews: HashMap<String, crew::db::State>,
    pub(super) crew_names: HashMap<String, String>,
    /// The sessions of frag's own window that are Solo. They are no crews.
    pub(super) solos: HashSet<String>,
    /// The sessions that have been a crew and Solo.
    turned: HashSet<String>,
    pub(super) crew_calls: CrewCalls,
    /// Sessions whose agent went while nobody looked, and whether it was done then.
    pub finished: HashMap<String, bool>,
    /// What is being stopped, by the id of what runs it.
    stops: HashMap<String, Stop>,
    /// The stops that turning crews off waits for.
    pub(super) crews_off: Vec<String>,
    leaving: Option<Leave>,
    after_stop: Option<AfterStop>,
    /// The dialog behind the agent that starts now. It comes back when the start fails.
    pub(super) opened_from: Option<Box<OpenForm>>,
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
            press: Press { alone: true, since: None },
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
            cwd,
            active_sessions: std::collections::HashSet::new(),
            active_sessions_checked: Instant::now(),
            live: Live::off(),
            auto: None,
            publishing: None,
            agents: HashMap::new(),
            hosts: None,
            herdr: None,
            herdr_app: None,
            told: None,
            calls: Default::default(),
            host_start: None,
            reading: None,
            branch: None,
            recents: None,
            indexing: None,
            running: Vec::new(),
            crews: HashMap::new(),
            crew_names: HashMap::new(),
            solos: HashSet::new(),
            turned: HashSet::new(),
            crew_calls: CrewCalls::default(),
            finished: HashMap::new(),
            stops: HashMap::new(),
            crews_off: Vec::new(),
            leaving: None,
            after_stop: None,
            opened_from: None,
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
            .is_some_and(|s| s.status != "trashed" && s.workspace != "personal" && !s.stays_here())
    }

    pub fn selected_can_share(&self) -> bool {
        let has_rw = self.ctx.cfg.workspaces.remote.iter().any(|w| {
            matches!(AccessRole::parse(&w.role), Some(AccessRole::Rw | AccessRole::Admin))
        });
        self.selected()
            .is_some_and(|s| s.status != "trashed" && s.stays_here() && has_rw)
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
                Some(ListRow::Local(session)) => Some(session),
                _ => None,
            }
        }
    }

    /// Where a session of this machine stands in the list on the screen.
    fn row_of(&self, id: &str) -> Option<usize> {
        if self.workspace == "personal" { return self.sessions.iter().position(|s| s.id == id); }
        self.list_rows.iter().position(|row| matches!(row, ListRow::Local(session) if session.id == id))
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
                Some(ListRow::Local(session)) => Some(SelKey::Local(session.id.clone())),
                Some(ListRow::Remote(snap)) => Some(SelKey::Remote(snap.id.clone())),
                None => None,
            }
        };
        // A row of a new agent turns into its session.
        let keep = keep.map(|key| match key {
            SelKey::Local(id) => SelKey::Local(self.running.iter().find(|r| format!("new:{}", r.id()) == id).map(Running::row_id)
                .or_else(|| self.ctx.store.resolve_session(&id).ok()).unwrap_or(id)),
            other => other,
        });

        self.refresh_active_sessions();
        if let Screen::Detail(d) = &mut self.screen
            && d.remote_snap.is_none()
            // It may have been joined with another one.
            && let Ok(session) = self.ctx.store.resolve_session(&d.session.id).and_then(|id| self.ctx.store.session(&id))
        {
            // An agent or a crew has written since.
            let seen = |s: &SessionRow| (s.id.clone(), s.updated_at, s.last_activity_at, s.turns);
            if seen(&d.session) != seen(&session)
                && let (Ok(segs), Ok(items), Ok(sides)) = (self.ctx.store.session_segments(&session.id),
                    self.ctx.store.session_items(&session.id, d.show_tools), self.ctx.store.side_questions(&session.id))
            {
                (d.segs, d.items, d.sides) = (segs, items, sides);
                d.lines.clear();
            }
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
                // What runs stays in reach, also when the curation rules would hide it: it counts as active.
                let hidden = SessionFilter { visibility: Visibility::Hidden, ..filter(View::Active) };
                let running: Vec<SessionRow> = self.ctx.store.list_sessions(&hidden).unwrap_or_default().into_iter()
                    .filter(|s| self.running.iter().any(|r| r.session.as_ref() == Some(&s.id))).collect();
                counts[0] += running.len();
                counts[2] = counts[2].saturating_sub(running.len());
                match self.view {
                    View::Active => rows.extend(running),
                    View::Hidden => rows.retain(|s| running.iter().all(|r| r.id != s.id)),
                    _ => {}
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
        {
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
            if self.view == View::Active { local_rows.extend(new); }
        }

        if self.workspace == "personal" {
            let mut rows = local_rows;
            sort_sessions(&mut rows, self.sort, &self.ctx, &self.crew_names, &self.agents);
            self.list_rows = rows
                .iter()
                .cloned()
                .map(ListRow::Local)
                .collect();
            self.sessions = rows;
            self.counts = counts;
            self.sel = keep
                .and_then(|k| match k {
                    SelKey::Local(id) => self.row_of(&id),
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
            let theirs: Vec<SharedSessionCacheRow> = if self.filter == Filter::All {
                remote_cache
                    .into_iter()
                    .filter(|r| !linked_snaps.contains(&r.id))
                    .collect()
            } else {
                Vec::new()
            };
            counts[0] += theirs.len();

            let mut list_rows: Vec<ListRow> = local_rows
                .iter()
                .cloned()
                .map(ListRow::Local)
                .collect();
            if self.view == View::Active && self.filter == Filter::All {
                list_rows.extend(theirs.into_iter().map(ListRow::Remote));
            }
            sort_list_rows(&mut list_rows, self.sort, &self.ctx, &self.crew_names, &self.agents);
            let mut sorted_local = local_rows;
            sort_sessions(&mut sorted_local, self.sort, &self.ctx, &self.crew_names, &self.agents);
            self.sessions = sorted_local;
            self.list_rows = list_rows;
            self.counts = counts;
            self.sel = keep
                .and_then(|k| match k {
                    SelKey::Local(id) => self.row_of(&id),
                    SelKey::Remote(id) => self.list_rows.iter().position(|r| matches!(r, ListRow::Remote(s) if s.id == id)),
                })
                .unwrap_or(self.sel);
            self.sel = self.sel.min(self.list_rows.len().saturating_sub(1));
        }
    }

    /// Incremental ingest and trash purge, without touching the terminal. All waits for it: only before the window is there.
    pub fn refresh(&mut self) {
        let done = index(&self.ctx.store, &self.ctx.paths, &self.ctx.cfg);
        self.indexed(done);
    }

    /// The same on a thread and a connection of its own. What runs shows at once, what was indexed once it is done.
    /// One runs at a time: what is asked meanwhile follows it, as it can have been past the file that changed.
    pub(super) fn refresh_behind(&mut self) {
        #[cfg(test)]
        if self.ctx.store.conn.path().is_none_or(str::is_empty) {
            // No other thread can see such a database.
            return self.refresh();
        }
        self.poll_running();
        self.reload();
        if let Some(indexing) = &mut self.indexing {
            indexing.again = true;
            return;
        }
        let (paths, cfg, (tx, done)) = (self.ctx.paths.clone(), self.ctx.cfg.clone(), std::sync::mpsc::channel());
        std::thread::spawn(move || {
            let _ = tx.send(match crate::store::Store::open(&paths.db) {
                Ok(store) => index(&store, &paths, &cfg),
                Err(e) => (Err(e), Ok(0)),
            });
        });
        self.indexing = Some(Indexing { done, again: false, sync: None, nudge: false });
    }

    fn take_index(&mut self) {
        let Some(indexing) = &self.indexing else { return };
        let done = match indexing.done.try_recv() {
            Ok(done) => done,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => (Err(anyhow::anyhow!("it ended without an answer")), Ok(0)),
        };
        let Some(Indexing { again, sync, nudge, .. }) = self.indexing.take() else { return };
        if !again && self.msg.as_ref().is_some_and(|msg| msg.text == INDEXES) { self.msg = None; }
        self.indexed(done);
        if again {
            self.refresh_behind();
            if let Some(indexing) = &mut self.indexing { (indexing.sync, indexing.nudge) = (sync, nudge); }
            return;
        }
        if nudge { self.nudge_sync(); }
        if sync.is_some() { self.request_sync(sync); }
    }

    /// The team sync reads what the index has: it waits for one that runs.
    fn nudge_after_index(&mut self) {
        match &mut self.indexing {
            Some(indexing) => indexing.nudge = true,
            None => self.nudge_sync(),
        }
    }

    fn indexed(&mut self, (index, purged): Indexed) {
        match index {
            Ok(r) => {
                self.ctx.cfg.apply_last_used(&self.ctx.store, &self.ctx.paths);
                if let Some(e) = r.errors.first() {
                    self.error(format!("index: {} error(s), first: {e}", r.errors.len()));
                }
            }
            Err(e) => self.error(format!("index failed: {e:#}")),
        }
        self.indexed_at = Instant::now();
        match purged {
            Ok(n) if n > 0 => self.info(format!("purged {n} expired trashed session(s)")),
            Ok(_) => {}
            Err(e) => self.error(format!("trash purge failed: {e:#}")),
        }
        self.poll_running();
        self.reload();
        self.offer_share_notice();
    }

    /// Refreshes local transcripts and then syncs the remote workspace that is shown (`R`).
    pub fn refresh_with_workspace_sync(&mut self) {
        self.info(INDEXES);
        self.refresh_behind();
        self.nudge_after_index();
        let sync = (self.workspace != "personal").then(|| self.workspace.clone());
        if let Some(indexing) = &mut self.indexing {
            if sync.is_some() { indexing.sync = sync; }
            return;
        }
        if self.msg.as_ref().is_some_and(|msg| msg.text == INDEXES) { self.msg = None; }
        if sync.is_some() { self.request_sync(sync); }
    }

    /// Does what a key asked for. Only the editor and an attached agent take the terminal.
    pub fn execute(&mut self, p: Pending) {
        match p {
            Pending::Edit { path, tab, sel, memory_filter } => self.edit(&path, tab, sel, memory_filter),
            Pending::Open(plan) => self.start_agent(&plan),
            Pending::Attach(host) => self.show_agent(&host),
            Pending::NewCrew(new) => self.new_crew(new),
        }
    }

    /// Starts the agent in a herdr tab, or in a host that is then attached.
    fn start_agent(&mut self, plan: &OpenPlan) {
        if self.hosts.is_none() && self.herdr.is_none() {
            return self.not_started("there is no folder for background agents".into());
        }
        let hosts = self.hosts.clone();
        self.start_agent_with(plan, move |args, cwd| {
            host::spawn(&hosts.context("there is no folder for background agents")?, args, cwd)
        });
    }

    pub(super) fn start_agent_with(&mut self, plan: &OpenPlan,
        spawn: impl FnOnce(&[std::ffi::OsString], &Path) -> Result<HostInfo> + Send + 'static) {
        if self.calls.opening.is_some() || self.host_start.is_some() {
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
                None => self.finish_start_with(prepared, None, spawn),
            },
            Err(e) => self.not_started(format!("{e:#}")),
        }
    }

    fn not_started(&mut self, why: String) {
        self.error(why.clone());
        if let Some(form) = self.opened_from.take() { self.bring_back(form, why); }
    }

    fn finish_start(&mut self, prepared: open::Prepared, found: Option<anyhow::Result<open::Found>>) {
        let hosts = self.hosts.clone();
        self.finish_start_with(prepared, found, move |args, cwd| {
            host::spawn(&hosts.context("there is no folder for background agents")?, args, cwd)
        });
    }

    fn finish_start_with(&mut self, prepared: open::Prepared, found: Option<Result<open::Found>>,
        spawn: impl FnOnce(&[std::ffi::OsString], &Path) -> Result<HostInfo> + Send + 'static) {
        let agent = prepared.plan.agent;
        let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
        let size = (rows, cols);
        if found.is_none() || matches!(found, Some(Ok(open::Found::Started(crate::herdr::Started::Nothing(_))))) {
            let paths = self.ctx.paths.clone();
            let cfg = self.ctx.cfg.clone();
            let (done, result) = std::sync::mpsc::channel();
            self.host_start = Some(HostStart { agent, result });
            self.info(STARTING);
            std::thread::spawn(move || {
                let launched = crate::store::Store::open(&paths.db)
                    .and_then(|store| open::finish(&paths, &store, &cfg, prepared, found, size, spawn));
                let _ = done.send(launched);
            });
        } else {
            let launched = open::finish(&self.ctx.paths, &self.ctx.store, &self.ctx.cfg, prepared, found, size, spawn);
            self.agent_started(agent, launched);
        }
    }

    fn take_host_start(&mut self) {
        use std::sync::mpsc::TryRecvError;

        let Some(start) = &self.host_start else { return };
        if self.pending.is_some() {
            return;
        }
        let launched = match start.result.try_recv() {
            Ok(launched) => launched,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(anyhow::anyhow!("the agent start ended without an answer")),
        };
        let agent = start.agent;
        self.host_start = None;
        self.agent_started(agent, launched);
    }

    pub(super) fn agent_started(&mut self, agent: AgentKind, launched: Result<Launched>) {
        if self.msg.as_ref().is_some_and(|m| m.text == STARTING) {
            self.msg = None;
        }
        match launched {
            // Keys that are meant for a dialog, a search or a crew would go to the agent.
            Ok(Launched::Host(_, None)) if self.dialog.is_some() || self.search.is_some() || matches!(self.screen, Screen::Crew(_)) => {
                self.refresh_behind();
                self.info(format!("{} is ready: enter on its row opens it", agent.name()));
            }
            Ok(Launched::Host(host, None)) => self.attach(host),
            Ok(Launched::Host(host, Some(why))) => {
                // The line has to be read: nothing takes the screen.
                self.refresh_behind();
                if let Some(row) = self.running.iter().find(|r| r.id() == host.id).map(Running::row_id) { self.bring_in_sight(&row); }
                self.info(why);
            }
            Ok(Launched::Tab(tab)) => {
                self.refresh_behind();
                self.info(format!("{} runs in a herdr tab", agent.name()));
                // It may have taken a while: what the user writes now is meant for frag.
                if self.dialog.is_none() && self.search.is_none() && !matches!(self.screen, Screen::Crew(_)) { self.focus_tab(tab.tab); }
                self.list_tabs();
            }
            Err(e) => return self.not_started(format!("{e:#}")),
        }
        self.opened_from = None;
    }

    // ---------- herdr ----------

    pub(super) fn call_herdr(&mut self, call: impl FnOnce(&Herdr) -> HerdrNews + Send + 'static) {
        let Some(herdr) = self.herdr.clone() else { return };
        self.call_beside(move || call(&herdr));
    }

    fn call_beside(&mut self, call: impl FnOnce() -> HerdrNews + Send + 'static) {
        let tx = self.calls.tx.clone();
        self.calls.under_way += 1;
        // Nobody is left to tell once the app is gone.
        std::thread::spawn(move || {
            let _ = tx.send(call());
        });
    }

    /// Shows an agent: in herdr-app in a tab of its own, else here.
    fn attach(&mut self, host: HostInfo) {
        let Some(dir) = self.hosts.clone().filter(|_| self.herdr_app.is_some()) else {
            self.pending = Some(Pending::Attach(Box::new(host)));
            return;
        };
        let name = host.agent.map_or("it", |agent| agent.name()).to_string();
        self.show_in_tab(herdr_app::View::agent(&dir, &host), name, HerdrNews::Here(Box::new(host)));
    }

    pub(super) fn show_in_tab(&mut self, view: herdr_app::View, name: String, here: HerdrNews) {
        let Some(app) = self.herdr_app.clone() else { return };
        // A second enter would open a second tab.
        if self.calls.showing.as_ref() == Some(&view.key) { return; }
        if self.calls.showing.is_some() { return self.info(format!("{name} {READY}")); }
        self.calls.showing = Some(view.key.clone());
        self.info(OPENING);
        self.call_beside(move || match launch::frag_exe() {
            Ok(frag) if app.show(&frag, &view) => HerdrNews::Shown(name),
            _ => here,
        });
    }

    /// What the terminal in herdr-app is to be told now: a title for its tab, and what the crew shown here does.
    pub(super) fn tell_terminal(&mut self) -> Option<String> {
        self.herdr_app.as_ref()?;
        let mut now = self.crew_shown().map_or_else(|| ("frag".to_string(), None), |(title, state)| (title, Some(state)));
        // One that has stopped working is done: herdr-app says so until somebody looks.
        if now.1 == Some(RunState::Idle) && matches!(self.told, Some((_, Some(RunState::Works | RunState::Done)))) { now.1 = Some(RunState::Done); }
        if self.told.as_ref() == Some(&now) { return None; }
        let text = herdr_app::title(&now.0) + herdr_app::report(now.1);
        self.told = Some(now);
        Some(text)
    }

    /// Another program had the terminal: it knows nothing any more.
    pub(super) fn terminal_was_away(&mut self) {
        self.told = None;
        self.hide_card();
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
                (self.calls.listing, self.calls.heard) = (false, true);
                match list {
                    Ok(list) => {
                        (self.calls.tabs, self.calls.failed) = (running::Tabs { list, asked_at }, None);
                        if self.msg.as_ref().is_some_and(|m| m.err && m.text.starts_with(NOT_LISTED)) { self.msg = None; }
                    }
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
            HerdrNews::Crew(session, Ok(())) => self.info(format!("the {} is in its herdr tab", self.called(&session))),
            HerdrNews::Told => {}
            HerdrNews::Moved(moved) => self.segment_moved(moved),
            HerdrNews::Labelled(tabs) => for (pane, label, has) in tabs {
                let entry = self.calls.labels.entry(pane).or_default();
                match has {
                    Ok(true) => entry.1 = Some(label),
                    // Somebody else named it.
                    Ok(false) => {}
                    Err(_) => entry.0 = None,
                }
            },
            HerdrNews::Shown(name) => {
                self.calls.showing = None;
                self.info(format!("{name} is in its tab; not in front of it? enter again shows it here"));
            }
            HerdrNews::Here(host) => {
                self.not_in_a_tab();
                if self.is_busy() {
                    self.info(format!("{} {READY}", host.agent.map_or("it", |agent| agent.name())));
                } else {
                    self.pending = Some(Pending::Attach(host));
                }
            }
            HerdrNews::CrewHere(session) => {
                self.not_in_a_tab();
                if self.is_busy() { self.info(format!("the {} {READY}", self.called(&session))); } else { self.show_crew(&session, false); }
            }
        }
    }

    fn segment_moved(&mut self, moved: anyhow::Result<String>) {
        match moved {
            Ok(moved) => self.info(moved),
            Err(e) => self.error(format!("{e:#}")),
        }
        self.reload();
    }

    /// Keys that are meant for a dialog, a search or a crew would go to what opens now, or a start would be lost.
    fn is_busy(&self) -> bool {
        self.dialog.is_some() || self.search.is_some() || matches!(self.screen, Screen::Crew(_)) || self.is_starting()
    }

    fn not_in_a_tab(&mut self) {
        self.calls.showing = None;
        if self.msg.as_ref().is_some_and(|m| m.text == OPENING) { self.msg = None; }
    }

    /// The tabs frag opened are called after their sessions, also once those have a name.
    fn label_tabs(&mut self) {
        let mut renamed = Vec::new();
        for r in self.running.iter().filter(|r| r.started_at.is_some()) {
            let (Place::Tab(tab), Some(session)) = (&r.place, &r.session) else { continue };
            let Ok(row) = self.ctx.store.session(session) else { continue };
            if row.title == launch::PLACEHOLDER_TITLE { continue; }
            let label = crate::herdr::tab_label(&row.title);
            let (asked, given) = self.calls.labels.entry(tab.pane.clone()).or_default();
            if asked.as_ref() == Some(&label) { continue; }
            *asked = Some(label.clone());
            let known: Vec<_> = given.iter().cloned().chain([format!("new {} session", r.agent.name())]).collect();
            renamed.push((tab.pane.clone(), tab.tab.clone(), known, label));
        }
        if renamed.is_empty() { return; }
        self.call_herdr(move |herdr| {
            HerdrNews::Labelled(renamed.into_iter().map(|(pane, tab, known, label)| {
                let has = herdr.rename_tab(&tab, &known, &label);
                (pane, label, has)
            }).collect())
        });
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
        // Not the shell's screen while the index is read.
        let _ = crossterm::execute!(std::io::stdout(), crossterm::terminal::EnterAlternateScreen);
        self.came_back(host, ended);
    }

    /// Selects a row; one that another view or the filter leaves out brings the list back to all active sessions.
    pub(super) fn bring_in_sight(&mut self, row: &str) {
        let before = (self.view, self.filter);
        let chosen = self.selected().map(|s| s.id.clone());
        for (view, filter) in [before, (View::Active, before.1), (View::Active, Filter::All)] {
            if (self.view, self.filter) != (view, filter) {
                (self.view, self.filter) = (view, filter);
                self.reload();
            }
            if let Some(i) = self.row_of(row) {
                self.sel = i;
                return;
            }
        }
        // It is nowhere: hidden or gone.
        if (self.view, self.filter) != before {
            (self.view, self.filter) = before;
            self.reload();
        }
        if let Some(i) = chosen.and_then(|id| self.row_of(&id)) { self.sel = i; }
    }

    pub(super) fn came_back(&mut self, host: &HostInfo, ended: anyhow::Result<AttachEnd>) {
        if matches!(ended, Ok(AttachEnd::Exited(..))) {
            self.forget(&host.id);
        }
        self.refresh_behind();
        self.nudge_after_index();
        let row = self.running.iter().find(|r| r.id() == host.id).map(Running::row_id).or_else(|| host.session.clone());
        if let Some(row) = row { self.bring_in_sight(&row); }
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
                // At the start herdr is still being asked, and nobody waits for its answer.
                if self.herdr.is_none() || self.calls.heard { self.error(format!("{NOT_LISTED}{e:#}")); }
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
        // A session can turn from a crew into Solo and back.
        let solos = crew::db::solos(&self.ctx.store.conn)?;
        let changed = !now.iter().map(seen).eq(self.running.iter().map(seen)) || crews != self.crews || solos != self.solos;
        if solos != self.solos || crews.len() != self.crew_names.len() || crews.keys().any(|sid| !self.crew_names.contains_key(sid)) {
            self.crew_names = crew::db::names(&self.ctx.store.conn)?;
            self.turned = crew::db::turned(&self.ctx.store.conn)?;
        }
        self.solos = solos;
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

    /// Something in sight moves: somebody works.
    pub(super) fn moves(&self) -> bool {
        match &self.screen {
            Screen::Crew(window) => window.moves(),
            Screen::List => self.dialog.is_none() && self.search.is_none() && self.sessions.iter().any(|s| self.state_word(&s.id) == "works"),
            Screen::Detail(_) => false,
        }
    }

    /// What the list says beside the title of a row.
    pub(super) fn state_word(&self, row: &str) -> &'static str {
        if let Some(r) = self.running_in(row).first() {
            if self.stops.contains_key(r.id()) { "stopping" } else if self.stop_failed.contains_key(r.id()) { "stop failed" }
            // In herdr-app that window is a tab beside this one.
            else if self.herdr_app.is_some() && r.attached && r.state == Some(RunState::Idle) { "idle" } else { r.word() }
        } else if let Some(&done) = self.finished.get(row) {
            if done { "done in the background" } else { "stopped" }
        } else if let Some(word) = self.crews.get(row).filter(|_| self.ctx.cfg.frag.crew || self.solos.contains(row)).map(|&state| crew::cli::word(state, false)).filter(|word| !matches!(*word, "idle" | "done")) {
            word
        } else if self.active_sessions.contains(row) {
            "open in another window"
        } else {
            ""
        }
    }

    /// The agents that have a native session of this one, and its crew, as letters.
    pub(super) fn lives_in(&self, row: &str, tight: bool) -> Vec<ratatui::text::Span<'static>> {
        let own = self.crew_names.contains_key(row).then(|| (if self.solos.contains(row) { "S" } else { "W" }, self.turned.contains(row)));
        theme::agent_letters(self.agents.get(row).map_or(&[][..], Vec::as_slice), own, tight)
    }

    /// What the crew of a session does, whatever else runs there.
    /// What the user calls what frag's own window has of a session, as in `CrewDef::whole`.
    pub(super) fn called(&self, row: &str) -> &'static str {
        if self.solos.contains(row) || crew::db::is_solo(&self.ctx.store.conn, row).unwrap_or(false) { "session" } else { "crew" }
    }

    /// Why frag does not close or leave yet.
    pub(super) fn still_reaching(&self) -> &'static str {
        let solo = match &self.screen {
            Screen::Crew(window) => self.solos.contains(&window.session),
            _ => self.selected().is_some_and(|s| self.solos.contains(&s.id)),
        };
        if solo { STILL_SENDING } else { STILL_REACHING }
    }

    pub(super) fn crew_word(&self, row: &str) -> Option<&'static str> {
        let state = *self.crews.get(row)?;
        Some(self.crew_host(row).map_or_else(|| crew::cli::word(state, false), Running::word)).map(|word| if word == "done" { "" } else { word })
    }

    /// The crew of a row is at something the user follows or has to answer.
    pub(super) fn crew_is_busy(&self, row: &str) -> bool {
        matches!(self.crew_word(row), Some("works" | "needs you" | "waits"))
    }

    /// The process of the session's crew, while it lives.
    pub(super) fn crew_host(&self, row: &str) -> Option<&Running> {
        self.running.iter().find(|r| r.crew.is_some() && r.session.as_deref() == Some(row))
    }

    /// Opens an agent or a crew once `resting`, which holds the session, has ended.
    /// The form comes back with its message whenever that does not work out.
    pub(super) fn open_after(&mut self, resting: &[Running], plan: Option<OpenPlan>, mut form: Box<OpenForm>) {
        if self.after_stop.is_some() {
            form.error = Some("another one is still ending; try again in a moment".into());
            self.dialog = Some(Dialog::Open(form));
            return;
        }
        self.stop_agents(resting);
        let names: Vec<&str> = resting.iter().map(|r| if r.solo && r.crew.is_some() { "the session's process" } else if r.crew.is_some() { "the crew's process" } else { r.agent.name() }).collect();
        self.info(format!("ending {}…", names.join(" and ")));
        self.after_stop = Some(AfterStop { ids: resting.iter().map(|r| r.id().to_string()).collect(), plan, form });
    }

    /// Something else is about to open or start: only one can at a time.
    pub(super) fn is_starting(&self) -> bool {
        self.pending.is_some() || self.calls.opening.is_some() || self.host_start.is_some()
    }

    /// What waits for the stops goes on once they are done, what they wrote last is indexed and nothing else starts.
    fn take_after_stop(&mut self) -> Option<AfterStop> {
        if self.is_starting() || self.indexing.is_some() { return None; }
        self.after_stop.take_if(|next| next.ids.iter().all(|id| !self.stops.contains_key(id)))
    }

    /// All that was in the way has ended, or did not.
    fn go_on_after(&mut self, AfterStop { ids, plan, form }: AfterStop) {
        let failed = ids.iter().find_map(|id| self.stop_failed.get(id)).cloned();
        // Whoever opened something meanwhile, or wants to close frag, stays; what was typed is not lost.
        let elsewhere = self.dialog.is_some() || self.search.is_some() || !matches!(self.screen, Screen::List | Screen::Detail(_));
        let leaves = self.leaving.is_some();
        if leaves && failed.is_none() && form.message.text().trim().is_empty() { return self.leave_now(); }
        let why = match failed {
            Some(why) => why,
            None if leaves => "this was not opened yet · enter opens it · esc and q close frag".into(),
            None if elsewhere => "what was in the way has ended · enter opens it".into(),
            None => {
                self.msg = None;
                match plan {
                    Some(plan) => (self.pending, self.opened_from) = (Some(Pending::Open(plan)), Some(form)),
                    None => self.open_crew_after(form),
                }
                return;
            }
        };
        self.leaving = None;
        self.bring_back(form, why);
    }

    /// Closes frag when the user has asked for it and nothing stops any more. Whoever opened something meanwhile stays.
    fn leave_now(&mut self) {
        if self.stops.is_empty() && self.after_stop.is_none() && let Some(leave) = self.leaving.take()
            && self.dialog.is_none() && self.search.is_none() && matches!(self.screen, Screen::List)
        {
            match leave {
                Leave::Close => self.quit = true,
                Leave::Ask => self.ask_quit(),
            }
        }
    }

    pub(super) fn switch_to(&mut self, place: &Place) {
        match place {
            Place::Tab(tab) => self.focus_tab(tab.tab.clone()),
            Place::Host(HostInfo { kind: HostKind::Crew, session: Some(session), .. }) => self.open_crew(session),
            Place::Host(host) => self.attach(host.clone()),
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
        let agents: Vec<Running> = agents.into_iter().filter(|r| !self.stops.contains_key(r.id())).collect();
        if agents.is_empty() {
            return self.info("it is stopping already");
        }
        self.dialog = Some(Dialog::Stop(StopForm { name, agents }));
    }

    /// Ends what the hosts run, all at once and beside the window: `take_stops` says how it went.
    fn stop_agents(&mut self, agents: &[Running]) {
        let dir = self.hosts.clone().unwrap_or_default();
        for r in agents {
            let Place::Host(host) = &r.place else { continue };
            if self.stops.contains_key(r.id()) { continue; }
            let (dir, host) = (dir.clone(), host.clone());
            self.stop_failed.remove(r.id());
            self.stops.insert(r.id().to_string(), Stop { who: r.who(), worker: std::thread::spawn(move || host::stop(&dir, &host)) });
        }
        self.info("stopping…");
    }

    fn take_stops(&mut self) {
        let done: Vec<String> = self.stops.iter().filter(|(_, stop)| stop.worker.is_finished()).map(|(id, _)| id.clone()).collect();
        if done.is_empty() {
            if let Some(next) = self.take_after_stop() { self.go_on_after(next); }
            return;
        }
        let mut failed = None;
        for id in done {
            let Some(Stop { who, worker }) = self.stops.remove(&id) else { continue };
            let why = match worker.join() {
                Ok(Ok(())) => {
                    self.forget(&id);
                    continue;
                }
                Ok(Err(e)) => format!("{who} did not stop: {e:#}"),
                Err(_) => format!("{who} did not stop"),
            };
            // It stays in the list, with its reason.
            failed.get_or_insert_with(|| why.clone());
            self.stop_failed.insert(id, why);
        }
        self.refresh_behind();
        // The switch holds only when every crew has stopped.
        let mut off = false;
        if !self.crews_off.is_empty() && !self.crews_off.iter().any(|id| self.stops.contains_key(id)) {
            let ids = std::mem::take(&mut self.crews_off);
            match ids.iter().find_map(|id| self.stop_failed.get(id)).cloned() {
                Some(why) => {
                    if self.set_crews(true) { failed = Some(format!("crews stay on: {why}")); }
                    if let Some(Dialog::Settings(form)) = &mut self.dialog { form.reload(&self.ctx); }
                }
                None => off = true,
            }
        }
        if let Some(next) = self.take_after_stop() {
            if let Some(e) = failed { self.error(e); }
            return self.go_on_after(next);
        }
        let left = self.stops.is_empty();
        if let Some(e) = failed {
            // One that does not stop stays on the screen.
            self.leaving = None;
            self.error(e);
        } else if left && self.after_stop.is_none() {
            self.info(if off { "crews are off" } else { "stopped" });
        }
        self.leave_now();
    }

    /// Waits for every stop under way, as the event loop would take their ends.
    #[cfg(test)]
    pub(super) fn settle_stops(&mut self) {
        while !self.stops.is_empty() || self.indexing.is_some() {
            self.take_index();
            self.take_stops();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Closes the list; what works goes on, and frag says so first.
    fn ask_quit(&mut self) {
        if self.calls.opening.is_some() || self.host_start.is_some() {
            return self.info("still starting an agent; try again in a moment");
        }
        if self.crew_calls.under_way > 0 {
            return self.info(self.still_reaching());
        }
        // What waits for the stop can have a message.
        if !self.stops.is_empty() || self.after_stop.is_some() {
            self.leaving = Some(Leave::Ask);
            return self.info("still stopping an agent; frag closes when that is done");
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
    }

    pub(super) fn on_paste(&mut self, text: &str) {
        if self.is_opening() { return; }
        match &mut self.dialog {
            Some(Dialog::Open(_)) => self.paste_open(text),
            Some(Dialog::Settings(SettingsForm { role: Some(form), .. })) if form.field == Field::Job => form.paste(text),
            Some(Dialog::Settings(SettingsForm { name: Some(form), .. })) => _ = form.input.paste(text.trim()),
            Some(Dialog::Publish(form)) if form.field == 1 => {
                if form.topics_input.paste(text) {
                    form.error = None;
                    form.recompute_scan(&self.ctx);
                }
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
                } else if matches!(self.screen, Screen::Crew(_)) {
                    self.crew_paste(text);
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
            self.open_share_selected();
            return;
        }
        if keys.matches(KeyAction::Rename, k) {
            if let Some(session) = self.selected().cloned() { self.open_rename(&session); }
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
                        && !(remote && matches!(c, SortCol::Folder | SortCol::Prompts | SortCol::Size))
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
            return self.refresh_with_workspace_sync();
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
            sort_sessions(&mut rows, self.sort, &self.ctx, &self.crew_names, &self.agents);
            self.sessions = rows;
            self.sel = keep.and_then(|id| self.sessions.iter().position(|s| s.id == id)).unwrap_or(0);
        } else {
            #[derive(PartialEq, Eq)]
            enum Keep {
                Local(String),
                Remote(String),
            }
            let keep = match self.selected_list_row() {
                Some(ListRow::Local(session)) => Some(Keep::Local(session.id.clone())),
                Some(ListRow::Remote(s)) => Some(Keep::Remote(s.id.clone())),
                None => None,
            };
            let mut rows = std::mem::take(&mut self.list_rows);
            sort_list_rows(&mut rows, self.sort, &self.ctx, &self.crew_names, &self.agents);
            self.list_rows = rows;
            self.sel = keep
                .and_then(|k| match k {
                    Keep::Local(id) => self.list_rows.iter().position(|r| matches!(r, ListRow::Local(session) if session.id == id)),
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
            ListRow::Local(session) => self.open_local_session(&session),
            ListRow::Remote(snap) => self.open_teammate(&snap),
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
            ListRow::Local(session) => self.open_detail(&session.id, None),
            ListRow::Remote(snap) => self.open_remote_detail(&snap, None),
        }
    }

    fn open_local_session(&mut self, s: &SessionRow) {
        if s.status == "trashed" {
            return self.error("session is in the trash; press r to restore it first");
        }
        self.poll_running();
        // One agent or crew runs it, also when it only rests: switch to that. With two, the dialog asks which.
        // An agent that rests may have missed what others did since: only the dialog can tell it.
        // While crews are off, nothing leads into a crew's window.
        let crews = self.crews_on();
        let straight = |r: &Running| if r.crew.is_some() { crews || r.solo } else {
            r.busy() || !open::current(&self.ctx.paths, &self.ctx.store, &s.id, r.agent).is_ok_and(|n| n.is_some_and(|n| n.news))
        };
        if let [r] = self.running_in(&s.id)[..] && straight(r) {
            let place = r.place.clone();
            self.finished.remove(&s.id);
            return self.switch_to(&place);
        }
        self.finished.remove(&s.id);
        // A row of a new agent that has just ended.
        if s.id.starts_with("new:") {
            return self.refresh_behind();
        }
        if (crews || self.solos.contains(&s.id)) && self.crew_is_busy(&s.id) && self.running_in(&s.id).is_empty() {
            return self.open_crew(&s.id);
        }
        // The process of its own resting crew holds the session too.
        if self.crew_host(&s.id).is_none() && launch::is_session_active(&self.ctx.paths, &s.id) {
            self.active_sessions.insert(s.id.clone());
            return self.error("session is already open in another frag window");
        }
        self.open_dialog(Some(&s.id));
    }

    fn open_share_selected(&mut self) {
        if self.workspace != "personal"
            && matches!(self.selected_list_row(), Some(ListRow::Remote(_)))
        {
            self.info("a teammate's session; enter continues it as your own");
            return;
        }
        if let Some(s) = self.selected().cloned() { self.open_share_session(s); }
    }

    fn open_share_session(&mut self, s: SessionRow) {
        if s.status == "trashed" {
            self.error("session is in the trash; press r to restore it first");
            return;
        }
        let destinations = self.ctx.cfg.workspaces.remote.iter().filter_map(|ws| {
            sync::here(&self.ctx.store.conn, &ws.name).ok().flatten().map(|to| (ws.name.clone(), to))
        }).collect();
        if s.sync_status == "secret_blocked" {
            let findings_summary = sync::last_error(&self.ctx.store, &s.workspace, &s.id)
                .ok()
                .flatten()
                .filter(|r| !r.trim().is_empty())
                .or_else(|| {
                    let meta = workspace::load_workspace_state(&self.ctx.paths, &s.workspace);
                    let fw = workspace::build_firewall(&meta.extra_patterns, &self.ctx.cfg.memory.redact_patterns);
                    let opts = ShareSessionOpts {
                        session: s.id.clone(), workspace: s.workspace.clone(), redact: false, dry_run: true,
                    };
                    workspace::scan_local_snapshot_detailed(&self.ctx.store, &fw, &s.id, &self.ctx.paths.home, &opts)
                        .ok()
                        .and_then(Result::err)
                        .filter(|findings| !findings.is_empty())
                        .map(|findings| findings.join(", "))
                });
            self.dialog = Some(Dialog::ShareSession(ShareSessionForm {
                sid: s.id,
                title: s.title,
                workspace: s.workspace,
                destinations,
                kind: ShareSessionMode::Recovery { sel: 0, findings_summary },
                error: None,
            }));
            return;
        }
        if !s.stays_here() {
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
            workspace: s.workspace,
            destinations,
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

    fn open_rename(&mut self, s: &SessionRow) {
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
        self.dialog = Some(Dialog::Delete(DeleteForm { sid: id, title, files, warning, native: false, typed: Input::default(), scroll: 0, view: Cell::default(), read: Cell::default() }));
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

    /// A session in a message.
    fn named(s: &SessionRow) -> String { format!("“{}”", super::ui::head_fit(s.title.trim(), 40)) }

    fn set_status(&mut self, status: &str) {
        let Some(s) = self.selected() else { return };
        if s.status == status {
            return;
        }
        let (id, name) = (s.id.clone(), Self::named(s));
        let word = self.state_word(&id);
        if status == "archived" && matches!(word, "works" | "needs you" | "waits") {
            return self.error(format!("{name} {word}; stop it first"));
        }
        match self.ctx.store.set_status(&id, status) {
            Ok(()) => {
                self.info(format!("{name} is {status}"));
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
        let (id, name) = (s.id.clone(), Self::named(s));
        match trash::reopen(&self.ctx.store, &self.ctx.paths, &id) {
            Ok(r) if !r.kept.is_empty() => self.error(format!(
                "{name} is active, {} restored; {} kept in the trash, path taken: {}",
                r.moved,
                r.kept.len(),
                r.kept[0].display()
            )),
            Ok(r) if !r.unknown.is_empty() => self.error(format!(
                "{name} is active, {} restored; frag does not know where this was: {}", r.moved, r.unknown[0].display()
            )),
            Ok(r) if !r.refused.is_empty() => self.error(format!(
                "{name} is active, {} restored; {} kept in the trash, not from a transcript folder of the accounts in use now: {}",
                r.moved, r.refused.len(), r.refused[0].original.display()
            )),
            Ok(r) if r.moved > 0 => self.info(format!("{name} is active, {} restored", super::ui::plural(r.moved, "transcript file", "transcript files"))),
            Ok(_) => self.info(format!("{name} is active")),
            Err(e) => self.error(format!("{e:#}")),
        }
        self.reload();
    }

    pub fn open_detail(&mut self, sid: &str, jump: Option<i64>) {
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

    pub fn open_remote_detail(&mut self, snap: &SharedSessionCacheRow, jump: Option<i64>) {
        let turns = snap.snapshot().unwrap_or_default();
        let agent = AgentKind::parse(&snap.agent);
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
                agent: agent.unwrap_or(AgentKind::Claude),
                author: Some(teammate::author(snap).to_string()),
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
            chain: agent.into_iter().collect(),
            last_activity_at: Some(snap.updated_at),
            dialog_chars,
            marker_chars: 0,
            io_chars: 0,
            turns: turn_no,
            hidden: None,
            workspace: snap.workspace.clone(),
            share_mode: "ro".into(),
            shared_here: true,
            remote_snap_id: Some(snap.id.clone()),
            sync_status: String::new(),
            redact_on_push: false,
            held: None,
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
        {
            if let Some(snap) = d.remote_snap.clone() {
                return self.open_teammate(&snap);
            }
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
            if let Some(session) = self.detail_session(&id) { self.open_share_session(session); }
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
            KeyCode::Char('e') => {
                if d.remote_snap.is_some() {
                    self.info("a teammate's session keeps its title; enter continues it as your own");
                } else {
                    let id = d.session.id.clone();
                    if let Some(session) = self.detail_session(&id) { self.open_rename(&session); }
                }
            }
            _ => {}
        }
    }

    /// The session of the open details as it is now, also selected in the list. One that has gone closes them: the list has another one selected.
    fn detail_session(&mut self, id: &str) -> Option<SessionRow> {
        match self.ctx.store.session(id) {
            Ok(session) => {
                self.select_session(id);
                Some(session)
            }
            Err(e) => {
                self.screen = Screen::List;
                self.search = self.search_back.take();
                self.run_search();
                self.reload();
                self.error(format!("{e:#}"));
                None
            }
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
            .position(|r| matches!(r, ListRow::Local(session) if session.id == id))
        {
            self.sel = i;
        } else if let Ok(s) = self.ctx.store.session(id) {
            self.list_rows.insert(
                0,
                ListRow::Local(s),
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
                                    agent: AgentKind::parse(&row.agent).unwrap_or(AgentKind::Claude),
                                    author: Some(teammate::author(&row).to_string()),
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
                                    agent: AgentKind::parse(&row.agent).unwrap_or(AgentKind::Claude),
                                    author: Some(teammate::author(&row).to_string()),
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
                    self.open_teammate(&snap);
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
                    self.open_remote_detail(&snap, Some(h.turn));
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
                        // The question can have stood here for a while.
                        self.poll_running();
                        let now = |r: &Running| self.running.iter().find(|now| now.id() == r.id()).map(pausable);
                        if busy.iter().any(|r| pausable(r) && now(r) == Some(false)) {
                            self.ask_quit();
                            return self.info("another window shows one of them now");
                        }
                        let pause: Vec<Running> = busy.iter().filter(|r| pausable(r) && now(r).is_some()).cloned().collect();
                        if pause.is_empty() { self.quit = true; return; }
                        self.stop_agents(&pause);
                        self.leaving = Some(Leave::Close);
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
            Dialog::ShareSession(f) => share_session_key(f, k, &self.ctx),
            Dialog::Rename(f) => rename_key(f, k),
            Dialog::Delete(f) => {
                self.mouse.selection.offset = None;
                delete_key(f, k)
            }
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
            Dialog::ShareSession(mut f) => {
                let _lock = match launch::ActiveSessionLock::try_acquire(&self.ctx.paths, &f.sid) {
                    Ok(guard) => guard,
                    Err(e) => {
                        f.error = Some(format!("{e:#}"));
                        self.dialog = Some(Dialog::ShareSession(f));
                        return;
                    }
                };
                match &f.kind {
                    ShareSessionMode::Recovery { sel, .. } => {
                        if *sel == 0 {
                            let queued = (|| -> Result<()> {
                                let tx = self.ctx.store.immediate_tx()?;
                                let to = f.destinations.get(&f.workspace).context("workspace has no verified destination")?;
                                sync::require_destination(&tx, &f.workspace, to)?;
                                let row = self.ctx.store.session(&f.sid)?;
                                anyhow::ensure!(row.workspace == f.workspace && !row.stays_here() && row.status != "trashed",
                                    "session changed; reopen the confirmation");
                                self.ctx.store.set_session_redact_on_push(&f.sid, true)?;
                                sync::share(&self.ctx.store, &f.sid, &f.workspace)?;
                                tx.commit()?;
                                Ok(())
                            })();
                            if let Err(e) = queued {
                                self.error(format!("{e:#}"));
                                return;
                            }
                            self.finish_share_sync("redact-on-push enabled; uploading in the background".into());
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
                        let queued = f.destinations.get(&ws_name).context("workspace has no verified destination")
                            .and_then(|to| sync::confirm_share(&self.ctx.store, &f.sid, &ws_name, to, &f.workspace, *redact));
                        if let Err(e) = queued {
                            self.error(format!("{e:#}"));
                            return;
                        }
                        self.finish_share_sync(format!("session shared with {ws_name}; uploading in the background"));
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
                    trash::trash_native(&self.ctx.store, &self.ctx.paths, &f.sid, &f.files, || running::before_move(
                        &self.ctx.store, &[&f.sid], self.hosts.as_deref(), self.herdr.as_ref(), self.calls.tabs.asked_at))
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
                let (segment, target, paths, hosts, asked_at) =
                    (seg.id.clone(), target.id.clone(), self.ctx.paths.clone(), self.hosts.clone(), self.calls.tabs.asked_at);
                let go = move |store: &Store, herdr: Option<&Herdr>| running::move_segment(store, &paths, &segment, &target, |sids|
                    running::before_move(store, sids, hosts.as_deref(), herdr, asked_at)).map(|()| format!("attached {segment} to {}", cli::short(&target)));
                match self.ask_running() {
                    Err(e) => self.segment_moved(Err(e)),
                    // herdr is asked first, and may take its time.
                    Ok(_) if self.herdr.is_some() => {
                        self.info("moving…");
                        let db = self.ctx.paths.db.clone();
                        self.call_herdr(move |herdr| HerdrNews::Moved(Store::open(&db).and_then(|store| go(&store, Some(herdr)))));
                    }
                    Ok(_) => { let moved = go(&self.ctx.store, None); self.segment_moved(moved) }
                }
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
            KeyCode::Char(c @ '1'..='9') => {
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
            KeyCode::Enter | KeyCode::Char('e') if matches!(f.entries.get(f.sel).map(|e| &e.kind), Some(settings::Kind::CrewSwitch)) => {
                // One that shows what the file no longer says only shows it anew.
                let shown = self.ctx.cfg.frag.crew;
                if self.crews_on() != shown { f.reload(&self.ctx); }
                else if shown { self.turn_crews_off(&mut f, false) }
                else { self.turn_crews_on(&mut f) }
            }
            KeyCode::Char('m') if f.tab == Tab::Crew => self.next_mode(&mut f),
            KeyCode::Char('m') if f.tab == Tab::Solo => self.next_solo_mode(&mut f),
            KeyCode::Enter | KeyCode::Char('e') if matches!(f.entries.get(f.sel).map(|e| &e.kind), Some(settings::Kind::SoloMode)) => self.next_solo_mode(&mut f),
            KeyCode::Char('n') if f.tab == Tab::Crew => self.name_role(&mut f),
            KeyCode::Char('c') if f.tab == Tab::Crew => self.name_copy(&mut f),
            KeyCode::Char('x') if f.tab == Tab::Crew => self.ask_removal(&mut f),
            KeyCode::Char('x') if f.tab == Tab::Workspaces => self.ask_workspace_removal(&mut f),
            KeyCode::Enter | KeyCode::Char('e') if matches!(f.entries.get(f.sel).map(|e| &e.kind), Some(settings::Kind::CrewRole { .. } | settings::Kind::SoloAgent { .. } | settings::Kind::Btw)) => {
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
                self.crews_on();
                f.sel = self.first_row(f.tab);
                f.reload(&self.ctx);
            }
            KeyCode::Left | KeyCode::BackTab | KeyCode::Char('h') => {
                f.tab = tab_at(-1);
                self.crews_on();
                f.sel = self.first_row(f.tab);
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
                if self.publishing.is_some() {
                    self.info("publishing note in the background…");
                    self.dialog = Some(Dialog::Settings(f));
                    return;
                }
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
                            match crate::memory::index::read_original(&self.ctx.store, &self.ctx.paths, &self.ctx.cfg, &rel_path) {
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
                            settings::Kind::Workspace { name, .. } => Some(name.clone()),
                            _ => None,
                        })
                    } else {
                        None
                    };
                    self.request_sync(target);
                }
            }
            _ => {}
        }
        self.dialog = Some(Dialog::Settings(f));
    }

    /// Where the cursor starts on a tab. One enter too many must not turn crews off, so there it starts below the switch.
    pub(super) fn first_row(&self, tab: Tab) -> usize { usize::from(tab == Tab::Crew && self.ctx.cfg.frag.crew) }

    /// Whether crews are on, as config.toml says now: another frag may have changed it.
    pub(super) fn crews_on(&mut self) -> bool {
        // A config that does not load changes nothing here; a crew's process does not start with it.
        if let Ok(on) = crate::config::crews_on(&self.ctx.paths) { self.ctx.cfg.frag.crew = on; }
        self.ctx.cfg.frag.crew
    }

    fn set_crews(&mut self, on: bool) -> bool {
        match crate::config::set_crew(&self.ctx.paths, on) {
            Ok(()) => { self.ctx.cfg.frag.crew = on; true }
            Err(error) => { self.error(format!("{error:#}")); false }
        }
    }

    /// The processes of crews that run now, of this frag and of every other.
    fn running_crews(&self) -> Vec<HostInfo> {
        let mut hosts = self.hosts.as_deref().map(host::list).unwrap_or_default();
        // Solo does not hang on the switch of the crews: it is neither counted nor stopped.
        let solo = |session: &str| crew::db::is_solo(&self.ctx.store.conn, session).unwrap_or(false);
        hosts.retain(|host| host.kind == HostKind::Crew && !host.session.as_deref().is_some_and(solo));
        hosts
    }

    fn turn_crews_on(&mut self, f: &mut SettingsForm) {
        if !self.crews_off.is_empty() { return self.info("still stopping the crews"); }
        if self.set_crews(true) { f.reload(&self.ctx); }
    }

    /// Turns crews off; those that run are stopped, when the user has said yes to that.
    fn turn_crews_off(&mut self, f: &mut SettingsForm, stop: bool) {
        let running = self.running_crews().len();
        if running > 0 && !stop { f.ask = Some(Ask::CrewsOff(running)); return; }
        // Off before they are listed for good: from here on no other one starts.
        if !self.set_crews(false) { return; }
        let running = self.running_crews();
        if !running.is_empty() && !stop {
            if self.set_crews(true) { f.ask = Some(Ask::CrewsOff(running.len())); }
            return;
        }
        f.reload(&self.ctx);
        if running.is_empty() { return self.info("crews are off"); }
        let dir = self.hosts.clone().unwrap_or_default();
        for host in running {
            let id = host.id.clone();
            self.crews_off.push(id.clone());
            if self.stops.contains_key(&id) { continue; }
            self.stop_failed.remove(&id);
            let dir = dir.clone();
            self.stops.insert(id, Stop { who: "the crew", worker: std::thread::spawn(move || host::stop(&dir, &host)) });
        }
        self.info("stopping the crews…");
    }

    /// The chosen row, with the config and the rows as the file has them now.
    fn fresh_row(&mut self, f: &mut SettingsForm) -> Option<settings::Kind> {
        let chosen = f.entries.get(f.sel)?.kind.clone();
        if let Err(error) = self.reload_config() {
            self.error(format!("{error:#}"));
            return None;
        }
        f.reload(&self.ctx);
        f.select(|kind| *kind == chosen);
        Some(chosen)
    }

    fn next_mode(&mut self, f: &mut SettingsForm) {
        let Some(settings::Kind::Crew { crew } | settings::Kind::CrewRole { crew, .. }) = self.fresh_row(f) else { return };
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
        match self.change_crew(crew, |def, _| {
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

    fn next_solo_mode(&mut self, f: &mut SettingsForm) {
        if self.fresh_row(f).is_none() { return; }
        match CrewDef::solo(&self.ctx.cfg) {
            Ok(def) => {
                let at = Mode::ALL.iter().position(|m| *m == def.mode).unwrap_or(0);
                match Mode::ALL[(at + 1) % Mode::ALL.len()] {
                    Mode::Bypass => f.ask = Some(Ask::SoloBypass(def.mode)),
                    mode => self.set_solo_mode(f, mode, def.mode),
                }
            }
            Err(error) => self.error(format!("{:#}", error.root_cause())),
        }
    }

    /// `from`: the mode the user saw.
    fn set_solo_mode(&mut self, f: &mut SettingsForm, mode: Mode, from: Mode) {
        let saved = self.reload_config().and_then(|()| CrewDef::solo(&self.ctx.cfg))
            .and_then(|was| { anyhow::ensure!(was.mode == from, "config.toml has the mode {} meanwhile; choose again", was.mode.as_str()); Ok(was) })
            .and_then(|was| crate::config::save_solo(&self.ctx.paths, &CrewDef { mode, ..was.clone() }, &was))
            .and_then(|()| self.reload_config());
        match saved {
            Ok(()) => {
                f.reload(&self.ctx);
                self.info(format!("Solo: mode {}", mode.as_str()));
            }
            Err(error) => self.error(format!("{error:#}")),
        }
    }

    /// Changes the crew as `config.toml` has it now and saves it. `change` also gets it as the user sees it: the built-in one is saved
    /// with its own agents, also those that are not here now.
    fn change_crew(&mut self, crew: &str, change: impl FnOnce(&mut CrewDef, &CrewDef) -> Result<()>) -> Result<()> {
        self.reload_config()?;
        let mut def = CrewDef::load_for(&self.ctx.cfg, crew, &AgentKind::ALL)?;
        change(&mut def, &CrewDef::load(&self.ctx.cfg, crew)?)?;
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
                    NewName::Role(crew) => {
                        self.live.retry_models();
                        f.role = Some(RoleForm::added(crew, name));
                    }
                    NewName::Copy(from) => self.copy_crew(f, &from, &name),
                    NewName::Preset => {}
                }
                return;
            }
            _ => _ = form.input.key_line(k),
        }
        f.name = Some(form);
    }

    fn copy_crew(&mut self, f: &mut SettingsForm, from: &str, name: &str) {
        match self.add_crew(name, |cfg| CrewDef::load_for(cfg, from, &AgentKind::ALL)) {
            Ok(()) => {
                f.reload(&self.ctx);
                f.select(|kind| matches!(kind, settings::Kind::Crew { crew } if crew == name));
                self.info(format!("copied {from} to {name}"));
            }
            Err(error) => self.error(format!("{error:#}")),
        }
    }

    /// Saves a new crew under a name that none has yet.
    pub(super) fn add_crew(&mut self, name: &str, def: impl FnOnce(&crate::config::Config) -> Result<CrewDef>) -> Result<()> {
        self.reload_config()?;
        anyhow::ensure!(!CrewDef::names(&self.ctx.cfg).iter().any(|taken| taken == name), "crew '{name}' exists already");
        let def = def(&self.ctx.cfg)?;
        crate::config::save_crew(&self.ctx.paths, name, &def)?;
        self.reload_config()
    }

    fn ask_workspace_removal(&mut self, f: &mut SettingsForm) {
        if let Some(settings::Kind::Workspace { name, .. }) = f.entries.get(f.sel).map(|e| e.kind.clone()) {
            match sync::pending_withdrawals(&self.ctx.store.conn, &name) {
                Ok(pending) => f.ask = Some(Ask::RemoveWorkspace { name, pending }),
                Err(error) => self.error(format!("{error:#}")),
            }
        }
    }

    fn ask_removal(&mut self, f: &mut SettingsForm) {
        match f.entries.get(f.sel).map(|e| e.kind.clone()) {
            Some(settings::Kind::CrewRole { role, .. }) if role == COORDINATOR => self.error("the coordinator cannot be removed"),
            Some(settings::Kind::CrewRole { crew, role, .. }) => f.ask = Some(Ask::RemoveRole { crew, role }),
            Some(settings::Kind::Crew { crew }) if self.ctx.cfg.crews.contains_key(&crew) => f.ask = Some(Ask::RemoveCrew(crew)),
            Some(settings::Kind::Crew { .. }) => self.info("default is the built-in crew; there is nothing to remove"),
            _ => {}
        }
    }

    /// `y` does what was asked; for Bypass `n` goes on to the next mode.
    fn answer(&mut self, f: &mut SettingsForm, ask: Ask, key: KeyCode) {
        match (ask, key) {
            (Ask::CrewsOff(_), KeyCode::Char('y')) => self.turn_crews_off(f, true),
            (Ask::Bypass(crew), KeyCode::Char('y')) => self.set_mode(f, &crew, Mode::Bypass),
            (Ask::Bypass(crew), KeyCode::Char('n')) => self.set_mode(f, &crew, Mode::Ask),
            (Ask::SoloBypass(from), KeyCode::Char('y')) => self.set_solo_mode(f, Mode::Bypass, from),
            (Ask::SoloBypass(from), KeyCode::Char('n')) => self.set_solo_mode(f, Mode::Ask, from),
            (Ask::RemoveRole { crew, role }, KeyCode::Char('y')) => {
                let removed = self.change_crew(&crew, |def, _| {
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
            (Ask::RemoveWorkspace { name, pending }, KeyCode::Char('y')) => {
                match workspace::remove_workspace_confirmed(&self.ctx.store, &self.ctx.paths, &self.ctx.cfg, &name, &pending)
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
        let row = self.fresh_row(f);
        if matches!(row, Some(settings::Kind::Btw)) {
            let original = self.ctx.cfg.btw.as_ref().map(|settings| settings.role());
            let def = original.clone().unwrap_or_else(|| {
                CrewDef::load(&self.ctx.cfg, "default").unwrap_or_else(|_| CrewDef::built_in()).roles[COORDINATOR].clone()
            });
            let mut form = RoleForm::new(String::new(), "btw".into(), def);
            form.btw = true;
            form.original = original;
            self.live.retry_models();
            f.role = Some(form);
            return;
        }
        if let Some(settings::Kind::SoloAgent { role, .. }) = row {
            match CrewDef::solo(&self.ctx.cfg) {
                Ok(def) => {
                    self.live.retry_models();
                    f.role = RoleForm::solo("Solo", &role, def);
                }
                Err(error) => self.error(format!("{:#}", error.root_cause())),
            }
            return;
        }
        let Some(settings::Kind::CrewRole { crew, role, .. }) = row else { return };
        match CrewDef::load(&self.ctx.cfg, &crew) {
            Ok(mut def) => match def.roles.remove(&role) {
                Some(def) => {
                    self.live.retry_models();
                    f.role = Some(RoleForm::new(crew, role, def));
                }
                None => self.error(format!("crew '{crew}' has no role '{role}' now")),
            },
            Err(error) => self.error(format!("{error:#}")),
        }
    }

    fn role_key(&mut self, f: &mut SettingsForm, k: KeyEvent) {
        let Some(mut form) = f.role.take() else { return };
        match k.code {
            KeyCode::Esc => {
                // A save that was refused has read the file again.
                f.reload(&self.ctx);
                f.select_role(&form);
                return;
            }
            // With `alt` or `shift` it is a line break in the job.
            KeyCode::Enter if k.modifiers.is_empty() => {
                let (name, mut role, original) = (form.role.clone(), form.result(), form.original.clone());
                let saved = if let Some(was) = &form.solo {
                    crate::config::save_solo(&self.ctx.paths, &(**was).clone().solo_with(&name, role), was).and_then(|()| self.reload_config())
                } else if form.btw {
                    crate::config::save_btw(&self.ctx.paths, &role, original.as_ref()).and_then(|_| self.reload_config())
                } else { self.change_crew(&form.crew, |def, shown| {
                    anyhow::ensure!(shown.roles.get(&name) == original.as_ref(),
                        "config.toml changed this role meanwhile; esc and open it again");
                    // Who stands in for an agent that is not here is no choice of the user.
                    if let (Some(own), Some(was)) = (def.roles.get(&name), &original)
                        && (&role.agent, &role.model, &role.effort) == (&was.agent, &was.model, &was.effort) { role.agent = own.agent; }
                    def.roles.insert(name.clone(), role);
                    Ok(())
                }) };
                match saved {
                    Ok(()) => {
                        f.reload(&self.ctx);
                        f.select_role(&form);
                        self.info(if form.btw { "saved btw".to_owned() } else if form.solo.is_some() { "saved Solo".to_owned() } else { format!("saved {} of crew {}", form.role, form.crew) });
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
        if self.publishing.is_some() && k.code != KeyCode::Esc {
            self.info("publishing note in the background…");
            self.dialog = Some(Dialog::Publish(f));
            return;
        }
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
                let paths = self.ctx.paths.clone();
                let cancelled = Arc::new(AtomicBool::new(false));
                let stop = cancelled.clone();
                let worker = std::thread::spawn(move || {
                    let store = crate::store::Store::open(&paths.db)?;
                    workspace::with_request_control(&stop, None, Some(&paths.data_dir), || {
                        let out = workspace::publish_note(&store, &paths, &ws_name, input, false)?;
                        let note_id = out.note.as_ref().map(|n| n.id.as_str()).unwrap_or("note");
                        Ok(format!("published {note_id} to {ws_name} (redacted={})", out.redacted_count))
                    })
                });
                self.publishing = Some(PublishCall { cancelled, worker: Some(worker) });
                f.error = None;
                self.info("publishing note in the background…");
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

    fn take_publish_result(&mut self) {
        let ready = self.publishing.as_ref().and_then(|call| call.worker.as_ref()).is_some_and(JoinHandle::is_finished);
        if !ready {
            return;
        }
        let mut call = self.publishing.take().unwrap();
        let result = call.worker.take().unwrap().join().unwrap_or_else(|_| Err(anyhow::anyhow!("publishing note failed")));
        match result {
            Ok(msg) => {
                match &mut self.dialog {
                    Some(Dialog::Publish(form)) => {
                        self.dialog = Some(Dialog::Settings(SettingsForm::with_filter(
                            &self.ctx, form.return_tab, form.return_sel, form.return_filter,
                        )));
                    }
                    Some(Dialog::Settings(form)) if form.tab == Tab::Memory => form.reload(&self.ctx),
                    _ => {}
                }
                self.info(msg);
            }
            Err(err) => match &mut self.dialog {
                Some(Dialog::Publish(form)) => form.error = Some(format!("{err:#}")),
                _ => self.error(format!("{err:#}")),
            },
        }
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
        self.take_host_start();
        self.take_index();
        self.take_stops();
        self.take_reading();
        self.take_branch();
        self.take_recents();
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
        self.take_publish_result();
        self.host_start.is_some() || self.reading.is_some() || self.branch.is_some() || self.indexing.is_some() || !self.stops.is_empty() || match &self.dialog {
            Some(Dialog::Usage(form)) => self.live.refreshing(&form.shown()),
            _ => self.calls.opening.is_some() || self.publishing.is_some() || self.live.refreshing(self.listed_limits()),
        }
    }

    /// Keeps the list with what runs: an end, or an agent without a session yet, needs the index.
    pub(super) fn follow_running(&mut self) {
        let before: Vec<String> = self.running.iter().map(|r| r.id().to_string()).collect();
        // Nobody asked: a herdr that gives no answer is told when something is to be done.
        let Ok(changed) = self.update_running() else { return };
        self.label_tabs();
        let gone = before.iter().any(|id| !self.running.iter().any(|r| r.id() == id));
        let unlisted = self.running.iter().any(|r| r.session.is_none());
        if gone || (unlisted && self.indexing.is_none() && self.indexed_at.elapsed() >= Duration::from_secs(5)) {
            self.refresh_behind();
        } else if changed {
            self.reload();
        }
    }

    /// The agents whose limits the list of a crew window shows.
    fn listed_limits(&self) -> &[AgentKind] { if let Screen::Crew(window) = &self.screen { window.limits() } else { &[] } }

    /// Tells the live service what is shown and gives the open screen its current numbers.
    pub(super) fn tick_live(&mut self, now: i64) {
        let enabled = self.ctx.cfg.enabled_agents();
        let mut need = Need::default();
        if let Some(Dialog::Usage(f)) = &self.dialog {
            need.quota.extend(f.shown());
        }
        need.quota.extend(self.listed_limits());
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
        } else if let Some(Dialog::Settings(form)) = &self.dialog {
            for entry in &form.entries {
                if let settings::Kind::CrewRole { agent, .. } | settings::Kind::SoloAgent { agent, .. } = entry.kind && enabled.contains(&agent) && !need.models.contains(&agent) { need.models.push(agent); }
            }
        }
        if let Screen::Crew(window) = &self.screen { need.models.extend(window.model_agents().into_iter().filter(|agent| enabled.contains(agent) || window.form_agent() == Some(*agent))); }
        // Somebody may have signed in meanwhile.
        need.quota.extend(enabled.iter().copied().filter(|&agent| self.live.signed_out(agent)));
        need.quota.retain(|agent| enabled.contains(agent));
        self.live.tick(&self.ctx.paths, &self.ctx.cfg, &need, now);
        if let State::Ready(models, _) = self.live.models(agy) {
            self.ctx.cfg.resolve_agy_label(models);
        }
    }

    pub fn shutdown(&mut self) {
        self.publishing = None;
        self.auto = None;
        self.mouse.clipboard.shutdown();
        self.drop_unsent_images();
        if let (Screen::Crew(window), Some(herdr)) = (&self.screen, &self.herdr) {
            let _ = herdr.release_crew(window.solo(), now_ms());
        }
    }

    fn finish_share_sync(&mut self, message: String) {
        self.nudge_sync();
        self.info(message);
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

    fn request_sync(&mut self, workspace: Option<String>) {
        if self.auto.is_none() {
            self.start_sync();
        }
        if let Some(auto) = &self.auto {
            auto.sync_now(workspace);
        }
        self.info("syncing in the background…");
    }

    /// Takes over what the background sync changed and found.
    fn take_sync_news(&mut self) {
        while let Some(news) = self.auto.as_ref().and_then(sync::Auto::news) {
            if news.changed || news.manual {
                self.reload();
                if let Some(Dialog::Settings(form)) = &mut self.dialog
                    && matches!(form.tab, Tab::Memory | Tab::Workspaces)
                    && form.ask.is_none()
                {
                    form.reload(&self.ctx);
                }
                self.offer_share_notice();
            }
            match (news.summary, news.problems.is_empty()) {
                (Some(summary), true) => self.info(summary),
                (Some(summary), false) => self.error(format!("{summary}; {}", news.problems.join("; "))),
                (None, false) if news.manual => self.error(news.problems.join("; ")),
                (None, false) => self.error(news.problems[0].clone()),
                (None, true) => {}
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

pub(super) type Indexed = (Result<ingest::IngestReport>, Result<usize>);

/// What `refresh_behind` waits for.
pub(super) struct Indexing {
    pub done: Receiver<Indexed>,
    pub again: bool,
    /// The team workspace to sync then.
    pub sync: Option<String>,
    /// What a team shares may have changed.
    pub nudge: bool,
}

const INDEXES: &str = "re-indexing…";

fn index(store: &crate::store::Store, paths: &Paths, cfg: &Config) -> Indexed {
    (ingest::run(store, paths, cfg, false), trash::purge_expired(store, paths, cfg))
}

fn delete_key(f: &mut DeleteForm, k: KeyEvent) -> Outcome {
    match k.code {
        KeyCode::Esc => Outcome::Close,
        KeyCode::Tab => {
            f.native = !f.native;
            f.typed.clear();
            (f.scroll, f.view, f.read) = Default::default();
            Outcome::Keep
        }
        KeyCode::Down | KeyCode::Up | KeyCode::PageDown | KeyCode::PageUp if f.native => {
            let (page, max) = f.view.get();
            let step = if matches!(k.code, KeyCode::PageDown | KeyCode::PageUp) { page.max(1) } else { 1 };
            f.scroll = if matches!(k.code, KeyCode::Down | KeyCode::PageDown) { (f.scroll + step).min(max) } else { f.scroll.min(max).saturating_sub(step) };
            Outcome::Keep
        }
        KeyCode::Enter => {
            if !f.native || f.typed.text() == "yes" && !f.unread() {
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
