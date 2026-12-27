//! `enter` on a session and `n`: which agent opens it (design §4).

use super::crew_window::NewCrew;
use super::app::{App, Dialog, FolderState, Pending, folder_path, folder_state};
use super::folder_names::FolderNames;
use super::input::Input;
use super::theme::{self, accent, plain};
use super::ui;
use crate::crew::db::Command as CrewCommand;
use crate::crew::def::{COORDINATOR, CrewDef, Mode};
use crate::model::{AgentKind, now_ms};
use crate::running::{self, Place, Running};
use crate::cli::Ctx;
use crate::config::{CREWS_OFF, KeyAction};
use crate::store::SharedSessionCacheRow;
use crate::sync::{self, SavedShare};
use crate::{git, ingest, launch, open, teammate, workspace};
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::text::{Line, Span};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthStr;

/// For what is typed on a row, which takes no text.
pub(super) const NO_TEXT_HERE: &str = "tab goes to the message; write it there";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Focus {
    Folder,
    Agent,
    Message,
}

#[derive(Clone, Debug)]
pub struct AgentRow {
    pub agent: AgentKind,
    /// The native session it continues; without one it starts anew.
    pub native: Option<open::Native>,
    /// It runs this session now; choosing it switches there.
    pub running: Option<Running>,
    /// It works or asks, or another window is about to run it.
    pub working: bool,
}

/// It waits in the background for the user, and frag can end it.
fn rests(r: &Running) -> bool { matches!(r.place, Place::Host(_)) && !r.busy() && !r.attached }

impl AgentRow {
    /// It rests, and only a new start can tell it what the user chose in the dialog.
    fn starts_again(&self, f: &OpenForm) -> bool {
        self.running.as_ref().is_some_and(rests)
            && (!f.message.text().trim().is_empty() || f.news && self.native.as_ref().is_some_and(|n| n.news && !n.foreign))
    }
}

/// The row below the agents: a crew for the session.
#[derive(Clone, Debug)]
pub struct CrewRow {
    pub names: Vec<String>,
    pub at: usize,
    pub mode: Mode,
    /// Which roles each agent plays in the chosen one, or why it cannot be read.
    roles: Vec<String>,
    /// The session has a crew: its state. `names` is then the one name.
    pub state: Option<&'static str>,
}

#[derive(Clone, Debug)]
pub struct OpenForm {
    /// `None`: a new session, in the folder typed.
    pub session: Option<String>,
    /// The teammate's session a new one continues.
    pub from: Option<SharedSessionCacheRow>,
    pub name: String,
    /// The session's folder and branch; who wrote a teammate's.
    pub place: String,
    pub folder: Input,
    /// What `tab` offers there.
    names: FolderNames,
    /// The team that reads a new session in that folder, unless it is `private`.
    pub team: Option<String>,
    /// The team that has the session already, or gets it again with another account. A crew can go on with it in private.
    pub shared: Option<SavedShare>,
    pub private: bool,
    /// A new agent gets a handoff.
    pub handoff: bool,
    pub rows: Vec<AgentRow>,
    pub crew: CrewRow,
    /// Crews are on: the row of the crew is there.
    pub crews: bool,
    /// Of the agents, then the crew.
    pub sel: usize,
    pub focus: Focus,
    pub message: Input,
    /// Continue with what other agents did since.
    pub news: bool,
    pub error: Option<String>,
    /// The agent the user was warned about, of what, and in which words. Another enter opens it while they stand there.
    warned: Option<(AgentKind, String, String)>,
    /// The process that rests and ends first, and what the user was told about it. Another enter ends only this one, for this.
    ends: Option<(String, String)>,
    /// The screen is too short for every row: only the chosen one shows.
    pub compact: std::cell::Cell<bool>,
    /// Lines above the rows.
    pub first: std::cell::Cell<usize>,
    /// Lines with the presets below the row of the crew.
    pub presets: std::cell::Cell<usize>,
}

impl CrewRow {
    /// Several presets to choose from: they stand below the row.
    fn chooses(&self) -> bool { self.state.is_none() && self.names.len() > 1 }

    fn take(&mut self, cfg: &crate::config::Config) {
        (self.mode, self.roles) = match CrewDef::load(cfg, &self.names[self.at]) {
            Ok(def) => (def.mode, roles_by_agent(&def)),
            Err(error) => (Mode::default(), vec![format!("{error:#}")]),
        };
    }

