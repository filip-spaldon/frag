//! The crew window: one conversation, a line to write, and what is behind `enter` and `c`.
//! What reaches the crew's process goes out on a thread of its own, so nothing here waits.

use super::app::{App, Dialog, HerdrNews, Msg, Screen};
use super::crew_card::{self, Answer};
use super::crew_changes::Changes;
use super::crew_input::Wrapped;
use super::crew_post::{Draft, Outgoing, Post};
use super::crew_roles::{self, Roles};
use super::crew_talk::{self, Item};
use super::input::Input;
use super::mouse::{self, Target};
use super::open_dialog::OpenForm;
use super::role_form::{Field, RoleForm};
use super::selection::{self, Document, Region};
use super::theme::{self, accent, bold, dim, key, warn};
use super::{crew_detail, ui};
use crate::cli::home_rel;
use crate::config::{Paths, parse_key_spec};
use crate::crew::cli::{self, NOT_DONE};
use crate::crew::commands::{self, CommandKind, Resolved, Skills, SlashMenu, WindowCommand};
use crate::crew::db::{self, Card, Command, Fate, State, TaskState};
use crate::crew::def::{COORDINATOR, CrewDef, Mode};
use crate::crew::runner::Runner;
use crate::crew::view::View;
use crate::git;
use crate::host::crew::{self as hosts, Crews, Start};
use crate::model::now_ms;
use crate::store::Store;
use anyhow::{Context, Result};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

/// The crew's process went while it did a command: a second time could do it twice.
const UNKNOWN: &str = "unknown outcome: look at the log before you repeat it";
const LOOK: Duration = Duration::from_millis(250);
/// The mode is chosen by going through the list: only one that rests this long is meant.
const MODE_RESTS: Duration = Duration::from_millis(700);
/// Between two looks at the branch.
const GIT: Duration = Duration::from_secs(2);

/// A crew the open dialog asked for.
#[derive(Clone, Debug)]
pub struct NewCrew {
    pub session: Option<String>,
    pub name: String,
    pub mode: Mode,
    pub cwd: PathBuf,
    pub command: Option<Command>,
    pub private: bool,
    /// The dialog it comes from: it opens again when no crew could be made.
    pub form: Option<Box<OpenForm>>,
}

enum Page {
    Talk,
    /// One item in full, or the card. The first row shown.
    Detail(Option<Item>, usize),
    Changes(Box<Changes>, usize),
    Roles(Roles),
}

struct SlashPopup {
    dismissed: bool,
    /// The entry the user went to with the arrows or a click. Without one, enter takes what is typed.
    chosen: Option<String>,
    skills: Option<Skills>,
    epoch: u64,
}

pub struct CrewWindow {
    pub session: String,
    /// The window was opened for this crew only: it has no list to go back to.
    pub alone: bool,
    pub input: Input,
    view: View,
    /// The project of the crew, to tell what lies outside.
    project: PathBuf,
    closed: Vec<PathBuf>,
    /// Whether the crew has its process.
    runs: bool,
    page: Page,
    selected: Option<Item>,
    /// The first row shown. None: the end, also when something is added.
    top: Option<usize>,
    /// Of the last drawing: the items with their rows, all rows, and how many fit.
    items: Vec<(Item, Range<usize>)>,
    rows: usize,
    height: usize,
    card: crew_card::Seen,
    /// The question the line says no to. It can be gone while the user still writes.
    refusing: Option<i64>,
    /// The line is a message whatever it begins with, until it is empty.
    literal: bool,
    mode: Option<(Mode, Instant)>,
    /// Inline mode choice opened by `/mode`.
    mode_picker: Option<usize>,
    /// Slash command & skill list above the input.
    slash: Option<SlashPopup>,
    slash_gen: u64,
    #[cfg(test)]
    pub(super) skill_scans: usize,
    post: Post,
    branch: Option<String>,
    branch_asked: Option<Instant>,
    looked: Instant,
    /// `data_version` of the database at the last reading.
    seen: Option<i64>,
    /// What herdr knows.
    reported: &'static str,
    /// Tells the crew's process that somebody looks.
    _shown: Option<File>,
}

/// What a thread brought back.
enum CrewNews {
    Made(Result<String>, NewCrew),
    /// A command and its number. `open`: the crew shows once it has it.
    Told { session: String, open: bool, command: Option<Command>, sent: Result<Option<i64>> },
    Branch(String, Option<String>),
    Skills(String, u64, Skills),
}

/// The calls that reach a crew's process.
pub(super) struct CrewCalls {
    tx: Sender<CrewNews>,
    rx: Receiver<CrewNews>,
    /// Calls whose loss the user would notice: frag does not quit meanwhile.
    pub under_way: usize,
    /// Of the crews without a window here, by their session.
    posts: HashMap<String, Post>,
    /// Dialogs whose crew could not be made. They open again once nothing else is in the way.
    unmade: VecDeque<Box<OpenForm>>,
    looked: Instant,
    /// Starts the host of a crew.
    pub start: Start,
}

impl Default for CrewCalls {
    fn default() -> Self {
        let (tx, rx) = channel();
        Self { tx, rx, under_way: 0, posts: HashMap::new(), unmade: VecDeque::new(), looked: Instant::now(), start: hosts::start() }
    }
}

/// Reaches the crew's process, which is started when there is none.
fn reach(paths: &Paths, dir: Option<&Path>, start: &Start, session: &str, out: &Outgoing) -> Result<Option<i64>> {
    let dir = dir.context("there is no folder for background agents")?;
    let store = Store::open(&paths.db)?;
    let crews = Crews::with_spawn(&store, paths, dir, Box::new(|args| start(paths, dir, args)));
    match (&out.command, out.lost) {
        (None, _) => crews.wake(session).map(|()| None),
        (Some(command), Some(id)) => crews.again(session, id, command).map(Some),
        (Some(command), None) => crews.tell(session, command).map(Some),
    }
}

/// The branch and how many files differ from it: `dev +3`.
fn branch(cwd: &Path) -> Option<String> {
    let mut git = std::process::Command::new("git");
    git::clear_git_env(&mut git);
    git.arg("--no-optional-locks").arg("-C").arg(cwd);
    let text = git::run_git(git, &["status", "--porcelain=v2", "--branch"], &[], None).ok()?;
    let text = String::from_utf8_lossy(&text);
    let head = |name: &str| text.lines().find_map(|line| line.strip_prefix(name)).map(str::trim);
    let name = match head("# branch.head ")? {
        "(detached)" => head("# branch.oid ")?.chars().take(7).collect(),
        name => name.to_owned(),
    };
    let changed = text.lines().filter(|line| !line.starts_with('#')).count();
    Some(if changed > 0 { format!("{name} +{changed}") } else { name })
}

impl CrewWindow {
    fn read(&mut self, store: &Store, dir: Option<&Path>) -> Result<bool> {
        self.looked = Instant::now();
        self.runs = dir.is_some_and(|dir| hosts::find(dir, &self.session).is_some());
        let version = Some(store.conn.pragma_query_value(None, "data_version", |row| row.get(0))?);
        if self.seen == version { return Ok(false); }
        self.view.update(store, &self.session)?;
        self.seen = version;
        if let Page::Changes(changes, _) = &mut self.page { changes.renewed(store, &self.session, &self.view)?; }
        Ok(true)
    }

    fn word(&self) -> &'static str { cli::word(self.view.state, self.runs) }

    /// What stops a task, when frag still can.
    fn stoppable(&self, at: usize) -> Option<Command> {
        let task = self.view.tasks.get(at).filter(|task| self.runs && task.state == TaskState::Works && !task.may_run)?;
        Some(Command::StopTask { role: task.role.clone(), task: task.native_id.clone() })
    }

    /// Whether an empty message lets the crew go on.
    fn rests(&self) -> bool { matches!(self.word(), "paused" | "stopped") }

