//! A crew's log, read-only, with a line to write to the crew.

use super::app::{App, HerdrNews, Pending, Screen};
use super::input::{self, Input};
use super::mouse::{self, Target};
use super::theme::{self, accent, plain};
use super::ui;
use crate::crew::cli::{self, NOT_DONE};
use crate::crew::db::{self, Command, Fate, State};
use crate::crew::def::{CrewDef, Mode};
use crate::crew::runner::Runner;
use crate::host::crew::{self as hosts, Crews};
use crate::model::now_ms;
use crate::store::Store;
use anyhow::{Context, Result};
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const LOOK: Duration = Duration::from_millis(250);

/// A crew the open dialog asked for.
#[derive(Clone, Debug)]
pub struct NewCrew {
    pub session: Option<String>,
    pub name: String,
    pub mode: Mode,
    pub cwd: PathBuf,
    pub command: Option<Command>,
}

pub struct CrewLog {
    pub session: String,
    title: String,
    text: String,
    state: State,
    /// Whether the crew has its process.
    runs: bool,
    pub input: Input,
    /// Rows above the end.
    scroll: usize,
    page: usize,
    /// The command the crew has not done yet.
    sent: Option<(i64, Command)>,
    /// The window was opened for this crew only: it has no list to go back to.
    pub alone: bool,
    looked: Instant,
    /// `data_version` of the database at the last reading.
    seen: Option<i64>,
    /// What herdr knows.
    reported: &'static str,
    /// Tells the crew's process that somebody looks.
    _shown: Option<File>,
}

impl CrewLog {
    fn read(&mut self, store: &Store, dir: Option<&Path>) -> Result<()> {
        self.looked = Instant::now();
        self.runs = dir.is_some_and(|dir| hosts::find(dir, &self.session).is_some());
        let version = Some(store.conn.pragma_query_value(None, "data_version", |row| row.get(0))?);
        if self.seen != version {
            self.state = db::state(&store.conn, &self.session)?;
            // frag names a new session after its first message.
            self.title = store.session(&self.session)?.title;
            self.text = cli::log(store, &self.session)?;
            self.seen = version;
        }
        Ok(())
    }

    fn word(&self) -> &'static str { cli::word(self.state, self.runs) }

    /// Whether an empty message lets the crew go on.
    pub fn rests(&self) -> bool { matches!(self.word(), "paused" | "stopped") }

    /// What was not sent stands in the line again, unless the user writes already.
    fn give_back(&mut self, command: Option<Command>) {
        if let Some(Command::Message(text)) = command && self.input.text().is_empty() { self.input.paste(&text); }
    }
}

impl App {
    /// Opens a crew: in herdr in a tab of its own, else here.
    pub(super) fn open_crew(&mut self, session: &str) {
        if self.herdr.is_none() { return self.show_crew(session, false); }
        let (frag, row) = match crate::launch::frag_exe().and_then(|frag| Ok((frag, self.ctx.store.session(session)?))) {
            Ok(found) => found,
            Err(e) => return self.error(format!("{e:#}")),
        };
        self.info("opening a herdr tab…");
        self.call_herdr(move |herdr| {
            let shown = herdr.show_crew(Path::new(&frag), &row.id, &row.cwd, &row.title);
            HerdrNews::Crew(row.id, shown)
        });
    }

    /// Shows a crew in this window.
    pub(super) fn show_crew(&mut self, session: &str, alone: bool) {
        let shown = self.hosts.as_deref().and_then(|dir| hosts::show(dir, session).ok());
        let opened = self.ctx.store.session(session).and_then(|row| {
            let mut log = CrewLog {
                session: row.id, title: row.title, text: String::new(), state: State::Idle, runs: false, input: Input::whole(),
                scroll: 0, page: 0, sent: None, alone, looked: Instant::now(), seen: None, reported: "", _shown: shown,
            };
            log.read(&self.ctx.store, self.hosts.as_deref())?;
            Ok(log)
        });
        match opened {
            Ok(log) => {
                (self.search, self.search_back) = (None, None);
                self.screen = Screen::Crew(Box::new(log));
                self.report_crew();
            }
            Err(e) => self.error(format!("{e:#}")),
        }
    }

    pub(super) fn new_crew(&mut self, new: NewCrew) {
        // The Coordinator goes on with the newest native session.
        if new.session.is_some() { self.refresh(); }
        let created = CrewDef::load(&self.ctx.cfg, &new.name).and_then(|def| {
            let (paths, def) = (&self.ctx.paths, CrewDef { mode: new.mode, ..def });
            let runner = Runner::create(Store::open(&paths.db)?, paths, def, &new.name, new.session.as_deref(), &new.cwd)?;
            Ok(runner.session().to_owned())
        });
        match created {
            Ok(session) => {
                self.refresh();
                self.select_session(&session);
                match new.command {
                    None => self.open_crew(&session),
                    command => self.tell_crew(session, command, None),
                }
            }
            Err(e) => self.error(format!("{e:#}")),
        }
    }

