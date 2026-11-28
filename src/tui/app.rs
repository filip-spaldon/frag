//! TUI state and key handling. No terminal access here, so it is testable with an in-memory store.

use crate::adapters;
use crate::cli::{self, Ctx};
use crate::ingest;
use crate::launch;
use crate::model::{AgentKind, ItemKind, est_tokens};
use crate::store::{ItemRow, SearchHit, SegmentRow, SessionFilter, SessionRow, Visibility};
use crate::transfer_run::{self, Preview};
use crate::trash;
use anyhow::{Context, Result, bail};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::widgets::TableState;
use std::path::PathBuf;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum View {
    Active,
    Archived,
    /// Active sessions that the curation rules hide (subagents, one-shot runs, ...).
    Hidden,
    Trashed,
}

impl View {
    pub fn label(self) -> &'static str {
        match self {
            View::Active => "active",
            View::Archived => "archived",
            View::Hidden => "hidden",
            View::Trashed => "trashed",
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
            Filter::All => "all".into(),
            Filter::Agent(a) => format!("agent {a}"),
            Filter::Cwd => "cwd".into(),
        }
    }
    fn next(self) -> Self {
        match self {
            Filter::All => Filter::Agent(AgentKind::Claude),
            Filter::Agent(AgentKind::Claude) => Filter::Agent(AgentKind::Codex),
            Filter::Agent(AgentKind::Codex) => Filter::Cwd,
            Filter::Cwd => Filter::All,
        }
    }
}

pub struct Msg {
    pub text: String,
    pub err: bool,
}

/// Something that needs the real terminal; the main loop suspends the TUI to run it.
#[derive(Clone, Debug)]
pub enum Pending {
    Resume { sid: String },
    New { agent: AgentKind, model: String, effort: String, cwd: PathBuf, title: Option<String> },
    Transfer { sid: String, target: AgentKind, model: String, effort: String, mode: String, cap: Option<u64> },
}

// ---------- forms ----------

#[derive(Clone, Debug)]
pub struct Choice {
    pub items: Vec<String>,
    pub idx: usize,
}

impl Choice {
    fn new(items: Vec<String>, current: &str) -> Self {
        let mut items = items;
        if !current.is_empty() && !items.iter().any(|i| i == current) {
            items.insert(0, current.to_string());
        }
        let idx = items.iter().position(|i| i == current).unwrap_or(0);
        Choice { items, idx }
    }
    pub fn cur(&self) -> &str {
        self.items.get(self.idx).map(String::as_str).unwrap_or("")
    }
    fn step(&mut self, d: i32) {
        if self.items.is_empty() {
            return;
        }
        let n = self.items.len() as i32;
        self.idx = ((self.idx as i32 + d).rem_euclid(n)) as usize;
    }
}

fn model_choice(ctx: &Ctx, a: AgentKind) -> Choice {
    let cfg = ctx.cfg.agent(a);
    Choice::new(adapters::adapter(a, &ctx.paths).models(cfg), &cfg.default_model)
}

fn effort_choice(ctx: &Ctx, a: AgentKind) -> Choice {
    let cfg = ctx.cfg.agent(a);
    Choice::new(cfg.efforts.clone(), &cfg.default_effort)
}

pub struct NewForm {
    pub agent: AgentKind,
    pub model: Choice,
    pub effort: Choice,
    pub cwd: String,
    pub title: String,
    pub field: usize,
    pub error: Option<String>,
}

impl NewForm {
    pub const FIELDS: usize = 5;
    fn new(ctx: &Ctx, cwd: &str) -> Self {
        let agent = AgentKind::Claude;
        NewForm {
            agent,
            model: model_choice(ctx, agent),
            effort: effort_choice(ctx, agent),
            cwd: cwd.to_string(),
            title: String::new(),
            field: 0,
            error: None,
        }
    }
    fn set_agent(&mut self, ctx: &Ctx, a: AgentKind) {
        self.agent = a;
        self.model = model_choice(ctx, a);
        self.effort = effort_choice(ctx, a);
    }
}

pub struct TransferForm {
    pub sid: String,
    pub title: String,
    pub last_agent: AgentKind,
    pub target: AgentKind,
    pub model: Choice,
    pub effort: Choice,
    pub mode: Choice,
    pub cap: Option<u64>,
    pub cap_default: u64,
    /// Text of the budget cap while it is being edited (`e`).
    pub editing: Option<String>,
    pub field: usize,
    pub preview: Result<Preview, String>,
}