    /// What was not sent stands in the line again once that is empty. Not while a card waits for a digit.
    fn offer(&mut self) {
        if !self.input.text().is_empty() || self.refusing.is_some() || self.mode_picker.is_some() { return; }
        let asks = self.asks().map(|(id, ..)| *id);
        let Some(draft) = self.post.kept.pop_front_if(|draft| asks.is_none() || draft.refuses == asks) else { return };
        self.write(draft);
    }

    fn write(&mut self, draft: Draft) {
        self.input.paste(&draft.text);
        (self.refusing, self.literal) = (draft.refuses, draft.literal);
    }

    /// The open cards. An agent whose process is gone waits for no permission.
    fn cards(&self) -> impl Iterator<Item = &(i64, String, Card)> {
        self.view.cards.iter().filter(|(_, _, card)| self.runs || !matches!(card, Card::Permission { .. }))
    }

    /// The question the line says no to got its answer elsewhere. The text is no message until the user says so.
    fn refusal_gone(&self) -> bool { self.refusing.is_some_and(|id| !self.cards().any(|(card, ..)| *card == id)) }

    /// What a digit says to the card with this number. Only the one the user has seen for a moment gets an answer.
    fn answer(&self, id: i64, digit: char) -> Option<Answer> {
        if self.refusing.is_some() || self.mode.is_some() || self.mode_picker.is_some() { return None; }
        let (_, _, card) = self.asks().filter(|(asks, ..)| *asks == id)?;
        crew_card::answer(&self.card, id, card, digit)
    }

    /// Live protocol skills published by the running Coordinator, if the host runs.
    fn live_protocol_skills(&self) -> Option<Skills> {
        self.runs.then(|| self.view.coordinator_commands.clone())
            .flatten()
            .filter(|list| !list.is_empty())
            .map(Skills::from_protocol)
    }

    fn effective_skills(&self) -> Skills {
        self.live_protocol_skills()
            .or_else(|| self.slash.as_ref().and_then(|s| s.skills.clone()))
            .unwrap_or_else(|| Skills::from_folders(Vec::new(), None))
    }

    fn slash_visible(&self) -> bool {
        matches!(self.page, Page::Talk)
            && self.refusing.is_none()
            && !self.literal
            && self.mode.is_none()
            && self.mode_picker.is_none()
            && self.selected.is_none()
            && self.input.text().starts_with('/')
            && !self.input.text()[1..].chars().any(char::is_whitespace)
            && self.slash.as_ref().is_some_and(|s| !s.dismissed)
    }

    fn slash_loading(&self) -> bool {
        self.live_protocol_skills().is_none() && self.slash.as_ref().is_some_and(|s| s.skills.is_none())
    }

    fn slash_menu(&self) -> Option<SlashMenu> {
        if !self.slash_visible() { return None; }
        Some(commands::entries(self.input.text(), &self.effective_skills()))
    }

    fn chosen_slash(&self, menu: &SlashMenu) -> Option<usize> {
        let chosen = self.slash.as_ref()?.chosen.as_deref()?;
        menu.entries.iter().position(|entry| entry.name == chosen)
    }

    fn step_slash(&mut self, down: bool) {
        let Some(menu) = self.slash_menu().filter(|menu| !menu.entries.is_empty()) else { return };
        let at = self.chosen_slash(&menu).unwrap_or(0);
        let at = if down { (at + 1).min(menu.entries.len() - 1) } else { at.saturating_sub(1) };
        if let Some(slash) = &mut self.slash { slash.chosen = Some(menu.entries[at].name.clone()); }
    }

    /// The question the user says no to, else the oldest without an answer.
    fn asks(&self) -> Option<&(i64, String, Card)> {
        if let Some(card) = self.cards().find(|(id, ..)| Some(*id) == self.refusing) { return Some(card); }
        self.cards().find(|(id, ..)| {
            !self.post.pending().any(|command| matches!(command, Command::Decide { request, .. } if request == id))
        })
    }

    fn current_mode(&self) -> Mode {
        let sent = self.post.pending().filter_map(|command| if let Command::Mode(mode) = command { Some(*mode) } else { None }).next_back();
        self.mode.map(|(mode, _)| mode).or(sent).unwrap_or(self.view.def.mode)
    }

    /// The path as the changes name it.
    fn path(project: &Path, paths: &Paths, path: &Path) -> String {
        path.strip_prefix(project).map_or_else(|_| home_rel(paths, &path.to_string_lossy()), |path| path.to_string_lossy().into_owned())
    }

    /// Chooses the item above or below; below the last one is the line.
    fn step(&mut self, down: bool) {
        let at = self.selected.and_then(|item| self.items.iter().position(|(known, _)| *known == item));
        let next = match (at, down) {
            (None, true) => return,
            (None, false) => self.items.len().checked_sub(1),
            (Some(at), true) => Some(at + 1).filter(|at| *at < self.items.len()),
            (Some(at), false) => Some(at.saturating_sub(1)),
        };
        self.selected = next.map(|at| self.items[at].0);
        let Some((_, rows)) = next.map(|at| &self.items[at]) else { self.top = None; return };
        let top = self.top.unwrap_or(self.end());
        if rows.start < top { self.top = Some(rows.start); }
        if rows.end > top + self.height { self.top = Some((rows.end - self.height).min(rows.start)); }
    }

    fn end(&self) -> usize { self.rows.saturating_sub(self.height) }

    fn scroll(&mut self, down: bool, by: usize) {
        let end = self.end();
        let moved = |top: usize| if down { top + by } else { top.min(end).saturating_sub(by) };
        match &mut self.page {
            Page::Talk => self.top = Some(moved(self.top.unwrap_or(end))).filter(|top| *top < end),
            Page::Detail(_, top) => *top = moved(*top).min(end),
            Page::Roles(roles) if roles.form.is_some() => {}
            Page::Roles(roles) => {
                let last = crew_roles::rows(&self.view, self.post.pending()).len().saturating_sub(1);
                roles.sel = if down { (roles.sel + 1).min(last) } else { roles.sel.saturating_sub(1) };
            }
            Page::Changes(changes, top) if changes.diff.is_some() => *top = moved(*top).min(end),
            Page::Changes(changes, _) => changes.step(down),
        }
    }

    fn roles(&self) -> Vec<crew_roles::Row> { crew_roles::rows(&self.view, self.post.pending()) }

    /// The agent whose models the open form of a role offers.
    pub(super) fn form_agent(&self) -> Option<crate::model::AgentKind> {
        if let Page::Roles(Roles { form: Some(form), .. }) = &self.page { Some(form.agent()) } else { None }
    }