    /// The presets with the chosen one marked, and its roles. What has no room on the left or on the right is an `…`.
    fn lines(&self, width: usize) -> Vec<Line<'static>> {
        if !self.chooses() { return Vec::new(); }
        let indent = " ".repeat(11);
        let room = width.saturating_sub(indent.len() + 4);
        let wide = |from: usize, to: usize| self.names[from..to].iter().map(|name| name.width() + 3).sum::<usize>().saturating_sub(3);
        let (mut from, mut to) = (self.at, self.at + 1);
        while to < self.names.len() && wide(from, to + 1) <= room { to += 1; }
        while from > 0 && wide(from - 1, to) <= room { from -= 1; }
        let mut spans = vec![Span::raw(indent.clone())];
        if from > 0 { spans.push(Span::styled("… ", theme::dim())); }
        for at in from..to {
            if at > from { spans.push(Span::styled(" · ", theme::dim())); }
            spans.push(Span::styled(self.names[at].clone(), if at == self.at { accent().add_modifier(ratatui::style::Modifier::BOLD) } else { theme::dim() }));
        }
        if to < self.names.len() { spans.push(Span::styled(" …", theme::dim())); }
        let room = width.saturating_sub(indent.len()).max(1);
        let mut rows: Vec<String> = Vec::new();
        for agent in &self.roles {
            match rows.last_mut() {
                Some(row) if row.width() + 3 + agent.width() <= room => _ = write!(row, " · {agent}"),
                _ => rows.push(agent.clone()),
            }
        }
        let rows = rows.into_iter().map(|row| Line::styled(format!("{indent}{}", ui::head_fit(&row, room)), theme::dim()));
        std::iter::once(Line::from(spans)).chain(rows).collect()
    }
}

/// `Claude coordinator, planner` and `Codex executor (gpt-6)`: the Coordinator's agent first.
fn roles_by_agent(def: &CrewDef) -> Vec<String> {
    let first = def.roles.get(COORDINATOR).map(|role| role.agent);
    let mut agents: Vec<AgentKind> = AgentKind::ALL.into_iter().filter(|agent| def.roles.values().any(|role| role.agent == *agent)).collect();
    agents.sort_by_key(|agent| Some(*agent) != first);
    let named = |agent: AgentKind| {
        let mut roles: Vec<_> = def.roles.iter().filter(|(_, role)| role.agent == agent).collect();
        roles.sort_by_key(|(name, _)| name.as_str() != COORDINATOR);
        roles.into_iter().map(|(name, role)| if role.model.is_empty() { name.clone() } else { format!("{name} ({})", role.model) }).collect::<Vec<_>>().join(", ")
    };
    agents.into_iter().map(|agent| format!("{} {}", agent.name(), named(agent))).collect()
}

impl OpenForm {
    pub fn focus_row(&mut self, at: usize) {
        match self.rows.len() + usize::from(self.crews) {
            n if at < n => (self.sel, self.focus) = (at, Focus::Agent),
            _ => self.focus = Focus::Message,
        }
    }

    fn on_crew(&self) -> bool { self.crews && self.sel == self.rows.len() }

    /// The team that would read what the chosen row starts, where the user can still say no.
    fn reader(&self) -> Option<&String> {
        self.team.as_ref().or_else(|| self.shared.as_ref().filter(|_| self.on_crew() && self.crew.state.is_none()).map(|share| &share.team))
    }

    fn step(&mut self, down: bool) {
        let last = (self.rows.len() + usize::from(self.crews)).saturating_sub(1);
        self.focus = match (self.focus, down) {
            (Focus::Folder, true) => Focus::Agent,
            (Focus::Folder, false) => Focus::Folder,
            (Focus::Agent, true) if self.sel < last => {
                self.sel += 1;
                Focus::Agent
            }
            (Focus::Agent, false) if self.sel > 0 => {
                self.sel -= 1;
                Focus::Agent
            }
            (Focus::Agent, false) if self.session.is_none() => Focus::Folder,
            (Focus::Agent, false) => Focus::Agent,
            (Focus::Agent, true) => Focus::Message,
            (Focus::Message, false) => Focus::Agent,
            (Focus::Message, true) => Focus::Message,
        };
    }

    pub fn input(&mut self) -> Option<&mut Input> {
        match self.focus {
            Focus::Folder => Some(&mut self.folder),
            Focus::Message => Some(&mut self.message),
            Focus::Agent => None,
        }
    }

    pub fn focused(&self) -> Option<&Input> {
        match self.focus {
            Focus::Folder => Some(&self.folder),
            Focus::Message => Some(&self.message),
            Focus::Agent => None,
        }
    }

    /// Reads the names `tab` offers when they are for another text.
    pub(super) fn read_names(&mut self, home: &Path) {
        if self.focus == Focus::Folder && !self.names.is_for(self.folder.text()) { self.names = FolderNames::read(self.folder.text(), home); }
    }

    /// `tab` in the folder.
    fn complete(&mut self, back: bool) {
        let Some(text) = self.names.next(back) else { return };
        self.folder.replace(0..self.folder.text().len(), &text);
        self.error = None;
    }

    /// Looks up the team again after the folder changed.
    pub fn set_team(&mut self, ctx: &Ctx) {
        let paths = &ctx.paths;
        let team = folder_path(&paths.home, &self.folder)
            .filter(|folder| self.session.is_none() && folder.is_dir())
            .and_then(|folder| workspace::workspace_of_new_session(&ctx.cfg, paths, &folder, now_ms()))
            // What a teammate wrote for one team is not for another.
            .filter(|team| self.from.as_ref().is_none_or(|from| from.workspace == *team));
        self.team = team;
    }

