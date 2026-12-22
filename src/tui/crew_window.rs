//! The crew window: one conversation, a line to write, and what is behind `enter` and `c`.
//! What reaches the crew's process goes out on a thread of its own, so nothing here waits.

use super::app::{App, HerdrNews, Msg, Screen};
use super::crew_card::{self, Answer};
use super::crew_changes::Changes;
use super::crew_input::Wrapped;
use super::crew_talk::{self, Item};
use super::input::Input;
use super::mouse::{self, Target};
use super::selection::{self, Document, Region};
use super::theme::{self, accent, bold, dim, key, warn};
use super::{crew_detail, ui};
use crate::cli::home_rel;
use crate::config::{Paths, parse_key_spec};
use crate::crew::cli::{self, NOT_DONE};
use crate::crew::db::{self, Card, Command, Fate, State};
use crate::crew::def::{CrewDef, Mode};
use crate::crew::runner::Runner;
use crate::crew::view::View;
use crate::git;
use crate::host::crew::{self as hosts, Crews};
use crate::model::now_ms;
use crate::store::Store;
use anyhow::{Context, Result};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use std::collections::VecDeque;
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
}

/// A command for the crew, or none when it only needs its process.
struct Outgoing {
    command: Option<Command>,
    /// The number it had when its process went before it took it.
    lost: Option<i64>,
}

enum Page {
    Talk,
    /// One item in full, or the card. The first row shown.
    Detail(Option<Item>, usize),
    Changes(Box<Changes>, usize),
}

pub struct CrewWindow {
    pub session: String,
    /// The window was opened for this crew only: it has no list to go back to.
    pub alone: bool,
    pub input: Input,
    view: View,
    /// The project of the crew, to tell what lies outside.
    project: PathBuf,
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
    mode: Option<(Mode, Instant)>,
    /// Waits for the one before it, is on its way, is in the database but not done.
    queue: VecDeque<Outgoing>,
    under_way: Option<Option<Command>>,
    sent: Vec<(i64, Command)>,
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
    Made(Result<String>, Option<Command>),
    /// A command and its number. `open`: the crew shows once it has it.
    Told { session: String, open: bool, command: Option<Command>, sent: Result<Option<i64>> },
    Branch(String, Option<String>),
}

/// The calls that reach a crew's process.
pub(super) struct CrewCalls {
    tx: Sender<CrewNews>,
    rx: Receiver<CrewNews>,
    /// Calls whose loss the user would notice: frag does not quit meanwhile.
    pub under_way: usize,
    /// What was written and not sent when a window was left, by its session.
    drafts: std::collections::HashMap<String, String>,
}

impl Default for CrewCalls {
    fn default() -> Self {
        let (tx, rx) = channel();
        Self { tx, rx, under_way: 0, drafts: Default::default() }
    }
}