    /// The keys that do something now, for the last row.
    pub(super) fn hints(&self, detach: &str) -> Vec<(String, &'static str, u8)> {
        let hint = |name: &str, what, rank| (name.to_owned(), what, rank);
        let list = if self.alone { "Close" } else { "List" };
        match &self.page {
            // The form names its keys itself.
            Page::Roles(roles) if roles.form.is_some() => Vec::new(),
            Page::Roles(roles) => {
                let mut keys = vec![hint("enter", "Change", 0), hint("↑↓", "Move", 1), hint("esc", "Back", 0)];
                if let Some(row) = self.roles().get(roles.sel).filter(|row| row.name != COORDINATOR) {
                    keys.insert(1, hint("x", if row.wanted().1 { "Turn off" } else { "Turn on" }, 0));
                }
                keys
            }
            Page::Detail(None, _) => vec![hint("↑↓", "Scroll", 1), hint("esc", "Back", 0)],
            Page::Detail(..) => vec![hint("↑↓", "Scroll", 1), hint("c", "Changes", 0), hint("esc", "Back", 0)],
            Page::Changes(changes, _) => match &changes.diff {
                Some(diff) if diff.undo.is_some() => vec![hint("y", "Bring it back", 0), hint("↑↓", "Scroll", 1), hint("esc", "Leave it", 0)],
                Some(_) => vec![hint("↑↓", "Scroll", 1), hint("esc", "Back", 0)],
                None => vec![hint("enter", "Diff", 0), hint("u", "Undo", 0), hint("↑↓", "Move", 1), hint("esc", "Back", 0)],
            },
            Page::Talk if self.mode_picker.is_some() =>
                vec![hint("enter", "Choose", 0), hint("↑↓", "Select", 1), hint("esc", "Back", 0)],
            Page::Talk if self.slash_visible() =>
                vec![hint("enter", "Run", 0), hint("tab", "Complete", 0), hint("↑↓", "Select", 1), hint("esc", "Close", 0)],
            Page::Talk if matches!(self.mode, Some((Mode::Bypass, _))) =>
                vec![hint("enter", "Turn bypass on", 0), hint("shift+tab", "Next mode", 1), hint("esc", "Leave it", 0)],
            Page::Talk if self.refusal_gone() => vec![hint("tab", "Make it a message", 0), hint("esc", "Drop it", 0)],
            Page::Talk if self.refusing.is_some() => vec![hint("enter", "Refuse", 0), hint("esc", "Back", 0)],
            Page::Talk if self.selected.is_some() => {
                let mut keys = vec![hint("enter", "Details", 0), hint("c", "Changes", 0), hint("↑↓", "Select", 1), hint("esc", "Back", 0)];
                match self.selected {
                    Some(Item::Open(_)) => keys.insert(0, hint("x", "Dismiss", 0)),
                    Some(Item::Task(at)) if self.stoppable(at).is_some() => keys.insert(0, hint("x", "Stop it", 0)),
                    _ => {}
                }
                keys
            }
            Page::Talk => {
                let enter = match (self.input.text().is_empty(), self.rests(), self.asks().is_some()) {
                    (false, ..) => "Send",
                    (_, true, _) => "Go on",
                    (_, _, true) => "Whole question",
                    _ => "Details",
                };
                vec![hint("enter", enter, 0), hint("/", "Commands", 1), hint("↑", "Select", 2), hint("shift+tab", "Mode", 3), hint(detach, list, 0)]
            }
        }
    }
}

/// Whether a key is the one that leaves an agent. Without the newer keyboard protocol the terminal
/// sends `ctrl+]` as `ctrl+5`.
fn leaves(spec: &str, k: KeyEvent) -> bool {
    let Some((code, mods)) = parse_key_spec(spec) else { return false };
    let old = match code { KeyCode::Char('\\') => '4', KeyCode::Char(']') => '5', KeyCode::Char('^') => '6', KeyCode::Char('_') => '7', _ => '\0' };
    k.modifiers == mods && (k.code == code || mods == KeyModifiers::CONTROL && k.code == KeyCode::Char(old))
}

