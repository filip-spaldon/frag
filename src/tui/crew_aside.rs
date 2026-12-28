//! The crew window lends its input and text viewport to a private conversation.

use super::*;
use crate::config::Config;
use crate::crew::aside::{self, Conversation, Message};
use crate::model::AgentKind;

pub(super) struct Aside {
    pub listing: bool,
    conversations: Vec<Conversation>,
    pub index: usize,
    id: Option<i64>,
    agent: AgentKind,
    history: Vec<Message>,
    /// What this agent runs without asking frag, by the user's own rules: frag cannot refuse it.
    unasked: Vec<String>,
    /// When frag looked last whether somebody answers.
    looked: Option<Instant>,
    pub top: Option<usize>,
}

/// So often frag looks whether somebody answers, and starts an agent if not.
const LOOKS: Duration = Duration::from_secs(if cfg!(test) { 0 } else { 2 });

impl Aside {
    fn open(window: &CrewWindow, store: &Store, paths: &Paths, cfg: &Config, args: &str) -> Result<Self> {
        let listing = args == "list";
        let mut page = Self { listing, conversations: aside::list(&store.conn, &window.session)?, ..Self::new(default_agent(window, cfg), paths) };
        if !listing {
            page.choose(paths);
            if args.is_empty() { page.refresh(store, paths, &window.session, true)?; }
            else { page.ask(store, paths, &window.session, cfg, args)?; }
        }
        Ok(page)
    }

    fn new(agent: AgentKind, paths: &Paths) -> Self {
        Self { listing: false, conversations: vec![], index: 0, id: None, agent, history: vec![],
            unasked: crate::adapters::own_allow_rules(agent, paths), looked: None, top: None }
    }

    fn choose(&mut self, paths: &Paths) {
        if let Some(item) = self.conversations.get(self.index) {
            self.id = Some(item.id);
            if self.agent != item.agent { (self.agent, self.unasked) = (item.agent, crate::adapters::own_allow_rules(item.agent, paths)); }
            self.listing = false;
        }
    }

    fn ask(&mut self, store: &Store, paths: &Paths, session: &str, cfg: &Config, text: &str) -> Result<()> {
        let id = aside::enqueue(store, session, self.id, text, cfg)?;
        if self.id.is_none() {
            self.agent = aside::list(&store.conn, session)?.iter().find(|c| c.id == id).context("conversation gone")?.agent;
        }
        self.id = Some(id);
        (self.top, self.looked) = (None, None);
        self.refresh(store, paths, session, true)
    }

    pub fn busy(&self) -> bool { self.history.iter().any(|m| matches!(m.state.as_str(), "waiting" | "running")) }

    pub fn refresh(&mut self, store: &Store, paths: &Paths, session: &str, changed: bool) -> Result<()> {
        if self.listing && changed {
            // The chosen one stays chosen when another window adds one above it.
            let chosen = self.conversations.get(self.index).map(|item| item.id);
            self.conversations = aside::list(&store.conn, session)?;
            self.index = self.conversations.iter().position(|item| Some(item.id) == chosen).unwrap_or(0);
        }
        let Some(id) = self.id else { return Ok(()) };
        if changed { self.history = aside::messages(&store.conn, id)?; }
        if self.busy() && self.looked.is_none_or(|at| at.elapsed() >= LOOKS) && { self.looked = Some(Instant::now()); aside::recover(store, paths, id)? } {
            self.history = aside::messages(&store.conn, id)?;
        }
        Ok(())
    }

    pub fn retry(&self) -> Option<&str> {
        self.history.last().filter(|m| m.state == "failed").map(|m| m.text.as_str())
    }

    pub fn step(&mut self, down: bool, by: usize) {
        self.index = if down { (self.index + by).min(self.conversations.len().saturating_sub(1)) } else { self.index.saturating_sub(by) };
    }