    /// It did not open: the dialog shows why, and asks again before it ends anything.
    pub(super) fn comes_back(&mut self, why: String) { (self.ends, self.error) = (None, Some(why)); }

    /// Says once what ending this resting agent means. True when the user has read it, still sees it and goes on.
    fn may_end(&mut self, r: &Running, why: String) -> bool {
        let asked = Some((r.id().to_owned(), why.clone()));
        if self.ends == asked && self.error.as_ref() == Some(&why) { return true; }
        (self.ends, self.error) = (asked, Some(why));
        false
    }

    fn has_news(&self) -> bool {
        self.rows.iter().any(|row| row.native.as_ref().is_some_and(|n| n.news))
    }
}

/// The native files of the dialog's session are read on a thread of their own.
pub(super) struct Reading {
    pub done: Receiver<anyhow::Result<bool>>,
    pub until: Instant,
    /// The row `enter` was pressed on: it opens when all is read.
    pub opens: Option<usize>,
}

/// The longest `enter` waits for the turns that were written since. The agent asks for them once more.
const READ_LIMIT: Duration = Duration::from_secs(2);
const READS: &str = "reading the newest turns…";
/// Within this time a dialog just opens.
const AT_ONCE: Duration = Duration::from_millis(if cfg!(test) { 2_000 } else { 40 });

/// The branch in the folder of a dialog. git can take long there, so the dialog is there first.
pub(super) struct BranchOf {
    pub session: String,
    /// What the dialog shows without it.
    pub place: String,
    pub done: Receiver<Option<String>>,
    pub until: Instant,
}

/// The branch checked out in `folder`, when it is a git folder.
fn branch(folder: &str) -> Option<String> {
    let mut git = Command::new("git");
    git::clear_git_env(&mut git);
    git.current_dir(folder);
    let out = git::run_git(git, &["branch", "--show-current"], &[], None).ok()?;
    Some(String::from_utf8_lossy(&out).trim().to_string()).filter(|b| !b.is_empty())
}

impl App {
    pub(super) fn open_dialog(&mut self, session: Option<&str>) {
        self.poll_running();
        self.crews_on();
        match self.open_form(session) {
            Ok(form) => {
                let place = form.place.clone();
                self.dialog = Some(Dialog::Open(Box::new(form)));
                if let Some(session) = session {
                    self.ask_folder_branch(session, place);
                    self.read_session(session, None);
                }
            }
            Err(e) => self.error(format!("{e:#}")),
        }
    }