impl App {
    fn crew_thread(&self, call: impl FnOnce() -> CrewNews + Send + 'static) {
        let tx = self.crew_calls.tx.clone();
        // Nobody is left to tell once the app is gone.
        std::thread::spawn(move || { let _ = tx.send(call()); });
    }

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
        let store = &self.ctx.store;
        let opened = View::open(store, session).and_then(|view| {
            let project = db::load(&store.conn, session)?.recorder.project().to_owned();
            let mut window = CrewWindow {
                session: session.to_owned(), alone, input: Input::whole(), view, closed: crate::fs_safe::closed_places(&self.ctx.paths, &project), project, runs: false, page: Page::Talk, selected: None, top: None,
                items: Vec::new(), rows: 0, height: 0, card: Default::default(), refusing: None, literal: false, mode: None, mode_picker: None, slash: None, slash_gen: 0,
                #[cfg(test)]
                skill_scans: 0,
                post: Post::default(), branch: None, branch_asked: None, looked: Instant::now(), seen: None, reported: "", _shown: shown,
            };
            window.read(store, self.hosts.as_deref())?;
            Ok(window)
        });
        match opened {
            Ok(mut window) => {
                self.put_away();
                window.post = self.crew_calls.posts.remove(session).unwrap_or_default();
                if let Some(draft) = window.post.line.take() { window.write(draft); }
                window.offer();
                (self.search, self.search_back) = (None, None);
                self.screen = Screen::Crew(Box::new(window));
                self.ask_branch();
                self.report_crew();
            }
            Err(e) => self.error(format!("{e:#}")),
        }
    }

    /// Keeps what the window has not sent, and what the crew has not done, for the next window.
    fn put_away(&mut self) {
        let Screen::Crew(window) = &mut self.screen else { return };
        let text = window.input.text();
        let line = (!text.is_empty()).then(|| Draft { text: text.to_owned(), refuses: window.refusing, literal: window.literal });
        let post = Post { line, left: true, ..std::mem::take(&mut window.post) };
        self.crew_calls.posts.insert(window.session.clone(), post);
    }

    fn leave_crew(&mut self) {
        let Screen::Crew(window) = &mut self.screen else { return };
        if window.alone {
            if self.crew_calls.under_way == 0 { self.quit = true; } else { self.info(super::app::STILL_REACHING); }
            return;
        }
        self.put_away();
        self.screen = Screen::List;
        self.call_herdr(|herdr| {
            let _ = herdr.release_crew(now_ms());
            HerdrNews::Told
        });
        self.reload();
    }

    pub(super) fn new_crew(&mut self, new: NewCrew) {
        // The Coordinator goes on with the newest native session.
        if new.session.is_some() { self.refresh(); }
        let def = match CrewDef::load(&self.ctx.cfg, &new.name) {
            Ok(def) => CrewDef { mode: new.mode, ..def },
            Err(e) => return self.no_crew(new.form, format!("{e:#}")),
        };
        self.info("making the crew…");
        let paths = self.ctx.paths.clone();
        self.crew_calls.under_way += 1;
        self.crew_thread(move || {
            let made = Store::open(&paths.db).and_then(|store| {
                Runner::create_with_privacy(store, &paths, def, &new.name, new.session.as_deref(), &new.cwd, new.private)
            });
            CrewNews::Made(made.map(|runner| runner.session().to_owned()), new)
        });
    }

    /// No crew could be made. What the user wrote is in its dialog.
    fn no_crew(&mut self, form: Option<Box<OpenForm>>, why: String) {
        self.error(why.clone());
        let Some(mut form) = form else { return };
        form.error = Some(why);
        self.crew_calls.unmade.push_back(form);
        self.reopen_unmade();
    }

    fn reopen_unmade(&mut self) {
        if !matches!(self.screen, Screen::List) || self.dialog.is_some() || self.search.is_some() || self.pending.is_some() { return; }
        if let Some(form) = self.crew_calls.unmade.pop_front() { self.dialog = Some(Dialog::Open(form)); }
    }

    /// Gives a crew its first or next message from outside its window, and shows it.
    pub(super) fn tell_crew(&mut self, session: String, command: Command) {
        if self.herdr.is_none() {
            self.show_crew(&session, false);
            return self.send_crew(Some(command));
        }
        self.info("reaching the crew…");
        self.reach_crew(session, true, Outgoing { command: Some(command), lost: None });
    }

    fn reach_crew(&mut self, session: String, open: bool, out: Outgoing) {
        self.crew_calls.under_way += 1;
        let (paths, dir, start) = (self.ctx.paths.clone(), self.hosts.clone(), self.crew_calls.start.clone());
        self.crew_thread(move || {
            let sent = reach(&paths, dir.as_deref(), &start, &session, &out);
            CrewNews::Told { session, open, command: out.command, sent }
        });
    }

    /// Sends a command from the window, behind those before it. None: only its process is needed.
    fn send_crew(&mut self, command: Option<Command>) {
        let Screen::Crew(window) = &mut self.screen else { return };
        window.post.queue.push_back(Outgoing { command, lost: None });
        let session = window.session.clone();
        self.pump_crew(session);
    }

    fn post(&mut self, session: &str) -> &mut Post {
        match &mut self.screen {
            Screen::Crew(window) if window.session == session => &mut window.post,
            _ => self.crew_calls.posts.entry(session.to_owned()).or_default(),
        }
    }

    /// Sends the next command, one after the other, also when the window was left.
    fn pump_crew(&mut self, session: String) {
        let post = self.post(&session);
        if post.under_way.is_some() { return; }
        let Some(out) = post.queue.pop_front() else { return };
        post.under_way = Some(out.command.clone());
        self.reach_crew(session, false, out);
    }

    /// Something for a crew without a window here failed. The text stands in the line of its window.
    fn crew_failed(&mut self, session: &str, why: String) {
        if matches!(self.screen, Screen::List) && self.dialog.is_none() && self.search.is_none() { self.show_crew(session, false); }
        self.error(why);
    }

    fn crew_news(&mut self, news: CrewNews) {
        if !matches!(news, CrewNews::Branch(..) | CrewNews::Skills(..)) { self.crew_calls.under_way -= 1; }
        match news {
            CrewNews::Made(Err(e), new) => self.no_crew(new.form, format!("{e:#}")),
            CrewNews::Made(Ok(session), NewCrew { command, .. }) => {
                self.msg = None;
                self.refresh();
                self.select_session(&session);
                match command {
                    None => self.open_crew(&session),
                    Some(command) => self.tell_crew(session, command),
                }
            }
            CrewNews::Branch(session, branch) => {
                if let Screen::Crew(window) = &mut self.screen && window.session == session { window.branch = branch; }
            }
            CrewNews::Skills(session, epoch, skills) => {
                if let Screen::Crew(window) = &mut self.screen
                    && window.session == session
                    && window.live_protocol_skills().is_none()
                    && let Some(slash) = &mut window.slash
                    && slash.epoch == epoch
                {
                    slash.skills = Some(skills);
                }
            }
            CrewNews::Told { session, open, command, sent } => {
                let here = matches!(&self.screen, Screen::Crew(window) if window.session == session);
                let post = self.post(&session);
                if !open { post.under_way = None; }
                match sent {
                    Ok(id) => {
                        post.sent.extend(id.zip(command));
                        if open && !here { self.open_crew(&session); }
                    }
                    Err(e) => {
                        post.give_back(command);
                        if here { self.error(format!("{e:#}")); } else { self.crew_failed(&session, format!("not sent: {e:#}")); }
                    }
                }
                if let Screen::Crew(window) = &mut self.screen { window.offer(); }
                self.pump_crew(session);
            }
        }
    }

    /// Looks what became of the commands whose window was left. One that waits is left alone: the user may have
    /// stopped the crew meanwhile.
    fn look_after_posts(&mut self) {
        if self.crew_calls.looked.elapsed() < LOOK { return; }
        self.crew_calls.looked = Instant::now();
        let mut failed = Vec::new();
        for (session, post) in &mut self.crew_calls.posts {
            for (id, command) in std::mem::take(&mut post.sent) {
                let why = match db::fate(&self.ctx.store.conn, id) {
                    Ok(Fate::Applied) => continue,
                    Ok(Fate::UnknownOutcome) => UNKNOWN.into(),
                    Ok(Fate::Refused(why)) => why,
                    Ok(Fate::Cancelled) => NOT_DONE.into(),
                    Ok(Fate::Waits | Fate::Taken) | Err(_) => { post.sent.push((id, command)); continue; }
                };
                post.give_back(Some(command));
                failed.push((session.clone(), why));
            }
        }
        for (session, why) in failed { self.crew_failed(&session, why); }
    }

    /// Reads what the crew did since.
    pub(super) fn tick_crew(&mut self) {
        while let Ok(news) = self.crew_calls.rx.try_recv() { self.crew_news(news); }
        self.look_after_posts();
        self.reopen_unmade();
        let Screen::Crew(window) = &mut self.screen else { return };
        if let Some((mode, since)) = window.mode && mode != Mode::Bypass && since.elapsed() >= MODE_RESTS {
            window.mode = None;
            if mode != window.current_mode() { return self.send_crew(Some(Command::Mode(mode))); }
            return;
        }
        if window.looked.elapsed() < LOOK { return; }
        let store = &self.ctx.store;
        let mut failed: Option<Msg> = None;
        let mut again = false;
        let fates = window.read(store, self.hosts.as_deref()).and_then(|new| {
            again = new;
            window.post.sent.iter().map(|(id, _)| db::fate(&store.conn, *id)).collect::<Result<Vec<_>>>()
        });
        let left = fates.is_ok() && std::mem::take(&mut window.post.left);
        let mut fail = |text: String| failed = Some(Msg { text, err: true });
        match fates {
            Err(e) => fail(format!("{e:#}")),
            Ok(fates) => for (fate, (id, command)) in fates.into_iter().zip(std::mem::take(&mut window.post.sent)) {
                let why = match fate {
                    Fate::Applied => continue,
                    Fate::Waits if !window.runs && left && db::cancel(&store.conn, id).unwrap_or(false) => NOT_DONE.into(),
                    Fate::Waits if !window.runs => {
                        window.post.queue.push_back(Outgoing { command: Some(command), lost: Some(id) });
                        continue;
                    }
                    Fate::Taken if !window.runs => UNKNOWN.into(),
                    Fate::Waits | Fate::Taken => {
                        window.post.sent.push((id, command));
                        continue;
                    }
                    Fate::UnknownOutcome => UNKNOWN.into(),
                    Fate::Refused(why) => why,
                    Fate::Cancelled => NOT_DONE.into(),
                };
                window.post.give_back(Some(command));
                fail(why);
            },
        }
        window.offer();
        let session = window.session.clone();
        if failed.is_some() { self.msg = failed; }
        if let Screen::Crew(window) = &mut self.screen
            && let Some(proto) = window.live_protocol_skills()
            && let Some(slash) = &mut window.slash
        {
            slash.skills = Some(proto);
        }
        self.pump_crew(session);
        if again { self.ask_branch(); }
        self.report_crew();
    }

    fn ask_branch(&mut self) {
        let Screen::Crew(window) = &mut self.screen else { return };
        if window.branch_asked.is_some_and(|at| at.elapsed() < GIT) { return; }
        window.branch_asked = Some(Instant::now());
        let (session, cwd) = (window.session.clone(), PathBuf::from(&window.view.cwd));
        self.crew_thread(move || CrewNews::Branch(session, branch(&cwd)));
    }

    /// Tells herdr about a new state of the crew this pane shows.
    fn report_crew(&mut self) {
        let Screen::Crew(window) = &mut self.screen else { return };
        let word = window.word();
        if self.herdr.is_none() || window.reported == word { return; }
        window.reported = word;
        let (session, state, seq) = (window.session.clone(), if word == "stopped" { State::Idle } else { window.view.state }, now_ms());
        self.call_herdr(move |herdr| {
            let _ = herdr.report_crew(&session, state.into(), word, seq);
            HerdrNews::Told
        });
    }

    pub(super) fn crew_paste(&mut self, text: &str) {
        let Screen::Crew(window) = &mut self.screen else { return };
        if let Page::Roles(Roles { form: Some(form), .. }) = &mut window.page && form.field == Field::Job { return form.paste(text); }
        // The line is not in sight in another view.
        if !matches!(window.page, Page::Talk) { return; }
        window.input.paste(text);
        self.sync_slash();
    }

    fn sync_slash(&mut self) {
        let Screen::Crew(window) = &mut self.screen else { return };
        if window.input.text().is_empty() { window.literal = false; }
        if window.refusing.is_some() || window.literal || !window.input.text().starts_with('/') {
            window.slash = None;
            return;
        }
        let proto = window.live_protocol_skills();
        if let Some(slash) = &mut window.slash {
            slash.chosen = None;
            if let Some(proto) = proto { slash.skills = Some(proto); }
            return;
        }
        window.slash_gen += 1;
        let epoch = window.slash_gen;
        if let Some(proto) = proto {
            window.slash = Some(SlashPopup { dismissed: false, chosen: None, skills: Some(proto), epoch });
            return;
        }
        window.slash = Some(SlashPopup { dismissed: false, chosen: None, skills: None, epoch });
        #[cfg(test)]
        { window.skill_scans += 1; }
        let paths = self.ctx.paths.clone();
        let agent = window.view.def.roles.get(COORDINATOR).map_or(crate::model::AgentKind::Claude, |role| role.agent);
        let cwd = PathBuf::from(&window.view.cwd);
        let session = window.session.clone();
        self.crew_thread(move || CrewNews::Skills(session, epoch, commands::discover_skills(&paths, agent, &cwd)));
    }

    fn run_slash_line(&mut self, text: String) {
        let Screen::Crew(window) = &mut self.screen else { return };
        let skills = window.effective_skills();
        match commands::resolve(&text, &skills) {
            Ok(Resolved::Window(WindowCommand::Mode)) => {
                window.input.clear();
                window.slash = None;
                let at = Mode::ALL.iter().position(|mode| *mode == window.current_mode()).unwrap_or(0);
                window.mode_picker = Some(at);
            }
            Ok(Resolved::Window(WindowCommand::Roles)) => {
                window.input.clear();
                window.slash = None;
                window.page = Page::Roles(Roles::default());
            }
            Ok(Resolved::Window(WindowCommand::Changes)) => {
                window.input.clear();
                window.slash = None;
                self.show_changes();
            }
            Ok(Resolved::Runner(Command::Mode(Mode::Bypass))) => {
                window.input.clear();
                window.slash = None;
                window.mode = Some((Mode::Bypass, Instant::now()));
            }
            Ok(Resolved::Runner(command)) => {
                window.input.clear();
                window.slash = None;
                window.top = None;
                self.send_crew(Some(command));
            }
            Err(error) => self.error(format!("{error:#}")),
        }
    }

    /// A click only chooses: enter runs it.
    pub(super) fn click_slash(&mut self, name: String) {
        if let Screen::Crew(window) = &mut self.screen && let Some(slash) = &mut window.slash { slash.chosen = Some(name); }
    }

    // ---------- keys ----------

    pub(super) fn crew_key(&mut self, k: KeyEvent) {
        let Screen::Crew(window) = &mut self.screen else { return };
        if leaves(&self.ctx.cfg.keys.detach, k) { return self.leave_crew(); }
        if let KeyCode::Char(c @ '1'..='3') = k.code && k.modifiers.is_empty() && matches!(window.page, Page::Talk | Page::Detail(None, _))
            && window.input.text().is_empty() && let Some(id) = window.card.id() && let Some(said) = window.answer(id, c)
        {
            return self.decide(id, said);
        }
        match k.code {
            KeyCode::PageUp | KeyCode::PageDown => {
                let page = window.height.saturating_sub(1).max(1);
                return window.scroll(k.code == KeyCode::PageDown, page);
            }
            _ => {}
        }
        match &window.page {
            Page::Talk => self.talk_key(k),
            Page::Detail(..) => match k.code {
                KeyCode::Esc => window.page = Page::Talk,
                KeyCode::Up | KeyCode::Down => window.scroll(k.code == KeyCode::Down, 1),
                KeyCode::Char('c') if k.modifiers.is_empty() => self.show_changes(),
                _ => {}
            },
            Page::Roles(_) => self.roles_key(k),
            Page::Changes(..) => self.changes_key(k),
        }
    }

    fn roles_key(&mut self, k: KeyEvent) {
        let Screen::Crew(window) = &mut self.screen else { return };
        let rows = window.roles();
        let Page::Roles(roles) = &mut window.page else { return };
        if let Some(form) = &mut roles.form {
            match k.code {
                KeyCode::Esc => roles.form = None,
                // With `alt` or `shift` it is a line break in the job.
                KeyCode::Enter if k.modifiers.is_empty() => {
                    let (name, role) = (form.role.clone(), form.result());
                    if let Err(error) = crew_roles::check(&window.view, &rows, &name, Some(&role)) {
                        form.error = Some(format!("{error:#}"));
                        return;
                    }
                    roles.form = None;
                    let same = rows.iter().any(|row| row.name == name && row.wanted() == (&role, true));
                    if !same { self.send_crew(Some(Command::SetRole { name, role: Some(role) })); }
                }
                _ => form.key(k, &self.ctx.cfg.enabled_agents(), self.live.models(form.agent())),
            }
            return;
        }
        let row = rows.get(roles.sel);
        match k.code {
            KeyCode::Esc => window.page = Page::Talk,
            KeyCode::Up | KeyCode::Down => window.scroll(k.code == KeyCode::Down, 1),
            KeyCode::Enter => if let Some(row) = row {
                let crew = format!("{} (only this one)", window.view.name);
                roles.form = Some(Box::new(RoleForm::new(crew, row.name.clone(), row.wanted().0.clone())));
                self.live.retry_models();
            },
            KeyCode::Char('x') if k.modifiers.is_empty() && let Some(row) = row => {
                let (def, on) = row.wanted();
                let role = (!on).then(|| def.clone());
                match crew_roles::check(&window.view, &rows, &row.name, role.as_ref()) {
                    _ if row.name == COORDINATOR => self.error("you talk to the Coordinator: it can change, but not be turned off"),
                    Err(error) => self.error(format!("{error:#}")),
                    Ok(()) => self.send_crew(Some(Command::SetRole { name: row.name.clone(), role })),
                }
            }
            _ => {}
        }
    }

    /// A click on what a card offers. It counts only for the card it was drawn for.
    pub(super) fn click_card(&mut self, id: i64, digit: char) {
        let Screen::Crew(window) = &self.screen else { return };
        if let Some(said) = window.answer(id, digit) { self.decide(id, said); }
    }

    fn decide(&mut self, id: i64, said: Answer) {
        let Screen::Crew(window) = &mut self.screen else { return };
        (window.page, window.selected, window.top) = (Page::Talk, None, None);
        match said {
            Answer::Send(command) => self.send_crew(Some(command)),
            Answer::AskWhy => {
                // A click can meet a message in the line; it comes back after the reason.
                let text = window.input.text().to_owned();
                if !text.trim().is_empty() { window.post.kept.push_front(Draft { text, refuses: None, literal: window.literal }); }
                window.input.clear();
                (window.slash, window.refusing, window.literal) = (None, Some(id), false);
            }
        }
    }

    fn talk_key(&mut self, k: KeyEvent) {
        let Screen::Crew(window) = &mut self.screen else { return };
        if k.code == KeyCode::Tab && window.refusal_gone() {
            (window.refusing, window.literal) = (None, true);
            return self.sync_slash();
        }
        if let Some(at) = window.mode_picker {
            match k.code {
                KeyCode::Up => window.mode_picker = Some(at.saturating_sub(1)),
                KeyCode::Down => window.mode_picker = Some((at + 1).min(Mode::ALL.len() - 1)),
                KeyCode::BackTab => window.mode_picker = Some((at + 1) % Mode::ALL.len()),
                KeyCode::Esc => window.mode_picker = None,
                KeyCode::Enter => {
                    let chosen = Mode::ALL[at];
                    window.mode_picker = None;
                    if chosen == Mode::Bypass {
                        window.mode = Some((Mode::Bypass, Instant::now()));
                    } else {
                        self.send_crew(Some(Command::Mode(chosen)));
                    }
                }
                _ => {}
            }
            return;
        }
        if k.code == KeyCode::BackTab {
            let at = Mode::ALL.iter().position(|mode| *mode == window.current_mode()).unwrap_or(0);
            window.mode = Some((Mode::ALL[(at + 1) % Mode::ALL.len()], Instant::now()));
            return;
        }
        if let Some((mode, _)) = window.mode {
            match k.code {
                KeyCode::Enter => {
                    window.mode = None;
                    return self.send_crew(Some(Command::Mode(mode)));
                }
                KeyCode::Esc => { window.mode = None; return; }
                // Bypass is only taken with a yes.
                _ if mode == Mode::Bypass => window.mode = None,
                _ => {}
            }
        }
        if window.slash_visible() {
            match k.code {
                KeyCode::Esc => {
                    if let Some(slash) = &mut window.slash { slash.dismissed = true; }
                    return;
                }
                KeyCode::Up | KeyCode::Down => return window.step_slash(k.code == KeyCode::Down),
                KeyCode::Tab => {
                    let marked = window.slash_menu().and_then(|menu| {
                        let at = window.chosen_slash(&menu).unwrap_or(0);
                        menu.entries.into_iter().nth(at)
                    });
                    if let Some(entry) = marked {
                        let space = if entry.kind == CommandKind::Frag && matches!(entry.name.as_str(), "roles" | "changes" | "stop") { "" } else { " " };
                        let text = format!("/{}{space}", entry.name);
                        window.input.clear();
                        window.input.paste(&text);
                        if let Some(slash) = &mut window.slash { slash.chosen = None; }
                    }
                    return;
                }
                KeyCode::Enter if !k.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) => {
                    // A part of a name runs nothing the user did not choose, least of all /stop.
                    let line = window.slash_menu().and_then(|menu| Some(format!("/{}", menu.entries[window.chosen_slash(&menu)?].name)))
                        .unwrap_or_else(|| window.input.text().to_owned());
                    self.run_slash_line(line);
                    return;
                }
                _ => {}
            }
        }
        let plain = !k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match k.code {
            KeyCode::Esc if window.refusing.is_some() => { window.refusing = None; window.input.clear(); }
            KeyCode::Esc if window.selected.is_some() => (window.selected, window.top) = (None, None),
            KeyCode::Esc => self.leave_crew(),
            KeyCode::Up | KeyCode::Down => window.step(k.code == KeyCode::Down),
            KeyCode::Enter if k.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) => _ = window.input.paste("\n"),
            KeyCode::Enter => self.crew_enter(),
            KeyCode::Char('c') if plain && window.selected.is_some() => self.show_changes(),
            KeyCode::Char('x') if plain && let Some(Item::Open(job)) = window.selected => {
                window.selected = None;
                self.send_crew(Some(Command::Dismiss(job)));
            }
            KeyCode::Char('x') if plain && let Some(Item::Task(at)) = window.selected => {
                window.selected = None;
                let stop = window.stoppable(at);
                if stop.is_some() { self.send_crew(stop); }
            }
            _ => {
                window.selected = None;
                window.input.key_line(k);
                self.sync_slash();
            }
        }
    }

    fn crew_enter(&mut self) {
        let Screen::Crew(window) = &mut self.screen else { return };
        if let Some(item) = window.selected { window.page = Page::Detail(Some(item), 0); return; }
        if window.refusal_gone() { return; }
        let text = window.input.text().to_owned();
        if window.refusing.is_none() && !window.literal && text.starts_with('/') {
            return self.run_slash_line(text);
        }
        let command = if let Some(id) = window.refusing.take() {
            Some(crew_card::refusal(id, text.trim().to_owned()))
        } else if !text.trim().is_empty() {
            Some(Command::Message(text))
        } else if window.rests() {
            (window.view.state == State::Paused).then_some(Command::Pause(false))
        } else if window.asks().is_some() {
            window.page = Page::Detail(None, 0);
            return;
        } else {
            let last = window.items.iter().rev().find(|(item, _)| matches!(item, Item::Turn(_)));
            if let Some((item, _)) = last { window.page = Page::Detail(Some(*item), 0); }
            return;
        };
        window.input.clear();
        window.literal = false;
        window.slash = None;
        window.top = None;
        self.send_crew(command);
    }

    fn show_changes(&mut self) {
        let Screen::Crew(window) = &mut self.screen else { return };
        match Changes::open(&self.ctx.store, &window.session, &window.view) {
            Ok(changes) => window.page = Page::Changes(Box::new(changes), 0),
            Err(e) => self.error(format!("{e:#}")),
        }
    }

    fn changes_key(&mut self, k: KeyEvent) {
        let paths = self.ctx.paths.clone();
        let Screen::Crew(window) = &mut self.screen else { return };
        let Page::Changes(changes, top) = &mut window.page else { return };
        let project = changes.project();
        let shown = |path: &Path| CrewWindow::path(&project, &paths, path);
        let done = match (k.code, changes.diff.is_some()) {
            (KeyCode::Up | KeyCode::Down, _) => { window.scroll(k.code == KeyCode::Down, 1); return; }
            (KeyCode::Esc, true) => { changes.diff = None; Ok(()) }
            (KeyCode::Esc, false) => { window.page = Page::Talk; Ok(()) }
            (KeyCode::Char('y'), true) => {
                let Some((command, _)) = changes.diff.as_mut().and_then(|diff| diff.undo.take()) else { return };
                changes.diff = None;
                return self.send_crew(Some(command));
            }
            (KeyCode::Enter, false) => { *top = 0; changes.enter(shown) }
            (KeyCode::Char('u'), false) => { *top = 0; changes.undo(shown) }
            _ => Ok(()),
        };
        if let Err(e) = done { self.error(format!("{e:#}")); }
    }

    /// A click on a row: the first chooses it, one on the chosen row opens it.
    pub(super) fn click_crew(&mut self, at: usize) {
        let Screen::Crew(window) = &mut self.screen else { return };
        let chosen = match &mut window.page {
            Page::Talk => {
                let item = window.items.get(at).map(|(item, _)| *item);
                std::mem::replace(&mut window.selected, item) == item
            }
            Page::Changes(changes, _) => std::mem::replace(&mut changes.sel, at) == at,
            Page::Roles(roles) if roles.form.is_none() => std::mem::replace(&mut roles.sel, at) == at,
            Page::Detail(..) | Page::Roles(_) => return,
        };
        if chosen { self.on_key(KeyCode::Enter.into()); }
    }

    pub(super) fn scroll_crew(&mut self, down: bool, by: usize) {
        if let Screen::Crew(window) = &mut self.screen { window.scroll(down, by); }
    }
}