    /// Gives a crew a command, or without one only its process, and shows the crew. `lost` is the number of the
    /// command when its process went before it took it.
    pub(super) fn tell_crew(&mut self, session: String, command: Option<Command>, lost: Option<i64>) {
        let told = self.hosts.as_deref().context("there is no folder for background agents").and_then(|dir| {
            let crews = Crews::new(&self.ctx.store, &self.ctx.paths, dir);
            match (&command, lost) {
                (None, _) => crews.wake(&session).map(|()| None),
                (Some(command), Some(id)) => crews.again(&session, id, command).map(Some),
                (Some(command), None) => crews.tell(&session, command).map(Some),
            }
        });
        if !matches!(&self.screen, Screen::Crew(log) if log.session == session) {
            // What was not sent needs the line of this window.
            if told.is_ok() { self.open_crew(&session) } else { self.show_crew(&session, false) }
        }
        let Screen::Crew(log) = &mut self.screen else { return };
        match told {
            Ok(id) => log.sent = id.zip(command),
            Err(e) => {
                log.give_back(command);
                self.error(format!("{e:#}"));
            }
        }
    }

    pub(super) fn crew_key(&mut self, k: KeyEvent) {
        let Screen::Crew(log) = &mut self.screen else { return };
        match k.code {
            KeyCode::Esc if log.alone => self.quit = true,
            KeyCode::Esc => {
                self.screen = Screen::List;
                self.call_herdr(|herdr| {
                    let _ = herdr.release_crew(now_ms());
                    HerdrNews::Told
                });
                self.reload();
            }
            KeyCode::Up => log.scroll += 1,
            KeyCode::Down => log.scroll = log.scroll.saturating_sub(1),
            KeyCode::PageUp => log.scroll += log.page,
            KeyCode::PageDown => log.scroll = log.scroll.saturating_sub(log.page),
            KeyCode::Enter => {
                let command = match log.input.text().trim().is_empty() {
                    false => Some(Command::Message(log.input.text().to_owned())),
                    true if !log.rests() => return,
                    true => (log.state == State::Paused).then_some(Command::Pause(false)),
                };
                if log.sent.is_some() { return self.info("the crew has not taken the last message yet"); }
                log.input.clear();
                log.scroll = 0;
                self.pending = Some(Pending::Crew { session: log.session.clone(), command, lost: None });
            }
            _ => _ = log.input.key_line(k),
        }
    }

    /// Reads what the crew did since.
    pub(super) fn tick_crew(&mut self) {
        let Screen::Crew(log) = &mut self.screen else { return };
        if log.looked.elapsed() < LOOK { return; }
        let read = log.read(&self.ctx.store, self.hosts.as_deref());
        let fate = match &log.sent {
            Some((id, _)) if read.is_ok() => db::fate(&self.ctx.store.conn, *id).map(Some),
            _ => read.map(|()| None),
        };
        let failed = match fate {
            Ok(None | Some(Fate::Applied)) => { log.sent = None; None }
            Ok(Some(Fate::Refused(why))) => Some(why),
            Ok(Some(Fate::Cancelled)) => Some(NOT_DONE.into()),
            Ok(Some(Fate::Taken)) if !log.runs => Some(NOT_DONE.into()),
            Ok(Some(Fate::Waits)) if !log.runs => {
                if let Some((id, command)) = log.sent.take() {
                    self.pending = Some(Pending::Crew { session: log.session.clone(), command: Some(command), lost: Some(id) });
                }
                None
            }
            Ok(Some(Fate::Waits | Fate::Taken)) => None,
            Err(e) => Some(format!("{e:#}")),
        };
        if let Some(why) = failed {
            let command = log.sent.take().map(|(_, command)| command);
            log.give_back(command);
            self.error(why);
        }
        self.report_crew();
    }

    /// Tells herdr about a new state of the crew this pane shows.
    fn report_crew(&mut self) {
        let Screen::Crew(log) = &mut self.screen else { return };
        let word = log.word();
        if self.herdr.is_none() || log.reported == word { return; }
        log.reported = word;
        let (session, state, seq) = (log.session.clone(), if word == "stopped" { State::Idle } else { log.state }, now_ms());
        self.call_herdr(move |herdr| {
            let _ = herdr.report_crew(&session, state.into(), word, seq);
            HerdrNews::Told
        });
    }
}

pub(super) fn draw(f: &mut Frame, top: Rect, body: Rect, app: &mut App) {
    let free = app.dialog.is_none();
    let Screen::Crew(log) = &mut app.screen else { return };
    let word = log.word();
    f.render_widget(Paragraph::new(Line::from(vec![
        Span::styled(log.title.clone(), theme::bold()), Span::raw("  "), Span::styled(word, ui::state_style(word)),
    ])), top);
    let [pane, line] = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(body);
    mouse::hit(pane, Target::Wheel);
    let block = ui::pane("Log", false);
    let inner = block.inner(pane);
    let rows: Vec<Line> = log.text.lines().flat_map(|row| ui::wrap_line(&Line::raw(row.to_owned()), usize::from(inner.width))).collect();
    log.page = usize::from(inner.height);
    log.scroll = log.scroll.min(rows.len().saturating_sub(log.page));
    let end = rows.len() - log.scroll;
    f.render_widget(Paragraph::new(rows[end.saturating_sub(log.page)..end].to_vec()).block(block), pane);
    let (text, column) = log.input.line(Line::styled("❯ ", accent()), usize::from(line.width), plain(), free);
    f.render_widget(Paragraph::new(text), line);
    input::place_cursor(f, line, column, 0);
}