impl TransferForm {
    pub const FIELDS: usize = 4;
    fn new(ctx: &Ctx, sid: &str, title: &str, last_agent: AgentKind) -> Self {
        let target = last_agent.other();
        let mut f = TransferForm {
            sid: sid.to_string(),
            title: title.to_string(),
            last_agent,
            target,
            model: model_choice(ctx, target),
            effort: effort_choice(ctx, target),
            mode: Choice::new(vec!["auto".into(), "native".into(), "seeded".into()], &ctx.cfg.transfer.mode),
            cap: None,
            cap_default: ctx.cfg.transfer.max_tokens,
            editing: None,
            field: 0,
            preview: Err(String::new()),
        };
        f.recompute(ctx);
        f
    }
    fn recompute(&mut self, ctx: &Ctx) {
        self.preview = transfer_run::preview(ctx, &self.sid, self.target, Some(self.model.cur()), Some(self.mode.cur()), self.cap)
            .map_err(|e| format!("{e:#}"));
    }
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
    New(NewForm),
    Transfer(Box<TransferForm>),
    Delete(DeleteForm),
    Pick(PickForm),
    Help,
}

enum Outcome {
    Keep,
    Close,
    Done,
}

// ---------- detail ----------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LineKind {
    Head,
    Text,
    Marker,
    Output,
}

#[derive(Clone, Debug)]
pub struct DLine {
    pub text: String,
    pub kind: LineKind,
    pub turn: i64,
}