// ---------- drawing ----------

/// `title · crew · mode` and the folder with its branch; the folder goes first when it is narrow.
fn head(window: &CrewWindow, paths: &Paths, width: usize) -> Line<'static> {
    let mode = window.current_mode();
    let style = if mode == Mode::Bypass { theme::err() } else if window.mode.is_some() { accent() } else { theme::plain() };
    let page = match window.page {
        Page::Changes(..) => " · changes",
        Page::Roles(_) => " · roles",
        _ => "",
    };
    let name = &window.view.name;
    let rest = 6 + name.len() + mode.as_str().len() + page.len();
    let title = crate::cli::plain(&window.view.title).replace('\n', " ");
    let left = vec![Span::raw(" "), Span::styled(ui::head_fit(&title, width.saturating_sub(rest + 1)), bold()), Span::raw(format!(" · {name} · ")),
        Span::styled(mode.as_str(), style), Span::styled(page, dim())];
    let used: usize = left.iter().map(Span::width).sum();
    let (cwd, branch) = (home_rel(paths, &window.view.cwd), window.branch.clone().unwrap_or_default());
    let both = if branch.is_empty() { cwd.clone() } else { format!("{cwd} · {branch}") };
    let fits = |text: &String| used + 3 + Span::raw(text.as_str()).width() <= width;
    let right = [both, branch].into_iter().find(fits).unwrap_or_default();
    ui::spread(left, vec![Span::styled(right, dim())], width.saturating_sub(1))
}

