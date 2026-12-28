//! `enter` on a session and `n`: which agent opens it (design §4).

use super::crew_motion;
use super::crew_window::NewCrew;
use super::app::{App, Dialog, FolderState, Pending, folder_path, folder_state};
use super::folder_names::{FolderList, Found, Recent, What};
use super::input::Input;
use super::theme::{self, accent, bold, dim, plain};
use super::ui;
use crate::crew::db::Command as CrewCommand;
use crate::crew::def::{COORDINATOR, CrewDef, Mode, SOLO, stand_ins};
use crate::model::{AgentKind, now_ms};
use crate::running::{self, Place, Running};
use crate::cli::Ctx;
use crate::config::CREWS_OFF;
use crate::store::{SessionFilter, SharedSessionCacheRow};
use crate::sync::{self, SavedShare};
use anyhow::Context as _;
use crate::{git, ingest, launch, open, teammate, workspace};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthStr;

/// The fields, from the top down. Some show only for what they are about.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Focus {
    Folder,
    Agent,
    /// Solo's agent.
    Lead,
    Preset,
    Mode,
    /// Whether the agent gets what changed since.
    Changes,
    /// Whether the team reads the session.
    Team,
    Message,
}

/// What a click chooses.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Spot {
    Field(Focus),
    /// The nth choice of a field.
    Choice(Focus, usize),
}
/// What a click in a line chooses, from a column up to another.
type Hits = Vec<(usize, usize, Spot)>;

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
    /// Which of them another agent takes, since their own is not here.
    changed: Vec<String>,
    /// The session has a crew: its state, also that of Solo. `names` of a crew is then the one name.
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
    pub folder: String,
    /// What is typed to find another one, and what it finds.
    pub search: Input,
    pub folders: FolderList,
    /// The team that reads a new session in that folder, unless it is `private`.
    pub team: Option<String>,
    /// The team that has the session already, or gets it again with another account. A crew can go on with it in private.
    pub shared: Option<SavedShare>,
    pub private: bool,
    /// A new agent gets a handoff.
    pub handoff: bool,
    pub rows: Vec<AgentRow>,
    pub here: Here,
    pub crew: CrewRow,
    /// Crews are on: the row of the crew is there.
    pub crews: bool,
    /// The session has a window of frag, and it is Solo's (true) or a crew's.
    pub has: Option<bool>,
    /// Solo: as the session has it, else as config.toml says a new one is; else why that cannot be read.
    pub solo: Result<CrewDef, String>,
    /// Of the agents, then Solo, then the crew.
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
    /// What stands in each line for the mouse: the column, the width and what a click there chooses.
    pub hits: RefCell<Vec<Hits>>,
    /// What the last click chose. Only a second one on the same opens the dialog's agent.
    clicked: Option<Spot>,
}

/// Which agents can do something now.
#[derive(Clone, Debug, Default)]
pub struct Here {
    pub usable: Vec<AgentKind>,
    /// Turned on, but nobody is signed in to them.
    signed_out: Vec<AgentKind>,
}

impl Here {
    fn why(&self, cfg: &crate::config::Config, agent: AgentKind) -> &'static str {
        if self.signed_out.contains(&agent) { "is not signed in" } else { cfg.why_off(agent) }
    }

    /// A crew as it starts here, and what is not as `config.toml` has it.
    pub fn crew(&self, cfg: &crate::config::Config, name: &str) -> anyhow::Result<(CrewDef, Vec<String>)> {
        let (def, changed) = CrewDef::load_for(cfg, name, &self.usable)?.standing_in(&self.usable);
        Ok((def, stand_ins(&changed, |agent| self.why(cfg, agent))))
    }
}

