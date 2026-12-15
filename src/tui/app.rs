//! TUI state and key handling. No terminal access here, so it is testable with an in-memory store.

use crate::cli::{self, Ctx};
use crate::ingest;
use crate::launch;
use super::{console::Console, crew_input::Input, crew_new::{self, CrewNew}, crew_picker::{self, Picker}, crew_host::CrewHost, crew_state::{self, CrewState}, theme};
use crate::model::{AgentKind, ItemKind, est_tokens, now_ms};
use crate::store::{ItemRow, SearchHit, SegmentRow, SessionFilter, SessionRow, SharedSessionCacheRow, SideRow, Visibility};
use crate::trash;
use crate::config::{AccessRole, KeyAction, RemoteWorkspaceCfg, format_key_event};
use crate::settings::{self, Tab};
use crate::live::{Live, Need, State};
use crate::usage::{self, AgentUsage};
use crate::workspace::{self, LivePushOutcome, PublishNoteInput, PullOrResumeOutcome, ShareSessionOpts, TurnTimestamp};
use anyhow::{Context, Result};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::widgets::TableState;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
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

/// How a shared turn shows in the remote preview and search. Crew snapshots label role
/// messages with the role (`executor`) and tool rows with `tool:<role>`.
fn remote_turn_kind(role: &str) -> ItemKind {
    if role.eq_ignore_ascii_case("user") {
        ItemKind::User
    } else if role.eq_ignore_ascii_case("tool") || role.get(..5).is_some_and(|prefix| prefix.eq_ignore_ascii_case("tool:")) {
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
                    ListRow::Remote(snap) => snap.snapshot().map_or(0, |(turns, _)| turns.len()) as i64,
                };
                let tb = match b {
                    ListRow::Local { session, .. } => session.turns,
                    ListRow::Remote(snap) => snap.snapshot().map_or(0, |(turns, _)| turns.len()) as i64,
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

/// History of an old session put into the first Coordinator turn of the crew that continues it.
const CONTINUE_BUDGET: usize = 16 * 1024;

/// Something that needs the real terminal; the main loop suspends the TUI to run it.
#[derive(Clone, Debug)]
pub enum Pending {
    /// Opens a shared-layer file in `$VISUAL` / `$EDITOR`, then the settings again.
    Edit { path: PathBuf, tab: Tab, sel: usize, memory_filter: settings::MemoryFilter },
    CrewEdit { role: crate::crew::model::Role },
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
    /// Roles tab: the preset being renamed and its new name.
    pub editing: Option<(String, Input)>,
    /// Roles tab: the open agent, model or effort picker of a role default.
    pub(super) picker: Option<(crate::crew::model::Role, Picker)>,
    /// Roles tab: the preset row waiting for a second `x` to be deleted.
    pub confirm: Option<usize>,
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
    pub fn new(ctx: &Ctx, cwd: &str, tab: Tab, sel: usize) -> Self {
        Self::with_filter(ctx, cwd, tab, sel, settings::MemoryFilter::default())
    }

    pub fn with_filter(ctx: &Ctx, cwd: &str, tab: Tab, sel: usize, memory_filter: settings::MemoryFilter) -> Self {
        let mut f = SettingsForm { tab, sel, entries: Vec::new(), copy: None, memory_filter, capturing_key: None, editing: None, picker: None, confirm: None };
        f.reload(ctx, cwd);
        f
    }

    pub(super) fn reload(&mut self, ctx: &Ctx, cwd: &str) {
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
        share_mode: String,
        redact: bool,
        crew_diffs: Option<bool>,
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
        let ShareSessionMode::Share { workspaces, ws_sel, share_mode, crew_diffs, scan, .. } = &mut self.kind else {
            return;
        };
        let ws_name = workspaces.get(*ws_sel).map(String::as_str).unwrap_or("");
        let meta = workspace::load_workspace_state(&ctx.paths, ws_name);
        let fw = workspace::build_firewall(&meta.extra_patterns, &ctx.cfg.memory.redact_patterns);
        let mut opts = ShareSessionOpts {
            session: self.sid.clone(), workspace: ws_name.to_owned(), mode: share_mode.clone(),
            topics: Vec::new(), include_tools: false, diffs: crew_diffs.unwrap_or_default(),
            redact: false, dry_run: true,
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

pub enum Dialog {
    Settings(SettingsForm),
    Publish(PublishForm),
    Usage(Box<UsageForm>),
    CrewNew(Box<CrewNew>),
    PullRemote(PullRemoteForm),
    Divergence(DivergenceForm),
    ShareSession(ShareSessionForm),
    Rename(RenameForm),
    Delete(DeleteForm),
    Pick(PickForm),
    Help,
    /// `q` while crews run in this window: pause them all and quit, or cancel.
    QuitRunning,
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
    Console(Box<Console>),
}

struct WorkspaceOpen {
    workspace: String,
    snap_id: String,
    reservation: launch::ActiveSessionLock,
}

/// The end of an old session's history, as the seed of the crew that continues it.
fn continue_history(store: &crate::store::Store, old: &str) -> Result<String> {
    crate::crew::transcript::history_seed(&store.conn, old, CONTINUE_BUDGET)?
        .context("this session has no history to continue")
}

/// Gives the server lease of a pulled `rw` session back (if still held), then the reservation.
fn release_open(ctx: &Ctx, open: WorkspaceOpen) {
    if workspace::get_lock_lease(&ctx.paths, &open.workspace, &open.snap_id).ok().flatten().is_some() {
        let _ = workspace::unlock_session(&ctx.store, &ctx.paths, &ctx.cfg, &open.workspace, &open.snap_id, false);
    }
    drop(open.reservation);
}

struct CrewStart {
    result: Receiver<Result<crate::crew::engine::Engine>>,
    worker: std::thread::JoinHandle<()>,
    cancel: std::sync::Arc<crate::crew::changes::GitCancellation>,
    mock: Option<crate::crew::driver::mock::Script>,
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
    quitting: Option<Instant>,
    pub(super) crew_host: CrewHost,
    crew_start: Option<CrewStart>,
    /// Live quotas and model catalogs; off until `tui::run` starts it.
    pub live: Live,
    /// Agents of the crews hosted here, read every 2 s: their quota is kept current.
    notifier: super::crew_notify::Notifier,
    pub(super) crew_mock: Option<crate::crew::driver::mock::Script>,
    crew_db_version: i64,
    /// Engine or DB changes not yet shown. They are applied at most every `CREW_RELOAD`.
    crew_stale: bool,
    crew_reloaded: Instant,
    /// The session list lags behind while the console is open and reloads when it closes.
    list_stale: bool,
    /// Unsent console input per crew, kept while the console is closed.
    drafts: HashMap<String, (String, Vec<crate::crew::images::Draft>)>,
}

const CREW_RELOAD: Duration = Duration::from_millis(250);

impl App {
    pub fn new(ctx: Ctx) -> Self {
        let cwd = std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        Self::with_cwd(ctx, cwd)
    }

    pub fn with_cwd(ctx: Ctx, cwd: String) -> Self {
        let mut a = App {
            mouse: Default::default(),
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
            quitting: None,
            crew_host: CrewHost::default(),
            crew_start: None,
            live: Live::off(),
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

    /// Whether Enter on the selected row opens a crew console (not a session to continue).
    pub fn selected_opens_crew(&self) -> bool {
        if self.workspace == "personal" {
            return self.selected().is_some_and(|s| self.crew_states.contains_key(&s.id));
        }
        match self.selected_list_row() {
            Some(ListRow::Local { session, .. }) => self.is_crew_kind(&session.id) || self.crew_states.contains_key(&session.id),
            Some(ListRow::Remote(snap)) => snap.is_crew(),
            None => false,
        }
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
                let existed = path.exists();
                settings::ensure_file(&self.ctx.paths, &path)?;
                if existed {
                    crate::config::backup_text(&path, &std::fs::read_to_string(&path)?)?;
                }
                run_editor(&path)
            })();
            match result {
                Ok(true) => self.info(format!("saved {}", path.display())),
                Ok(false) => self.error("the editor exited with an error"),
                Err(error) => self.error(format!("{error:#}")),
            }
            // The Roles tab says where the role's prompt comes from.
            if let Screen::Console(console) = &mut self.screen
                && let Err(error) = console.refresh(&self.ctx) { self.error(format!("{error:#}")); }
        }
    }

    /// Asks every running crew to pause; `tick` quits once they are done.
    fn stop_all_and_quit(&mut self) {
        if let Some(start) = &self.crew_start { start.cancel.cancel(); }
        self.crew_host.request_pause(&self.ctx.store);
        self.quitting = Some(Instant::now());
        self.busy = Some(self.quit_status());
    }

    fn quit_status(&self) -> String {
        let crews = self.crew_host.running().len();
        format!("pausing {crews} crew{}, saving their state…   ctrl+c quits now", if crews == 1 { "" } else { "s" })
    }

    // ---------- keys ----------

    pub fn on_key(&mut self, k: KeyEvent) {
        if k.kind == KeyEventKind::Release {
            return;
        }
        self.mouse.clipboard.dismiss();
        if k.code == KeyCode::Esc && self.mouse.selection.clear() { return; }
        if matches!(self.mouse.selection.offset, Some((super::selection::Region::Message | super::selection::Region::Preview, _))) {
            self.mouse.selection.offset = None;
        }
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            if self.quitting.is_some() {
                self.quit = true;
            } else {
                self.request_quit();
            }
            return;
        }
        if self.quitting.is_some() {
            return;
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

    pub(super) fn on_paste(&mut self, text: &str) {
        if self.quitting.is_some() { return; }
        match &mut self.dialog {
            Some(Dialog::CrewNew(form)) => form.paste(&self.ctx, text),
            Some(Dialog::Settings(form)) => {
                if let Some((_, picker)) = &mut form.picker { picker.paste(text); }
                else if let Some((_, input)) = &mut form.editing { input.paste(text, false); }
            }
            Some(Dialog::Publish(form)) if form.field == 1 => {
                if form.topics_input.paste(text, false) {
                    form.error = None;
                    form.recompute_scan(&self.ctx);
                }
            }
            Some(Dialog::PullRemote(form)) if form.field == 1 && !form.create => {
                if form.cwd.paste(text, false) { form.error = None; }
            }
            Some(Dialog::Rename(form)) => {
                if form.title.paste(text, false) { form.error = None; }
            }
            Some(Dialog::Delete(form)) if form.native => { form.typed.paste(text, false); }
            None => {
                self.msg = None;
                if let Some(search) = &mut self.search {
                    if search.query.paste(text, false) { self.run_search(); }
                } else if let Screen::Console(console) = &mut self.screen
                    && let Err(error) = console.paste(&self.ctx, text)
                {
                    self.error(format!("{error:#}"));
                }
            }
            _ => {}
        }
    }

    /// Quits, or first asks what to do with agents that still run.
    pub(super) fn can_suspend(&mut self) -> bool {
        if self.crew_start.is_some() || self.crew_host.is_running() {
            self.info("Pause the crew before suspending frag");
            return false;
        }
        true
    }

    fn request_quit(&mut self) {
        if !self.crew_host.is_running() {
            if let Some(start) = &self.crew_start { start.cancel.cancel(); }
            self.quit = true;
        } else {
            self.dialog = Some(Dialog::QuitRunning);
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
            self.request_quit();
            return;
        }
        if keys.matches(KeyAction::Help, k) {
            self.dialog = Some(Dialog::Help);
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
            } else {
                self.info("crews live in Personal: press w to switch there, then n");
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

    /// Whether the session is a crew or a crew role session (`sessions.kind`).
    fn is_crew_kind(&self, sid: &str) -> bool {
        self.ctx.store.is_crew_session(sid).unwrap_or(false)
    }

    /// Open a team crew in the read-only console.
    fn open_team_crew(&mut self, sid: &str) {
        if self.ctx.store.has_crew(sid).unwrap_or(false) {
            if let Err(error) = self.open_console(sid.to_owned()) { self.error(format!("{error:#}")); }
        } else {
            self.open_detail_with_banner(sid, None, Some("team workspace crew — read-only".into()));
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
        if snap.is_crew() {
            return "remote crew preview · Enter opens the read-only console".into();
        }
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
            "remote rw preview — press Enter on list to continue as a crew, or f to fork privately".to_string()
        } else {
            "read-only workspace role — press f to fork a private local copy".to_string()
        }
    }

    /// Open a pulled team crew. When a sync cached a newer version of its snapshot, pull that
    /// one first (it replaces the old import), so Enter never reopens a stale crew.
    fn open_latest_team_crew(&mut self, local: &SessionRow) {
        let newer = local.remote_snap_id.as_deref()
            .and_then(|snap| self.ctx.store.get_shared_session_cache(snap).ok().flatten())
            .filter(|row| row.workspace == local.workspace && row.is_crew() && row.version > local.remote_version);
        let Some(row) = newer else { return self.open_team_crew(&local.id) };
        let cwd = Some(PathBuf::from(&local.cwd)).filter(|path| path.is_dir())
            .or_else(|| folder_path(&self.ctx.paths.home, &self.cwd).filter(|path| path.is_dir()));
        match workspace::pull_session_with(&self.ctx.store, &self.ctx.paths, &self.ctx.cfg,
            &local.workspace, &row.id, None, cwd.as_deref())
        {
            Ok(pulled) => {
                self.reload();
                self.select_session(&pulled.local_session_id);
                self.info(format!("loaded crew snapshot v{}", pulled.record.version));
                self.open_team_crew(&pulled.local_session_id);
            }
            Err(error) => {
                self.open_team_crew(&local.id);
                self.error(format!("showing v{}: loading v{} failed: {error:#}", local.remote_version, row.version));
            }
        }
    }

    fn open_local_session(&mut self, s: &SessionRow) {
        if s.workspace != "personal" && self.is_crew_kind(&s.id) {
            return self.open_latest_team_crew(s);
        }
        if self.crew_states.contains_key(&s.id) {
            if let Err(error) = self.open_console(s.id.clone()) { self.error(format!("{error:#}")); }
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
                        Ok(target) => self.open_as_crew(&target),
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
        self.open_as_crew(s);
    }

    fn open_remote_row(&mut self, snap: &SharedSessionCacheRow) {
        if launch::is_workspace_session_active(&self.ctx.paths, &self.workspace, &snap.id) {
            return self.error("session is already open in another frag window");
        }
        if let Ok(Some(local)) = self.ctx.store.session_by_remote_snap(&self.workspace, &snap.id) {
            if self.is_crew_kind(&local.id) { return self.open_latest_team_crew(&local); }
            if launch::is_session_active(&self.ctx.paths, &local.id) {
                self.active_sessions.insert(local.id);
                return self.error("session is already open in another frag window");
            }
        }
        if snap.is_crew() {
            let ws = self.workspace.clone();
            let cwd = folder_path(&self.ctx.paths.home, &self.cwd).filter(|path| path.is_dir());
            match workspace::pull_session_with(&self.ctx.store, &self.ctx.paths, &self.ctx.cfg,
                &ws, &snap.id, None, cwd.as_deref())
            {
                Ok(pulled) => {
                    self.reload();
                    self.select_session(&pulled.local_session_id);
                    self.open_team_crew(&pulled.local_session_id);
                }
                Err(error) => self.error(format!("{error:#}")),
            }
            return;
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
        let crew = self.ctx.store.has_crew(&s.id).unwrap_or(false);
        if !crew && self.is_crew_kind(&s.id) {
            self.error("crew role sessions cannot be shared");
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
                share_mode: if crew { "ro" } else { "rw" }.into(),
                redact: false,
                crew_diffs: crew.then_some(false),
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

    /// `enter` on a session: the dialog that continues it as a crew seeded from its history. A
    /// pulled shared session gives its server lease and snapshot reservation back here: the crew
    /// reads the local copy and is a separate session, nothing is written back to the shared one.
    fn open_as_crew(&mut self, s: &SessionRow) {
        if s.status == "trashed" {
            return self.error("session is in the trash; press r to restore it first");
        }
        let result = launch::ActiveSessionLock::try_acquire(&self.ctx.paths, &s.id)
            .and_then(|_source| self.open_continue(&s.id));
        self.release_workspace_open();
        if let Err(error) = result { self.error(format!("{error:#}")); }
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
        let files = trash::native_files(&self.ctx.store, &id).unwrap_or_default();
        let warning = trash::native_warning(&self.ctx.paths, &self.ctx.cfg, &id, &files);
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
        let (turns, _) = snap.snapshot().unwrap_or_default();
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
            document: Default::default(),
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
            KeyCode::Char('f') | KeyCode::Enter if d.remote_snap.as_ref().is_some_and(|s| s.is_crew()) => {
                let snap = d.remote_snap.clone().unwrap();
                self.open_remote_row(&snap);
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
                    let session = d.session.clone();
                    self.open_local_session(&session);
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
                        let (turns, _) = row.snapshot().unwrap_or_default();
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
            _ => { if s.query.key_line(k) { self.run_search(); } }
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
            Dialog::PullRemote(f) => pull_remote_key(f, k, &self.ctx),
            Dialog::Divergence(f) => divergence_key(f, k),
            Dialog::ShareSession(f) => share_session_key(f, k, &self.ctx),
            Dialog::Rename(f) => rename_key(f, k),
            Dialog::Delete(f) => delete_key(f, k),
            Dialog::Pick(f) => pick_key(f, k),
            Dialog::StopCrew { .. } => match k.code {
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
        if key.code == KeyCode::F(1) || key.code == KeyCode::Char('?')
            && !key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) && !console.typing() {
            self.dialog = Some(Dialog::Help);
            return;
        }
        if key.code == KeyCode::Esc {
            if !console.cancel() {
                let draft = console.draft().to_owned();
                let sid = console.sid.clone();
                let images = console.take_draft_images();
                if draft.trim().is_empty() && images.is_empty() { self.drafts.remove(&sid); }
                else { self.drafts.insert(sid, (draft, images)); }
                self.screen = Screen::List;
                self.search = self.search_back.take();
            }
            return;
        }
        let result = console.key(&self.ctx, key);
        self.console_action(result);
    }

    /// Carries out what a key, or a catalog that arrived, asks of the open console.
    pub(super) fn console_action(&mut self, result: Result<Option<super::console::Action>>) {
        let Screen::Console(console) = &self.screen else { return };
        let sid = console.sid.clone();
        use super::console::Action;
        let reply = matches!(result, Ok(Some(Action::Reply(..))));
        let images = matches!(result, Ok(Some(Action::Command(crate::crew::engine::Command::ImageMessage(..)))));
        let result = result.and_then(|command| {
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
                Some(Action::Retry(agent)) => {
                    self.live.retry_models(agent);
                    Ok(None)
                }
                None => Ok(None),
            }
        });
        match result {
            Ok(Some(request)) => {
                if let Screen::Console(console) = &mut self.screen {
                    if images { console.submitted_images(); }
                    if reply { console.submitted_reply(request); } else { console.submitted(request); }
                }
            }
            Ok(None) => {}
            Err(error) => self.error(format!("{error:#}")),
        }
    }

    /// Opens the dialog that continues an old session as a crew. Nothing is created or started
    /// before the user confirms it.
    pub(super) fn open_continue(&mut self, old: &str) -> Result<()> {
        let session = self.ctx.store.session(old)?;
        continue_history(&self.ctx.store, old)?;
        let mut form = CrewNew::continuing(&self.ctx, &session)?;
        if let Some(script) = &self.crew_mock { form.mock_script = Some(script.clone()); }
        self.dialog = Some(Dialog::CrewNew(Box::new(form)));
        Ok(())
    }

    /// The crew of the dialog: an idle one, or one seeded from an old session's history in frag's
    /// DB (no native resume). The old session and its native files are only read; the crew names it
    /// in a `continued` event.
    fn start_crew(&mut self, form: &mut CrewNew, bypass: bool) -> Result<()> {
        use crate::crew::{db::{self, EventInput}, engine::{Engine, NewCrew}};
        let folder = form.folder(&self.ctx)?;
        let roles = form.roles_for_start(&self.ctx, &self.live)?;
        let mut cfg = self.ctx.cfg.crew.clone();
        cfg.changes = form.changes;
        cfg.approvals = form.approvals;
        cfg.questions = form.questions;
        let routing = form.routing;
        let paths = self.ctx.paths.clone();
        let old = form.continues.clone();
        let title = form.title.trim().to_owned();
        let preset = form.preset.clone();
        let extra = form.extra(&self.ctx, &folder);
        let source = form.source();
        let cancel = std::sync::Arc::new(crate::crew::changes::GitCancellation::default());
        let worker_cancel = cancel.clone();
        let (send, result) = mpsc::channel();
        let worker = std::thread::Builder::new().name("frag-crew-start".into()).spawn(move || {
            let start = || -> Result<_> {
                let _source = old.as_ref().map(|old| launch::ActiveSessionLock::try_acquire(&paths, old)).transpose()?;
                let store = crate::store::Store::open(&paths.db)?;
                let seed = old.as_ref().map(|old| -> Result<_> {
                    Ok((old, continue_history(&store, old)?, store.session(old)?.title))
                }).transpose()?;
                let goal = seed.as_ref().map_or_else(String::new, |(old, history, title)| format!(
                    "Continue the earlier session {old} (\"{title}\") as a crew. It has no native resume: its history from frag's \
                    database follows. Read it, then continue the work; ask the user when the next step is unclear.\n\n{history}"));
                let engine_store = crate::store::Store::open(&paths.db)?;
                engine_store.conn.busy_timeout(Duration::from_secs(1))?;
                let mut engine = Engine::create_with_routing(engine_store,
                    paths, cfg, source, NewCrew {
                        title: &title, goal: &goal, folder: &folder, preset: &preset, extra: &extra,
                        bypass_confirmation: bypass.then_some("bypass"),
                    }, roles, routing)?;
                let sid = engine.id().to_owned();
                if let Some((old, history, _)) = &seed {
                    let prepared = engine.set_context(history).and_then(|()| db::event(&store.conn, &sid, EventInput {
                        kind: "continued", role: None, task: None, parent: None,
                        text: &format!("Continues session {old}"), payload: serde_json::json!({"session": old}) }).map(drop));
                    if let Err(error) = prepared {
                        engine.cancel_start()?;
                        return Err(error);
                    }
                }
                Ok(engine)
            };
            let _ = send.send(crate::crew::changes::with_git_cancellation(worker_cancel, start));
        })?;
        self.crew_start = Some(CrewStart { result, worker, cancel, mock: form.mock_script.clone() });
        form.starting = true;
        Ok(())
    }

    fn poll_crew_start(&mut self) {
        if self.quit || self.quitting.is_some() { return; }
        let Some(start) = self.crew_start.as_ref() else { return };
        let result = match start.result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(anyhow::anyhow!("crew start worker stopped")),
        };
        let start = self.crew_start.take().unwrap();
        let _ = start.worker.join();
        let attached = matches!(&self.dialog, Some(Dialog::CrewNew(form)) if form.starting);
        let result = result.and_then(|engine| {
            let sid = engine.id().to_owned();
            let hosted = crate::crew::engine::host_new(engine, self.crew_host.changes())?;
            self.crew_host.register(sid.clone(), hosted);
            self.crew_mock = start.mock;
            self.reload();
            if attached {
                self.dialog = None;
                self.select_session(&sid);
                self.open_console(sid)?;
            } else {
                self.info(format!("Crew {} started", cli::short(&sid)));
            }
            Ok(())
        });
        if let Err(error) = result {
            let message = format!("{error:#}");
            if let Some(Dialog::CrewNew(form)) = &mut self.dialog && form.starting {
                form.starting = false;
                form.error = Some(message);
            } else {
                self.error(message);
            }
        }
    }

    fn open_console(&mut self, sid: String) -> Result<()> {
        let external = !self.crew_host.contains(&sid) && launch::is_session_active(&self.ctx.paths, &sid);
        if !external && !self.crew_host.contains(&sid) && self.ctx.store.conn.query_row(
            "SELECT status='waiting' AND json_type(runtime_json,'$.waiting.Permission')='object'
                AND json_type(runtime_json,'$.active')='object' AND json_extract(runtime_json,'$.fixture') IS NULL
             FROM crews WHERE session_id=?1", [&sid], |row| row.get::<_, Option<bool>>(0),
        )? == Some(true) {
            crate::crew::engine::Engine::restore(crate::store::Store::open(&self.ctx.paths.db)?,
                self.ctx.paths.clone(), &sid, self.crew_source()?)?;
        }
        let mut console = Console::open(&self.ctx, sid.clone(), external)?;
        console.set_live(&self.ctx, &self.live);
        if let Some((draft, images)) = self.drafts.remove(&sid) {
            console.restore_draft(&draft);
            console.restore_draft_images(images);
        }
        if self.search.is_some() {
            self.search_back = self.search.take();
        }
        self.screen = Screen::Console(Box::new(console));
        Ok(())
    }

    fn crew_new_key(&mut self, mut form: Box<CrewNew>, key: KeyEvent) {
        if form.starting {
            if self.ctx.cfg.keys.matches(KeyAction::Quit, key) {
                self.request_quit();
            } else if key.code == KeyCode::Esc {
                self.info("Crew starting…");
            } else {
                self.dialog = Some(Dialog::CrewNew(form));
            }
            return;
        }
        let result = (|| -> Result<bool> {
            match form.key(&self.ctx, &mut self.live, key)? {
                crew_new::Action::Cancel => return Ok(true),
                crew_new::Action::Keep => {}
                crew_new::Action::Save(name) => {
                    self.save_crew_preset(&name, &form.roles)?;
                    form.saved(name);
                }
                action @ (crew_new::Action::Start | crew_new::Action::StartBypass) => {
                    anyhow::ensure!(self.crew_start.is_none(), "A crew is already starting");
                    self.start_crew(&mut form, matches!(action, crew_new::Action::StartBypass))?;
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
                        if self.is_crew_kind(&session_id) {
                            self.reload();
                            self.open_team_crew(&session_id);
                            return;
                        }
                        if f.share_as_private {
                            let _ = self.ctx.store.set_session_workspace_sync(&session_id, "private", None, 0, 0);
                        }
                        self.screen = Screen::List;
                        self.search = None;
                        self.search_back = None;
                        self.reload();
                        self.select_session(&session_id);
                        match self.ctx.store.session(&session_id) {
                            Ok(row) => self.open_as_crew(&row),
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
                                Ok(row) => self.open_as_crew(&row),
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
                        self.open_as_crew(&row);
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
                    ShareSessionMode::Share { workspaces, ws_sel, share_mode, redact, crew_diffs, scan, .. } => {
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
                        if let Some(diffs) = *crew_diffs {
                            let opts = ShareSessionOpts {
                                session: f.sid.clone(), workspace: ws_name, mode: "ro".into(),
                                topics: Vec::new(), include_tools: false, diffs, redact: *redact, dry_run: false,
                            };
                            match workspace::share_session(&self.ctx.store, &self.ctx.paths, &self.ctx.cfg, opts) {
                                Ok(result) => {
                                    if let Some(record) = result.record {
                                        self.info(format!("shared read-only crew snapshot {} (v{})", record.id, record.version));
                                    }
                                }
                                Err(error) => {
                                    f.error = Some(format!("{error:#}"));
                                    self.dialog = Some(Dialog::ShareSession(f));
                                }
                            }
                            return;
                        }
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
                f.load_local(&self.ctx);
                if self.live.hurry_quota(&f.shown()) { self.info("refreshing live quotas…"); }
                else { self.info("quotas are asked at most every 5 minutes"); }
            }
            _ => {}
        }
        self.dialog = Some(Dialog::Usage(f));
    }

    /// The default spec of a crew role as `default` shows it.
    fn crew_default(&self, role: crate::crew::model::Role) -> crate::crew::config::RoleConfig {
        self.ctx.cfg.crew.preset("default").ok().and_then(|roles| roles.get(&role).cloned().flatten())
            .or_else(|| self.ctx.cfg.crew.roles.get(&role).cloned())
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

    /// The name of a preset is typed; enter saves it.
    fn settings_edit_key(&mut self, f: &mut SettingsForm, old: String, mut text: Input, k: KeyEvent) {
        match k.code {
            KeyCode::Esc => {}
            KeyCode::Enter if !text.trim().is_empty() => {
                let value = text.trim().to_owned();
                if self.roles_tab_apply(f, |app| {
                    crate::config::rename_crew_preset(&app.ctx.paths, &old, &value)?;
                    Ok(format!("preset {old} renamed to {value}"))
                }) { return; }
                f.editing = Some((old, text));
            }
            _ => {
                text.key_line(k);
                f.editing = Some((old, text));
            }
        }
    }

    fn settings_picker_key(&mut self, f: &mut SettingsForm, role: crate::crew::model::Role, mut picker: Picker, k: KeyEvent) {
        use crew_picker::{Action, Choice, Data};
        let agent = picker.agent();
        let action = picker.key(k, Data { catalog: self.live.models(agent), agents: &self.ctx.cfg.enabled_agents(),
            quotas: &self.live.quotas(&self.ctx.cfg), hints: &[] });
        let choice = match action {
            Action::Cancel => return,
            Action::Apply(Choice::Agent(new)) if new == agent => return,
            Action::Apply(choice) => choice,
            Action::Keep | Action::Retry(_) => {
                if let Action::Retry(agent) = action { self.live.retry_models(agent); }
                f.picker = Some((role, picker));
                return;
            }
        };
        self.roles_tab_apply(f, |app| {
            let mut spec = app.crew_default(role);
            match choice {
                // No model: the new agent's own default, also when that changes later.
                Choice::Agent(agent) => {
                    let effort = match app.live.models(agent) {
                        State::Ready(models, _) => crew_picker::find_model(models, "").map(|model| crew_picker::valid_effort(model, "").to_owned()),
                        _ => None,
                    };
                    spec = crate::crew::config::RoleConfig { agent, model: String::new(),
                        effort: effort.unwrap_or_default(), subagents: Vec::new() };
                }
                Choice::Model { id, effort } => (spec.model, spec.effort) = (id, effort),
                Choice::Effort(effort) => spec.effort = effort,
            }
            crate::config::save_crew_role_default(&app.ctx.paths, role, Some(&spec))?;
            Ok(format!("{role} default: {} {} {}", spec.agent.name(), settings::stored_model(&spec.model), spec.effort))
        });
    }

    fn settings_key(&mut self, mut f: SettingsForm, k: KeyEvent) {
        if let Some((role, picker)) = f.picker.take() {
            self.settings_picker_key(&mut f, role, picker, k);
            self.dialog = Some(Dialog::Settings(f));
            return;
        }
        if let Some((edit, text)) = f.editing.take() {
            self.settings_edit_key(&mut f, edit, text, k);
            self.dialog = Some(Dialog::Settings(f));
            return;
        }
        if let Some(action) = f.capturing_key {
            if k.code == KeyCode::Esc {
                f.capturing_key = None;
                self.info("cancelled");
            } else if let Some(spec) = format_key_event(k) {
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
                    (settings::Kind::CrewRole(role), KeyCode::Char('a' | 'm' | 'e') | KeyCode::Enter) => {
                        let spec = self.crew_default(role);
                        let kind = match k.code {
                            KeyCode::Char('a') => crew_picker::Kind::Agent,
                            KeyCode::Char('e') => crew_picker::Kind::Effort,
                            _ => crew_picker::Kind::Model,
                        };
                        if !matches!(kind, crew_picker::Kind::Agent) && !self.ctx.cfg.agent_enabled(spec.agent) {
                            self.error(format!("{} is disabled; choose an enabled agent with a", spec.agent.name()));
                        } else {
                            f.picker = Some((role, Picker::new(kind, crew_state::role_name(role), spec.agent, &spec.model, &spec.effort)));
                        }
                    }
                    (settings::Kind::CrewRole(role), KeyCode::Char('x')) => {
                        self.roles_tab_apply(&mut f, |app| {
                            crate::config::save_crew_role_default(&app.ctx.paths, role, None)?;
                            Ok(format!("{role} default back to the built-in one"))
                        });
                    }
                    (settings::Kind::CrewPreset(name), KeyCode::Char('r') | KeyCode::Enter) => f.editing = Some((name.clone(), name.into())),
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
            _ => {
                if f.field == 1 && f.topics_input.key_line(k) {
                    f.error = None;
                    f.recompute_scan(&self.ctx);
                }
            }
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
        // Probing takes shared locks briefly. Let the start worker acquire its exclusive locks first.
        if self.crew_start.is_some() { return; }
        self.active_sessions = launch::active_session_ids(&self.ctx.paths);
        self.active_sessions_checked = Instant::now();
    }

    /// Polls running agents and dialogs. Returns true while the screen animates.
    pub fn tick(&mut self) -> bool {
        let starting = self.crew_start.is_some();
        self.poll_crew_start();
        let (crew_changed, completed) = self.crew_host.poll();
        if crew_changed && let Err(error) = self.notifier.observe(&self.ctx.store.conn, self.ctx.cfg.crew.notify) {
            self.error(format!("notifications: {error:#}"));
        }
        let version = self.ctx.store.conn.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
            .unwrap_or(self.crew_db_version);
        let db_changed = version != self.crew_db_version;
        self.crew_db_version = version;
        self.crew_stale |= crew_changed || db_changed;
        let due = self.crew_start.is_none() && self.crew_stale && self.crew_reloaded.elapsed() >= CREW_RELOAD;
        if due { self.crew_stale = false; self.crew_reloaded = Instant::now(); }
        let in_console = matches!(self.screen, Screen::Console(_));
        // The list is only reloaded while it can be seen; it catches up when the console closes.
        if (due && !in_console) || (!in_console && self.list_stale) {
            self.list_stale = false;
            self.reload();
        } else if due {
            self.list_stale = true;
        }
        let mut diff_busy = false;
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
            diff_busy = console.poll_diff(&self.ctx.paths.data_dir);
            match console.poll_message(&self.ctx) {
                Ok(busy) => diff_busy |= busy,
                Err(error) => problem = Some(format!("{error:#}")),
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
        self.tick_live(now_ms());
        if let Some(since) = self.quitting {
            if !self.crew_host.is_running() || since.elapsed() >= Duration::from_secs(3) {
                self.quit = true;
            }
            self.busy = Some(self.quit_status());
            return true;
        }
        let animating = match &mut self.dialog {
            Some(Dialog::Usage(f)) => self.live.refreshing(&f.shown()),
            Some(Dialog::CrewNew(f)) => {
                f.poll_size(&self.ctx);
                f.size_busy() || self.crew_host.is_running()
            }
            _ => diff_busy || self.crew_host.is_running(),
        };
        starting || animating
    }

    /// Tells the live service what is shown and gives the open screen its current numbers.
    pub(super) fn tick_live(&mut self, now: i64) {
        let enabled = self.ctx.cfg.enabled_agents();
        let mut need = Need::default();
        if let Screen::Console(console) = &self.screen {
            need.quota.extend(console.quota_agents(&enabled));
            if console.shows_models() { need.models.clone_from(&enabled); }
        }
        match &self.dialog {
            Some(Dialog::CrewNew(_)) => {
                need.quota.extend(&enabled);
                need.models.clone_from(&enabled);
            }
            Some(Dialog::Settings(f)) if f.tab == Tab::Roles => {
                if f.picker.is_some() { need.quota.extend(&enabled); }
                need.models.clone_from(&enabled);
            }
            Some(Dialog::Usage(f)) => need.quota.extend(f.shown()),
            _ => {}
        }
        // Agy saves its model as a label: ask for the models once to know the id.
        let agy = AgentKind::Agy;
        let label = &self.ctx.cfg.agents.agy.default_model;
        if enabled.contains(&agy) && !need.models.contains(&agy) && !label.is_empty() && !crate::adapters::valid_model(label)
            && !matches!(self.live.models(agy), State::Ready(..))
        {
            need.models.push(agy);
        }
        need.quota.retain(|agent| enabled.contains(agent));
        self.live.tick(&self.ctx.paths, &self.ctx.cfg, &need, now);
        if let State::Ready(models, _) = self.live.models(agy) {
            self.ctx.cfg.resolve_agy_label(models);
            if let Some(Dialog::CrewNew(form)) = &mut self.dialog { form.resolve_agy_label(models); }
        }
        let quotas = self.live.quotas(&self.ctx.cfg);
        if let Some(Dialog::CrewNew(form)) = &mut self.dialog { form.quotas = quotas; }
        if let Screen::Console(console) = &mut self.screen {
            console.set_live(&self.ctx, &self.live);
            let result = console.asked();
            if !matches!(result, Ok(None)) { self.console_action(result); }
        }
    }

    /// Releases the workspace reservation and pauses running crews before quitting.
    pub fn shutdown(&mut self) {
        self.mouse.clipboard.shutdown();
        if let Some(start) = self.crew_start.take() {
            start.cancel.cancel();
            let _ = start.worker.join();
            match start.result.try_recv() {
                Ok(Ok(engine)) => {
                    if let Err(error) = engine.cancel_start() { eprintln!("Crew start cleanup failed: {error:#}"); }
                }
                Ok(Err(error)) if !format!("{error:#}").contains("cancelled")
                    || format!("{error:#}").contains("cleanup failed") => eprintln!("Crew start: {error:#}"),
                _ => {}
            }
        }
        self.crew_host.shutdown(&self.ctx.store, self.quitting.is_some());
        self.release_workspace_open();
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
        ShareSessionMode::Share { workspaces, ws_sel, share_mode, redact, crew_diffs, field, .. } => {
            match k.code {
                KeyCode::Esc | KeyCode::Char('q') => Outcome::Close,
                KeyCode::Enter => Outcome::Done,
                KeyCode::Char('x') => {
                    *redact = !*redact;
                    Outcome::Keep
                }
                _ if nav(field, if crew_diffs.is_some() { 4 } else { 3 }, k) => Outcome::Keep,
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
                        1 if crew_diffs.is_none() && k.code != KeyCode::Char(' ') => {
                            *share_mode = if share_mode == "rw" { "ro".into() } else { "rw".into() };
                        }
                        2 => {
                            *redact = !*redact;
                        }
                        3 => {
                            if let Some(diffs) = crew_diffs {
                                *diffs = !*diffs;
                                recompute = true;
                            }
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