pub(super) fn draw(f: &mut Frame, top: Rect, body: Rect, app: &mut App) {
    let free = app.dialog.is_none();
    let (paths, live) = (&app.ctx.paths, &app.live);
    let Screen::Crew(window) = &mut app.screen else { return };
    // The question can go while it is read.
    if matches!(window.page, Page::Detail(None, _)) && window.asks().is_none() { window.page = Page::Talk; }
    f.render_widget(Paragraph::new(head(window, paths, usize::from(top.width))), top);
    mouse::hit(body, Target::Wheel);
    if matches!(window.page, Page::Talk | Page::Detail(None, _)) {
        let shown = window.asks().map(|(id, ..)| *id).filter(|_| !window.refusal_gone());
        window.card.shows(shown);
    }
    match &window.page {
        Page::Talk => draw_talk(f, body, window, free),
        Page::Detail(item, _) => {
            let width = usize::from(body.width).saturating_sub(2);
            let lines = match item {
                Some(item) => crew_detail::lines(&window.view, *item, width),
                None => window.asks().map(|(_, role, card)| crew_card::lines(&window.view.def, (&window.project, &window.closed), role, card, width, usize::MAX)).unwrap_or_default(),
            };
            draw_text(f, body, window, lines);
        }
        Page::Roles(Roles { form: Some(form), .. }) => {
            let area = Rect { x: body.x + 1, width: body.width.saturating_sub(2), ..body };
            ui::draw_role(f, form, live.models(form.agent()), area);
        }
        Page::Roles(_) => draw_roles(f, body, window),
        Page::Changes(changes, _) => match &changes.diff {
            Some(diff) => {
                let mut ask = Vec::new();
                if let Some((_, warning)) = &diff.undo {
                    if let Some(text) = warning { ask.extend(crew_talk::marked("! ", text, warn(), usize::from(body.width).saturating_sub(2), 4)); }
                    ask.push(Line::styled("Bring it back as it was before this change?", warn().patch(bold())));
                }
                let mut lines = vec![Line::styled(diff.title.clone(), bold())];
                lines.extend(diff.lines.iter().flat_map(|line| ui::wrap_line(line, usize::from(body.width).saturating_sub(2))));
                let [text, below] = Layout::vertical([Constraint::Min(1), Constraint::Length(ask.len() as u16)]).areas(body);
                f.render_widget(Paragraph::new(ask), Rect { x: below.x + 1, width: below.width.saturating_sub(1), ..below });
                draw_text(f, text, window, lines);
            }
            None => draw_changes(f, body, window, paths),
        },
    }
}