impl CrewRow {
    fn take(&mut self, cfg: &crate::config::Config, here: &Here) {
        (self.mode, self.roles, self.changed) = match here.crew(cfg, &self.names[self.at]) {
            Ok((def, changed)) => (def.mode, roles_by_agent(&def), changed),
            Err(error) => (Mode::default(), vec![format!("{error:#}")], Vec::new()),
        };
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
    /// Chooses an agent, or Solo or the crew behind them.
    #[cfg(test)]
    pub fn focus_row(&mut self, at: usize) { (self.sel, self.focus) = (at.min(self.choices() - 1), Focus::Agent); }

    /// A crew cannot turn into Solo while crews are off: its process would not take the word.
    fn offers_solo(&self) -> bool { self.crews || self.has != Some(false) }

    /// The agents, Solo and the crew.
    fn choices(&self) -> usize { self.rows.len() + usize::from(self.offers_solo()) + usize::from(self.crews) }

    pub(super) fn on_solo(&self) -> bool { self.offers_solo() && self.sel == self.rows.len() }

    fn on_crew(&self) -> bool { self.crews && self.sel == self.rows.len() + usize::from(self.offers_solo()) }

    /// Solo's agent, as a place among the agents.
    fn solo_at(&self) -> usize {
        let agent = self.solo.as_ref().ok().and_then(|def| def.roles.get(COORDINATOR)).map(|role| role.agent);
        self.rows.iter().position(|row| Some(row.agent) == agent).unwrap_or(0)
    }

    /// The mode of the chosen one of the two.
    fn mode(&self) -> Mode { if self.on_solo() { self.solo.as_ref().map_or_else(|_| Mode::default(), |def| def.mode) } else { self.crew.mode } }

    /// The team that would read what the chosen row starts, where the user can still say no.
    fn reader(&self) -> Option<&String> {
        self.team.as_ref().or_else(|| self.shared.as_ref().filter(|_| (self.on_solo() || self.on_crew()) && self.has.is_none()).map(|share| &share.team))
    }

    /// The fields that show now.
    fn fields(&self) -> Vec<Focus> {
        let new_crew = self.on_crew() && self.has != Some(false);
        let new_solo = self.on_solo() && self.has != Some(true) && self.solo.is_ok();
        [(Focus::Folder, self.session.is_none()), (Focus::Agent, true), (Focus::Lead, new_solo), (Focus::Preset, new_crew), (Focus::Mode, new_crew || new_solo),
            (Focus::Changes, self.gets_news()), (Focus::Team, self.reader().is_some()), (Focus::Message, true)]
            .into_iter().filter(|(_, shown)| *shown).map(|(field, _)| field).collect()
    }

    fn step(&mut self, down: bool) {
        let fields = self.fields();
        let at = fields.iter().position(|field| *field == self.focus).unwrap_or(0);
        self.focus = fields[if down { (at + 1).min(fields.len() - 1) } else { at.saturating_sub(1) }];
    }

    /// `←→` on a field with choices.
    fn turn(&mut self, right: bool, cfg: &crate::config::Config) {
        let next = |at: usize, len: usize| (at + if right { 1 } else { len - 1 }) % len;
        let at = match self.focus {
            Focus::Agent => next(self.sel, self.choices()),
            Focus::Lead => next(self.solo_at(), self.rows.len()),
            Focus::Preset => next(self.crew.at, self.crew.names.len()),
            Focus::Mode => next(Mode::ALL.iter().position(|mode| *mode == self.mode()).unwrap_or(0), Mode::ALL.len()),
            Focus::Changes => usize::from(self.news),
            Focus::Team => usize::from(!self.private),
            Focus::Folder | Focus::Message => return,
        };
        self.choose(self.focus, at, cfg);
    }

    /// Takes the nth choice of a field.
    fn choose(&mut self, field: Focus, at: usize, cfg: &crate::config::Config) {
        // The same choice once more, as in a double click, changes nothing: a warning that stands there still counts.
        let same = match field {
            Focus::Agent => self.sel == at,
            Focus::Lead => self.solo_at() == at,
            Focus::Preset => self.crew.at == at,
            Focus::Mode => self.mode() == Mode::ALL[at],
            Focus::Changes => self.news == (at == 0),
            Focus::Team => self.private == (at == 1),
            Focus::Folder | Focus::Message => false,
        };
        if same {
            self.focus = field;
            return;
        }
        self.error = None;
        match field {
            Focus::Agent => self.sel = at,
            Focus::Lead => if let Ok(def) = &mut self.solo { *def = def.clone().led_by(self.rows[at].agent) },
            Focus::Preset => {
                self.crew.at = at;
                self.crew.take(cfg, &self.here);
            }
            Focus::Mode if self.on_solo() => if let Ok(def) = &mut self.solo { def.mode = Mode::ALL[at] },
            Focus::Mode => self.crew.mode = Mode::ALL[at],
            Focus::Changes => self.news = at == 0,
            Focus::Team => self.private = at == 1,
            Focus::Folder => {
                self.folders.at = at;
                return self.take_folder();
            }
            Focus::Message => {}
        }
        self.focus = field;
    }

    /// The folder's list opens with what was chosen before.
    fn find_folder(&mut self, cwd: &Path, paths: &crate::config::Paths) {
        self.folders.search(self.search.text(), &self.folder, cwd, paths);
    }

    /// The chosen row of the list becomes the folder.
    fn take_folder(&mut self) {
        let Some(found) = self.folders.chosen() else {
            self.error = Some(if self.folders.is_file { "that is a file, not a folder" } else { "no such folder" }.into());
            return;
        };
        (self.folder, self.error, self.focus) = (found.path.clone(), None, Focus::Agent);
        self.search.clear();
    }

    pub fn input(&mut self) -> Option<&mut Input> {
        match self.focus {
            Focus::Folder => Some(&mut self.search),
            Focus::Message => Some(&mut self.message),
            _ => None,
        }
    }

    pub fn focused(&self) -> Option<&Input> {
        match self.focus {
            Focus::Folder => Some(&self.search),
            Focus::Message => Some(&self.message),
            _ => None,
        }
    }

    /// Looks up the team again after the folder changed.
    pub fn set_team(&mut self, ctx: &Ctx) {
        let paths = &ctx.paths;
        let team = folder_path(&paths.home, &self.folder)
            .filter(|_| self.session.is_none())
            // One that is still missing counts as it will: by its own name, or the repository it is made in.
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

    /// The chosen agent has not seen what others did since, and can be told.
    fn gets_news(&self) -> bool {
        self.rows.get(self.sel).is_some_and(|row| row.native.as_ref().is_some_and(|n| n.news && !n.foreign))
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

/// Of how many folders the list shows the branch.
const BRANCHES: usize = 12;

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
                if session.is_none() { self.ask_recents(); }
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

    /// The folders the user has worked in, the newest first. A disk can take long to say which of them are left.
    fn ask_recents(&mut self) {
        let filter = SessionFilter { statuses: vec!["active".into(), "archived".into()], ..SessionFilter::default() };
        let mut rows = self.ctx.store.list_sessions(&filter).unwrap_or_default();
        rows.sort_by_key(|row| std::cmp::Reverse(row.last_activity_at.unwrap_or(row.updated_at)));
        let mut folders: Vec<(String, Option<i64>)> = vec![(self.cwd.clone(), None)];
        for row in rows {
            if !row.cwd.is_empty() && folders.iter().all(|(folder, _)| *folder != row.cwd) { folders.push((row.cwd, Some(row.last_activity_at.unwrap_or(row.updated_at)))); }
        }
        let paths = self.ctx.paths.clone();
        let (tx, recents) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            folders.retain(|(folder, _)| Path::new(folder).is_dir());
            let mut found: Vec<Recent> = folders.iter().map(|(folder, at)| Recent { path: crate::cli::home_rel(&paths, folder), branch: String::new(), at: *at }).collect();
            if tx.send(found.clone()).is_err() { return; }
            for (recent, (folder, _)) in found.iter_mut().zip(&folders).take(BRANCHES) { recent.branch = branch(folder).unwrap_or_default(); }
            let _ = tx.send(found);
        });
        self.recents = Some(recents);
        let soon = Instant::now() + AT_ONCE;
        while self.recents.is_some() && Instant::now() < soon {
            std::thread::sleep(Duration::from_millis(2));
            self.take_recents();
        }
    }

    pub(super) fn take_recents(&mut self) {
        let Some(recents) = &self.recents else { return };
        let (found, ended) = match recents.try_recv() {
            Ok(found) => (found, false),
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => (Vec::new(), true),
        };
        if ended { self.recents = None; }
        else if let Some(Dialog::Open(form)) = &mut self.dialog && form.session.is_none() {
            form.folders.recents = found;
            // The list does not change under the user's hand.
            if form.focus != Focus::Folder || !form.folders.moved { form.find_folder(Path::new(&self.cwd), &self.ctx.paths); }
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
                    if new.has.is_some() { (form.has, form.crew, form.solo) = (new.has, new.crew, new.solo); }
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
            Ok(form) => {
                self.dialog = Some(Dialog::Open(Box::new(form)));
                self.ask_recents();
            }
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
        anyhow::ensure!(!rows.is_empty(), "{}", crate::config::Config::NO_AGENT);
        let last = match session {
            Some(sid) => self.agents.get(sid).and_then(|a| a.first().copied()),
            None => self.ctx.store.last_agent()?,
        };
        let state = session.and_then(|sid| self.crew_word(sid));
        let has = session.and_then(|sid| self.has_window(sid));
        let preset = session.filter(|_| has == Some(false)).and_then(|sid| self.crew_names.get(sid));
        let mut crew = CrewRow {
            names: preset.map_or_else(|| CrewDef::names(&self.ctx.cfg), |name| vec![name.clone()]), at: 0, mode: Mode::default(),
            roles: Vec::new(), changed: Vec::new(), state,
        };
        let here = self.here();
        crew.take(&self.ctx.cfg, &here);
        let solo = match (session, has) {
            (Some(sid), Some(true)) => crate::crew::db::definition(&self.ctx.store.conn, sid),
            _ => CrewDef::solo_for(&self.ctx.cfg, &here.usable),
        }.map_err(|error| format!("{:#}", error.root_cause()));
        let crews = self.ctx.cfg.frag.crew;
        let sel = match has {
            Some(true) => rows.len(),
            Some(false) if crews => rows.len() + 1,
            _ => rows.iter().position(|r| Some(r.agent) == last && here.usable.contains(&r.agent))
                .or_else(|| rows.iter().position(|r| here.usable.contains(&r.agent))).unwrap_or(0),
        };
        let place = row.as_ref().map_or(String::new(), |s| crate::cli::home_rel(&self.ctx.paths, &s.cwd));
        let mut form = OpenForm {
            session: session.map(str::to_string),
            from: None,
            name: row.as_ref().map_or(String::new(), |s| s.title.clone()),
            place,
            folder: if session.is_none() { crate::cli::home_rel(&self.ctx.paths, &self.cwd) } else { String::new() },
            search: Input::default(),
            folders: FolderList::default(),
            team: None,
            shared: session.map(|sid| sync::saved_share(&self.ctx.store, sid)).transpose()?.flatten(),
            private: false,
            handoff: row.as_ref().is_some_and(|s| !s.chain.is_empty()),
            rows,
            here,
            crew,
            crews,
            has,
            solo,
            sel,
            focus: Focus::Agent,
            message: Input::whole(),
            news: true,
            error: None,
            warned: None,
            ends: None,
            hits: Default::default(),
            clicked: None,
        };
        form.set_team(&self.ctx);
        Ok(form)
    }

    /// Without anybody signed in every agent that is turned on counts: its window asks for the sign-in.
    pub(super) fn here(&self) -> Here {
        let (signed_out, usable): (Vec<_>, Vec<_>) = self.ctx.cfg.enabled_agents().into_iter().partition(|agent| self.live.signed_out(*agent));
        Here { usable: if usable.is_empty() { signed_out.clone() } else { usable }, signed_out }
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
        let typed = matches!(k.code, KeyCode::Char(_)) && !k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match k.code {
            KeyCode::Esc if f.focus == Focus::Folder => {
                (f.focus, f.error) = (Focus::Agent, None);
                f.search.clear();
            }
            KeyCode::Esc => {
                self.reading = None;
                return;
            }
            // It opens in a moment, as it is.
            _ if self.reading.as_ref().is_some_and(|reading| reading.opens.is_some()) => {}
            KeyCode::Enter if f.focus == Focus::Folder => {
                f.take_folder();
                f.set_team(&self.ctx);
            }
            KeyCode::Enter => return self.read_and_open(f),
            KeyCode::Down | KeyCode::Tab | KeyCode::Up | KeyCode::BackTab if f.focus == Focus::Folder => f.folders.step(matches!(k.code, KeyCode::Down | KeyCode::Tab)),
            KeyCode::Down | KeyCode::Tab => f.step(true),
            KeyCode::Up | KeyCode::BackTab => {
                f.step(false);
                if f.focus == Focus::Folder { f.find_folder(Path::new(&self.cwd), &self.ctx.paths); }
            }
            KeyCode::Left | KeyCode::Right if f.focused().is_none() => f.turn(k.code == KeyCode::Right, &self.ctx.cfg),
            _ if f.focus == Focus::Folder => {
                let into = if k.code == KeyCode::Char('/') { f.folders.inside_chosen(f.search.text(), &self.ctx.paths.home) } else { None };
                let changed = match into {
                    Some(folder) => f.search.replace(0..f.search.text().len(), &folder),
                    None => f.search.key_line(k),
                };
                if changed {
                    f.error = None;
                    f.find_folder(Path::new(&self.cwd), &self.ctx.paths);
                }
            }
            _ => {
                // A letter on a field with choices begins the message.
                if typed { f.focus = Focus::Message; }
                if f.focus == Focus::Message && f.message.key_line(k) { f.error = None; }
            }
        }
        self.dialog = Some(Dialog::Open(f));
    }

    /// Text from the clipboard goes where letters would.
    pub(super) fn paste_open(&mut self, text: &str) {
        let Some(Dialog::Open(f)) = &mut self.dialog else { return };
        if f.focus == Focus::Folder {
            if f.search.paste(text.trim()) {
                f.error = None;
                f.find_folder(Path::new(&self.cwd), &self.ctx.paths);
            }
            return;
        }
        f.focus = Focus::Message;
        if f.message.paste(text) { f.error = None; }
    }

    /// A click on what the dialog drew there. A second one on the same agent opens it.
    pub(super) fn click_open(&mut self, at: usize, double: bool) {
        let Some(Dialog::Open(f)) = &mut self.dialog else { return };
        let Some(spot) = f.hits.borrow().iter().flatten().nth(at).map(|(_, _, spot)| *spot) else { return };
        let again = f.clicked.replace(spot) == Some(spot) && double;
        let field = match spot { Spot::Field(field) | Spot::Choice(field, _) => field };
        // Who leaves the list by a click means the folder that was found.
        if f.focus == Focus::Folder && field != Focus::Folder && (f.folders.moved || !f.search.text().trim().is_empty()) {
            f.take_folder();
            if f.focus == Focus::Folder { return; }
        }
        match spot {
            Spot::Field(Focus::Folder) if f.focus != Focus::Folder => {
                f.focus = Focus::Folder;
                f.find_folder(Path::new(&self.cwd), &self.ctx.paths);
            }
            Spot::Field(field) => f.focus = field,
            Spot::Choice(field, at) => f.choose(field, at, &self.ctx.cfg),
        }
        f.set_team(&self.ctx);
        if again && matches!(spot, Spot::Choice(Focus::Agent, _)) { self.on_key(KeyCode::Enter.into()); }
    }

    /// Whether the session is Solo or a crew. None: neither.
    fn has_window(&self, session: &str) -> Option<bool> { self.crew_word(session).map(|_| self.solos.contains(session)) }

    fn open_chosen(&mut self, mut f: Box<OpenForm>) {
        // The dialog may have been open for a while.
        self.poll_running();
        self.read_running(f.session.as_deref(), &mut f.rows);
        // Who gets the message in Solo.
        let lead = |def: &CrewDef| def.roles.get(COORDINATOR).map(|role| role.agent);
        let other = |sid: &str| f.on_solo() && f.has == Some(true)
            && crate::crew::db::definition(&self.ctx.store.conn, sid).is_ok_and(|def| f.solo.as_ref().is_ok_and(|was| lead(was) != lead(&def)));
        if let Some(sid) = f.session.clone() && (self.has_window(&sid) != f.has || other(&sid)) {
            // Another window made it a crew or Solo, or gave it another agent. The user looks at what it is now before anything is sent.
            self.open_dialog(Some(&sid));
            if let Some(Dialog::Open(new)) = &mut self.dialog {
                (new.message, new.focus) = (f.message, Focus::Message);
                new.error = Some("this session changed meanwhile: look, then enter again".into());
            }
            return;
        }
        if f.on_solo() || f.on_crew() { return self.open_crew_row(f); }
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
                    ("to get what changed since", ", or leave the changes out")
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
                } else if let Err(e) = self.make_folder(&f) {
                    f.error = Some(format!("{e:#}"));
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

    /// The agent of the session that whom the user talks to in the window would go on in.
    fn in_the_way(&self, f: &OpenForm) -> anyhow::Result<Option<Running>> {
        let Some(sid) = f.session.as_deref().filter(|sid| self.crew_host(sid).is_none()) else { return Ok(None) };
        let def = if f.has == Some(f.on_solo()) { crate::crew::db::load(&self.ctx.store.conn, sid)?.def } else { window_def(f, &self.ctx.cfg)? };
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
        let solo = f.on_solo();
        // Turned off since the dialog was made. A crew that would turn into Solo needs them too.
        if (!solo || f.has == Some(false)) && !self.crews_on() {
            (f.crews, f.sel, f.error) = (false, f.sel.min(f.rows.len() - 1), Some(CREWS_OFF.into()));
            self.dialog = Some(Dialog::Open(f));
            return;
        }
        if solo && let Err(error) = &f.solo {
            f.error = Some(error.clone());
            self.dialog = Some(Dialog::Open(f));
            return;
        }
        match self.in_the_way(&f) {
            Ok(None) => {}
            Ok(Some(r)) if !rests(&r) => {
                let needs = if solo { "Solo" } else { "the crew's Coordinator" };
                f.error = Some(format!("{} runs in this session, and {needs} needs it: end it there first", r.agent.name()));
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
        if let Some(session) = &f.session && f.has == Some(solo) {
            match command {
                None => self.open_crew(session),
                Some(command) => self.tell_crew(session.clone(), command),
            }
            return;
        }
        if f.from.is_some() {
            let what = if solo { "Solo" } else { "a crew" };
            f.error = Some(format!("continue a teammate's session with an agent first, then start {what} in it"));
            self.dialog = Some(Dialog::Open(f));
            return;
        }
        let bypass = if f.mode() == Mode::Bypass { "bypass: the agents ask for nothing · " } else { "" };
        let warning = match f.rows.iter().find(|row| row.working) {
            Some(row) => Some(format!("{bypass}{} is working in this session · enter again to start {} too", row.agent.name(), if solo { "Solo" } else { "a crew" })),
            None if !bypass.is_empty() => Some(format!("{bypass}enter again to start")),
            None => None,
        };
        // Another enter is a yes only to what stands there.
        if warning.is_some() && f.error != warning {
            f.error = warning;
        } else if let Some(session) = f.session.clone().filter(|_| f.has.is_some()) {
            // The session goes on as the other of the two.
            match window_def(&f, &self.ctx.cfg) {
                Ok(def) => {
                    let name = if solo { SOLO.into() } else { f.crew.names[f.crew.at].clone() };
                    return self.turn_session(f, session, def, name, command);
                }
                Err(e) => f.error = Some(format!("{e:#}")),
            }
        } else {
            let made = window_def(&f, &self.ctx.cfg).and_then(|def| self.open_folder(&f).map(|cwd| (def, cwd)));
            match made.and_then(|made| self.make_folder(&f).map(|()| made)) {
                Ok((def, cwd)) => {
                    let name = if solo { SOLO.into() } else { f.crew.names[f.crew.at].clone() };
                    let private = f.private && f.reader().is_some();
                    let (session, mode) = (f.session.clone(), def.mode);
                    self.pending = Some(Pending::NewCrew(NewCrew { session, name, mode, cwd, command, private, solo: solo.then_some(def), form: Some(f) }));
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
        let folder = folder_path(home, &f.folder).context("choose a folder")?;
        match folder_state(home, &f.folder) {
            FolderState::Exists | FolderState::Missing => Ok(folder),
            FolderState::Empty | FolderState::NotDir => anyhow::bail!("not a folder: {}", f.folder),
        }
    }

    /// Makes the folder the dialog offered as a new one, last of all: nothing else holds the session back.
    fn make_folder(&self, f: &OpenForm) -> anyhow::Result<()> {
        let folder = self.open_folder(f)?;
        if f.session.is_some() || folder.is_dir() { return Ok(()); }
        std::fs::create_dir_all(&folder).with_context(|| format!("cannot create {}", f.folder))
    }

    /// `None` when the user has to say yes once more.
    fn open_plan(&mut self, f: &mut OpenForm) -> anyhow::Result<Option<open::OpenPlan>> {
        let chosen = &f.rows[f.sel];
        // Only a lock without a host is left: another window is starting it.
        let (agent, again) = (chosen.agent, chosen.working);
        anyhow::ensure!(!again, "{} already runs this session", agent.name());
        let crew = f.session.as_deref().filter(|sid| self.crew_host(sid).is_some());
        let (who, whole) = if f.has == Some(true) { ("Solo", "session") } else { ("the crew", "crew") };
        anyhow::ensure!(crew.is_none_or(|sid| !self.crew_is_busy(sid)), "{who} works in this session: let it finish, or stop it first");
        let cwd = self.open_folder(f)?;
        let message = Some(f.message.text());
        let mut plan = match &f.from {
            Some(from) => open::plan_teammate(&self.ctx.paths, &self.ctx.cfg, from, agent, &cwd, message)?,
            None if f.session.is_none() => open::plan_new(&self.ctx.paths, agent, &cwd, message)?,
            None => open::plan(&self.ctx.paths, &self.ctx.store, f.session.as_deref(), agent, &cwd, message, f.news)?,
        };
        plan.workspace = self.workspace.clone();
        plan.private = f.private && f.team.is_some();
        let tasks = crew.map(|sid| crate::crew::db::tasks(&self.ctx.store.conn, sid)).transpose()?.into_iter().flatten()
            .filter(|task| task.state == crate::crew::db::TaskState::Works).count();
        let mut warning = f.rows.iter().find(|r| r.working)
            .map(|other| (other.agent.name().to_owned(), format!("{} is working in this session · enter again to open {} too", other.agent.name(), agent.name())));
        if tasks > 0 {
            warning = Some((format!("{tasks} tasks"), format!("the {whole} pauses, and {} of it in the background {} · enter again to open {}",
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

/// The definition that the chosen one of Solo and Crew starts with.
fn window_def(f: &OpenForm, cfg: &crate::config::Config) -> anyhow::Result<CrewDef> {
    if f.on_solo() { return f.solo.clone().map_err(anyhow::Error::msg); }
    Ok(CrewDef { mode: f.crew.mode, ..f.here.crew(cfg, &f.crew.names[f.crew.at])?.0 })
}

/// Where the fields begin, behind their names.
const LABEL: usize = 11;
/// So many folders show at once.
const FOLDERS: usize = 8;

/// The lines of the dialog.
#[derive(Default)]
struct Rows {
    /// Each with what a click in it chooses, and how soon it goes when the screen is too short: 0 never does.
    lines: Vec<(Line<'static>, Hits, u8)>,
    /// The line and the column.
    cursor: Option<(usize, usize)>,
}

impl Rows {
    fn gap(&mut self) { if !self.lines.is_empty() { self.lines.push((Line::default(), Vec::new(), u8::MAX)); } }

    /// Text below a field, in as many lines as it needs.
    fn below(&mut self, text: &str, style: Style, width: usize, field: Focus, goes: u8) {
        for line in ui::wrap_line(&Line::styled(text.to_owned(), style), width.saturating_sub(LABEL + 1).max(1)) {
            let line = Line::from([vec![Span::raw(" ".repeat(LABEL + 1))], line.spans].concat());
            self.lines.push((line, vec![(0, width, Spot::Field(field))], goes));
        }
    }

    /// The choices of a field in one line, else only the chosen one between two arrows.
    fn choices(&mut self, field: Focus, on: bool, names: &[(String, Style)], at: usize, width: usize, goes: u8) {
        let mut spans = label(field, on);
        let mut hits = vec![(0, width, Spot::Field(field))];
        let chosen = if on { theme::pill() } else { theme::selected() };
        let room = width.saturating_sub(LABEL);
        let mut x = LABEL;
        if names.iter().map(|(name, _)| name.width() + 3).sum::<usize>() <= room + 1 {
            for (n, (name, style)) in names.iter().enumerate() {
                let name = format!(" {name} ");
                hits.push((x, name.width(), Spot::Choice(field, n)));
                x += name.width() + 1;
                spans.extend([Span::styled(name, if n == at { chosen } else { *style }), Span::raw(" ")]);
            }
        } else {
            let name = format!(" {} ", ui::head_fit(&names[at].0, room.saturating_sub(6).max(1)));
            let (len, all) = (name.width(), names.len());
            hits.extend([(x, 2, Spot::Choice(field, (at + all - 1) % all)), (x + 2 + len, 2, Spot::Choice(field, (at + 1) % all))]);
            spans.extend([Span::styled("‹ ", dim()), Span::styled(name, chosen), Span::styled(" ›", dim())]);
        }
        self.lines.push((Line::from(spans), hits, goes));
    }

    /// Leaves out what goes first until the rest has room in `height` lines. Empty ones go by themselves.
    fn fit(&mut self, height: usize) {
        while self.lines.iter().filter(|(line, ..)| line.width() > 0).count() > height {
            let Some(goes) = self.lines.iter().map(|(.., goes)| *goes).filter(|goes| (1..u8::MAX).contains(goes)).max() else { return };
            let kept: Vec<usize> = (0..self.lines.len()).filter(|at| self.lines[*at].2 != goes).collect();
            self.cursor = self.cursor.and_then(|(row, column)| kept.iter().position(|at| *at == row).map(|row| (row, column)));
            self.lines.retain(|(.., own)| *own != goes);
        }
    }
}

fn label(field: Focus, on: bool) -> Vec<Span<'static>> {
    let name = match field {
        Focus::Folder => "Folder",
        Focus::Agent => "Open in",
        Focus::Lead => "Agent",
        Focus::Preset => "Preset",
        Focus::Mode => "Mode",
        Focus::Changes => "Changes",
        Focus::Team => "Team",
        Focus::Message => "Message",
    };
    vec![if on { Span::styled("▌ ", accent()) } else { Span::raw("  ") }, Span::styled(format!("{name:<9}"), if on { theme::key() } else { dim() })]
}

/// What opening the row does.
fn told(f: &OpenForm, row: &AgentRow) -> String {
    let mut text = match &row.native {
        Some(n) if n.foreign => "belongs to another account".to_string(),
        Some(n) => format!("continue · {} · {}", ui::plural(n.turns as usize, "turn", "turns"), theme::last_active(n.last_activity_at, now_ms())),
        None if f.handoff => "new · gets a handoff".to_string(),
        None => "new session".to_string(),
    };
    if f.news && row.native.as_ref().is_some_and(|n| n.news && !n.foreign) {
        text.push_str(if row.running.is_none() || row.starts_again(f) { " · gets what changed since" } else { " · does not know what changed since" });
    }
    match &row.running {
        Some(r) => text.extend([" · ", r.word()]),
        None if row.working => text.push_str(" · working"),
        None => {}
    }
    text
}

/// A found folder, with the typed letters marked and what is known of it on the right.
fn folder_row(f: &OpenForm, found: &Found, on: bool, width: usize) -> Line<'static> {
    let (right, new) = match found.what {
        What::Recent(n) => f.folders.recents.get(n).map_or(Default::default(), |recent| {
            let when = recent.at.map_or("here".into(), |at| theme::last_active(Some(at), now_ms()));
            (if recent.branch.is_empty() { vec![when] } else { vec![format!("{} · {when}", recent.branch), when] }, false)
        }),
        What::Folder => (Vec::new(), false),
        What::New => (vec!["new folder".into()], true),
    };
    let first = if new { "+ Create " } else { "" };
    let room = width.saturating_sub(4 + first.width());
    // The path before what is known of it.
    let right = right.into_iter().find(|text| found.path.width() + text.width() + 2 <= room).unwrap_or_default();
    let own = room.saturating_sub(if right.is_empty() { 0 } else { right.width() + 2 });
    let path = ui::truncate_left(&found.path, own);
    let gone = found.path.chars().count() - path.chars().count();
    let style = if on { bold() } else { plain() };
    let mut spans = vec![Span::raw("  "), if on { Span::styled("❯ ", accent()) } else { Span::raw("  ") }, Span::styled(first, theme::ok())];
    for (at, letter) in path.chars().enumerate() {
        let hit = found.hits.contains(&(at + gone)) && !(gone > 0 && at == 0);
        spans.push(Span::styled(letter.to_string(), if hit { theme::key() } else { style }));
    }
    ui::spread(spans, vec![Span::styled(right, dim())], width)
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
    let on = |field: Focus| f.focus == field;
    let input = |rows: &mut Rows, field: Focus, value: &Input, hint: &str, room: usize| {
        let (mut line, column) = value.layout_line(Line::from([label(field, on(field)), vec![Span::raw(" ")]].concat()), room, plain(), on(field));
        if value.text().is_empty() { line.spans.push(Span::styled(ui::head_fit(hint, room.saturating_sub(LABEL + 1)), dim())); }
        if let Some(column) = column.filter(|_| on(field)) { rows.cursor = Some((rows.lines.len(), column)); }
        rows.lines.push((line, vec![(0, iw, Spot::Field(field))], 0));
    };
    let mut rows = Rows::default();
    if on(Focus::Folder) {
        let count = format!("  {}/{}", f.folders.at + usize::from(f.folders.chosen().is_some()), f.folders.found.len());
        input(&mut rows, Focus::Folder, &f.search, "search or write a path", iw.saturating_sub(count.width()));
        let (line, ..) = &mut rows.lines[0];
        *line = ui::spread(std::mem::take(&mut line.spans), vec![Span::styled(count, dim())], iw);
        rows.gap();
        // The field, the agents, the message, the keys and the borders stay.
        let errors = f.error.as_ref().map_or(0, |e| ui::wrap_line(&Line::raw(e.clone()), iw.max(1)).len());
        let shown = f.folders.window(usize::from(height).saturating_sub(6 + errors).clamp(1, FOLDERS));
        for at in shown {
            rows.lines.push((folder_row(f, &f.folders.found[at], at == f.folders.at, iw), vec![(0, iw, Spot::Choice(Focus::Folder, at))], 0));
        }
        if f.folders.found.is_empty() { rows.lines.push((Line::styled(if f.folders.is_file { "    a file, not a folder" } else { "    no such folder" }, theme::err()), Vec::new(), 0)); }
    } else if f.session.is_none() {
        let branch = f.folders.recents.iter().find(|recent| recent.path == f.folder).map_or("", |recent| &recent.branch);
        let (note, style) = match folder_state(&app.ctx.paths.home, &f.folder) {
            FolderState::Exists => (branch, dim()),
            FolderState::Missing => ("new folder", theme::ok()),
            FolderState::NotDir | FolderState::Empty => ("not a folder", theme::err()),
        };
        let room = iw.saturating_sub(LABEL + 1);
        let path = ui::truncate_left(&f.folder, room.saturating_sub(if note.is_empty() { 0 } else { (note.width() + 2).min(room / 2) }).max(1));
        let note = ui::head_fit(note, room.saturating_sub(path.width() + 2));
        let mut spans = label(Focus::Folder, false);
        spans.extend([Span::raw(format!(" {path}  ")), Span::styled(note, style)]);
        rows.lines.push((Line::from(spans), vec![(0, iw, Spot::Field(Focus::Folder))], 2));
    }
    rows.gap();
    // A dot marks who has a session of its own in this one, and the mark of work who is busy in it.
    let mut names: Vec<(String, Style)> = f.rows.iter().map(|row| {
        let mark = if row.working { format!(" {}", crew_motion::mark(crew_motion::step())) } else if row.native.is_some() { "•".into() } else { String::new() };
        (format!("{}{mark}", row.agent.name()), if f.here.signed_out.contains(&row.agent) { dim() } else { theme::agent(row.agent) })
    }).collect();
    if f.offers_solo() { names.push((if f.has == Some(true) { "Solo•" } else { "Solo" }.into(), bold())); }
    if f.crews { names.push((if f.has == Some(false) { "Crew•" } else { "Crew" }.into(), bold())); }
    rows.choices(Focus::Agent, on(Focus::Agent), &names, f.sel, iw, 0);
    let state = f.crew.state.filter(|state| !state.is_empty()).map_or_else(String::new, |state| format!(" · {state}"));
    let text = match f.rows.get(f.sel) {
        Some(row) if f.here.signed_out.contains(&row.agent) => format!("not signed in: {} asks you to · {}", row.agent.name(), told(f, row)),
        Some(row) => told(f, row),
        None if f.on_solo() => match &f.solo {
            Err(error) => error.clone(),
            Ok(def) if f.has == Some(true) => format!("continue · {}{state}", def.lead()),
            Ok(_) => if f.session.is_some() { "goes on in this session" } else { "new session" }.into(),
        },
        None if f.has == Some(false) => format!("continue · {}{state}", f.crew.names[0]),
        None => "new crew".into(),
    };
    rows.below(&text, dim(), iw, Focus::Agent, 1);
    let fields = f.fields();
    let modes = |rows: &mut Rows| {
        let names: Vec<_> = Mode::ALL.iter().map(|mode| (mode.as_str().to_string(), plain())).collect();
        let at = Mode::ALL.iter().position(|mode| *mode == f.mode()).unwrap_or(0);
        rows.choices(Focus::Mode, on(Focus::Mode), &names, at, iw, if on(Focus::Mode) { 0 } else { 4 });
    };
    if fields.contains(&Focus::Lead) {
        rows.gap();
        let names: Vec<_> = f.rows.iter().map(|row| (row.agent.name().to_owned(), theme::agent(row.agent))).collect();
        rows.choices(Focus::Lead, on(Focus::Lead), &names, f.solo_at(), iw, if on(Focus::Lead) { 0 } else { 3 });
        let helpers: Vec<String> = f.solo.iter().flat_map(|def| def.helpers().filter(|(_, helper)| helper.agent.name() != def.lead())).map(|(_, helper)| helper.agent.name().to_owned()).collect();
        if !helpers.is_empty() { rows.below(&format!("can call {}", crate::crew::def::listed(&helpers)), dim(), iw, Focus::Lead, 6); }
        rows.gap();
        modes(&mut rows);
    }
    if fields.contains(&Focus::Preset) {
        rows.gap();
        let names: Vec<_> = f.crew.names.iter().map(|name| (name.clone(), plain())).collect();
        rows.choices(Focus::Preset, on(Focus::Preset), &names, f.crew.at, iw, if on(Focus::Preset) { 0 } else { 3 });
        rows.below(&f.crew.roles.join(" · "), dim(), iw, Focus::Preset, 6);
        for line in &f.crew.changed { rows.below(line, theme::warn(), iw, Focus::Preset, 0); }
        rows.gap();
        modes(&mut rows);
    }
    if fields.contains(&Focus::Changes) {
        rows.gap();
        rows.choices(Focus::Changes, on(Focus::Changes), &[("send".into(), plain()), ("leave out".into(), plain())], usize::from(!f.news), iw, if on(Focus::Changes) { 0 } else { 5 });
    }
    if let Some(team) = f.reader() {
        rows.gap();
        rows.choices(Focus::Team, on(Focus::Team), &[("shared".into(), plain()), ("private".into(), plain())], usize::from(f.private), iw, 0);
        let (text, style) = if f.private && f.team.is_none() {
            (format!("Private: frag withdraws the session from {team}"), plain())
        } else if f.private {
            ("Private: stays on this machine".into(), plain())
        } else if f.team.is_none() && f.shared.as_ref().is_some_and(|share| !share.here) {
            (format!("Shared with {team} as another account or on another server"), theme::warn())
        } else {
            (format!("The team {team} reads this session"), theme::ok())
        };
        rows.below(&text, style, iw, Focus::Team, 0);
    }
    rows.gap();
    input(&mut rows, Focus::Message, &f.message, if on(Focus::Message) { "optional" } else { "optional, just type" }, iw);
    if let Some(e) = &f.error {
        rows.gap();
        rows.lines.extend(ui::wrap_line(&Line::styled(e.clone(), theme::warn()), iw.max(1)).into_iter().map(|line| (line, Vec::new(), 0)));
    }
    let detach = app.ctx.cfg.keys.detach.clone();
    let mut keys = match f.focus {
        Focus::Folder => vec![("enter", "Choose", 0u8), ("esc", "Back", 0), ("tab", "Next", 1), ("/", "Go into", 1)],
        Focus::Message => vec![("enter", "Open", 0), ("esc", "Close", 0), ("↑", "Fields", 1)],
        _ => vec![("enter", "Open", 0), ("esc", "Close", 0), ("←→", "Choose", 1), ("↑↓", "Field", 1)],
    };
    if app.herdr.is_none() && !f.on_crew() && !f.on_solo() && f.focus == Focus::Agent { keys.push((&detach, "Back from the agent", 2)); }
    rows.fit(usize::from(height).saturating_sub(3));
    rows.gap();
    let (mut lines, hits): (Vec<_>, Vec<_>) = rows.lines.into_iter().map(|(line, hits, _)| (line, hits)).unzip();
    f.hits.replace(hits);
    lines.push(Line::from(ui::fit_hints(&keys, iw)));
    (title, lines, rows.cursor)
}

/// The widest the dialog gets.
pub(super) const WIDTH: u16 = 80;
/// Its top stands as for so many lines, so it stays when a field comes or goes.
pub(super) const TALL: u16 = 20;