pub struct Detail {
    pub session: SessionRow,
    pub segs: Vec<SegmentRow>,
    pub items: Vec<ItemRow>,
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
        let mut cur = String::new();
        let mut n = 0usize;
        for word in raw.split(' ') {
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

impl Detail {
    /// Builds the dialog lines for `width`; cheap when the width did not change.
    pub fn ensure_lines(&mut self, width: usize) {
        if self.built_width == width && !self.lines.is_empty() {
            return;
        }
        self.built_width = width;
        let w = width.saturating_sub(2).max(10);
        let mut lines = Vec::new();
        for it in &self.items {
            let text = it.text.as_deref().unwrap_or("");
            match it.kind {
                ItemKind::User | ItemKind::Assistant => {
                    let who = if it.kind == ItemKind::User { "user".to_string() } else { it.agent.to_string() };
                    lines.push(DLine { text: format!("t{} {}:", it.turn, who), kind: LineKind::Head, turn: it.turn });
                    for l in wrap_text(text, w) {
                        lines.push(DLine { text: format!("  {l}"), kind: LineKind::Text, turn: it.turn });
                    }
                }
                ItemKind::CompactSummary => lines.push(DLine {
                    text: format!("[t{} compact summary, {} chars]", it.turn, text.chars().count()),
                    kind: LineKind::Marker,
                    turn: it.turn,
                }),
                ItemKind::Tool => {
                    let m = it.marker.as_deref().or(it.tool_name.as_deref()).unwrap_or("tool");
                    lines.push(DLine { text: format!("  [t{} {}]", it.turn, m.replace('\n', " ")), kind: LineKind::Marker, turn: it.turn });
                    if self.show_tools {
                        if let Some(out) = it.tool_output.as_deref().filter(|o| !o.is_empty()) {
                            let cut: String = out.chars().take(1500).collect();
                            let mut ls = wrap_text(&cut, w.saturating_sub(4));
                            let more = ls.len() > 12 || out.chars().count() > 1500;
                            ls.truncate(12);
                            let err = if it.tool_error == Some(true) { " (error)" } else { "" };
                            lines.push(DLine { text: format!("    output{err}:"), kind: LineKind::Output, turn: it.turn });
                            for l in ls {
                                lines.push(DLine { text: format!("      {l}"), kind: LineKind::Output, turn: it.turn });
                            }
                            if more {
                                lines.push(DLine { text: "      …(truncated)".into(), kind: LineKind::Output, turn: it.turn });
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        self.lines = lines;
        if let Some(t) = self.jump.take() {
            self.scroll = self.lines.iter().position(|l| l.turn >= t).unwrap_or(0);
        }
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
    pub hits: Vec<SearchHit>,
    pub sel: usize,
}

pub enum Screen {
    List,
    Detail(Box<Detail>),
}

pub struct App {
    pub ctx: Ctx,
    pub view: View,
    pub filter: Filter,
    pub sessions: Vec<SessionRow>,
    pub sel: usize,
    pub table: TableState,
    pub screen: Screen,
    pub search: Option<Search>,
    pub dialog: Option<Dialog>,
    pub msg: Option<Msg>,
    /// Shown instead of the message while a blocking step runs.
    pub busy: Option<String>,
    pub quit: bool,
    pub pending: Option<Pending>,
    pub want_refresh: bool,
    pub cwd: String,
}

impl App {
    pub fn new(ctx: Ctx) -> Self {
        let cwd = std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        Self::with_cwd(ctx, cwd)
    }

    pub fn with_cwd(ctx: Ctx, cwd: String) -> Self {
        let mut a = App {
            ctx,
            view: View::Active,
            filter: Filter::All,
            sessions: Vec::new(),
            sel: 0,
            table: TableState::default(),
            screen: Screen::List,
            search: None,
            dialog: None,
            msg: None,
            busy: None,
            quit: false,
            pending: None,
            want_refresh: false,
            cwd,
        };
        a.reload();
        a
    }

    fn info(&mut self, t: impl Into<String>) {
        self.msg = Some(Msg { text: t.into(), err: false });
    }

    fn error(&mut self, t: impl Into<String>) {
        self.msg = Some(Msg { text: t.into(), err: true });
    }

    pub fn selected(&self) -> Option<&SessionRow> {
        self.sessions.get(self.sel)
    }

    /// Reloads the list for the current view and filter, keeping the selection by id.
    pub fn reload(&mut self) {
        let keep = self.selected().map(|s| s.id.clone());
        let f = SessionFilter {
            agent: if let Filter::Agent(a) = self.filter { Some(a) } else { None },
            cwd_prefix: (self.filter == Filter::Cwd).then(|| self.cwd.clone()),
            statuses: vec![self.view.status().to_string()],
            visibility: self.view.visibility(),
            limit: None,
        };
        match self.ctx.store.list_sessions(&f) {
            Ok(rows) => self.sessions = rows,
            Err(e) => self.error(format!("loading sessions: {e:#}")),
        }
        self.sel = keep.and_then(|id| self.sessions.iter().position(|s| s.id == id)).unwrap_or(self.sel);
        self.sel = self.sel.min(self.sessions.len().saturating_sub(1));
    }

    /// Incremental ingest and trash purge, without touching the terminal.
    pub fn refresh(&mut self) {
        match ingest::run(&self.ctx.store, &self.ctx.paths, &self.ctx.cfg, false) {
            Ok(r) => {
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

    /// Runs a launch in the real terminal (the caller has suspended the TUI), then refreshes.
    pub fn execute(&mut self, p: Pending) {
        let res = self.run_pending(&p);
        match res {
            Ok(out) if out.success => self.info("back from the agent"),
            Ok(_) => self.error("the agent exited with an error"),
            Err(e) => self.error(format!("{e:#}")),
        }
        self.refresh();
        if let Screen::Detail(d) = &self.screen {
            let id = d.session.id.clone();
            self.open_detail(&id, None);
        }
    }

    fn run_pending(&self, p: &Pending) -> Result<launch::LaunchOutcome> {
        let ctx = &self.ctx;
        match p {
            Pending::Resume { sid } => {
                let spec = cli::resume_spec(ctx, sid, None, None, None)?;
                cli::finish_quiet(ctx, sid, launch::launch(ctx, &spec))
            }
            Pending::New { agent, model, effort, cwd, title } => {
                let (sid, spec) = cli::new_spec(ctx, *agent, Some(model.clone()), Some(effort.clone()), cwd.clone(), title.as_deref(), None)?;
                cli::finish_quiet(ctx, &sid, launch::launch(ctx, &spec))
            }
            Pending::Transfer { sid, target, model, effort, mode, cap } => {
                let segs = ctx.store.session_segments(sid)?;
                let last = segs.last().context("session has no segments")?;
                let res = if last.agent == *target {
                    let spec = cli::resume_spec(ctx, sid, Some(model.clone()), Some(effort.clone()), None)?;
                    launch::launch(ctx, &spec)
                } else {
                    transfer_run::transfer_and_launch(ctx, sid, *target, Some(model.clone()), Some(effort.clone()), Some(mode.clone()), None, *cap)
                };
                cli::finish_quiet(ctx, sid, res)
            }
        }
    }

    // ---------- keys ----------

    pub fn on_key(&mut self, k: KeyEvent) {
        if k.kind == KeyEventKind::Release {
            return;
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
        } else {
            self.list_key(k);
        }
    }

    fn list_key(&mut self, k: KeyEvent) {
        let n = self.sessions.len();
        match k.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('?') => self.dialog = Some(Dialog::Help),
            KeyCode::Down | KeyCode::Char('j') => self.sel = (self.sel + 1).min(n.saturating_sub(1)),
            KeyCode::Up | KeyCode::Char('k') => self.sel = self.sel.saturating_sub(1),
            KeyCode::PageDown => self.sel = (self.sel + 10).min(n.saturating_sub(1)),
            KeyCode::PageUp => self.sel = self.sel.saturating_sub(10),
            KeyCode::Char('g') | KeyCode::Home => self.sel = 0,
            KeyCode::Char('G') | KeyCode::End => self.sel = n.saturating_sub(1),
            KeyCode::Enter => self.act_resume(),
            KeyCode::Char('t') => self.open_transfer(),
            KeyCode::Char('n') => self.dialog = Some(Dialog::New(NewForm::new(&self.ctx, &self.cwd))),
            KeyCode::Char('/') => self.search = Some(Search { query: String::new(), hits: Vec::new(), sel: 0 }),
            KeyCode::Char('f') => {
                self.filter = self.filter.next();
                self.reload();
            }
            KeyCode::Char('A') | KeyCode::Tab => {
                self.view = self.view.next();
                self.sel = 0;
                self.reload();
            }
            KeyCode::Char('v') => {
                if let Some(id) = self.selected().map(|s| s.id.clone()) {
                    self.open_detail(&id, None);
                }
            }
            KeyCode::Char('a') => self.set_status("archived"),
            KeyCode::Char('r') => self.reopen_selected(),
            KeyCode::Char('d') => self.open_delete(),
            KeyCode::Char('m') => self.open_pick(),
            KeyCode::Char('R') => self.want_refresh = true,
            _ => {}
        }
    }

    fn act_resume(&mut self) {
        let Some(s) = self.selected() else { return };
        if s.status == "trashed" {
            return self.error("session is in the trash; press r to restore it first");
        }
        if s.chain.is_empty() {
            return self.error("session has no segments");
        }
        self.pending = Some(Pending::Resume { sid: s.id.clone() });
    }

    fn open_transfer(&mut self) {
        let Some(s) = self.selected() else { return };
        if s.status == "trashed" {
            return self.error("session is in the trash; press r to restore it first");
        }
        let Some(last) = s.chain.last().copied() else { return self.error("session has no segments") };
        let (id, title) = (s.id.clone(), s.title.clone());
        self.dialog = Some(Dialog::Transfer(Box::new(TransferForm::new(&self.ctx, &id, &title, last))));
    }

    fn open_delete(&mut self) {
        let Some(s) = self.selected() else { return };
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
        let from = s.id.clone();
        let segs = self.ctx.store.session_segments(&from).unwrap_or_default();
        if segs.is_empty() {
            return self.error("session has no segments");
        }
        let mut targets = Vec::new();
        for st in ["active", "archived"] {
            if let Ok(r) = self.ctx.store.list_sessions(&SessionFilter { statuses: vec![st.into()], ..Default::default() }) {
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
            Ok(n) if n > 0 => self.info(format!("{} -> active, {n} native file(s) restored", cli::short(&id))),
            Ok(_) => self.info(format!("{} -> active", cli::short(&id))),
            Err(e) => self.error(format!("{e:#}")),
        }
        self.reload();
    }

    pub fn open_detail(&mut self, sid: &str, jump: Option<i64>) {
        let built = (|| -> Result<Detail> {
            let session = self.ctx.store.session(sid)?;
            let segs = self.ctx.store.session_segments(sid)?;
            let items = self.ctx.store.session_items(sid, false)?;
            Ok(Detail { session, segs, items, show_tools: false, lines: Vec::new(), built_width: 0, scroll: 0, jump, view_h: 20 })
        })();
        match built {
            Ok(mut d) => {
                // Keep the scroll position when reopening the same session after a launch.
                if let Screen::Detail(old) = &self.screen {
                    if old.session.id == sid && jump.is_none() {
                        d.scroll = old.scroll;
                        d.show_tools = old.show_tools;
                        if d.show_tools {
                            if let Ok(items) = self.ctx.store.session_items(sid, true) {
                                d.items = items;
                            }
                        }
                    }
                }
                self.screen = Screen::Detail(Box::new(d));
            }
            Err(e) => self.error(format!("{e:#}")),
        }
    }

    fn detail_key(&mut self, k: KeyEvent) {
        let Screen::Detail(d) = &mut self.screen else { return };
        let page = d.view_h.saturating_sub(1).max(1) as isize;
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') => self.screen = Screen::List,
            KeyCode::Down | KeyCode::Char('j') => d.scroll_by(1),
            KeyCode::Up | KeyCode::Char('k') => d.scroll_by(-1),
            KeyCode::PageDown | KeyCode::Char(' ') => d.scroll_by(page),
            KeyCode::PageUp => d.scroll_by(-page),
            KeyCode::Char('g') | KeyCode::Home => d.scroll = 0,
            KeyCode::Char('G') | KeyCode::End => d.scroll = d.max_scroll(),
            KeyCode::Char('o') => {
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
            KeyCode::Enter => {
                let id = d.session.id.clone();
                self.select_session(&id);
                self.act_resume();
            }
            KeyCode::Char('t') => {
                let id = d.session.id.clone();
                self.select_session(&id);
                self.open_transfer();
            }
            _ => {}
        }
    }

    /// Makes `id` the selected list row (when visible) so list actions apply to it.
    fn select_session(&mut self, id: &str) {
        if let Some(i) = self.sessions.iter().position(|s| s.id == id) {
            self.sel = i;
        } else if let Ok(s) = self.ctx.store.session(id) {
            self.sessions.insert(0, s);
            self.sel = 0;
        }
    }

    // ---------- search ----------

    fn run_search(&mut self) {
        let Some(s) = &self.search else { return };
        let q = s.query.clone();
        match self.ctx.store.search(&q, None, 100, self.view == View::Hidden) {
            Ok(h) => {
                if let Some(s) = &mut self.search {
                    s.hits = h;
                    s.sel = 0;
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
            KeyCode::Enter => {
                let Some(h) = s.hits.get(s.sel).cloned() else { return };
                let off = self.ctx.store.turn_offsets(&h.session_id).ok().and_then(|m| m.get(&h.segment_id).copied()).unwrap_or(0);
                self.search = None;
                self.open_detail(&h.session_id, Some(off + h.turn));
            }
            _ => {}
        }
    }

    // ---------- dialogs ----------

    fn dialog_key(&mut self, k: KeyEvent) {
        let Some(mut d) = self.dialog.take() else { return };
        let out = match &mut d {
            Dialog::Help => {
                if matches!(k.code, KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('?') | KeyCode::Enter) {
                    Outcome::Close
                } else {
                    Outcome::Keep
                }
            }
            Dialog::New(f) => new_key(f, k, &self.ctx),
            Dialog::Transfer(f) => transfer_key(f, k, &self.ctx),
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
            Dialog::New(mut f) => match self.new_pending(&f) {
                Ok(p) => self.pending = Some(p),
                Err(e) => {
                    f.error = Some(format!("{e:#}"));
                    self.dialog = Some(Dialog::New(f));
                }
            },
            Dialog::Transfer(f) => {
                self.pending = Some(Pending::Transfer {
                    sid: f.sid.clone(),
                    target: f.target,
                    model: f.model.cur().to_string(),
                    effort: f.effort.cur().to_string(),
                    mode: f.mode.cur().to_string(),
                    cap: f.cap,
                })
            }
            Dialog::Delete(f) => {
                let res = if f.native {
                    trash::trash_native(&self.ctx.store, &self.ctx.paths, &f.sid).map(|n| format!("trashed, {n} native file(s) moved"))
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
            Dialog::Help => {}
        }
    }

    fn new_pending(&self, f: &NewForm) -> Result<Pending> {
        let raw = f.cwd.trim();
        let expanded = match raw.strip_prefix('~') {
            Some(rest) => format!("{}{}", self.ctx.paths.home.display(), rest),
            None => raw.to_string(),
        };
        let cwd = PathBuf::from(&expanded).canonicalize().with_context(|| format!("cwd {expanded}"))?;
        if !cwd.is_dir() {
            bail!("{} is not a directory", cwd.display());
        }
        let title = f.title.trim();
        Ok(Pending::New {
            agent: f.agent,
            model: f.model.cur().to_string(),
            effort: f.effort.cur().to_string(),
            cwd,
            title: (!title.is_empty()).then(|| title.to_string()),
        })
    }

    // ---------- derived data for the UI ----------

    pub fn size_k(&self, s: &SessionRow) -> String {
        format!("~{}k tok", (cli::size_tokens(&self.ctx.cfg, s) + 500) / 1000)
    }

    pub fn detail_sizes(&self, d: &Detail) -> String {
        let cpt = d.session.chain.last().map(|a| self.ctx.cfg.agent(*a).chars_per_token).unwrap_or(3.0);
        let k = |c: i64| format!("~{}k", (est_tokens(c, cpt) + 500) / 1000);
        let s = &d.session;
        format!("size: dialog {} | markers {} | tool I/O {} tokens | {} turns", k(s.dialog_chars), k(s.marker_chars), k(s.io_chars), s.turns)
    }
}

fn text_edit(s: &mut String, k: KeyEvent) -> bool {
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

fn nav(field: &mut usize, n: usize, k: KeyEvent) -> bool {
    match k.code {
        KeyCode::Tab | KeyCode::Down => *field = (*field + 1) % n,
        KeyCode::BackTab | KeyCode::Up => *field = (*field + n - 1) % n,
        _ => return false,
    }
    true
}

fn new_key(f: &mut NewForm, k: KeyEvent, ctx: &Ctx) -> Outcome {
    f.error = None;
    match k.code {
        KeyCode::Esc => return Outcome::Close,
        KeyCode::Enter => return Outcome::Done,
        _ => {}
    }
    if nav(&mut f.field, NewForm::FIELDS, k) {
        return Outcome::Keep;
    }
    let step = match k.code {
        KeyCode::Left => -1,
        KeyCode::Right => 1,
        _ => 0,
    };
    match f.field {
        0 if step != 0 => {
            let a = f.agent.other();
            f.set_agent(ctx, a);
        }
        1 if step != 0 => f.model.step(step),
        2 if step != 0 => f.effort.step(step),
        3 => {
            text_edit(&mut f.cwd, k);
        }
        4 => {
            text_edit(&mut f.title, k);
        }
        _ => {}
    }
    Outcome::Keep
}

fn transfer_key(f: &mut TransferForm, k: KeyEvent, ctx: &Ctx) -> Outcome {
    if let Some(buf) = &mut f.editing {
        match k.code {
            KeyCode::Esc => f.editing = None,
            KeyCode::Enter => {
                let t = buf.trim().to_string();
                f.editing = None;
                f.cap = t.parse::<u64>().ok().filter(|v| *v > 0);
                f.recompute(ctx);
            }
            KeyCode::Char(c) if c.is_ascii_digit() => buf.push(c),
            KeyCode::Backspace => {
                buf.pop();
            }
            _ => {}
        }
        return Outcome::Keep;
    }
    match k.code {
        KeyCode::Esc | KeyCode::Char('q') => return Outcome::Close,
        KeyCode::Enter => return if f.preview.is_ok() { Outcome::Done } else { Outcome::Keep },
        KeyCode::Char('e') => {
            f.editing = Some(f.cap.unwrap_or(f.cap_default).to_string());
            return Outcome::Keep;
        }
        _ => {}
    }
    if nav(&mut f.field, TransferForm::FIELDS, k) {
        return Outcome::Keep;
    }
    let step = match k.code {
        KeyCode::Left | KeyCode::Char('h') => -1,
        KeyCode::Right | KeyCode::Char('l') => 1,
        _ => return Outcome::Keep,
    };
    match f.field {
        0 => {
            f.target = f.target.other();
            f.model = model_choice(ctx, f.target);
            f.effort = effort_choice(ctx, f.target);
        }
        1 => f.model.step(step),
        2 => f.effort.step(step),
        _ => f.mode.step(step),
    }
    if f.field != 2 {
        f.recompute(ctx);
    }
    Outcome::Keep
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