/// Text that only scrolls.
fn draw_text(f: &mut Frame, area: Rect, window: &mut CrewWindow, lines: Vec<Line<'static>>) {
    let area = Rect { x: area.x + 1, width: area.width.saturating_sub(2), ..area };
    (window.rows, window.height) = (lines.len(), usize::from(area.height));
    let end = window.end();
    let (Page::Detail(_, top) | Page::Changes(_, top)) = &mut window.page else { return };
    *top = (*top).min(end);
    selection::register(Region::Crew, area, *top, Document::lines(&lines).into());
    for (y, line) in lines.into_iter().skip(*top).take(window.height).enumerate() {
        let row = mouse::row(area, y);
        // A background goes to both edges.
        if line.style.bg.is_some() { f.render_widget(ratatui::widgets::Block::new().style(line.style), Rect { x: row.x - 1, width: row.width + 2, ..row }); }
        f.render_widget(Paragraph::new(line), row);
    }
}

fn draw_roles(f: &mut Frame, area: Rect, window: &mut CrewWindow) {
    let area = Rect { x: area.x + 1, width: area.width.saturating_sub(2), ..area };
    let rows = window.roles();
    let height = usize::from(area.height);
    let Page::Roles(roles) = &mut window.page else { return };
    roles.sel = roles.sel.min(rows.len().saturating_sub(1));
    let lines = crew_roles::lines(&rows, roles.sel, usize::from(area.width));
    // The whole chosen role is in sight, its first line above all.
    let of_chosen = |(_, row): &(Line, Option<usize>)| *row == Some(roles.sel);
    let start = lines.iter().position(of_chosen).unwrap_or(0);
    let end = lines.iter().rposition(of_chosen).map_or(0, |at| at + 1);
    let start = if roles.sel == 0 { 0 } else { start };
    roles.top = roles.top.max(end.saturating_sub(height)).min(start).min(lines.len().saturating_sub(height));
    let top = roles.top;
    (window.rows, window.height) = (lines.len(), height);
    for (y, (line, row)) in lines.into_iter().skip(top).take(height).enumerate() {
        let place = mouse::row(area, y);
        if let Some(row) = row { mouse::hit(place, Target::Row(row, "crew".into())); }
        f.render_widget(Paragraph::new(line), place);
    }
}

fn draw_changes(f: &mut Frame, area: Rect, window: &mut CrewWindow, paths: &Paths) {
    let area = Rect { x: area.x + 1, width: area.width.saturating_sub(2), ..area };
    let Page::Changes(changes, _) = &window.page else { return };
    let project = changes.project();
    let (lines, chosen) = changes.lines(|path| CrewWindow::path(&project, paths, path), usize::from(area.width));
    let height = usize::from(area.height);
    (window.rows, window.height) = (lines.len(), height);
    let first = (chosen + 2).saturating_sub(height).min(window.end());
    for (y, (line, choice)) in lines.into_iter().skip(first).take(height).enumerate() {
        let row = mouse::row(area, y);
        if let Some(choice) = choice { mouse::hit(row, Target::Row(choice, "crew".into())); }
        f.render_widget(Paragraph::new(line), row);
    }
}