    fn ask_folder_branch(&mut self, session: &str, place: String) {
        let Ok(row) = self.ctx.store.session(session) else { return };
        let (tx, done) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(branch(&row.cwd)));
        self.branch = Some(BranchOf { session: session.to_owned(), place, done, until: Instant::now() + READ_LIMIT });
        let soon = Instant::now() + AT_ONCE;
        while self.branch.is_some() && Instant::now() < soon {
            std::thread::sleep(Duration::from_millis(2));
            self.take_branch();
        }
    }

    /// Shows the branch if the dialog still is the one it was looked up for.
    pub(super) fn take_branch(&mut self) {
        let Some(look) = &self.branch else { return };
        let name = match look.done.try_recv() {
            Err(TryRecvError::Empty) if Instant::now() < look.until => return,
            name => name.ok().flatten(),
        };
        let Some(BranchOf { session, place, .. }) = self.branch.take() else { return };
        if let (Some(name), Some(Dialog::Open(form))) = (name, &mut self.dialog) && form.session.as_ref() == Some(&session) && form.place == place {
            form.place = format!("{place} · {name}");
        }
    }

    /// Enter was pressed: the dialog opens in a moment, as it is now.
    pub(super) fn is_opening(&self) -> bool { matches!(self.dialog, Some(Dialog::Open(_))) && self.reading.as_ref().is_some_and(|reading| reading.opens.is_some()) }

    /// The agents may have worked since the last index run, which only follows the end of an agent.
    fn read_session(&mut self, session: &str, opens: Option<usize>) {
        #[cfg(test)]
        if self.ctx.store.conn.path().is_none_or(str::is_empty) {
            // No other thread can see such a database.
            let (tx, done) = std::sync::mpsc::channel();
            let _ = tx.send(Ok(true));
            self.reading = Some(Reading { done, until: Instant::now() + READ_LIMIT, opens });
            return;
        }
        let done = ingest::read_session(&self.ctx.paths, &self.ctx.cfg, session, READ_LIMIT);
        self.reading = Some(Reading { done, until: Instant::now() + READ_LIMIT, opens });
    }

    /// Shows in the dialog what was read, and opens the row the user chose.
    pub(super) fn take_reading(&mut self) {
        let Some(Reading { done, until, .. }) = &self.reading else { return };
        if matches!(done.try_recv(), Err(TryRecvError::Empty)) && Instant::now() < *until { return; }
        let opens = self.reading.take().and_then(|reading| reading.opens);
        if self.msg.as_ref().is_some_and(|msg| msg.text == READS) { self.msg = None; }
        let Some(Dialog::Open(mut form)) = self.dialog.take_if(|dialog| matches!(dialog, Dialog::Open(_))) else { return };
        // It may have turned out to be the beginning of another one.
        if let Some(sid) = &form.session && let Ok(now) = self.ctx.store.resolve_session(sid) && now != *sid {
            self.poll_running();
            self.reload();
            if let Some(look) = self.branch.as_mut().filter(|look| look.session == *sid) { look.session = now.clone(); }
            match self.open_form(Some(&now)) {
                Ok(new) => {
                    (form.session, form.name, form.shared, form.rows) = (new.session, new.name, new.shared, new.rows);
                    // That one may have a crew, or an agent that runs.
                    if new.crew.state.is_some() { form.crew = new.crew; }
                }
                Err(e) => form.error = Some(format!("{e:#}")),
            }
        }
        if let Err(e) = self.read_natives(&mut form) { form.error = Some(format!("{e:#}")); }
        match opens {
            Some(sel) => {
                form.sel = sel;
                self.open_chosen(form);
            }
            None => self.dialog = Some(Dialog::Open(form)),
        }
    }

    fn read_natives(&self, f: &mut OpenForm) -> anyhow::Result<()> {
        let Some(sid) = &f.session else { return Ok(()) };
        for row in &mut f.rows { row.native = open::current(&self.ctx.paths, &self.ctx.store, sid, row.agent)?; }
        f.handoff = !self.ctx.store.session(sid)?.chain.is_empty();
        Ok(())
    }

    /// Opens the chosen row with all that stands in the native files now.
    fn read_and_open(&mut self, mut f: Box<OpenForm>) {
        let Some(session) = f.session.clone() else { return self.open_chosen(f) };
        self.poll_running();
        self.read_running(Some(&session), &mut f.rows);
        // The window of an agent that runs is only shown.
        if f.rows.get(f.sel).is_some_and(|row| row.running.is_some() && !row.starts_again(&f)) { return self.open_chosen(f); }
        self.read_session(&session, Some(f.sel));
        self.dialog = Some(Dialog::Open(f));
        let soon = Instant::now() + AT_ONCE;
        while self.reading.is_some() && Instant::now() < soon {
            std::thread::sleep(Duration::from_millis(2));
            self.take_reading();
        }
        if self.reading.is_some() { self.info(READS); }
    }

    /// Continues a teammate's session as a new one, in a folder of the user.
    pub(super) fn open_teammate(&mut self, from: &SharedSessionCacheRow) {
        self.crews_on();
        let form = teammate::dialog(from).and_then(|_| {
            let mut form = self.open_form(None)?;
            (form.name, form.place) = (from.title.clone(), format!("by {}", teammate::author(from)));
            (form.handoff, form.from) = (true, Some(from.clone()));
            form.set_team(&self.ctx);
            Ok(form)
        });
        match form {
            Ok(form) => self.dialog = Some(Dialog::Open(Box::new(form))),
            Err(e) => self.error(format!("{e:#}")),
        }
    }

    fn open_form(&self, session: Option<&str>) -> anyhow::Result<OpenForm> {
        let row = session.map(|sid| self.ctx.store.session(sid)).transpose()?;
        let mut rows = self.ctx.cfg.enabled_agents().into_iter().map(|agent| {
            Ok(AgentRow {
                agent,
                native: match session {
                    Some(sid) => open::current(&self.ctx.paths, &self.ctx.store, sid, agent)?,
                    None => None,
                },
                working: false,
                running: None,
            })
        }).collect::<anyhow::Result<Vec<_>>>()?;
        self.read_running(session, &mut rows);
        anyhow::ensure!(!rows.is_empty(), "no agent is installed, or [frag] agents in config.toml names none");
        let last = match session {
            Some(sid) => self.agents.get(sid).and_then(|a| a.first().copied()),
            None => self.ctx.store.last_agent()?,
        };
        let mut crew = CrewRow {
            names: session.and_then(|sid| self.crew_names.get(sid)).map_or_else(|| CrewDef::names(&self.ctx.cfg), |name| vec![name.clone()]), at: 0, mode: Mode::default(),
            roles: Vec::new(), state: session.and_then(|sid| self.crew_word(sid)),
        };
        crew.take(&self.ctx.cfg);
        let crews = self.ctx.cfg.frag.crew;
        let sel = if crews && crew.state.is_some() { rows.len() } else { rows.iter().position(|r| Some(r.agent) == last).unwrap_or(0) };
        let place = row.as_ref().map_or(String::new(), |s| crate::cli::home_rel(&self.ctx.paths, &s.cwd));
        let mut form = OpenForm {
            session: session.map(str::to_string),
            from: None,
            name: row.as_ref().map_or(String::new(), |s| s.title.clone()),
            place,
            folder: if session.is_none() { crate::cli::home_rel(&self.ctx.paths, &self.cwd).into() } else { Input::default() },
            names: FolderNames::default(),
            team: None,
            shared: session.map(|sid| sync::saved_share(&self.ctx.store, sid)).transpose()?.flatten(),
            private: false,
            handoff: row.as_ref().is_some_and(|s| !s.chain.is_empty()),
            rows,
            crew,
            crews,
            sel,
            focus: Focus::Agent,
            message: Input::whole(),
            news: true,
            error: None,
            warned: None,
            ends: None,
            compact: Default::default(),
            first: Default::default(),
            presets: Default::default(),
        };
        form.set_team(&self.ctx);
        Ok(form)
    }

    /// Which of the agents run this session now.
    fn read_running(&self, session: Option<&str>, rows: &mut [AgentRow]) {
        // The process of the crew holds the lock of its Coordinator's agent.
        let locked = session.filter(|sid| self.crew_host(sid).is_none()).map(|sid| launch::running_agents(&self.ctx.paths, sid)).unwrap_or_default();
        for row in rows {
            row.running = session.and_then(|sid| running::find(&self.running, sid, row.agent)).cloned();
            row.working = row.running.as_ref().map_or(locked.contains(&row.agent), Running::busy);
        }
    }

    pub(super) fn open_key(&mut self, mut f: Box<OpenForm>, k: KeyEvent) {
        let share = f.reader().is_some() && self.ctx.cfg.keys.matches(KeyAction::Share, k);
        match k.code {
            KeyCode::Esc => {
                self.reading = None;
                return;
            }
            // It opens in a moment, as it is.
            _ if self.reading.as_ref().is_some_and(|reading| reading.opens.is_some()) => {}
            KeyCode::Enter => return self.read_and_open(f),
            KeyCode::Up => f.step(false),
            KeyCode::Down => f.step(true),
            KeyCode::Tab | KeyCode::BackTab if f.focus == Focus::Folder => {
                f.complete(k.code == KeyCode::BackTab);
                f.set_team(&self.ctx);
            }
            // Behind a folder `tab` went to, it goes into that one.
            KeyCode::Char('/') if f.focus == Focus::Folder && f.folder.before_cursor().ends_with('/') => f.names = FolderNames::read(f.folder.text(), &self.ctx.paths.home),
            code => match f.input() {
                Some(input) => {
                    if input.key_line(k) {
                        f.error = None;
                    }
                    if f.focus == Focus::Folder {
                        f.set_team(&self.ctx);
                    }
                }
                None if share => f.private = !f.private,
                None => match code {
                    KeyCode::Char('k') => f.step(false),
                    KeyCode::Char('j') => f.step(true),
                    KeyCode::Left | KeyCode::Right if f.on_crew() && f.crew.chooses() => {
                        let n = f.crew.names.len();
                        f.crew.at = (f.crew.at + if code == KeyCode::Right { 1 } else { n - 1 }) % n;
                        f.crew.take(&self.ctx.cfg);
                        f.error = None;
                    }
                    // Every row has it: a message to an agent would else lead over the crew.
                    KeyCode::Tab => f.focus = Focus::Message,
                    KeyCode::BackTab if f.on_crew() && f.crew.state.is_none() => {
                        let at = Mode::ALL.iter().position(|&mode| mode == f.crew.mode).unwrap_or(0);
                        (f.crew.mode, f.error) = (Mode::ALL[(at + 1) % Mode::ALL.len()], None);
                    }
                    KeyCode::Char('x') if f.has_news() => (f.news, f.error) = (!f.news, None),
                    KeyCode::Char(_) => f.error = Some(NO_TEXT_HERE.into()),
                    _ => {}
                },
            },
        }
        f.read_names(&self.ctx.paths.home);
        self.dialog = Some(Dialog::Open(f));
    }

    fn open_chosen(&mut self, mut f: Box<OpenForm>) {
        // The dialog may have been open for a while.
        self.poll_running();
        self.read_running(f.session.as_deref(), &mut f.rows);
        if f.on_crew() { return self.open_crew_row(f); }
        let chosen = &f.rows[f.sel];
        let resting = chosen.running.clone().filter(|_| chosen.starts_again(&f));
        if let Some(r) = &chosen.running && resting.is_none() {
            if f.message.text().trim().is_empty() {
                let place = r.place.clone();
                if let Some(sid) = &f.session {
                    self.finished.remove(sid);
                }
                return self.switch_to(&place);
            }
            f.error = Some(format!("{} already runs this session: clear the message and write it there", chosen.agent.name()));
            self.dialog = Some(Dialog::Open(f));
            return;
        }
        match self.open_plan(&mut f) {
            Ok(Some(_)) if resting.as_ref().is_some_and(|r| {
                let (why, how) = if f.message.text().trim().is_empty() {
                    ("to get what changed since", " · x opens it as it is")
                } else { ("with your message", "") };
                !f.may_end(r, format!("{} starts again {why}; text it was not sent is lost · enter again{how}", r.agent.name()))
            }) => self.dialog = Some(Dialog::Open(f)),
            Ok(Some(plan)) => {
                // The crew's process holds the whole session.
                let crew = f.session.as_deref().and_then(|sid| self.crew_host(sid)).cloned();
                let resting: Vec<Running> = resting.into_iter().chain(crew).collect();
                if self.is_starting() {
                    f.error = Some("another agent is still starting; try again in a moment".into());
                    self.dialog = Some(Dialog::Open(f));
                } else if resting.is_empty() {
                    (self.pending, self.opened_from) = (Some(Pending::Open(plan)), Some(f));
                } else {
                    self.open_after(&resting, Some(plan), f);
                }
            }
            Ok(None) => self.dialog = Some(Dialog::Open(f)),
            Err(e) => {
                let text = format!("{e:#}");
                if text == open::NEEDS_MESSAGE {
                    f.focus = Focus::Message;
                }
                f.error = Some(text);
                self.dialog = Some(Dialog::Open(f));
            }
        }
    }

    /// The agent of the session that the crew's Coordinator would go on in.
    fn in_the_way(&self, f: &OpenForm) -> anyhow::Result<Option<Running>> {
        let Some(sid) = f.session.as_deref().filter(|sid| self.crew_host(sid).is_none()) else { return Ok(None) };
        let def = match f.crew.state {
            Some(_) => crate::crew::db::load(&self.ctx.store.conn, sid)?.def,
            None => CrewDef::load(&self.ctx.cfg, &f.crew.names[f.crew.at])?,
        };
        let agent = def.roles[COORDINATOR].agent;
        Ok(f.rows.iter().find(|row| row.agent == agent).and_then(|row| row.running.clone()))
    }

    /// The agent that was in the way has ended; one that came meanwhile is asked about again.
    pub(super) fn open_crew_after(&mut self, mut f: Box<OpenForm>) {
        f.ends = None;
        self.poll_running();
        self.read_running(f.session.as_deref(), &mut f.rows);
        self.open_crew_row(f);
    }

    fn open_crew_row(&mut self, mut f: Box<OpenForm>) {
        // Turned off since the dialog was made.
        if !self.crews_on() {
            (f.crews, f.sel, f.error) = (false, f.sel.min(f.rows.len() - 1), Some(CREWS_OFF.into()));
            self.dialog = Some(Dialog::Open(f));
            return;
        }
        match self.in_the_way(&f) {
            Ok(None) => {}
            Ok(Some(r)) if !rests(&r) => {
                f.error = Some(format!("{} runs in this session, and the crew's Coordinator needs it: end it there first", r.agent.name()));
                self.dialog = Some(Dialog::Open(f));
                return;
            }
            Ok(Some(r)) => {
                if f.may_end(&r, format!("{} rests in this session and ends first; text it was not sent is lost · enter again", r.agent.name())) {
                    self.open_after(&[r], None, f);
                } else { self.dialog = Some(Dialog::Open(f)); }
                return;
            }
            Err(e) => {
                f.error = Some(format!("{e:#}"));
                self.dialog = Some(Dialog::Open(f));
                return;
            }
        }
        let command = (!f.message.text().trim().is_empty()).then(|| CrewCommand::Message(f.message.text().to_owned()));
        if let (Some(session), Some(_)) = (&f.session, f.crew.state) {
            match command {
                None => self.open_crew(session),
                Some(command) => self.tell_crew(session.clone(), command),
            }
            return;
        }
        if f.from.is_some() {
            f.error = Some("continue a teammate's session with an agent first, then start a crew in it".to_string());
            self.dialog = Some(Dialog::Open(f));
            return;
        }
        let bypass = if f.crew.mode == Mode::Bypass { "bypass: the agents ask for nothing · " } else { "" };
        let warning = match f.rows.iter().find(|row| row.working) {
            Some(row) => Some(format!("{bypass}{} is working in this session · enter again to start a crew too", row.agent.name())),
            None if !bypass.is_empty() => Some(format!("{bypass}enter again to start")),
            None => None,
        };
        // Another enter is a yes only to what stands there.
        if warning.is_some() && f.error != warning {
            f.error = warning;
        } else {
            match self.open_folder(&f) {
                Ok(cwd) => {
                    let name = f.crew.names[f.crew.at].clone();
                    let private = f.private && f.reader().is_some();
                    let (session, mode) = (f.session.clone(), f.crew.mode);
                    self.pending = Some(Pending::NewCrew(NewCrew { session, name, mode, cwd, command, private, form: Some(f) }));
                    return;
                }
                Err(e) => f.error = Some(format!("{e:#}")),
            }
        }
        self.dialog = Some(Dialog::Open(f));
    }

    fn open_folder(&self, f: &OpenForm) -> anyhow::Result<PathBuf> {
        if f.session.is_some() { return Ok(PathBuf::from(&self.cwd)); }
        let home = &self.ctx.paths.home;
        match folder_state(home, &f.folder) {
            FolderState::Exists => {}
            FolderState::Empty => anyhow::bail!("enter a folder"),
            _ => anyhow::bail!("folder does not exist: {}", f.folder.text()),
        }
        Ok(folder_path(home, &f.folder).unwrap_or_else(|| Path::new(f.folder.text()).to_path_buf()))
    }

    /// `None` when the user has to say yes once more.
    fn open_plan(&mut self, f: &mut OpenForm) -> anyhow::Result<Option<open::OpenPlan>> {
        let chosen = &f.rows[f.sel];
        // Only a lock without a host is left: another window is starting it.
        let (agent, again) = (chosen.agent, chosen.working);
        anyhow::ensure!(!again, "{} already runs this session", agent.name());
        let crew = f.session.as_deref().filter(|sid| self.crew_host(sid).is_some());
        anyhow::ensure!(crew.is_none_or(|sid| !self.crew_is_busy(sid)), "the crew works in this session: let it finish, or stop it first");
        let cwd = self.open_folder(f)?;
        let message = Some(f.message.text());
        let mut plan = match &f.from {
            Some(from) => open::plan_teammate(&self.ctx.paths, &self.ctx.cfg, from, agent, &cwd, message)?,
            None => open::plan(&self.ctx.paths, &self.ctx.store, f.session.as_deref(), agent, &cwd, message, f.news)?,
        };
        plan.workspace = self.workspace.clone();
        plan.private = f.private && f.team.is_some();
        let tasks = crew.map(|sid| crate::crew::db::tasks(&self.ctx.store.conn, sid)).transpose()?.into_iter().flatten()
            .filter(|task| task.state == crate::crew::db::TaskState::Works).count();
        let mut warning = f.rows.iter().find(|r| r.working)
            .map(|other| (other.agent.name().to_owned(), format!("{} is working in this session · enter again to open {} too", other.agent.name(), agent.name())));
        if tasks > 0 {
            warning = Some((format!("{tasks} tasks"), format!("the crew pauses, and {} of it in the background {} · enter again to open {}",
                ui::plural(tasks, "task", "tasks"), if tasks == 1 { "ends" } else { "end" }, agent.name())));
        }
        // Outside herdr nobody can ask it whether its tab is still there.
        if warning.is_none() && self.herdr.is_none() && let Some(sid) = &f.session {
            warning = running::tab_warning(&self.ctx.store, sid, agent)?.map(|w| ("tab".into(), format!("{w} · enter again to open it here")));
        }
        if let Some((what, warning)) = warning
            && !f.warned.as_ref().is_some_and(|(warned, of, said)| (*warned, of) == (agent, &what) && f.error.as_ref() == Some(said))
        {
            // Its words can tell a time, which goes on.
            (f.warned, f.error) = (Some((agent, what, warning.clone())), Some(warning));
            return Ok(None);
        }
        Ok(Some(plan))
    }
}