    pub fn head(&self, window: &CrewWindow, width: usize) -> Line<'static> {
        let label = if self.listing { "conversations".into() } else { format!("{} · only reads", self.agent.name()) };
        let left = vec![Span::styled(" btw", bold()), Span::raw(format!(" · {label}"))];
        let mut right = vec![Span::styled(if window.view.def.solo { "work: " } else { "crew: " }, dim())];
        if window.runs && window.view.state == State::Works {
            let role = window.view.jobs.values().find(|job| job.job.state == db::JobState::Runs)
                .map_or(COORDINATOR, |job| job.job.role.as_str());
            let step = crew_motion::step();
            right.push(Span::styled(format!("{} ", crew_motion::mark(step)), accent()));
            let room = width.saturating_sub(left.iter().map(Span::width).sum::<usize>() + 11);
            right.extend(crew_motion::lit(&ui::head_fit(&window.view.def.title(role), room), step));
        } else {
            right.push(Span::raw(window.word()));
        }
        ui::spread(left, right, width.saturating_sub(1))
    }

    pub fn draw_list(&self, f: &mut Frame, body: Rect) {
        if self.conversations.is_empty() { f.render_widget(Paragraph::new(" No conversations yet"), body); return; }
        let height = usize::from(body.height);
        let width = usize::from(body.width).saturating_sub(1);
        let first = self.index.saturating_sub(height.saturating_sub(1));
        for (i, item) in self.conversations.iter().enumerate().skip(first).take(height) {
            let time = crate::model::local_time(item.at);
            let question = crate::noise::one_line(&crate::cli::plain(&item.first), width);
            let mark = if i == self.index { " ❯ " } else { "   " };
            let left = vec![Span::raw(mark), Span::raw(ui::head_fit(&question, width.saturating_sub(time.len() + 5)))];
            let line = ui::spread(left, vec![Span::styled(time, dim())], width);
            let row = mouse::row(body, i - first);
            mouse::hit(row, Target::Row(i, format!("btw-{}", item.id)));
            f.render_widget(Paragraph::new(if i == self.index { line.style(theme::selected()) } else { line }), row);
        }
    }

    pub fn lines(&self, width: usize) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        if !self.unasked.is_empty() {
            let text = format!("By your own rules {} runs this without asking frag, also here: {}", self.agent.name(), self.unasked.join(", "));
            lines.extend(crew_talk::marked("· ", &crate::cli::plain(&text), dim(), width, 3));
        }
        for m in &self.history {
            let text = crate::cli::plain(&m.text);
            if m.question {
                if !lines.is_empty() { lines.push(Line::default()); }
                lines.extend(crew_talk::yours(&text, theme::chat_text(), width, usize::MAX, &crew_talk::time_of(m.at)));
                match m.state.as_str() {
                    "running" => lines.push(crew_motion::now(&format!("answering · {}", crew_talk::span(now_ms() - m.at)))),
                    "waiting" => lines.push(Line::styled("  waiting", dim())),
                    "failed" => lines.extend(crew_talk::marked("! ", &format!("not answered · {}", crate::cli::plain(&m.error)), warn(), width, usize::MAX)),
                    _ => {}
                }
            } else {
                lines.extend(super::super::markdown::render(&text, "  ", width, theme::plain()));
            }
        }
        lines
    }
}

fn default_agent(window: &CrewWindow, cfg: &Config) -> AgentKind {
    cfg.btw.as_ref().map_or_else(|| window.view.def.roles[COORDINATOR].agent, |choice| choice.agent)
}

impl CrewWindow {
    pub(super) fn writing(&self) -> bool {
        matches!(self.page, Page::Talk | Page::Aside(Aside { listing: false, .. }))
    }

    fn clear_aside(&mut self) {
        self.clear_line();
        self.texts.clear();
        self.literal = false;
    }
}

fn config(paths: &Paths, solo: bool) -> Result<Config> {
    let cfg = Config::load(paths)?;
    anyhow::ensure!(cfg.frag.crew || solo, CREWS_OFF);
    Ok(cfg)
}

impl App {
    pub(super) fn open_aside(&mut self, args: &str) {
        let Screen::Crew(window) = &mut self.screen else { return };
        let paths = &self.ctx.paths;
        match config(paths, window.solo()).and_then(|cfg| Aside::open(window, &self.ctx.store, paths, &cfg, args)) {
            Ok(aside) => {
                window.clear_aside();
                window.page = Page::Aside(aside);
                window.shows(None);
            }
            Err(error) => self.error(format!("{error:#}")),
        }
    }

    pub(super) fn aside_key(&mut self, k: KeyEvent) {
        let Screen::Crew(window) = &mut self.screen else { return };
        let names = window.names_visible();
        let Page::Aside(page) = &mut window.page else { return };
        let (store, paths) = (&self.ctx.store, &self.ctx.paths);
        let ctrl = k.modifiers == KeyModifiers::CONTROL;
        match k.code {
            // The list of files closes first.
            KeyCode::Esc if !names => {
                window.clear_aside();
                window.page = Page::Talk;
            }
            KeyCode::Enter if page.listing => {
                page.choose(paths);
                if let Err(e) = page.refresh(store, paths, &window.session, true) { self.error(format!("{e:#}")); }
            }
            KeyCode::Up | KeyCode::Down if !names => window.scroll(k.code == KeyCode::Down, 1),
            _ if page.listing => {}
            KeyCode::Char('n') if ctrl => {
                let cfg = match config(paths, window.solo()) { Ok(cfg) => cfg, Err(e) => return self.error(format!("{e:#}")) };
                window.clear_aside();
                window.page = Page::Aside(Aside::new(default_agent(window, &cfg), paths));
            }
            KeyCode::Char('s') if ctrl => {
                let text = if window.input.text().trim().is_empty() {
                    let Some(last) = page.history.iter().rev().find(|m| !m.question) else { return self.error("nothing to send"); };
                    last.text.clone()
                } else { window.whole(window.input.text()) };
                if let Err(e) = config(paths, window.solo()) { return self.error(format!("{e:#}")); }
                window.clear_aside();
                window.page = Page::Talk;
                window.top = None;
                let sent = if window.view.def.solo { "sent" } else { "sent to the crew" };
                self.send_crew(Some(Command::Message(text)));
                self.info(sent);
            }
            KeyCode::BackTab => {}
            KeyCode::Enter if !k.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::SHIFT)
                && !(names && window.names.as_ref().is_some_and(Names::takes)) => {
                let text = if window.input.text().trim().is_empty() {
                    let Some(text) = page.retry() else { return };
                    text.to_owned()
                } else { window.whole(window.input.text()) };
                let Page::Aside(page) = &mut window.page else { return };
                match config(paths, window.view.def.solo).and_then(|cfg| page.ask(store, paths, &window.session, &cfg, &text)) {
                    Ok(()) => window.clear_aside(),
                    Err(error) => self.error(format!("{error:#}")),
                }
            }
            _ => self.talk_key(k),
        }
    }
}