fn draw_talk(f: &mut Frame, area: Rect, window: &mut CrewWindow, free: bool) {
    let width = usize::from(area.width);
    let gone = window.refusal_gone();
    let prompt = if window.refusing.is_some() { " why not ❯ " } else { " ❯ " };
    let left = Span::raw(prompt).width();
    let input = Wrapped::new(&window.input, width.saturating_sub(left + 1));
    let height = usize::from(area.height);
    let input_rows = input.len().min((height / 3).clamp(1, 8));
    let max_popup = height.saturating_sub(input_rows + 1).min(10);
    let mut entries = Vec::new();
    let mut below = if let Some(selected) = window.mode_picker {
        mode_picker_lines(selected, window.current_mode(), width, max_popup)
    } else if window.slash_visible() {
        let (lines, names) = slash_list_lines(window, width, max_popup);
        entries = names;
        lines
    } else {
        match (window.mode, window.asks()) {
            (Some((Mode::Bypass, _)), _) => crew_talk::marked(" ! ", "bypass: the agents ask for nothing, outside the project too", warn(), width, 2),
            _ if gone => crew_talk::marked(" ! ", "the question is gone: this was not sent", warn(), width, 2),
            (_, Some((_, role, card))) => {
                let more = window.cards().count() - 1;
                let mut lines = crew_card::lines(&window.view.def, (&window.project, &window.closed), role, card, width, height.saturating_sub(input_rows + 1 + usize::from(more > 0)));
                if more > 0 { lines.push(Line::styled(format!("   {} after this one", ui::plural(more, "more question", "more questions")), dim())); }
                lines
            }
            _ => Vec::new(),
        }
    };
    // Some air where there is room.
    if height >= 12 {
        let kept = window.post.kept.len();
        if kept > 0 { below.push(Line::styled(format!("   {} not sent: back here once the line is empty", ui::plural(kept, "text", "texts")), dim())); }
        let asks = window.asks().is_some() && window.mode_picker.is_none() && !window.slash_visible();
        below.insert(0, Line::styled("─".repeat(width), if asks { warn() } else { theme::line() }));
    }
    let [talk, card, line] = Layout::vertical([Constraint::Min(1), Constraint::Length(below.len() as u16), Constraint::Length(input_rows as u16)]).areas(area);
    // The last row of a card names its keys.
    if let Some(id) = window.card.id() && window.refusing.is_none() && window.mode.is_none() && window.mode_picker.is_none() && !window.slash_visible()
        && let Some(keys) = below.iter().rposition(|line| line.spans.iter().any(|span| span.style == key()))
    {
        mouse::card_hints(mouse::row(card, keys), &below[keys], id);
    }
    let air = usize::from(height >= 12);
    for (at, name) in entries.into_iter().enumerate() { mouse::hit(mouse::row(card, at + air), Target::Slash(name)); }
    f.render_widget(Paragraph::new(below), card);
    f.render_widget(Paragraph::new(Span::styled(prompt, key())), line);
    input.draw(f, Rect { x: line.x + (left as u16).min(line.width), width: line.width.saturating_sub(left as u16), ..line }, free);

    let word = window.word();
    let waiting = window.post.pending().filter_map(|command| match command {
        Command::Message(text) => Some(text.as_str()),
        Command::RunCommand { typed: Some(text), .. } => Some(text.as_str()),
        _ => None,
    });
    let rows = crew_talk::rows(&window.view, (word, window.runs), waiting, width.saturating_sub(2));
    window.items.clear();
    for (at, row) in rows.iter().enumerate() {
        let Some(item) = row.item else { continue };
        match window.items.last_mut() {
            Some((last, rows)) if *last == item => rows.end = at + 1,
            _ => window.items.push((item, at..at + 1)),
        }
    }
    if window.selected.is_some_and(|item| !window.items.iter().any(|(known, _)| *known == item)) { window.selected = None; }
    (window.rows, window.height) = (rows.len(), usize::from(talk.height));
    let end = window.end();
    let first = window.top.map_or(end, |top| top.min(end));
    let mut doc = Document::default();
    for row in &rows {
        if row.live { doc.skip(); } else { doc.extend(std::slice::from_ref(&row.line), 1); }
    }
    selection::register(Region::Crew, talk, first, doc.into());
    for (y, row) in rows.into_iter().skip(first).take(window.height).enumerate() {
        let area = mouse::row(talk, y);
        if let Some(at) = row.item.and_then(|item| window.items.iter().position(|(known, _)| *known == item)) {
            mouse::hit(area, Target::Row(at, "crew".into()));
        }
        let chosen = row.item.is_some() && row.item == window.selected;
        let mut line = row.line;
        line.spans.insert(0, if chosen { Span::styled("▌", accent()) } else { Span::raw(" ") });
        if line.style.bg.is_some() { f.render_widget(ratatui::widgets::Block::new().style(line.style), area); }
        f.render_widget(Paragraph::new(line), area);
    }
}

/// The list with a notice below it, and the entries its first rows show.
fn slash_list_lines(window: &CrewWindow, width: usize, max_rows: usize) -> (Vec<Line<'static>>, Vec<String>) {
    if max_rows == 0 { return Default::default(); }
    let Some(menu) = window.slash_menu() else { return Default::default() };
    let notice = if window.slash_loading() {
        Some(Line::styled("   loading skills…", dim()))
    } else if let Some(text) = menu.notice() {
        Some(Line::styled(format!(" ! {}", ui::head_fit(text, width.saturating_sub(4))), warn()))
    } else if menu.entries.is_empty() {
        let text = if window.effective_skills().source() == Some(commands::SkillSource::Folders) {
            format!("enter sends {} to the Coordinator", window.input.text())
        } else {
            "no matching command or skill".into()
        };
        Some(Line::styled(format!("   {}", ui::head_fit(&text, width.saturating_sub(4))), dim()))
    } else {
        None
    };

    let entry_rows = max_rows.saturating_sub(usize::from(notice.is_some()));
    let mut lines = Vec::new();
    let mut names = Vec::new();
    if entry_rows > 0 && !menu.entries.is_empty() {
        let picked = window.chosen_slash(&menu);
        let sel = picked.unwrap_or(0);
        let first = sel.saturating_sub(entry_rows.saturating_sub(1));
        let slice = &menu.entries[first..(first + entry_rows).min(menu.entries.len())];
        let name_cap = (width / 2).clamp(8, 28);
        let col = slice.iter().map(|e| (e.name.len() + 1).min(name_cap)).max().unwrap_or(0);
        for (offset, entry) in slice.iter().enumerate() {
            let chosen = first + offset == sel;
            let raw_name = format!("/{}", entry.name);
            let shown_name = ui::head_fit(&raw_name, name_cap);
            let name_w = Span::raw(shown_name.as_str()).width();
            let pad = col.saturating_sub(name_w) + 2;
            let desc_room = width.saturating_sub(3 + name_w + pad + 1);
            let desc = if desc_room >= 4 { ui::head_fit(&entry.description, desc_room) } else { String::new() };
            // Dim where only tab would take it.
            let runs = picked.is_some() || window.input.text()[1..] == entry.name;
            let (mark, mark_style, name_style) = if chosen && !runs {
                (" ❯ ", dim(), theme::plain())
            } else if chosen {
                (" ❯ ", accent().patch(bold()), bold())
            } else if entry.kind == CommandKind::Frag {
                ("   ", dim(), key())
            } else {
                ("   ", dim(), theme::plain())
            };
            let mut spans = vec![Span::styled(mark, mark_style), Span::styled(shown_name, name_style)];
            if !desc.is_empty() {
                spans.push(Span::raw(" ".repeat(pad)));
                spans.push(Span::styled(desc, dim()));
            }
            lines.push(Line::from(spans));
            names.push(entry.name.clone());
        }
    }
    if let Some(notice) = notice { lines.push(notice); }
    (lines, names)
}

fn mode_about(mode: Mode) -> &'static str {
    match mode {
        Mode::Ask => "ask before every edit and command",
        Mode::Edits => "allow project edits, ask before commands",
        Mode::Auto => "allow known project work, ask outside",
        Mode::Plan => "read-only; refuse edits and commands",
        Mode::Bypass => "allow everything without asking (confirms first)",
    }
}

fn mode_picker_lines(selected: usize, current: Mode, width: usize, max_rows: usize) -> Vec<Line<'static>> {
    if max_rows == 0 { return Vec::new(); }
    let sel = selected.min(Mode::ALL.len() - 1);
    let first = sel.saturating_sub(max_rows.saturating_sub(1));
    let mut lines = Vec::new();
    for (offset, &mode) in Mode::ALL[first..(first + max_rows).min(Mode::ALL.len())].iter().enumerate() {
        let chosen = first + offset == sel;
        let label = mode.as_str();
        let tag = if mode == current { " (current)" } else { "" };
        let mark = if chosen { " ❯ " } else { "   " };
        let name_style = if mode == Mode::Bypass { theme::err() } else if chosen { bold() } else { key() };
        let left_w = 3 + 6 + tag.len() + 2;
        let desc = ui::head_fit(mode_about(mode), width.saturating_sub(left_w + 1));
        let mut spans = vec![
            Span::styled(mark, if chosen { accent().patch(bold()) } else { dim() }),
            Span::styled(format!("{label:<6}"), name_style),
            Span::styled(tag, dim()),
        ];
        if !desc.is_empty() {
            spans.push(Span::raw("  "));
            spans.push(Span::styled(desc, dim()));
        }
        lines.push(Line::from(spans));
    }
    lines
}