/// Title, body and cursor of the dialog, for a screen `width` columns wide.
pub(super) fn view(app: &App, f: &OpenForm, width: u16, height: u16) -> (String, Vec<Line<'static>>, Option<(usize, usize)>) {
    let w = width.min(WIDTH);
    let iw = usize::from(w).saturating_sub(6);
    // The name on the left of the top border, folder and branch on its right.
    let title = if f.session.is_none() && f.from.is_none() {
        "New session".to_string()
    } else {
        let room = iw.saturating_sub(1);
        let place = ui::truncate_left(&f.place, room / 2);
        let left = format!("Open \"{}\"", crate::cli::truncate(&f.name, room.saturating_sub(place.width() + 10).max(8)));
        let fill = room.saturating_sub(left.width() + place.width() + 2);
        format!("{left} {} {place}", "─".repeat(fill))
    };
    let (mut lines, mut cursor) = (Vec::new(), None);
    if f.session.is_none() {
        let state = folder_state(&app.ctx.paths.home, &f.folder);
        let (line, column) = ui::folder_field(&f.folder, state, f.focus == Focus::Folder, iw);
        // The field tells its column also when another row is chosen.
        cursor = column.filter(|_| f.focus == Focus::Folder).map(|column| (0, column));
        lines.push(line);
        // Its place stays when the user goes on, so no row moves under the mouse.
        lines.extend(f.names.line(iw).map(|names| if f.focus == Focus::Folder { names } else { Line::raw("") }));
    }
    let mut above = lines.len();
    let now = now_ms();
    for (i, row) in f.rows.iter().enumerate() {
        let on = i == f.sel;
        let mut text = match &row.native {
            Some(n) if n.foreign => "belongs to another account".to_string(),
            Some(n) => format!(
                "continue · {} · {}",
                ui::plural(n.turns as usize, "turn", "turns"),
                theme::last_active(n.last_activity_at, now),
            ),
            None if f.handoff => "new · gets a handoff".to_string(),
            None => "new".to_string(),
        };
        if f.news && row.native.as_ref().is_some_and(|n| n.news && !n.foreign) {
            text.push_str(if row.running.is_none() || row.starts_again(f) { " · gets what changed since" } else { " · does not know what changed since" });
        }
        match &row.running {
            Some(r) => text.extend([" · ", r.word()]),
            None if row.working => text.push_str(" · working"),
            None => {}
        }
        let chosen = if on && f.focus == Focus::Agent { theme::selected() } else { plain() };
        lines.push(Line::from(vec![
            Span::styled(if on { "❯ " } else { "  " }, accent()),
            Span::styled(format!("{:<9}", row.agent.name()), theme::agent(row.agent)),
            Span::styled(text, chosen),
        ]));
    }
    let crew = match f.crew.state {
        Some("") => format!("continue · {}", f.crew.names[0]),
        Some(state) => format!("continue · {} · {state}", f.crew.names[0]),
        None => format!("new · {} · {}", f.crew.names[f.crew.at], f.crew.mode.as_str()),
    };
    if f.crews {
        lines.push(Line::from(vec![
            Span::styled(if f.on_crew() { "❯ " } else { "  " }, accent()),
            Span::styled(format!("{:<9}", "Crew"), theme::bold()),
            Span::styled(crew, if f.on_crew() && f.focus == Focus::Agent { theme::selected() } else { plain() }),
        ]));
    }
    // Their place stays on the other rows too, so the message does not move.
    let presets = if f.crews { f.crew.lines(iw) } else { Vec::new() };
    f.presets.set(presets.len());
    lines.extend(presets);
    let active = f.focus == Focus::Message;
    let (line, column) = f.message.line(Line::raw("Message (optional) "), iw, if active { theme::selected() } else { plain() }, active);
    if active {
        cursor = column.map(|column| (lines.len(), column));
    }
    lines.push(line);
    if let Some(team) = f.reader() {
        lines.push(if f.private && f.team.is_none() {
            Line::raw(format!("Private: frag withdraws the session from {team}"))
        } else if f.private {
            Line::raw("Private: stays on this machine")
        } else if f.team.is_none() && f.shared.as_ref().is_some_and(|share| !share.here) {
            Line::styled(format!("Shared with {team} as another account or on another server"), theme::warn())
        } else {
            Line::styled(format!("The team {team} reads this session"), theme::ok())
        });
    }
    if let Some(e) = &f.error {
        lines.extend(ui::wrap_line(&Line::styled(e.clone(), theme::warn()), iw.max(1)));
    }
    let mut keys = vec![("enter", "open", 0u8), ("esc", "back", 0)];
    match f.focus {
        Focus::Agent => keys.push(("tab", "message", 1)),
        Focus::Folder => keys.push(("tab", "complete", 1)),
        Focus::Message => {}
    }
    if f.focus == Focus::Agent && f.on_crew() && f.crew.state.is_none() {
        keys.push(("shift+tab", "mode", 1));
        if f.crew.chooses() { keys.push(("←→", "preset", 1)); }
    }
    if f.has_news() && f.focus == Focus::Agent && !f.on_crew() {
        keys.push(("x", if f.news { "leave out changes" } else { "add changes" }, 1));
    }
    let share = app.ctx.cfg.keys.get(KeyAction::Share);
    if f.reader().is_some() && f.focus == Focus::Agent {
        keys.push((share, if f.private { "share" } else { "private" }, 0));
    }
    let detach = app.ctx.cfg.keys.detach.clone();
    if app.herdr.is_none() && !f.on_crew() {
        keys.push((&detach, "in the agent returns", 2));
    }
    lines.push(Line::from(ui::fit_hints(&keys, iw)));
    // Too short: the chosen row, the message and the error stay together.
    let too_long = |lines: &[Line<'static>]| lines.iter().map(|line| ui::wrap_line(line, iw.max(1)).len()).sum::<usize>() + 2 > usize::from(height);
    // The names below the folder give way first.
    if above > 1 && too_long(&lines) {
        lines.remove(1);
        above = 1;
        cursor = cursor.map(|(row, column)| (if row > 0 { row - 1 } else { row }, column));
    }
    // Then the presets: the row names the chosen one.
    if f.presets.get() > 0 && too_long(&lines) {
        let (from, gone) = (above + f.rows.len() + 1, f.presets.take());
        lines.drain(from..from + gone);
        cursor = cursor.map(|(row, column)| (if row >= from { row - gone } else { row }, column));
    }
    f.first.set(above);
    f.compact.set(too_long(&lines));
    if f.compact.get() {
        // The first line behind the agents and the crew.
        let end = above + f.rows.len() + usize::from(f.crews);
        let others = end - above - 1;
        lines = lines.into_iter().enumerate()
            .filter(|&(i, _)| i < above || i == above + f.sel || i >= end)
            .map(|(_, line)| line).collect();
        cursor = cursor.map(|(row, column)| (if row >= end { row - others } else { row }, column));
    }
    (title, lines, cursor)
}

/// The widest the dialog gets.
pub(super) const WIDTH: u16 = 80;