/// Reaches the crew's process, which is started when there is none.
fn reach(paths: &Paths, dir: Option<&Path>, session: &str, out: &Outgoing) -> Result<Option<i64>> {
    let dir = dir.context("there is no folder for background agents")?;
    let store = Store::open(&paths.db)?;
    let crews = Crews::new(&store, paths, dir);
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

    /// Whether an empty message lets the crew go on.
    fn rests(&self) -> bool { matches!(self.word(), "paused" | "stopped") }

    /// What was not sent stands in the line again, unless the user writes already.
    fn give_back(&mut self, command: Option<Command>) {
        if let Some(Command::Message(text)) = command && self.input.text().is_empty() { self.input.paste(&text); }
    }

    /// The commands the crew has not done yet.
    fn pending(&self) -> impl DoubleEndedIterator<Item = &Command> {
        self.sent.iter().map(|(_, command)| command).chain(self.under_way.iter().flatten())
            .chain(self.queue.iter().filter_map(|out| out.command.as_ref()))
    }

    /// The oldest question without an answer.
    fn asks(&self) -> Option<&(i64, String, Card)> {
        self.view.cards.iter().find(|(id, ..)| {
            !self.pending().any(|command| matches!(command, Command::Decide { request, .. } if request == id))
        })
    }

    fn current_mode(&self) -> Mode {
        let sent = self.pending().filter_map(|command| if let Command::Mode(mode) = command { Some(*mode) } else { None }).next_back();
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
            Page::Changes(changes, top) if changes.diff.is_some() => *top = moved(*top).min(end),
            Page::Changes(changes, _) => changes.step(down),
        }
    }

    /// The keys that do something now, for the last row.
    pub(super) fn hints(&self, detach: &str) -> Vec<(String, &'static str, u8)> {
        let hint = |name: &str, what, rank| (name.to_owned(), what, rank);
        let list = if self.alone { "Close" } else { "List" };
        match &self.page {
            Page::Detail(None, _) => vec![hint("↑↓", "Scroll", 1), hint("esc", "Back", 0)],
            Page::Detail(..) => vec![hint("↑↓", "Scroll", 1), hint("c", "Changes", 0), hint("esc", "Back", 0)],
            Page::Changes(changes, _) => match &changes.diff {
                Some(diff) if diff.undo.is_some() => vec![hint("y", "Bring it back", 0), hint("↑↓", "Scroll", 1), hint("esc", "Leave it", 0)],
                Some(_) => vec![hint("↑↓", "Scroll", 1), hint("esc", "Back", 0)],
                None => vec![hint("enter", "Diff", 0), hint("u", "Undo", 0), hint("↑↓", "Move", 1), hint("esc", "Back", 0)],
            },
            Page::Talk if matches!(self.mode, Some((Mode::Bypass, _))) =>
                vec![hint("enter", "Turn bypass on", 0), hint("shift+tab", "Next mode", 1), hint("esc", "Leave it", 0)],
            Page::Talk if self.card.refusing => vec![hint("enter", "Refuse", 0), hint("esc", "Back", 0)],
            Page::Talk if self.selected.is_some() => {
                let mut keys = vec![hint("enter", "Details", 0), hint("c", "Changes", 0), hint("↑↓", "Select", 1), hint("esc", "Back", 0)];
                if matches!(self.selected, Some(Item::Open(_))) { keys.insert(0, hint("x", "Dismiss", 0)); }
                keys
            }
            Page::Talk => {
                let enter = match (self.input.text().is_empty(), self.rests(), self.asks().is_some()) {
                    (false, ..) => "Send",
                    (_, true, _) => "Go on",
                    (_, _, true) => "Whole question",
                    _ => "Details",
                };
                vec![hint("enter", enter, 0), hint("↑", "Select", 1), hint("shift+tab", "Mode", 2), hint(detach, list, 0)]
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
            let mut input = Input::whole();
            if let Some(draft) = self.crew_calls.drafts.remove(session) { input.paste(&draft); }
            let mut window = CrewWindow {
                session: session.to_owned(), alone, input, view, project, runs: false, page: Page::Talk, selected: None, top: None,
                items: Vec::new(), rows: 0, height: 0, card: Default::default(), mode: None, queue: VecDeque::new(), under_way: None,
                sent: Vec::new(), branch: None, branch_asked: None, looked: Instant::now(), seen: None, reported: "", _shown: shown,
            };
            window.read(store, self.hosts.as_deref())?;
            Ok(window)
        });
        match opened {
            Ok(window) => {
                (self.search, self.search_back) = (None, None);
                self.screen = Screen::Crew(Box::new(window));
                self.ask_branch();
                self.report_crew();
            }
            Err(e) => self.error(format!("{e:#}")),
        }
    }

    fn leave_crew(&mut self) {
        let Screen::Crew(window) = &mut self.screen else { return };
        if window.alone {
            if self.crew_calls.under_way == 0 { self.quit = true; } else { self.info(super::app::STILL_REACHING); }
            return;
        }
        let (session, queue) = (window.session.clone(), std::mem::take(&mut window.queue));
        if !window.input.text().is_empty() && !window.card.refusing {
            self.crew_calls.drafts.insert(window.session.clone(), window.input.text().to_owned());
        }
        self.screen = Screen::List;
        for out in queue { self.reach_crew(session.clone(), false, out); }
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
            Err(e) => return self.error(format!("{e:#}")),
        };
        self.info("making the crew…");
        let paths = self.ctx.paths.clone();
        self.crew_calls.under_way += 1;
        self.crew_thread(move || {
            let made = Store::open(&paths.db).and_then(|store| {
                Runner::create_with_privacy(store, &paths, def, &new.name, new.session.as_deref(), &new.cwd, new.private)
            });
            CrewNews::Made(made.map(|runner| runner.session().to_owned()), new.command)
        });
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
        let (paths, dir) = (self.ctx.paths.clone(), self.hosts.clone());
        self.crew_thread(move || {
            let sent = reach(&paths, dir.as_deref(), &session, &out);
            CrewNews::Told { session, open, command: out.command, sent }
        });
    }

    /// Sends a command from the window, behind those before it. None: only its process is needed.
    fn send_crew(&mut self, command: Option<Command>) {
        if let Screen::Crew(window) = &mut self.screen { window.queue.push_back(Outgoing { command, lost: None }); }
        self.pump_crew();
    }

    fn pump_crew(&mut self) {
        let Screen::Crew(window) = &mut self.screen else { return };
        if window.under_way.is_some() { return; }
        let Some(out) = window.queue.pop_front() else { return };
        window.under_way = Some(out.command.clone());
        let session = window.session.clone();
        self.reach_crew(session, false, out);
    }

    fn crew_news(&mut self, news: CrewNews) {
        if !matches!(news, CrewNews::Branch(..)) { self.crew_calls.under_way -= 1; }
        match news {
            CrewNews::Made(Err(e), _) => self.error(format!("{e:#}")),
            CrewNews::Made(Ok(session), command) => {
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
            CrewNews::Told { session, open, command, sent } => {
                let here = matches!(&self.screen, Screen::Crew(window) if window.session == session);
                match (sent, here) {
                    (Ok(_), false) if open => return self.open_crew(&session),
                    (Ok(_), false) => return,
                    // What was not sent needs the line of its window.
                    (Err(e), false) => {
                        if matches!(self.screen, Screen::List) && self.dialog.is_none() { self.show_crew(&session, false); }
                        if let Screen::Crew(window) = &mut self.screen && window.session == session { window.give_back(command); }
                        return self.error(format!("not sent: {e:#}"));
                    }
                    (sent, true) => {
                        let Screen::Crew(window) = &mut self.screen else { return };
                        window.under_way = None;
                        match sent {
                            Ok(id) => window.sent.extend(id.zip(command)),
                            Err(e) => {
                                window.give_back(command);
                                self.error(format!("{e:#}"));
                            }
                        }
                    }
                }
                self.pump_crew();
            }
        }
    }

    /// Reads what the crew did since.
    pub(super) fn tick_crew(&mut self) {
        while let Ok(news) = self.crew_calls.rx.try_recv() { self.crew_news(news); }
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
            std::mem::take(&mut window.sent).into_iter().map(|(id, command)| Ok((db::fate(&store.conn, id)?, id, command))).collect::<Result<Vec<_>>>()
        });
        let mut fail = |text: String| failed = Some(Msg { text, err: true });
        match fates {
            Err(e) => fail(format!("{e:#}")),
            Ok(fates) => for (fate, id, command) in fates {
                let why = match fate {
                    Fate::Applied => continue,
                    Fate::Waits if !window.runs => {
                        window.queue.push_back(Outgoing { command: Some(command), lost: Some(id) });
                        continue;
                    }
                    Fate::Taken if !window.runs => UNKNOWN.into(),
                    Fate::Waits | Fate::Taken => {
                        window.sent.push((id, command));
                        continue;
                    }
                    // So the next process marks what the one before it had taken.
                    Fate::Refused(why) if why.ends_with("unknown outcome") => UNKNOWN.into(),
                    Fate::Refused(why) => why,
                    Fate::Cancelled => NOT_DONE.into(),
                };
                window.give_back(Some(command));
                fail(why);
            },
        }
        if window.card.refusing && !window.view.cards.iter().any(|(id, ..)| Some(*id) == window.card.id()) {
            fail("the question is gone; enter would send this as a message".into());
        }
        if failed.is_some() { self.msg = failed; }
        self.pump_crew();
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

    // ---------- keys ----------

    pub(super) fn crew_key(&mut self, k: KeyEvent) {
        let Screen::Crew(window) = &mut self.screen else { return };
        if leaves(&self.ctx.cfg.keys.detach, k) { return self.leave_crew(); }
        if let KeyCode::Char(c @ '1'..='3') = k.code && k.modifiers.is_empty() && matches!(window.page, Page::Talk | Page::Detail(None, _))
            && !window.card.refusing && window.mode.is_none() && window.input.text().is_empty()
            && let Some(said) = window.asks().and_then(|(id, _, card)| crew_card::answer(&window.card, *id, card, c))
        {
            (window.page, window.selected, window.top) = (Page::Talk, None, None);
            match said {
                Answer::Send(command) => self.send_crew(Some(command)),
                Answer::AskWhy => window.card.refusing = true,
            }
            return;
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
            Page::Changes(..) => self.changes_key(k),
        }
    }

    fn talk_key(&mut self, k: KeyEvent) {
        let Screen::Crew(window) = &mut self.screen else { return };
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
        let plain = !k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match k.code {
            KeyCode::Esc if window.card.refusing => { window.card.refusing = false; window.input.clear(); }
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
            _ => {
                window.selected = None;
                window.input.key_line(k);
            }
        }
    }

    fn crew_enter(&mut self) {
        let Screen::Crew(window) = &mut self.screen else { return };
        if let Some(item) = window.selected { window.page = Page::Detail(Some(item), 0); return; }
        let text = window.input.text().to_owned();
        let command = if window.card.refusing && let Some(id) = window.card.id() {
            window.card.refusing = false;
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
            Page::Detail(..) => return,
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
    let (name, page) = (&window.view.name, if matches!(window.page, Page::Changes(..)) { " · changes" } else { "" });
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
    let paths = &app.ctx.paths;
    let Screen::Crew(window) = &mut app.screen else { return };
    // The question can go while it is read.
    if matches!(window.page, Page::Detail(None, _)) && window.asks().is_none() { window.page = Page::Talk; }
    f.render_widget(Paragraph::new(head(window, paths, usize::from(top.width))), top);
    mouse::hit(body, Target::Wheel);
    match &window.page {
        Page::Talk => draw_talk(f, body, window, free),
        Page::Detail(item, _) => {
            let width = usize::from(body.width).saturating_sub(2);
            let lines = match item {
                Some(item) => crew_detail::lines(&window.view, *item, width),
                None => window.asks().map(|(_, role, card)| crew_card::lines(&window.view.def, &window.project, role, card, width, usize::MAX)).unwrap_or_default(),
            };
            draw_text(f, body, window, lines);
        }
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
    f.render_widget(Paragraph::new(lines.into_iter().skip(*top).take(window.height).collect::<Vec<_>>()), area);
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
    let asks = window.asks().map(|(id, ..)| *id);
    window.card.shows(asks);
    let prompt = if window.card.refusing { " why not ❯ " } else { " ❯ " };
    let left = Span::raw(prompt).width();
    let input = Wrapped::new(&window.input, width.saturating_sub(left + 1));
    let height = usize::from(area.height);
    let input_rows = input.len().min((height / 3).clamp(1, 8));
    let mut below = match (window.mode, window.asks()) {
        (Some((Mode::Bypass, _)), _) => crew_talk::marked(" ! ", "bypass: the agents ask for nothing, outside the project too", warn(), width, 2),
        (_, Some((_, role, card))) => {
            let more = window.view.cards.len() - 1;
            let mut lines = crew_card::lines(&window.view.def, &window.project, role, card, width, height.saturating_sub(input_rows + 1 + usize::from(more > 0)));
            if more > 0 { lines.push(Line::styled(format!("   {} after this one", ui::plural(more, "more question", "more questions")), dim())); }
            lines
        }
        _ => Vec::new(),
    };
    // Some air where there is room.
    if height >= 12 { below.insert(0, Line::default()); }
    let [talk, card, line] = Layout::vertical([Constraint::Min(1), Constraint::Length(below.len() as u16), Constraint::Length(input_rows as u16)]).areas(area);
    // The last row of a card names its keys.
    if asks.is_some() && !window.card.refusing && window.mode.is_none() && let Some(keys) = below.iter().rposition(|line| line.spans.iter().any(|span| span.style == key())) {
        mouse::hints(mouse::row(card, keys), &below[keys]);
    }
    f.render_widget(Paragraph::new(below), card);
    f.render_widget(Paragraph::new(Span::styled(prompt, key())), line);
    input.draw(f, Rect { x: line.x + (left as u16).min(line.width), width: line.width.saturating_sub(left as u16), ..line }, free);

    let word = window.word();
    let waiting = window.pending().filter_map(|command| if let Command::Message(text) = command { Some(text.as_str()) } else { None });
    let rows = crew_talk::rows(&window.view, word, waiting, width.saturating_sub(2));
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
        f.render_widget(Paragraph::new(line), area);
    }
}
