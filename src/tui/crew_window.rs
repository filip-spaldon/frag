//! The crew window: one conversation, a line to write, and what is behind `enter` and `c`.
//! What reaches the crew's process goes out on a thread of its own, so nothing here waits.

#[path = "crew_aside.rs"]
mod crew_aside;
use crew_aside::Aside;
use super::app::{App, Dialog, HerdrNews, Msg, Press, Screen, UsageForm};
use super::crew_card::{self, Answer};
use super::crew_changes::Changes;
use super::crew_context::{self, Contexts};
use super::crew_input::Wrapped;
use super::crew_later::{self, Later};
use super::crew_names::Names;
use super::crew_post::{Draft, Outgoing, Post, Sent};
use super::crew_roles::{self, Roles};
use super::crew_talk::{self, Item};
use super::input::Input;
use super::mouse::{self, Target};
use super::open_dialog::OpenForm;
use super::paste::{self, Clip};
use super::role_form::{self, Field, NameForm, NewName, RoleForm};
use super::selection::{self, Document, Region};
use super::theme::{self, accent, bold, dim, key, warn};
use super::{code, crew_detail, crew_motion, crew_next, pictures, ui};
use crate::cli::home_rel;
use crate::config::{CREWS_OFF, Paths, parse_key_spec};
use crate::crew::cli;
use crate::crew::driver::AgentCommand;
use crate::crew::commands::{self, Resolved, Skills, SlashEntry, WindowCommand};
use crate::crew::db::{self, Card, Command, Fate, Queued, State, TaskState};
use crate::crew::def::{COORDINATOR, CrewDef, Mode, RoleDef};
use crate::crew::images;
use crate::crew::mentions::{self, Listing};
use crate::crew::policy::Class;
use crate::crew::runner::Runner;
use crate::crew::title;
use crate::crew::view::{Turn, View};
use crate::git;
use crate::host::crew::{self as hosts, Crews, Start};
use crate::ingest;
use crate::live::{self, Live, short_model, shown_spec};
use crate::reveal::{self, Shown};
use crate::model::{AgentKind, now_ms};
use crate::store::Store;
use anyhow::{Context, Result};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fs::File;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

/// Solo's list for `/model` or `/effort`, of the agent the user talks to or of a named one. No row: the one in use now.
#[derive(Clone, Copy)]
struct Picker { effort: bool, of: Option<AgentKind>, at: Option<usize> }

/// A row of that list: the value, empty for the agent's default, and what is said beside it.
type Choice = (String, String);

/// The crew's process went while it did a command: a second time could do it twice.
const UNKNOWN: &str = "unknown outcome: look at the log before you repeat it";
const LOOK: Duration = Duration::from_millis(250);
/// Rows from which lines set the parts of the window apart, and from which there is air around the keys.
const RULED: usize = 12;
const AIR: u16 = 16;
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
    /// Solo as the dialog has it, then `name` is `SOLO` and `mode` is the definition's own.
    pub solo: Option<CrewDef>,
    /// The dialog it comes from: it opens again when no crew could be made.
    pub form: Option<Box<OpenForm>>,
}

enum Page {
    Talk,
    Aside(Aside),
    /// One item in full, or the card. The first row shown, none: the end, also when something is added.
    Detail(Option<Item>, Option<usize>),
    Changes(Box<Changes>, usize),
    Roles(Roles),
    Context(Contexts),
    Later(Later),
}

struct SlashPopup {
    wake: Option<Instant>,
    dismissed: bool,
    /// The entry the user went to with the arrows or a click. Without one, enter takes what is typed.
    chosen: Option<String>,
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
    /// The same for the question whether bypass is meant.
    bypass: crew_card::Seen,
    rows_made: crew_talk::Cache,
    /// The turns whose line "How it went" is unfolded, by their id.
    unfolded: BTreeSet<i64>,
    /// The turns whose notes are unfolded, by their id.
    notes: BTreeSet<i64>,
    /// The jobs whose points that were left open are unfolded.
    points: BTreeSet<i64>,
    /// The long thoughts that are unfolded in the details, by their events, and all long ones of the page that is shown.
    thoughts: BTreeSet<i64>,
    long: Vec<i64>,
    /// The one folded or unfolded since the last drawing, and the first row shown then.
    folded: Option<(Item, usize)>,
    /// The question the line says no to. It can be gone while the user still writes.
    refusing: Option<i64>,
    /// The line is a message whatever it begins with, until it is empty.
    literal: bool,
    mode: Option<(Mode, Instant)>,
    /// Inline mode choice opened by `/mode`.
    mode_picker: Option<usize>,
    picker: Option<Picker>,
    /// What was typed after `/model` and `/effort` before the agent gave its list: the value and the whole line.
    specs: Vec<(Picker, String, Option<String>)>,
    /// A model makes a name for the session.
    pub(super) naming: bool,
    /// The list of frag's commands above the input.
    slash: Option<SlashPopup>,
    /// The list for the `@` word at the cursor.
    names: Option<Names>,
    /// The images whose marks the line can have.
    images: BTreeMap<usize, PathBuf>,
    /// The long texts that were pasted, each with the mark that stands for it.
    texts: BTreeMap<usize, (String, String)>,
    /// The last list for `@`.
    names_gen: u64,
    post: Post,
    branch: Option<String>,
    branch_asked: Option<Instant>,
    looked: Instant,
    /// `data_version` of the database at the last reading.
    seen: Option<i64>,
    /// What herdr knows.
    reported: (&'static str, String),
    /// Tells the crew's process that somebody looks.
    _shown: Option<File>,
}

/// What a thread brought back.
enum CrewNews {
    Made(Result<String>, NewCrew),
    /// A session was to become Solo or a crew, from its dialog: what goes to it then.
    Turned { session: String, form: Box<OpenForm>, message: Option<Command>, done: Result<()> },
    /// A command and its number. `open`: the crew shows once it has it.
    Told { session: String, open: bool, command: Option<Command>, typed: Option<String>, sent: Result<Option<i64>> },
    Branch(String, Option<String>),
    /// For the list of an `@`.
    Named(String, u64, Skills),
    Folder(String, u64, Listing),
    Pasted(String, bool, Result<Pasted>),
    /// A name a model made for a session that had the title `before`.
    Titled { session: String, before: String, made: Result<String> },
    /// A file that was to be shown in the file manager.
    Shown(PathBuf, Result<Shown>),
}

/// What ctrl+v brought. An image is a private copy already.
enum Pasted { Image(PathBuf), Text(String) }

type Clipboard = std::sync::Arc<dyn Fn() -> Result<Clip> + Send + Sync>;
type Reveal = std::sync::Arc<dyn Fn(&Path) -> Result<Shown> + Send + Sync>;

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
    pub clipboard: Clipboard,
    pub reveal: Reveal,
}

impl Default for CrewCalls {
    fn default() -> Self {
        let (tx, rx) = channel();
        Self { tx, rx, under_way: 0, posts: HashMap::new(), unmade: VecDeque::new(), looked: Instant::now(), start: hosts::start(), clipboard: std::sync::Arc::new(paste::read), reveal: std::sync::Arc::new(reveal::reveal) }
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

    /// The same for herdr and herdr-app. A crew without its process does nothing.
    fn does(&self) -> crate::host::RunState {
        if self.word() == "stopped" { State::Idle } else { self.view.state }.into()
    }

    /// What stops a task, when frag still can.
    fn stoppable(&self, at: usize) -> Option<Command> {
        let task = self.view.tasks.get(at).filter(|task| self.runs && task.state == TaskState::Works && !task.may_run)?;
        Some(Command::StopTask { role: task.role.clone(), task: task.native_id.clone() })
    }

    /// Something in sight moves: somebody works.
    pub(super) fn moves(&self) -> bool {
        if let Page::Aside(aside) = &self.page { return aside.busy() || self.runs && self.view.state == State::Works; }
        if let Page::Changes(changes, _) = &self.page { return changes.diff.as_ref().is_some_and(|diff| diff.lines.is_empty()); }
        let task = matches!(self.page, Page::Detail(Some(Item::Task(at)), _) if self.view.tasks.get(at).is_some_and(|task| task.state == TaskState::Works));
        let shown = matches!(self.page, Page::Talk | Page::Detail(Some(_), _) | Page::Roles(Roles { form: None, .. }) | Page::Context(_));
        self.runs && (task || shown && self.view.state == State::Works)
    }

    /// Whether an empty message lets the crew go on.
    fn rests(&self) -> bool { matches!(self.word(), "paused" | "stopped") }

    /// What was not sent stands in the line again once that is empty. Not while a card waits for a digit.
    fn offer(&mut self) {
        if matches!(self.page, Page::Aside(_)) { return; }
        if !self.input.text().is_empty() || self.refusing.is_some() || self.picking() { return; }
        let asks = self.asks().map(|(id, ..)| *id);
        let Some(draft) = self.post.kept.pop_front_if(|draft| asks.is_none() || draft.refuses == asks) else { return };
        self.write(draft);
    }

    fn write(&mut self, draft: Draft) {
        self.input.paste(&draft.text);
        self.images.extend(draft.images);
        self.texts = draft.texts;
        (self.refusing, self.literal) = (draft.refuses, draft.literal);
    }

    /// The open cards. An agent whose process is gone waits for no permission.
    fn cards(&self) -> impl Iterator<Item = &(i64, String, Card)> {
        self.view.cards.iter().filter(|(_, _, card)| self.runs || !matches!(card, Card::Permission { .. }))
    }

    /// The question the line says no to got its answer elsewhere. The text is no message until the user says so.
    fn refusal_gone(&self) -> bool { self.refusing.is_some_and(|id| !self.cards().any(|(card, ..)| *card == id)) }

    /// Notes the card that is in sight now. None: nothing shows it, or something covers it.
    fn shows(&mut self, card: Option<i64>) {
        self.card.shows(card);
    }

    /// Whether nothing has the place of the card.
    fn shows_cards(&self) -> bool {
        match self.page {
            Page::Talk => !self.picking() && !self.slash_visible() && !self.names_visible() && !self.confirms() && !self.refusal_gone(),
            Page::Detail(None, _) => true,
            _ => false,
        }
    }

    /// Whether enter turns bypass on.
    fn confirms(&self) -> bool { matches!(self.mode, Some((Mode::Bypass, _))) }

    /// Bypass is only taken with a yes: whatever else the user does is a no.
    pub(super) fn no_bypass(&mut self) { if self.confirms() { self.mode = None; } }

    fn ask_bypass(&mut self) {
        self.mode = Some((Mode::Bypass, Instant::now()));
        self.bypass.shows(None);
    }

    /// What a digit says to the card with this number. Only the one the user has seen for a moment gets an answer.
    fn answer(&self, id: i64, digit: char, press: Press) -> Option<Answer> {
        // A digit of a text that is pasted as keys, or one that was pressed before the user could read the card, says nothing.
        if !press.alone { return None; }
        if self.refusing.is_some() || self.mode.is_some() || self.picking() { return None; }
        let (_, _, card) = self.asks().filter(|(asks, ..)| *asks == id)?;
        crew_card::answer(&self.card, id, card, digit, press.since.unwrap_or_else(Instant::now))
    }

    /// The commands and skills the Coordinator's agent tells of, while it runs.
    fn live(&self) -> Option<&[AgentCommand]> { self.view.coordinator_commands.as_deref().filter(|list| self.runs && !list.is_empty()) }

    /// Whether the Coordinator's agent can start now only to tell its commands. The process of a stopped crew would go on with its work,
    /// and so would that of one whose process ended while a role waited for a permission.
    fn can_wake(&self) -> bool {
        let cut = !self.runs && self.view.cards.iter().any(|(_, _, card)| matches!(card, Card::Permission { .. }));
        !cut && self.live().is_none() && !self.rests() && !matches!(self.view.state, State::Works | State::Waits) && !self.is_waking()
    }

    fn is_waking(&self) -> bool { self.post.pending().any(|command| *command == Command::Wake) }

    fn slash_visible(&self) -> bool {
        matches!(self.page, Page::Talk)
            && self.refusing.is_none()
            && !self.literal
            && self.mode.is_none()
            && !self.picking()
            && self.selected.is_none()
            && self.input.text().starts_with('/')
            && !self.input.text()[1..].chars().any(char::is_whitespace)
            && self.slash.as_ref().is_some_and(|s| !s.dismissed)
    }

    fn slash_menu(&self) -> Vec<SlashEntry> { if self.slash_visible() { commands::entries(self.view.def.solo, self.input.text(), self.live().unwrap_or_default()) } else { Vec::new() } }

    pub(super) fn solo(&self) -> bool { self.view.def.solo }

    /// A list of frag takes the place of what is below the conversation.
    fn picking(&self) -> bool { self.mode_picker.is_some() || self.picker.is_some() }

    /// The role of the picker as the user wants it: with what was sent and not done yet.
    fn picked(&self, picker: Picker) -> Option<crew_roles::Row> {
        let rows = self.roles();
        let def = crew_roles::wanted(&self.view, &rows);
        let name = picker.of.map_or(COORDINATOR, |agent| def.place(agent.as_str()));
        rows.into_iter().find(|row| row.name == name)
    }

    /// The list of the picker, live from the agent, and the row in use. An error: why there is none.
    fn choices(&self, picker: Picker, live: &Live) -> std::result::Result<(Vec<Choice>, usize), String> {
        let Some(row) = self.picked(picker) else { return Err("unavailable".into()) };
        let role = row.wanted().0;
        let models = match live.models(role.agent) {
            live::State::Ready(models, _) if !models.is_empty() => models,
            live::State::Ready(..) => return Err("unavailable".into()),
            live::State::Loading => return Err("loading…".into()),
            live::State::Unavailable(why) => return Err(format!("unavailable: {why}")),
        };
        let (mut choices, at): (Vec<Choice>, Option<usize>) = if picker.effort {
            let choices: Vec<_> = role_form::efforts(models, &role.model).into_iter().map(|effort| (effort, String::new())).collect();
            let at = choices.iter().position(|(effort, _)| *effort == role.effort);
            (choices, at)
        } else {
            let choices = models.iter().map(|known| {
                let name = short_model(if known.resolved.is_empty() { &known.id } else { &known.resolved });
                let about: Vec<&str> = [(name != known.id).then_some(name.as_str()), known.default.then_some("default")].into_iter().flatten().collect();
                (known.id.clone(), about.join(" · "))
            }).collect();
            let at = models.iter().position(|known| if role.model.is_empty() { known.default } else { known.id == role.model });
            (choices, at)
        };
        let Some(at) = at else {
            // What is in use is not among them, and enter must not change it by itself.
            let value = if picker.effort { &role.effort } else { &role.model };
            choices.insert(0, (value.clone(), "in use · not in the list".into()));
            return Ok((choices, 0));
        };
        let about = &mut choices[at].1;
        if !about.is_empty() { about.push_str(" · "); }
        about.push_str("in use");
        Ok((choices, at))
    }

    fn chosen_slash(&self, menu: &[SlashEntry]) -> Option<usize> {
        let chosen = self.slash.as_ref()?.chosen.as_deref()?;
        menu.iter().position(|entry| entry.name == chosen)
    }

    fn step_slash(&mut self, down: bool) {
        let menu = self.slash_menu();
        if menu.is_empty() { return; }
        let at = self.chosen_slash(&menu).unwrap_or(0);
        let at = if down { (at + 1).min(menu.len() - 1) } else { at.saturating_sub(1) };
        if let Some(slash) = &mut self.slash { slash.chosen = Some(menu[at].name.clone()); }
    }

    fn names_visible(&self) -> bool {
        self.writing() && self.refusing.is_none() && self.mode.is_none() && !self.picking()
            && self.selected.is_none() && !self.slash_visible() && self.names.as_ref().is_some_and(Names::has_list)
    }

    /// The skills of the running agent: it knows more of them than the folders show.
    fn live_names(&self) -> Option<Skills> { Some(Skills::from_protocol(self.live()?.iter().filter(|known| known.skill).cloned().collect())) }

    /// The images the text names, in its order, with their numbers.
    fn attached(&self, text: &str) -> Vec<(usize, PathBuf)> { images::marks(text).into_iter().filter_map(|n| Some((n, self.images.get(&n)?.clone()))).collect() }

    fn clear_line(&mut self) {
        self.input.clear();
        (self.slash, self.names) = (None, None);
    }

    /// The copies of images nothing here will send any more.
    fn left_images(&mut self, sent: &[(usize, PathBuf)]) -> Vec<PathBuf> {
        let kept: Vec<&PathBuf> = self.post.kept.iter().flat_map(|draft| draft.images.values()).chain(sent.iter().map(|(_, path)| path)).collect();
        std::mem::take(&mut self.images).into_values().filter(|path| !kept.contains(&path)).collect()
    }

    /// Where the marks of images and pasted texts stand in the line.
    fn marks(&self) -> Vec<Range<usize>> {
        let marks = self.images.keys().map(|n| images::mark(*n)).chain(self.texts.values().map(|(mark, _)| mark.clone()));
        marks.flat_map(|mark| self.input.text().match_indices(&mark).map(|(at, found)| at..at + found.len()).collect::<Vec<_>>()).collect()
    }

    /// The cursor never stands in a mark.
    fn leave_mark(&mut self, back: bool) {
        let at = self.input.before_cursor().len();
        if let Some(mark) = self.marks().into_iter().find(|mark| mark.start < at && at < mark.end) { self.input.place(if back { mark.start } else { mark.end }); }
    }

    /// A key in the line. A mark goes as a whole: a part of it would stand for nothing.
    fn edit(&mut self, k: KeyEvent) {
        self.leave_mark(false);
        let (before, marks) = (self.input.clone(), self.marks());
        self.input.key_line(k);
        let at = self.input.before_cursor().len();
        let gone = at..at + before.len().saturating_sub(self.input.len());
        if gone.is_empty() { return self.leave_mark(at < before.before_cursor().len()); }
        let whole = marks.iter().filter(|mark| mark.start < gone.end && gone.start < mark.end)
            .fold(gone.clone(), |gone, mark| gone.start.min(mark.start)..gone.end.max(mark.end));
        if whole != gone {
            self.input = before;
            self.input.replace(whole, "");
        }
    }

    /// Puts a pasted text in the line, a long one as a mark.
    fn paste(&mut self, text: &str) {
        self.no_bypass();
        self.selected = None;
        self.leave_mark(false);
        let mut clean = Input::whole();
        clean.paste(text);
        let line = self.input.text();
        self.texts.retain(|_, (mark, _)| line.contains(mark.as_str()));
        let n = self.texts.keys().last().map_or(1, |n| n + 1);
        let Some(mark) = paste::mark(n, &clean) else { self.input.paste(&clean); return };
        self.input.paste(&mark);
        self.texts.insert(n, (mark, clean.text().to_owned()));
    }

    /// The text with what its marks stand for. Marks in a pasted text are only text.
    fn whole(&self, text: &str) -> String {
        let (mut whole, mut rest) = (String::new(), text);
        while let Some((at, mark, pasted)) = self.texts.values().filter_map(|(mark, pasted)| Some((rest.find(mark.as_str())?, mark, pasted))).min_by_key(|found| found.0) {
            whole.push_str(&rest[..at]);
            whole.push_str(pasted);
            rest = &rest[at + mark.len()..];
        }
        whole + rest
    }

    /// The number of the next image. One number means one image in the whole conversation.
    fn next_image(&self) -> usize {
        let shown = self.view.turns.iter().flat_map(|turn| &turn.messages).map(|message| message.text.as_str());
        let pending = self.post.pending().filter_map(|command| if let Command::Images { text, .. } = command { Some(text.as_str()) } else { None });
        let kept = self.post.kept.iter().map(|draft| draft.text.as_str());
        shown.chain(pending).chain(kept).chain([self.whole(self.input.text()).as_str()]).flat_map(images::marks).chain(self.images.keys().copied()).max().map_or(1, |n| n.saturating_add(1))
    }

    fn class(&self, id: i64, card: &Card) -> Class { self.card.class(id, card, (&self.project, &self.closed)) }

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

    /// What enter does with an item: the line "How it went", the notes and what was left open unfold or fold in place, everything else has a page.
    fn open_item(&mut self, item: Item) {
        let (known, id) = match item {
            Item::Went(at) => {
                let Some(turn) = self.view.turns.get(at).and_then(Turn::id) else { return };
                (&mut self.unfolded, turn)
            }
            Item::Notes(at) => {
                let Some(turn) = self.view.turns.get(at).and_then(Turn::id) else { return };
                (&mut self.notes, turn)
            }
            Item::Open(job) => (&mut self.points, job),
            _ => { self.page = Page::Detail(Some(item), (!crew_detail::grows(&self.view, item)).then_some(0)); return }
        };
        if !known.remove(&id) { known.insert(id); }
        self.folded = Some((item, self.top.unwrap_or(self.end())));
    }

    /// Whether an item that folds is unfolded. None for all others.
    fn unfolds(&self, item: Item) -> Option<bool> {
        match item {
            Item::Went(at) => Some(self.view.turns.get(at).and_then(Turn::id).is_some_and(|turn| self.unfolded.contains(&turn))),
            Item::Notes(at) => Some(self.view.turns.get(at).and_then(Turn::id).is_some_and(|turn| self.notes.contains(&turn))),
            Item::Open(job) => Some(self.points.contains(&job)),
            _ => None,
        }
    }

    /// What enter opens without a choice: all of the turn the crew is at, else how the last one went, or all of that one.
    fn main_item(&self) -> Option<Item> {
        let (view, now) = (&self.view, self.view.now);
        if view.turns.get(now).is_some_and(|turn| turn.taken && !view.is_over(now, turn)) { return Some(Item::Turn(now)); }
        let at = view.turns.iter().rposition(|turn| !turn.messages.is_empty() || !turn.jobs.is_empty() || turn.answer().is_some())?;
        let went = Item::Went(at);
        Some(if self.items.iter().any(|(item, _)| *item == went) { went } else { Item::Turn(at) })
    }

    /// Keeps the line that was unfolded where it stood, or moves it up as far as its rows need.
    fn unfold(&mut self) {
        let Some((item, first)) = self.folded.take() else { return };
        let rows = |of| self.items.iter().find(|(item, _)| *item == of).map(|(_, rows)| rows.clone());
        let Some(line) = rows(item) else { return };
        let end = if let Item::Went(at) = item { rows(Item::Turn(at)) } else { None };
        let last = end.map_or(line.end, |rows| rows.end);
        let top = if last > first + self.height { last - self.height } else { first };
        self.top = Some(top.min(line.start)).filter(|top| *top < self.end());
    }

    /// Chooses the item above or below; below the last one is the line.
    fn step(&mut self, down: bool) {
        if self.items.is_empty() { return self.scroll(down, 1); }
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

    fn all_thoughts(&self) -> bool { self.long.iter().all(|id| self.thoughts.contains(id)) }

    /// Unfolds all long thoughts of the page, or folds them when they are.
    fn turn_thoughts(&mut self) {
        let open = !self.all_thoughts();
        for id in &self.long { if open { self.thoughts.insert(*id); } else { self.thoughts.remove(id); } }
    }

    fn scroll(&mut self, down: bool, by: usize) {
        let end = self.end();
        let moved = |top: usize| if down { top + by } else { top.min(end).saturating_sub(by) };
        match &mut self.page {
            Page::Talk => self.top = Some(moved(self.top.unwrap_or(end))).filter(|top| *top < end),
            Page::Aside(aside) if aside.listing => aside.step(down, by),
            Page::Aside(aside) => aside.top = Some(moved(aside.top.unwrap_or(end))).filter(|top| *top < end),
            Page::Detail(_, top) => *top = Some(moved(top.unwrap_or(end))).filter(|top| *top < end),
            Page::Roles(roles) if roles.form.is_some() => {}
            Page::Roles(roles) => {
                let rows = crew_roles::rows(&self.view, self.post.pending());
                roles.sel.step(&crew_roles::names(&rows), down);
            }
            Page::Context(context) => context.step(&self.view, down),
            Page::Later(later) => later.step(&self.view, down),
            Page::Changes(changes, top) if changes.diff.is_some() => *top = moved(*top).min(end),
            Page::Changes(changes, _) => changes.step(down),
        }
    }

    fn roles(&self) -> Vec<crew_roles::Row> { crew_roles::rows(&self.view, self.post.pending()) }

    /// The agent of the open form. It offers its models even when the agent is turned off for new crews.
    pub(super) fn form_agent(&self) -> Option<crate::model::AgentKind> {
        if let Page::Roles(Roles { form: Some(form), .. }) = &self.page { return Some(form.agent()); }
        Some(self.picked(self.picker?)?.wanted().0.agent)
    }

    /// The agents whose models the page names or the open form offers.
    pub(super) fn model_agents(&self) -> Vec<crate::model::AgentKind> {
        match &self.page {
            Page::Roles(Roles { form: Some(form), .. }) => vec![form.agent()],
            Page::Roles(_) => {
                let mut agents: Vec<_> = self.roles().iter().flat_map(crew_roles::Row::agents).collect();
                agents.sort_by_key(|agent| agent.name());
                agents.dedup();
                agents
            }
            Page::Detail(Some(_), _) | Page::Context(_) => {
                let mut agents: Vec<_> = self.view.def.roles.values().map(|role| role.agent).collect();
                agents.sort_by_key(|agent| agent.name());
                agents.dedup();
                agents
            }
            // The head says what the agent of Solo runs on.
            Page::Talk if self.view.def.solo && self.picker.is_none() && self.specs.is_empty() && !["/model", "/effort"].iter().any(|command| self.input.text().starts_with(command)) =>
                self.view.def.roles.get(COORDINATOR).map(|role| role.agent).into_iter().collect(),
            // A list that is chosen from, and one a typed model or effort is checked against.
            _ if self.picker.is_some() => self.form_agent().into_iter().collect(),
            _ if !self.specs.is_empty() => self.specs.iter().filter_map(|(picker, ..)| Some(self.picked(*picker)?.wanted().0.agent)).collect(),
            _ if self.view.def.solo && ["/model", "/effort"].iter().any(|command| self.input.text().starts_with(command)) =>
                self.view.def.roles.values().map(|role| role.agent).collect(),
            _ => Vec::new(),
        }
    }

    /// The keys that do something now, for the last row.
    pub(super) fn hints(&self, detach: &str, width: usize) -> Vec<(String, &'static str, u8)> {
        let hint = |name: &str, what, rank| (name.to_owned(), what, rank);
        let list = if self.alone { "Close" } else { "List" };
        let solo = self.view.def.solo;
        let back = if solo { "Back" } else { "Crew" };
        let send = if !solo { "Send to the crew" } else {
            match self.view.def.roles.get(COORDINATOR).map(|role| role.agent) {
                Some(crate::model::AgentKind::Claude) => "Send to Claude",
                Some(crate::model::AgentKind::Codex) => "Send to Codex",
                Some(crate::model::AgentKind::Agy) => "Send to Agy",
                Some(crate::model::AgentKind::Copilot) => "Send to Copilot",
                None => "Send",
            }
        };
        match &self.page {
            Page::Aside(aside) if aside.listing => vec![hint("enter", "Open", 0), hint("↑↓", "Move", 1), hint("esc", back, 0)],
            Page::Talk | Page::Aside(_) if self.names_visible() => {
                let enter = match (&self.page, self.names.as_ref().is_some_and(Names::takes)) { (_, true) => "Take", (Page::Talk, _) => "Send", _ => "Ask" };
                vec![hint("enter", enter, 0), hint("tab", "Complete", 0), hint("↑↓", "Select", 1), hint("esc", "Close", 0)]
            }
            Page::Aside(aside) => vec![hint("enter", if aside.retry().is_some() && self.input.text().is_empty() { "Retry" } else { "Ask" }, 0),
                hint("ctrl+s", if width >= 58 { send } else { "Send" }, 0), hint("ctrl+n", "New", 0), hint("esc", back, 0)],
            Page::Roles(Roles { form: Some(form), .. }) if form.field == Field::Job =>
                vec![hint("↑↓", "Move", 2), hint("alt+enter", "Newline", 1), hint("enter", "Save", 0), hint("esc", "Back", 0)],
            Page::Roles(roles) if roles.form.is_some() =>
                vec![hint("↑↓", "Field", 1), hint("←→", "Change", 1), hint("enter", "Save", 0), hint("esc", "Back", 0)],
            Page::Roles(roles) if roles.name.is_some() => vec![hint("enter", "Save", 0), hint("esc", "Back", 0)],
            Page::Roles(_) if solo => vec![hint("enter", "Change", 0), hint("↑↓", "Move", 1), hint("esc", "Back", 0)],
            Page::Roles(roles) => {
                let mut keys = vec![hint("enter", "Change", 0), hint("s", "Save as a preset", 1), hint("↑↓", "Move", 2), hint("esc", "Back", 0)];
                let rows = self.roles();
                if let Some(row) = roles.sel.now(&crew_roles::names(&rows)).map(|at| &rows[at]).filter(|row| row.name != COORDINATOR) {
                    keys.insert(1, hint("x", if row.wanted().1 { "Turn off" } else { "Turn on" }, 0));
                }
                keys
            }
            Page::Later(_) if self.view.goal.is_none() && self.view.timers.is_empty() => vec![hint("esc", "Back", 0)],
            Page::Later(_) => vec![hint("x", "Remove", 0), hint("↑↓", "Move", 1), hint("esc", "Back", 0)],
            Page::Context(_) => vec![hint("enter", "Make room now", 0), hint("↑↓", "Move", 1), hint("esc", "Back", 0)],
            Page::Detail(None, _) => vec![hint("↑↓", "Scroll", 1), hint("esc", "Back", 0)],
            Page::Detail(item, top) => {
                let mut keys = vec![hint("↑↓", "Scroll", 1), hint("c", "Changes", 0), hint("esc", "Back", 0)];
                if top.is_some_and(|top| top < self.end()) && item.is_some_and(|item| crew_detail::grows(&self.view, item)) { keys.insert(1, hint("end", "Newest", 1)); }
                if !self.long.is_empty() { keys.insert(1, hint("t", if self.all_thoughts() { "Fold thinking" } else { "Unfold thinking" }, 1)); }
                keys
            }
            Page::Changes(changes, _) => match &changes.diff {
                Some(_) => vec![hint("o", "Show in folder", 0), hint("↑↓", "Scroll", 1), hint("esc", "Back", 0)],
                None if changes.is_empty() => vec![hint("esc", "Back", 0)],
                None => vec![hint("enter", "Diff", 0), hint("o", "Show in folder", 0), hint("↑↓", "Move", 1), hint("esc", "Back", 0)],
            },
            Page::Talk if self.picking() =>
                vec![hint("enter", "Choose", 0), hint("↑↓", "Select", 1), hint("esc", "Back", 0)],
            Page::Talk if self.slash_visible() =>
                vec![hint("enter", "Run", 0), hint("tab", "Complete", 0), hint("↑↓", "Select", 1), hint("esc", "Close", 0)],
            Page::Talk if self.confirms() =>
                vec![hint("enter", "Turn bypass on", 0), hint("shift+tab", "Next mode", 1), hint("esc", "Leave it", 0)],
            Page::Talk if self.refusal_gone() => vec![hint("tab", "Make it a message", 0), hint("esc", "Drop it", 0)],
            Page::Talk if self.refusing.is_some() => vec![hint("enter", "Refuse", 0), hint("esc", "Back", 0)],
            Page::Talk if self.selected.is_some() => {
                let enter = match self.selected.and_then(|item| self.unfolds(item)) {
                    Some(true) => "Fold",
                    Some(false) => "Open",
                    None => "Details",
                };
                let mut keys = vec![hint("enter", enter, 0), hint("c", "Changes", 0), hint("↑↓", "Select", 1), hint("esc", "Back", 0)];
                match self.selected {
                    Some(Item::Open(_)) => keys.insert(0, hint("x", "Dismiss", 0)),
                    Some(Item::Task(at)) if self.stoppable(at).is_some() => keys.insert(0, hint("x", "Stop it", 0)),
                    Some(Item::Next(_)) => {
                        keys.retain(|(key, ..)| key != "c");
                        keys.splice(0..0, [hint("a", "Add to the work", 0), hint("x", "Cancel", 0)]);
                        keys.insert(3, hint("shift+↑↓", "Order", 1));
                    }
                    _ => {}
                }
                keys
            }
            Page::Talk => {
                let enter = match (self.input.text().is_empty(), self.rests(), self.asks().is_some()) {
                    (false, ..) => "Send",
                    (_, true, _) => "Go on",
                    (_, _, true) => "Whole question",
                    _ if crew_next::is_held(&self.view) => "Start next",
                    _ => "Open",
                };
                vec![hint("enter", enter, 0), hint("/", "Commands", 1), hint("@", "Skill, file", 2), hint("ctrl+v", "Image", 5), hint("↑", "Select", 3), hint("shift+tab", "Mode", 4), hint(detach, list, 0)]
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

    /// Opens a crew: in herdr and in herdr-app in a tab of its own, else here.
    pub(super) fn open_crew(&mut self, session: &str) {
        if !self.may_show(session) { return self.error(CREWS_OFF); }
        if self.herdr.is_none() && self.herdr_app.is_none() { return self.show_crew(session, false); }
        let (frag, row) = match crate::launch::frag_exe().and_then(|frag| Ok((frag, self.ctx.store.session(session)?))) {
            Ok(found) => found,
            Err(e) => return self.error(format!("{e:#}")),
        };
        if self.herdr.is_none() {
            let what = format!("the {}", self.called(&row.id));
            return self.show_in_tab(crate::herdr_app::View::crew(&row.id, &row.cwd), what, HerdrNews::CrewHere(row.id));
        }
        self.info("opening a herdr tab…");
        self.call_herdr(move |herdr| {
            let shown = herdr.show_crew(Path::new(&frag), &row.id, &row.cwd, &row.title);
            HerdrNews::Crew(row.id, shown)
        });
    }

    /// Whether the window of this session may show: Solo's does also while crews are off.
    fn may_show(&mut self, session: &str) -> bool { self.crews_on() || db::is_solo(&self.ctx.store.conn, session).unwrap_or(false) }

    /// Shows a crew in this window.
    pub(super) fn show_crew(&mut self, session: &str, alone: bool) {
        if !self.may_show(session) { return self.error(CREWS_OFF); }
        let shown = self.hosts.as_deref().and_then(|dir| hosts::show(dir, session).ok());
        let store = &self.ctx.store;
        let opened = View::open(store, session).and_then(|view| {
            let project = db::load(&store.conn, session)?.recorder.project().to_owned();
            let mut window = CrewWindow {
                session: session.to_owned(), alone, input: Input::whole(), view, closed: crate::fs_safe::closed_places(&self.ctx.paths, &project), project, runs: false, page: Page::Talk, selected: None, top: None,
                items: Vec::new(), rows: 0, height: 0, card: Default::default(), bypass: Default::default(), rows_made: Default::default(), unfolded: BTreeSet::new(), notes: BTreeSet::new(), points: BTreeSet::new(), thoughts: BTreeSet::new(), long: Vec::new(), folded: None, refusing: None, literal: false, mode: None, mode_picker: None, picker: None, specs: Vec::new(), naming: false, slash: None, names: None, images: BTreeMap::new(), texts: BTreeMap::new(), names_gen: 0,
                post: Post::default(), branch: None, branch_asked: None, looked: Instant::now(), seen: None, reported: Default::default(), _shown: shown,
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
                // Only its process sends what comes later.
                let waits = !window.runs && !window.view.timers.is_empty() && !matches!(window.view.state, State::Paused | State::Done);
                self.screen = Screen::Crew(Box::new(window));
                self.ask_branch();
                self.report_crew();
                if waits { self.send_crew(None); }
            }
            Err(e) => self.error(format!("{e:#}")),
        }
    }

    /// Keeps what the window has not sent, and what the crew has not done, for the next window.
    fn put_away(&mut self) {
        let Screen::Crew(window) = &mut self.screen else { return };
        let text = if matches!(window.page, Page::Aside(_)) { "" } else { window.input.text() };
        let line = (!text.is_empty()).then(|| Draft { text: text.to_owned(), refuses: window.refusing, literal: window.literal, images: window.images.clone(), texts: window.texts.clone() });
        let post = Post { line, left: true, ..std::mem::take(&mut window.post) };
        self.crew_calls.posts.insert(window.session.clone(), post);
    }

    /// frag closes: a text that was not sent is gone, and its images with it.
    pub(super) fn drop_unsent_images(&mut self) {
        self.put_away();
        for (session, post) in &mut self.crew_calls.posts {
            let drafts = post.line.take().into_iter().chain(std::mem::take(&mut post.kept));
            images::drop_unused(&self.ctx.store.conn, session, drafts.flat_map(|draft| draft.images.into_values()));
        }
    }

    fn leave_crew(&mut self) {
        let Screen::Crew(window) = &mut self.screen else { return };
        if window.alone {
            let still = if window.view.def.solo { super::app::STILL_SENDING } else { super::app::STILL_REACHING };
            if self.crew_calls.under_way == 0 { self.quit = true; } else { self.info(still); }
            return;
        }
        let solo = window.view.def.solo;
        self.put_away();
        self.screen = Screen::List;
        self.call_herdr(move |herdr| {
            let _ = herdr.release_crew(solo, now_ms());
            HerdrNews::Told
        });
        self.reload();
    }

    pub(super) fn new_crew(&mut self, new: NewCrew) {
        if !self.crews_on() && new.solo.is_none() { return self.no_crew(new.form, CREWS_OFF.into()); }
        // The agents are those the dialog has shown.
        let crew = || new.form.as_ref().map_or_else(|| self.here().crew(&self.ctx.cfg, &new.name), |form| form.here.crew(&self.ctx.cfg, &new.name));
        let def = match new.solo.clone().map_or_else(|| crew().map(|(def, _)| def), Ok) {
            Ok(def) => CrewDef { mode: new.mode, ..def },
            Err(e) => return self.no_crew(new.form, format!("{e:#}")),
        };
        self.info(if def.solo { "starting the session…" } else { "making the crew…" });
        let (paths, cfg) = (self.ctx.paths.clone(), self.ctx.cfg.clone());
        self.crew_calls.under_way += 1;
        self.crew_thread(move || {
            let made = Store::open(&paths.db).and_then(|store| {
                // The Coordinator goes on with the newest native session.
                if new.session.is_some() { let _ = ingest::run(&store, &paths, &cfg, false); }
                Runner::create_with_privacy(store, &paths, def, &new.name, new.session.as_deref(), &new.cwd, new.private)
            });
            CrewNews::Made(made.map(|runner| runner.session().to_owned()), new)
        });
    }

    /// Lets the session of a crew go on as Solo, or that of Solo as a crew, then opens it. It takes this only while it rests,
    /// and says why when not.
    pub(super) fn turn_session(&mut self, form: Box<OpenForm>, session: String, def: CrewDef, name: String, message: Option<Command>) {
        self.info("reaching the session…");
        let (paths, dir, start) = (self.ctx.paths.clone(), self.hosts.clone(), self.crew_calls.start.clone());
        self.crew_calls.under_way += 1;
        self.crew_thread(move || {
            let done = Store::open(&paths.db).and_then(|store| {
                let dir = dir.as_deref().context("there is no folder for background agents")?;
                let crews = Crews::with_spawn(&store, &paths, dir, Box::new(|args| start(&paths, dir, args)));
                cli::taken(&store, &crews, &session, &Command::Become { name, def: Box::new(def) })
            });
            CrewNews::Turned { session, form, message, done }
        });
    }

    /// No crew could be made. What the user wrote is in its dialog.
    fn no_crew(&mut self, form: Option<Box<OpenForm>>, why: String) {
        self.error(why.clone());
        if let Some(form) = form { self.bring_back(form, why); }
    }

    /// Shows the open dialog again with what was typed, once nothing else is open.
    pub(super) fn bring_back(&mut self, mut form: Box<OpenForm>, why: String) {
        form.comes_back(why);
        self.crew_calls.unmade.push_back(form);
        self.reopen_unmade();
    }

    fn reopen_unmade(&mut self) {
        if !matches!(self.screen, Screen::List | Screen::Detail(_)) || self.dialog.is_some() || self.search.is_some() || self.pending.is_some() { return; }
        if let Some(form) = self.crew_calls.unmade.pop_front() { self.dialog = Some(Dialog::Open(form)); }
    }

    /// Gives a crew its first or next message from outside its window, and shows it.
    pub(super) fn tell_crew(&mut self, session: String, command: Command) {
        if self.herdr.is_none() && self.herdr_app.is_none() {
            self.show_crew(&session, false);
            // Its window may not have opened: never to the one that is there instead.
            self.post(&session).queue.push_back(Outgoing { command: Some(command), typed: None, lost: None });
            return self.pump_crew(session);
        }
        self.info(format!("reaching the {}…", self.called(&session)));
        self.reach_crew(session, true, Outgoing { command: Some(command), typed: None, lost: None });
    }

    fn reach_crew(&mut self, session: String, open: bool, out: Outgoing) {
        self.crew_calls.under_way += 1;
        let (paths, dir, start) = (self.ctx.paths.clone(), self.hosts.clone(), self.crew_calls.start.clone());
        self.crew_thread(move || {
            let sent = reach(&paths, dir.as_deref(), &start, &session, &out);
            CrewNews::Told { session, open, command: out.command, typed: out.typed, sent }
        });
    }

    /// Sends a command from the window, behind those before it. None: only its process is needed.
    fn send_crew(&mut self, command: Option<Command>) { self.send_typed(command, None); }

    /// `typed`: the line it comes from, which stands there again if the crew does not do it.
    fn send_typed(&mut self, command: Option<Command>, typed: Option<String>) {
        let Screen::Crew(window) = &mut self.screen else { return };
        window.post.queue.push_back(Outgoing { command, typed, lost: None });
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
        if matches!(news, CrewNews::Made(..) | CrewNews::Turned { .. } | CrewNews::Told { .. }) { self.crew_calls.under_way -= 1; }
        match news {
            CrewNews::Turned { form, done: Err(e), .. } => self.no_crew(Some(form), format!("{e:#}")),
            CrewNews::Turned { session, message, .. } => {
                self.msg = None;
                self.poll_running();
                self.refresh_behind();
                match message {
                    None => self.open_crew(&session),
                    Some(command) => self.tell_crew(session, command),
                }
            }
            CrewNews::Made(Err(e), new) => self.no_crew(new.form, format!("{e:#}")),
            CrewNews::Made(Ok(session), NewCrew { command, .. }) => {
                self.msg = None;
                self.refresh_behind();
                self.bring_in_sight(&session);
                match command {
                    None => self.open_crew(&session),
                    Some(command) => self.tell_crew(session, command),
                }
            }
            CrewNews::Branch(session, branch) => {
                if let Screen::Crew(window) = &mut self.screen && window.session == session { window.branch = branch; }
            }
            CrewNews::Named(session, epoch, skills) => if let Some(names) = self.names_of(&session, epoch) { names.skills(skills) },
            CrewNews::Folder(session, epoch, listing) => if let Some(names) = self.names_of(&session, epoch) { names.listed(listing) },
            CrewNews::Pasted(session, btw, pasted) => self.pasted(&session, btw, pasted),
            CrewNews::Shown(path, shown) => match shown {
                Ok(Shown::File) => self.info("shown in the file manager"),
                Ok(Shown::Folder(folder)) => self.info(format!("the file is gone: opened {}", home_rel(&self.ctx.paths, &folder.to_string_lossy()))),
                Ok(Shown::NoDesktop) => self.mouse.clipboard.copy_saying(path.to_string_lossy().into_owned(), "no desktop here: path copied"),
                Err(e) => self.error(format!("{e:#}")),
            },
            CrewNews::Titled { session, before, made } => {
                if let Screen::Crew(window) = &mut self.screen && window.session == session { window.naming = false; }
                match made {
                    // The user was faster.
                    Ok(_) if self.ctx.store.is_named(&session).unwrap_or(false) && self.ctx.store.session(&session).is_ok_and(|row| row.title != before) => {}
                    Ok(title) => self.rename_crew(&session, &title),
                    Err(e) => self.error(format!("the session keeps its name: {e:#}. /rename TEXT names it")),
                }
            }
            CrewNews::Told { session, open, command, typed, sent } => {
                let here = matches!(&self.screen, Screen::Crew(window) if window.session == session);
                let post = self.post(&session);
                if !open { post.under_way = None; }
                match sent {
                    Ok(id) => {
                        post.sent.extend(id.zip(command).map(|(id, command)| Sent { id, command, typed }));
                        if open && !here { self.open_crew(&session); }
                    }
                    // The user did not ask for it, and is elsewhere.
                    Err(_) if !here && command == Some(Command::Wake) => {}
                    Err(e) => {
                        post.give_back(command, typed);
                        if here { self.error(format!("{e:#}")); } else { self.crew_failed(&session, format!("not sent: {e:#}")); }
                    }
                }
                if let Screen::Crew(window) = &mut self.screen { window.offer(); }
                self.pump_crew(session);
            }
        }
    }

    /// Shows a file in the file manager. The programs that are asked can take their time.
    pub(super) fn show_file(&mut self, path: PathBuf) {
        let reveal = self.crew_calls.reveal.clone();
        self.crew_thread(move || { let shown = reveal(&path); CrewNews::Shown(path, shown) });
    }

    /// Looks what became of the commands whose window was left. One that waits is left alone: the user may have
    /// stopped the crew meanwhile.
    fn look_after_posts(&mut self) {
        if self.crew_calls.looked.elapsed() < LOOK { return; }
        self.crew_calls.looked = Instant::now();
        let mut failed = Vec::new();
        for (session, post) in &mut self.crew_calls.posts {
            for sent in std::mem::take(&mut post.sent) {
                let why = match db::fate(&self.ctx.store.conn, sent.id) {
                    Ok(Fate::Applied) => continue,
                    Ok(Fate::UnknownOutcome) => UNKNOWN.into(),
                    Ok(Fate::Refused(why)) => why,
                    Ok(Fate::Cancelled) => cli::not_done(self.solos.contains(session)).into(),
                    Ok(Fate::Waits | Fate::Taken) | Err(_) => { post.sent.push(sent); continue; }
                };
                if sent.command == Command::Wake { continue; }
                post.give_back(Some(sent.command), sent.typed);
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
        self.set_waiting_specs();
        let Screen::Crew(window) = &mut self.screen else { return };
        if let Page::Changes(changes, _) = &mut window.page { changes.poll(); }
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
            if let Page::Aside(aside) = &mut window.page {
                aside.refresh(store, &self.ctx.paths, &window.session, new)?;
            }
            again = new;
            window.post.sent.iter().map(|sent| db::fate(&store.conn, sent.id)).collect::<Result<Vec<_>>>()
        });
        let left = fates.is_ok() && std::mem::take(&mut window.post.left);
        let mut fail = |text: String| failed = Some(Msg { text, err: true });
        match fates {
            Err(e) => fail(format!("{e:#}")),
            Ok(fates) => for (fate, Sent { id, command, typed }) in fates.into_iter().zip(std::mem::take(&mut window.post.sent)) {
                let why = match fate {
                    Fate::Applied => continue,
                    Fate::Waits | Fate::Taken | Fate::UnknownOutcome | Fate::Cancelled if command == Command::Wake && !window.runs => continue,
                    Fate::Waits if !window.runs && left && db::cancel(&store.conn, id).unwrap_or(false) => cli::not_done(window.view.def.solo).into(),
                    Fate::Waits if !window.runs => {
                        window.post.queue.push_back(Outgoing { command: Some(command), typed, lost: Some(id) });
                        continue;
                    }
                    Fate::Taken if !window.runs => UNKNOWN.into(),
                    Fate::Waits | Fate::Taken => {
                        window.post.sent.push(Sent { id, command, typed });
                        continue;
                    }
                    Fate::UnknownOutcome => UNKNOWN.into(),
                    Fate::Refused(why) => why,
                    Fate::Cancelled => cli::not_done(window.view.def.solo).into(),
                };
                window.post.give_back(Some(command), typed);
                fail(why);
            },
        }
        window.offer();
        // An immediately typed /btw must not start a resting Coordinator just to discover commands.
        let wake = window.slash_visible() && window.can_wake()
            && window.slash.as_ref().and_then(|s| s.wake).is_some_and(|at| at.elapsed() >= LOOK)
            && (window.input.text() == "/" || !"/btw".starts_with(window.input.text()));
        if wake && let Some(slash) = &mut window.slash { slash.wake = None; }
        let session = window.session.clone();
        if failed.is_some() { self.msg = failed; }
        if wake { self.send_crew(Some(Command::Wake)); } else { self.pump_crew(session); }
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
        let (word, state, title) = (window.word(), window.does(), window.view.title.clone());
        if self.herdr.is_none() || window.reported.0 == word && window.reported.1 == title { return; }
        let (_, before) = std::mem::replace(&mut window.reported, (word, title.clone()));
        let (session, seq, solo) = (window.session.clone(), now_ms(), window.view.def.solo);
        self.call_herdr(move |herdr| {
            let _ = herdr.report_crew(&session, solo, &title, state, word, seq);
            if !before.is_empty() && before != title { let _ = herdr.rename_own_tab(&before, &title); }
            HerdrNews::Told
        });
    }

    /// The title of the crew shown here, and what it does.
    pub(super) fn crew_shown(&self) -> Option<(String, crate::host::RunState)> {
        let Screen::Crew(window) = &self.screen else { return None };
        Some((window.view.title.clone(), window.does()))
    }

    /// Whether the keys go into the line of a message, where a paste may come as keys.
    pub(super) fn takes_text(&self) -> bool {
        self.dialog.is_none() && matches!(&self.screen, Screen::Crew(window) if window.writing() && !window.picking())
    }

    /// Whether one key can answer a question now.
    pub(super) fn asks(&self) -> bool {
        self.dialog.is_none() && matches!(&self.screen, Screen::Crew(window) if window.confirms()
            || window.card.id().is_some() && window.refusing.is_none() && window.mode.is_none() && window.input.text().is_empty())
    }

    /// The screen shows something else: no card is in sight.
    pub(super) fn hide_card(&mut self) {
        if let Screen::Crew(window) = &mut self.screen {
            window.shows(None);
            window.bypass.shows(None);
        }
    }

    pub(super) fn crew_paste(&mut self, text: &str) {
        let Screen::Crew(window) = &mut self.screen else { return };
        if let Page::Roles(Roles { form: Some(form), .. }) = &mut window.page && form.field == Field::Job { return form.paste(text); }
        if let Page::Roles(Roles { name: Some(name), .. }) = &mut window.page { _ = name.input.paste(text); return; }
        // The line is not in sight in another view.
        if !window.writing() { return; }
        // A terminal pastes nothing when the clipboard holds an image.
        if text.is_empty() { return self.paste_clipboard(); }
        window.paste(text);
        self.sync_line();
    }

    fn paste_clipboard(&mut self) {
        let Screen::Crew(window) = &self.screen else { return };
        let btw = matches!(window.page, Page::Aside(_));
        let (session, paths, read) = (window.session.clone(), self.ctx.paths.clone(), self.crew_calls.clipboard.clone());
        self.crew_thread(move || {
            let pasted = read().and_then(|clip| Ok(match clip {
                Clip::Image(_) if btw => anyhow::bail!("btw takes text only"),
                Clip::Image(bytes) => Pasted::Image(images::put(&paths, &session, &bytes)?),
                Clip::Text(text) => Pasted::Text(text),
            }));
            CrewNews::Pasted(session, btw, pasted)
        });
    }

    fn pasted(&mut self, session: &str, btw: bool, pasted: Result<Pasted>) {
        let window = match &mut self.screen {
            Screen::Crew(window) if window.session == session && window.writing() && matches!(window.page, Page::Aside(_)) == btw => window,
            // Nobody sees the line any more. A copy without its message is of no use.
            _ => { if let Ok(Pasted::Image(path)) = pasted { let _ = std::fs::remove_file(path); } return; }
        };
        let refused = match pasted {
            Ok(Pasted::Text(text)) => { window.paste(&text); None }
            Ok(Pasted::Image(path)) => {
                let why = if window.refusing.is_some() { Some("a reason has no image".to_owned()) }
                    else if window.attached(window.input.text()).len() >= images::MAX_IMAGES { Some(format!("a message has at most {} images", images::MAX_IMAGES)) }
                    else { None };
                if why.is_some() {
                    let _ = std::fs::remove_file(path);
                } else {
                    let n = window.next_image();
                    window.images.insert(n, path);
                    window.no_bypass();
                    window.selected = None;
                    window.leave_mark(false);
                    window.input.paste(&format!("{} ", images::mark(n)));
                }
                why
            }
            Err(e) => Some(format!("{e:#}")),
        };
        if let Some(why) = refused { self.error(why); }
        self.sync_line();
    }

    /// The line or its cursor has changed.
    pub(super) fn sync_line(&mut self) {
        self.sync_slash();
        self.sync_names();
    }

    fn names_of(&mut self, session: &str, epoch: u64) -> Option<&mut Names> {
        let Screen::Crew(window) = &mut self.screen else { return None };
        window.names.as_mut().filter(|names| window.session == session && names.epoch == epoch)
    }

    fn sync_names(&mut self) {
        let Screen::Crew(window) = &mut self.screen else { return };
        let word = if window.refusing.is_some() { None } else { mentions::at_cursor(window.input.before_cursor()) };
        let Some(word) = word else { window.names = None; return };
        let new = !window.names.as_ref().is_some_and(|names| names.is_for(&word));
        if new {
            window.names_gen += 1;
            window.names = Some(Names::new(window.names_gen, word.clone()));
        }
        let btw = matches!(window.page, Page::Aside(_));
        let live = if btw { Some(Skills::from_protocol(vec![])) } else { window.live_names() };
        let Some(names) = &mut window.names else { return };
        let (epoch, folder) = (names.epoch, names.typed(word, live));
        let (session, cwd) = (window.session.clone(), PathBuf::from(&window.view.cwd));
        let agent = window.view.def.roles.get(COORDINATOR).map_or(crate::model::AgentKind::Claude, |role| role.agent);
        if new && btw { names.skills(Skills::from_folders(vec![], None)); }
        if new && !btw {
            let (paths, session, cwd) = (self.ctx.paths.clone(), session.clone(), cwd.clone());
            self.crew_thread(move || CrewNews::Named(session, epoch, commands::discover_skills(&paths, agent, &cwd)));
        }
        if let Some(folder) = folder {
            let home = self.ctx.paths.home.clone();
            self.crew_thread(move || CrewNews::Folder(session, epoch, mentions::list(&folder, &cwd, &home)));
        }
    }

    /// Puts the marked entry in the place of the `@` word.
    fn take_name(&mut self, into: bool) {
        let Screen::Crew(window) = &mut self.screen else { return };
        let Some((start, text)) = window.names.as_ref().and_then(|names| names.take(into)) else { return };
        if !window.input.before_cursor().get(start..).is_some_and(|word| word.starts_with('@')) { return self.sync_line(); }
        window.input.replace(start..window.input.before_cursor().len(), &text);
        self.sync_line();
    }

    fn sync_slash(&mut self) {
        let Screen::Crew(window) = &mut self.screen else { return };
        if matches!(window.page, Page::Aside(_)) { return; }
        if window.input.text().is_empty() { window.literal = false; }
        if window.refusing.is_some() || window.literal || !window.input.text().starts_with('/') {
            window.slash = None;
            return;
        }
        let wake = window.can_wake().then(Instant::now);
        match &mut window.slash {
            Some(slash) => slash.chosen = None,
            slash => {
                *slash = Some(SlashPopup { wake, dismissed: false, chosen: None });
            }
        }
    }

    fn run_slash_line(&mut self, text: String) {
        let Screen::Crew(window) = &mut self.screen else { return };
        let attached = window.attached(&text);
        if !attached.is_empty() && !text.starts_with("/next ") { return self.error("a command takes no image: send it with a message".to_owned()); }
        let whole = window.whole(&text);
        match commands::resolve_in(window.view.def.solo, &whole, window.live()) {
            Ok(Resolved::Spec { effort, of, value }) => {
                window.clear_line();
                match value {
                    Some(value) => self.set_spec(Picker { effort, of, at: None }, value, Some(whole)),
                    None => {
                        window.picker = Some(Picker { effort, of, at: None });
                        self.live.retry_models();
                    }
                }
            }
            Ok(Resolved::Btw(args)) => self.open_aside(&args),
            Ok(Resolved::Window(WindowCommand::Mode)) => {
                window.clear_line();
                let at = Mode::ALL.iter().position(|mode| *mode == window.current_mode()).unwrap_or(0);
                window.mode_picker = Some(at);
            }
            Ok(Resolved::Window(WindowCommand::Roles)) => {
                window.clear_line();
                window.page = Page::Roles(Roles::default());
            }
            Ok(Resolved::Window(WindowCommand::Context)) => {
                window.clear_line();
                window.page = Page::Context(Contexts::default());
            }
            Ok(Resolved::Window(WindowCommand::Later)) => {
                window.clear_line();
                window.page = Page::Later(Later::default());
            }
            Ok(Resolved::Window(WindowCommand::Usage)) => {
                window.clear_line();
                self.dialog = Some(Dialog::Usage(Box::new(UsageForm::new(&self.ctx))));
            }
            Ok(Resolved::Window(WindowCommand::Changes)) => {
                window.clear_line();
                self.show_changes();
            }
            Ok(Resolved::Rename(title)) => {
                window.clear_line();
                let session = window.session.clone();
                match title {
                    Some(title) => self.rename_crew(&session, &title),
                    None => self.name_crew(),
                }
            }
            Ok(Resolved::Runner(Command::Mode(Mode::Bypass))) => {
                window.clear_line();
                window.ask_bypass();
            }
            Ok(Resolved::Runner(mut command)) => {
                if let Command::Next { images, numbers, .. } = &mut command {
                    let left = window.left_images(&attached);
                    images::drop_unused(&self.ctx.store.conn, &window.session, left);
                    (*numbers, *images) = attached.into_iter().unzip();
                }
                window.clear_line();
                window.top = None;
                self.send_typed(Some(command), Some(whole));
            }
            Err(error) => self.error(format!("{error:#}")),
        }
    }

    /// Changes the model or the effort of an agent of Solo. Without a live list the word is taken as typed.
    fn set_spec(&mut self, picker: Picker, value: String, typed: Option<String>) {
        let Screen::Crew(window) = &mut self.screen else { return };
        let Some(row) = window.picked(picker) else {
            let who = picker.of.map_or("the agent", AgentKind::name);
            return self.error(format!("{who} does not help in this session"));
        };
        let mut role: RoleDef = row.wanted().0.clone();
        let value = if value.eq_ignore_ascii_case("default") { String::new() } else { value };
        let catalog = self.live.models(role.agent);
        // Nobody asks an agent that is turned off for its list.
        if matches!(catalog, live::State::Loading) && self.ctx.cfg.agent_enabled(role.agent) {
            window.specs.push((picker, value, typed));
            let who = crew_roles::wanted(&window.view, &window.roles()).title(&row.name);
            return self.info(format!("{who}: loading the models…"));
        }
        let models = if let live::State::Ready(models, _) = catalog { models.as_slice() } else { &[] };
        let named = |ids: Vec<String>| ids.into_iter().map(|id| if id.is_empty() { "default".into() } else { id }).collect::<Vec<_>>().join(", ");
        if picker.effort {
            // A model the list does not know has efforts nobody can tell.
            let known = models.iter().any(|known| if role.model.is_empty() { known.default } else { known.id == role.model });
            let efforts = role_form::efforts(models, &role.model);
            if known && value != role.effort && !efforts.contains(&value) { return self.error(format!("no effort '{value}' here: {}", named(efforts))); }
            role.effort = value;
        } else if value != role.model {
            let found = models.iter().find(|known| known.id == value || short_model(&known.resolved) == value);
            if found.is_none() && !value.is_empty() && !models.is_empty() {
                return self.error(format!("no model '{value}' here: {}", named(models.iter().map(|known| known.id.clone()).collect())));
            }
            // The agent's default that is followed stays followed.
            let followed = role.model.is_empty() && found.is_some_and(|known| known.default);
            if !followed { role.model = found.map_or(value, |known| known.id.clone()); }
            if !models.is_empty() && !role_form::efforts(models, &role.model).contains(&role.effort) { role.effort.clear(); }
        }
        let (model, effort) = shown_spec(catalog, &role.model, &role.effort);
        let shown = if picker.effort { if role.effort.is_empty() { "default".into() } else { effort } }
            else if role.model.is_empty() && models.is_empty() { "default".into() } else { model };
        let who = crew_roles::wanted(&window.view, &window.roles()).title(&row.name);
        let note = if row.works() { format!("{who}: {shown} from the next turn") } else { format!("{who}: {shown}") };
        if role != *row.wanted().0 { self.send_typed(Some(Command::SetRole { name: row.name.clone(), role: Some(role) }), typed); }
        self.info(note);
    }

    /// Does what waited for the list of an agent, in the order it was typed.
    fn set_waiting_specs(&mut self) {
        let Screen::Crew(window) = &mut self.screen else { return };
        if window.specs.is_empty() { return; }
        let (wait, ready): (Vec<_>, Vec<_>) = std::mem::take(&mut window.specs).into_iter().partition(|(picker, ..)|
            window.picked(*picker).map(|row| row.wanted().0.agent).is_some_and(|agent| self.ctx.cfg.agent_enabled(agent) && matches!(self.live.models(agent), live::State::Loading)));
        window.specs = wait;
        for (picker, value, typed) in ready { self.set_spec(picker, value, typed); }
    }

    fn rename_crew(&mut self, session: &str, title: &str) {
        match self.ctx.store.rename_session(session, title) {
            Ok(title) => {
                if let Screen::Crew(window) = &mut self.screen && window.session == session { window.view.title.clone_from(&title); }
                self.refresh_behind();
                self.info(format!("the session is now: {}", crate::cli::plain(&title)));
                self.report_crew();
            }
            Err(e) => self.error(format!("{e:#}")),
        }
    }

    /// Lets a model name the session by what was talked about.
    fn name_crew(&mut self) {
        let Screen::Crew(window) = &mut self.screen else { return };
        if window.naming { return; }
        let Some(digest) = title::digest(&window.view.turns) else { return self.error("nothing to name the session by yet: /rename TEXT") };
        window.naming = true;
        let (session, before) = (window.session.clone(), window.view.title.clone());
        let (paths, cfg) = (self.ctx.paths.clone(), self.ctx.cfg.clone());
        self.info("naming the session…");
        self.crew_thread(move || CrewNews::Titled { session, before, made: title::make(&paths, &cfg, &digest) });
    }

    /// A click only chooses: enter runs it.
    pub(super) fn click_slash(&mut self, name: String) {
        let Screen::Crew(window) = &mut self.screen else { return };
        if window.names_visible() {
            if let Some(names) = &mut window.names { names.choose(name); }
        } else if let Some(picker) = window.picker {
            let Ok((choices, _)) = window.choices(picker, &self.live) else { return };
            let at = choices.iter().position(|(value, _)| shown_choice(value) == name);
            window.picker = Some(Picker { at: at.or(picker.at), ..picker });
        } else if let Some(slash) = &mut window.slash {
            slash.chosen = Some(name);
        }
    }

    // ---------- keys ----------

    pub(super) fn crew_key(&mut self, k: KeyEvent) {
        let Screen::Crew(window) = &mut self.screen else { return };
        if leaves(&self.ctx.cfg.keys.detach, k) { return self.leave_crew(); }
        if let KeyCode::Char(c @ '1'..='3') = k.code && k.modifiers.is_empty() && matches!(window.page, Page::Talk | Page::Detail(None, _))
            && window.input.text().is_empty() && let Some(id) = window.card.id() && let Some(said) = window.answer(id, c, self.press)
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
            Page::Aside(_) => self.aside_key(k),
            &Page::Detail(item, _) => match k.code {
                KeyCode::Esc => window.page = Page::Talk,
                KeyCode::Up | KeyCode::Down => window.scroll(k.code == KeyCode::Down, 1),
                KeyCode::Home => window.page = Page::Detail(item, Some(0)),
                KeyCode::End => window.page = Page::Detail(item, None),
                KeyCode::Char('c') if k.modifiers.is_empty() => self.show_changes(),
                KeyCode::Char('t') if k.modifiers.is_empty() => window.turn_thoughts(),
                _ => {}
            },
            Page::Roles(_) => self.roles_key(k),
            Page::Context(_) => self.context_key(k),
            Page::Later(later) => match k.code {
                KeyCode::Esc => window.page = Page::Talk,
                KeyCode::Up | KeyCode::Down => window.scroll(k.code == KeyCode::Down, 1),
                // Not twice while the crew has not done it yet.
                KeyCode::Char('x') if k.modifiers.is_empty() => if let Some(command) = later.remove(&window.view).filter(|command| !window.post.pending().any(|sent| sent == command)) {
                    self.send_crew(Some(command));
                },
                _ => {}
            },
            Page::Changes(..) => self.changes_key(k),
        }
    }

    fn context_key(&mut self, k: KeyEvent) {
        let Screen::Crew(window) = &mut self.screen else { return };
        let Page::Context(context) = &window.page else { return };
        match k.code {
            KeyCode::Esc => window.page = Page::Talk,
            KeyCode::Up | KeyCode::Down => window.scroll(k.code == KeyCode::Down, 1),
            KeyCode::Enter => {
                let mut names = crew_context::names(&window.view);
                if let Some(at) = context.sel.now(&names) { self.send_crew(Some(Command::MakeRoom { role: names.swap_remove(at) })); }
            }
            _ => {}
        }
    }

    fn roles_key(&mut self, k: KeyEvent) {
        let Screen::Crew(window) = &mut self.screen else { return };
        let rows = window.roles();
        let solo = window.view.def.solo;
        let Page::Roles(roles) = &mut window.page else { return };
        // Another window turned the session into a crew or into Solo: the form is about something else.
        // The same when it gave Solo another agent.
        let lead = |def: &CrewDef| def.roles.get(COORDINATOR).map(|role| role.agent);
        let now = lead(&crew_roles::wanted(&window.view, &rows));
        if roles.form.as_ref().is_some_and(|form| form.solo.is_some() != solo || form.solo.as_ref().is_some_and(|was| lead(was) != now)) {
            roles.form = None;
            return self.error("this session changed meanwhile: look, then choose again".to_owned());
        }
        if let Some(form) = &mut roles.form {
            match k.code {
                KeyCode::Esc => roles.form = None,
                // With `alt` or `shift` it is a line break in the job.
                KeyCode::Enter if k.modifiers.is_empty() && form.solo.is_some() => {
                    let (name, role) = (form.role.clone(), form.result());
                    let Some(was) = form.solo.take() else { return };
                    roles.form = None;
                    // Another agent changes places with the one that was there: the session does that itself.
                    let def = (*was).clone().solo_with(&name, role);
                    if def != *was { self.send_crew(Some(Command::SetRole { role: def.roles.get(&name).cloned(), name })); }
                }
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
        if let Some(form) = &mut roles.name {
            match k.code {
                KeyCode::Esc => roles.name = None,
                KeyCode::Enter if form.problem().is_none() => {
                    let (name, def) = (form.input.text().to_owned(), crew_roles::wanted(&window.view, &rows));
                    roles.name = None;
                    match self.add_crew(&name, |_| Ok(def)) {
                        Ok(()) => self.info(format!("saved the preset {name}: ←→ on the Crew row of a new session chooses it")),
                        Err(error) => self.error(format!("{error:#}")),
                    }
                }
                _ => _ = form.input.key_line(k),
            }
            return;
        }
        let row = roles.sel.now(&crew_roles::names(&rows)).map(|at| &rows[at]);
        match k.code {
            KeyCode::Enter if solo => if let Some(row) = row {
                roles.form = RoleForm::solo("this session", &row.name, crew_roles::wanted(&window.view, &rows)).map(Box::new);
                self.live.retry_models();
            },
            KeyCode::Char('s' | 'x') if solo => {}
            KeyCode::Char('s') if k.modifiers.is_empty() => roles.name = Some(Box::new(NameForm::new(NewName::Preset, CrewDef::names(&self.ctx.cfg)))),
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
        if let Some(said) = window.answer(id, digit, self.press) { self.decide(id, said); }
    }

    fn decide(&mut self, id: i64, said: Answer) {
        let Screen::Crew(window) = &mut self.screen else { return };
        (window.page, window.selected, window.top) = (Page::Talk, None, None);
        match said {
            Answer::Send(command) => self.send_crew(Some(command)),
            Answer::AskWhy => {
                // A click can meet a message in the line; it comes back after the reason.
                let text = window.input.text().to_owned();
                if !text.trim().is_empty() { window.post.kept.push_front(Draft { text, refuses: None, literal: window.literal, images: window.images.clone(), texts: window.texts.clone() }); }
                window.input.clear();
                (window.slash, window.names, window.refusing, window.literal) = (None, None, Some(id), false);
            }
        }
    }

    fn talk_key(&mut self, k: KeyEvent) {
        let Screen::Crew(window) = &mut self.screen else { return };
        if k.code == KeyCode::Tab && window.refusal_gone() {
            (window.refusing, window.literal) = (None, true);
            return self.sync_line();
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
                        window.ask_bypass();
                    } else {
                        self.send_crew(Some(Command::Mode(chosen)));
                    }
                }
                _ => {}
            }
            return;
        }
        if let Some(picker) = window.picker {
            let choices = window.choices(picker, &self.live).ok();
            let at = choices.as_ref().map_or(0, |(all, now)| picker.at.unwrap_or(*now).min(all.len().saturating_sub(1)));
            match (k.code, &choices) {
                (KeyCode::Esc, _) => window.picker = None,
                (KeyCode::Up, _) => window.picker = Some(Picker { at: Some(at.saturating_sub(1)), ..picker }),
                (KeyCode::Down, Some((all, _))) => window.picker = Some(Picker { at: Some((at + 1).min(all.len().saturating_sub(1))), ..picker }),
                (KeyCode::Enter, Some((all, _))) => {
                    window.picker = None;
                    if let Some((value, _)) = all.get(at) {
                        let value = shown_choice(value).to_owned();
                        self.set_spec(picker, value, None);
                    }
                }
                _ => {}
            }
            return;
        }
        if k.code == KeyCode::Char('v') && k.modifiers == KeyModifiers::CONTROL {
            window.no_bypass();
            return self.paste_clipboard();
        }
        if k.code == KeyCode::BackTab {
            let at = Mode::ALL.iter().position(|mode| *mode == window.current_mode()).unwrap_or(0);
            match Mode::ALL[(at + 1) % Mode::ALL.len()] {
                Mode::Bypass => window.ask_bypass(),
                mode => window.mode = Some((mode, Instant::now())),
            }
            return;
        }
        if let Some((mode, _)) = window.mode {
            match k.code {
                KeyCode::Enter if mode == Mode::Bypass && k.modifiers.is_empty() => {
                    // One that was pressed before the user could read the question says nothing. One of a text is a no.
                    if self.press.alone && !window.bypass.ready(0, self.press.since.unwrap_or_else(Instant::now)) { return; }
                    window.mode = None;
                    if self.press.alone { self.send_crew(Some(Command::Mode(mode))); }
                    return;
                }
                KeyCode::Enter if mode != Mode::Bypass => {
                    window.mode = None;
                    return self.send_crew(Some(Command::Mode(mode)));
                }
                KeyCode::Esc => { window.mode = None; return; }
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
                    let menu = window.slash_menu();
                    if let Some(entry) = menu.get(window.chosen_slash(&menu).unwrap_or(0)) {
                        let space = if matches!(entry.name.as_str(), "roles" | "agent" | "changes" | "usage" | "context" | "compact" | "stop") { "" } else { " " };
                        let text = format!("/{}{space}", entry.name);
                        window.input.clear();
                        window.input.paste(&text);
                        if let Some(slash) = &mut window.slash { slash.chosen = None; }
                    }
                    return;
                }
                KeyCode::Enter if !k.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) => {
                    // A part of a name runs nothing the user did not choose, least of all /stop.
                    let menu = window.slash_menu();
                    let line = window.chosen_slash(&menu).map_or_else(|| window.input.text().to_owned(), |at| format!("/{}", menu[at].name));
                    self.run_slash_line(line);
                    return;
                }
                _ => {}
            }
        }
        let plain = !k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if window.names_visible() && let Some(names) = &mut window.names {
            match k.code {
                KeyCode::Esc => { names.dismissed = true; return; }
                KeyCode::Up | KeyCode::Down => return names.step(k.code == KeyCode::Down),
                KeyCode::Tab => return self.take_name(true),
                KeyCode::Enter if names.takes() && !k.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) => return self.take_name(false),
                _ => {}
            }
        }
        match k.code {
            KeyCode::Esc if window.refusing.is_some() => { window.refusing = None; window.input.clear(); }
            KeyCode::Esc if window.selected.is_some() => (window.selected, window.top) = (None, None),
            KeyCode::Esc => self.leave_crew(),
            KeyCode::Up | KeyCode::Down if k.modifiers.contains(KeyModifiers::SHIFT) && let Some(Item::Next(id)) = window.selected => {
                let key = if k.code == KeyCode::Up { crew_next::Key::Up } else { crew_next::Key::Down };
                self.send_crew(Some(crew_next::change(id, key)));
            }
            KeyCode::Up | KeyCode::Down => window.step(k.code == KeyCode::Down),
            KeyCode::Enter if k.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) => {
                window.leave_mark(false);
                window.input.paste("\n");
                self.sync_line();
            }
            KeyCode::Enter => self.crew_enter(),
            KeyCode::Char(key @ ('a' | 'x')) if plain && let Some(Item::Next(id)) = window.selected => {
                let tasks: Vec<i64> = window.view.queue.tasks.iter().map(|task| task.id).collect();
                let at = tasks.iter().position(|task| *task == id).unwrap_or(0);
                window.selected = tasks.get(at + 1).or_else(|| tasks.get(at.checked_sub(1)?)).map(|id| Item::Next(*id));
                self.send_crew(Some(crew_next::change(id, if key == 'a' { crew_next::Key::Add } else { crew_next::Key::Drop })));
            }
            KeyCode::Char('c') if plain && window.selected.is_some() => self.show_changes(),
            KeyCode::Char('x') if plain && let Some(Item::Open(job)) = window.selected => {
                // The next one, so that several go one after the other.
                let open: Vec<Item> = window.items.iter().map(|(item, _)| *item).filter(|item| matches!(item, Item::Open(_))).collect();
                let at = open.iter().position(|item| *item == Item::Open(job)).unwrap_or(0);
                window.selected = open.get(at + 1).or_else(|| open.get(at.checked_sub(1)?)).copied();
                self.send_crew(Some(Command::Dismiss(job)));
            }
            KeyCode::Char('x') if plain && let Some(Item::Task(at)) = window.selected => {
                window.selected = None;
                let stop = window.stoppable(at);
                if stop.is_some() { self.send_crew(stop); }
            }
            _ => {
                window.selected = None;
                window.edit(k);
                self.sync_line();
            }
        }
    }

    fn crew_enter(&mut self) {
        let Screen::Crew(window) = &mut self.screen else { return };
        if let Some(item) = window.selected { return window.open_item(item); }
        if window.refusal_gone() { return; }
        let text = window.input.text().to_owned();
        if window.refusing.is_none() && !window.literal && text.starts_with('/') {
            return self.run_slash_line(text);
        }
        let command = if let Some(id) = window.refusing.take() {
            Some(crew_card::refusal(id, window.whole(text.trim())))
        } else if !text.trim().is_empty() {
            let attached = window.attached(&text);
            let left = window.left_images(&attached);
            images::drop_unused(&self.ctx.store.conn, &window.session, left);
            let (numbers, images): (Vec<_>, Vec<_>) = attached.into_iter().unzip();
            let text = window.whole(&text);
            Some(if images.is_empty() { Command::Message(text) } else { Command::Images { text, images, numbers } })
        } else if window.rests() {
            (window.view.state == State::Paused).then_some(Command::Pause(false))
        } else if window.asks().is_some() {
            window.page = Page::Detail(None, Some(0));
            return;
        } else if crew_next::is_held(&window.view) {
            Some(Command::Queue(Queued::Go))
        } else {
            let Some(item) = window.main_item() else { return };
            // Its rows are next with the arrows. One that is unfolded already is only chosen.
            if let Some(open) = window.unfolds(item) {
                window.selected = Some(item);
                if open { return; }
            }
            window.open_item(item);
            return;
        };
        window.input.clear();
        window.literal = false;
        (window.slash, window.names) = (None, None);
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
            (KeyCode::Enter, false) => { *top = 0; changes.enter(shown) }
            (KeyCode::Char('o'), _) if k.modifiers.is_empty() => {
                if let Some(path) = changes.path() { self.show_file(path); }
                return;
            }
            _ => Ok(()),
        };
        if let Err(e) = done { self.error(format!("{e:#}")); }
    }

    /// A click on a row: the first chooses it, one on the chosen row opens it. In the conversation the first opens it, but
    /// for a task, which `x` can stop. `double`: the second of two quick ones.
    pub(super) fn click_crew(&mut self, at: usize, double: bool) {
        let Screen::Crew(window) = &mut self.screen else { return };
        let end = window.end();
        // It opens what was clicked and nothing else: an enter would mean what waits for one.
        let enter = KeyEvent::from(KeyCode::Enter);
        let rows = window.roles();
        match &mut window.page {
            Page::Talk => {
                let Some((item, _)) = window.items.get(at).cloned() else { return };
                if !matches!(item, Item::Task(_) | Item::Next(_)) {
                    // `x` can dismiss what was left open.
                    window.selected = Some(item).filter(|item| matches!(item, Item::Open(_)));
                    if !double { window.open_item(item); }
                    return;
                }
                if window.selected.replace(item) == Some(item) { window.open_item(item); }
            }
            Page::Aside(aside) => if aside.listing && !double { aside.index = at; self.aside_key(enter); },
            Page::Changes(changes, _) => if std::mem::replace(&mut changes.sel, at) == at { self.changes_key(enter); },
            Page::Roles(roles) if roles.form.is_none() && roles.name.is_none() => if roles.sel.click(&crew_roles::names(&rows), at) { self.roles_key(enter); },
            Page::Context(context) => if context.sel.click(&crew_context::names(&window.view), at) { self.context_key(enter); },
            // A click only chooses.
            Page::Later(later) => _ = later.sel.click(&crew_later::names(&window.view), at),
            Page::Detail(_, top) => {
                let Some(id) = window.long.get(at).copied().filter(|_| !double) else { return };
                if !window.thoughts.remove(&id) { window.thoughts.insert(id); }
                // Its head stays where it was clicked, also at the end.
                *top = Some(top.unwrap_or(end));
            }
            Page::Roles(_) => {}
        }
    }

    pub(super) fn scroll_crew(&mut self, down: bool, by: usize) {
        if let Screen::Crew(window) = &mut self.screen { window.scroll(down, by); }
    }
}

// ---------- drawing ----------

/// `title · crew · mode` and the folder with its branch; the folder goes first when it is narrow. Solo has who works there with its model
/// and effort, as far as there is room.
fn head(window: &CrewWindow, paths: &Paths, live: &Live, width: usize) -> Line<'static> {
    if let Page::Aside(aside) = &window.page { return aside.head(window, width); }
    let mode = window.current_mode();
    let style = if mode == Mode::Bypass { theme::err() } else if window.mode.is_some() { accent() } else { theme::plain() };
    let page: std::borrow::Cow<str> = match window.page {
        Page::Changes(..) => " · changes".into(),
        Page::Roles(_) => if window.view.def.solo { " · agent" } else { " · roles" }.into(),
        Page::Context(_) => " · context".into(),
        Page::Later(_) => " · later".into(),
        _ => crew_later::short(&window.view).into(),
    };
    let lead = window.view.def.roles.get(COORDINATOR).filter(|_| window.view.def.solo);
    let who = lead.map(|def| {
        let models = live.models(def.agent);
        // Until its list is there only what is set is known.
        let (model, effort) = if matches!(models, live::State::Ready(..)) { shown_spec(models, &def.model, &def.effort) } else { (short_model(&def.model), def.effort.clone()) };
        // An effort nobody has named says nothing.
        let words = |words: &[&str]| words.iter().filter(|word| !matches!(**word, "" | "default")).copied().collect::<Vec<_>>().join(" ");
        let agent = def.agent.name();
        let tries = [words(&[agent, &model, &effort]), words(&[agent, &model]), agent.to_owned()];
        // Some of the title stays in sight.
        let room = width.saturating_sub(19 + window.view.name.len() + mode.as_str().len() + Span::raw(page.as_ref()).width());
        tries.into_iter().find(|text| Span::raw(text.as_str()).width() <= room).unwrap_or_else(|| agent.to_owned())
    });
    let name = &who.map_or_else(|| window.view.name.clone(), |who| format!("{} · {who}", window.view.name));
    let rest = 6 + Span::raw(name.as_str()).width() + mode.as_str().len() + page.len();
    let title = crate::cli::plain(&window.view.title).replace('\n', " ");
    let left = vec![Span::raw(" "), Span::styled(ui::head_fit(&title, width.saturating_sub(rest + 1)), bold()), Span::raw(format!(" · {name} · ")),
        Span::styled(mode.as_str(), style), Span::styled(page.into_owned(), dim())];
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
    f.render_widget(Paragraph::new(head(window, paths, live, usize::from(top.width))), top);
    mouse::hit(body, Target::Wheel);
    let card = window.asks().map(|(id, ..)| *id).filter(|_| free && window.shows_cards());
    window.shows(card);
    window.bypass.shows((free && matches!(window.page, Page::Talk) && window.confirms()).then_some(0));
    // Some air above the keys.
    let body = if window.writing() || body.height < AIR { body } else { Rect { height: body.height - 1, ..body } };
    match &window.page {
        Page::Aside(aside) if aside.listing => aside.draw_list(f, body),
        Page::Talk | Page::Aside(_) => draw_talk(f, body, window, free, live),
        &Page::Detail(Some(item), top) => {
            let width = usize::from(body.width).saturating_sub(2);
            let crew_detail::Details { lines, folds, mut now } = crew_detail::details(&window.view, item, (window.word(), window.runs), width, &window.thoughts, &|def| shown_spec(live.models(def.agent), &def.model, &def.effort));
            // What is done now stands below the text, and at the bottom when that is longer: it stays in sight.
            let height = usize::from(body.height);
            now.truncate(height / 3);
            let gap = usize::from(!now.is_empty() && height >= RULED);
            let text = height.saturating_sub(now.len() + gap);
            let below = lines.len().min(text) + gap;
            window.long.clear();
            for id in folds.values() { if !window.long.contains(id) { window.long.push(*id); } }
            draw_text(f, Rect { height: text as u16, ..body }, window, lines);
            // Who has come to the end stays there with what is new.
            let end = window.end();
            if crew_detail::grows(&window.view, item) && top.is_some_and(|top| top >= end) { window.page = Page::Detail(Some(item), None); }
            let top = top.map_or(end, |top| top.min(end));
            let area = Rect { x: body.x + 1, width: body.width.saturating_sub(2), ..body };
            for (y, line) in now.into_iter().enumerate() { f.render_widget(Paragraph::new(line), mouse::row(area, below + y)); }
            for (at, id) in folds.range(top..top + window.height) {
                let Some(place) = window.long.iter().position(|long| long == id) else { continue };
                mouse::hit(mouse::row(area, at - top), Target::Row(place, "crew".into()));
            }
        }
        Page::Detail(None, _) => {
            let width = usize::from(body.width).saturating_sub(2);
            let lines = window.asks().map(|(id, role, card)| crew_card::lines(&window.view.def, window.class(*id, card), role, card, width, usize::MAX)).unwrap_or_default();
            draw_text(f, body, window, lines);
        }
        Page::Roles(Roles { form: Some(form), .. }) => {
            let area = Rect { x: body.x + 1, width: body.width.saturating_sub(2), ..body };
            ui::draw_role(f, form, live.models(form.agent()), area, false);
        }
        Page::Roles(_) => draw_roles(f, body, window, live),
        Page::Context(_) => {
            let Page::Context(context) = &mut window.page else { return };
            (window.rows, window.height) = context.draw(f, body, &window.view, window.post.pending(),
                &|def| match live.models(def.agent) {
                    // Only its agent is known then, and that stands before it.
                    models if def.model.is_empty() && !matches!(models, live::State::Ready(..)) => Default::default(),
                    models => shown_spec(models, &def.model, &def.effort),
                });
        }
        Page::Later(_) => {
            let Page::Later(later) = &mut window.page else { return };
            (window.rows, window.height) = later.draw(f, body, &window.view);
        }
        Page::Changes(changes, _) => match &changes.diff {
            Some(diff) => {
                let mut lines = vec![Line::styled(diff.title.clone(), bold())];
                lines.push(Line::default());
                if diff.lines.is_empty() { lines.push(Line::styled("Loading diff…", dim())); }
                lines.extend(diff.lines.iter().flat_map(|line| code::wrap(line, usize::from(body.width).saturating_sub(2))));
                draw_text(f, body, window, lines);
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
    let top = &match window.page {
        Page::Aside(ref aside) => aside.top.map_or(end, |top| top.min(end)),
        Page::Detail(_, top) => top.map_or(end, |top| top.min(end)),
        Page::Changes(_, ref mut top) => { *top = (*top).min(end); *top }
        _ => return,
    };
    let mut doc = Document::default();
    for line in &lines { if pictures::is_part(line) || crew_motion::is(line) { doc.skip(); } else { doc.extend(std::slice::from_ref(line), 1); } }
    selection::register(Region::Crew, area, *top, doc.into());
    for (y, line) in lines.into_iter().skip(*top).take(window.height).enumerate() {
        let row = mouse::row(area, y);
        pictures::show(&line);
        // A background goes to both edges.
        if line.style.bg.is_some() { f.render_widget(ratatui::widgets::Block::new().style(line.style), Rect { x: row.x - 1, width: row.width + 2, ..row }); }
        f.render_widget(Paragraph::new(line), row);
    }
}

fn draw_roles(f: &mut Frame, area: Rect, window: &mut CrewWindow, live: &Live) {
    let mut area = Rect { x: area.x + 1, width: area.width.saturating_sub(2), ..area };
    let rows = window.roles();
    let Page::Roles(roles) = &mut window.page else { return };
    if let Some(form) = &roles.name {
        // Below the roles, with a rule above it where there is room.
        let width = usize::from(area.width);
        let (line, cursor) = form.input.line(Line::styled(format!("{} ", form.label()), bold()), width, theme::plain(), true);
        let mut lines = vec![line, Line::styled(ui::head_fit(&form.problem().unwrap_or_default(), width), if form.input.text().is_empty() { dim() } else { theme::err() })];
        let ruled = usize::from(area.height >= RULED as u16);
        if ruled > 0 { lines.insert(0, Line::styled("─".repeat(width), theme::line())); }
        let [above, below] = Layout::vertical([Constraint::Min(0), Constraint::Length(lines.len() as u16)]).areas(area);
        for (y, line) in lines.into_iter().enumerate().take(usize::from(below.height)) { f.render_widget(Paragraph::new(line), mouse::row(below, y)); }
        super::input::place_cursor(f, below, cursor, ruled);
        area = above;
    }
    let height = usize::from(area.height);
    let names = crew_roles::names(&rows);
    let sel = roles.sel.shown(&names);
    let solo = Some(&window.view.def).filter(|def| def.solo).map(|_| crew_roles::wanted(&window.view, &rows));
    let lines = crew_roles::lines(&rows, solo.as_ref(), sel, usize::from(area.width), &|def| shown_spec(live.models(def.agent), &def.model, &def.effort));
    // The whole chosen role is in sight, its first line above all.
    let of_chosen = |(_, row): &(Line, Option<usize>)| *row == Some(sel);
    let start = lines.iter().position(of_chosen).unwrap_or(0);
    let end = lines.iter().rposition(of_chosen).map_or(0, |at| at + 1);
    let start = if sel == 0 { 0 } else { start };
    roles.top = roles.top.max(end.saturating_sub(height)).min(start).min(lines.len().saturating_sub(height));
    let top = roles.top;
    (window.rows, window.height) = (lines.len(), height);
    for (y, (line, row)) in lines.into_iter().skip(top).take(height).enumerate() {
        let place = mouse::row(area, y);
        if let Some(row) = row { mouse::hit(place, Target::Row(row, format!("roles {}", names[row]))); }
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

fn draw_talk(f: &mut Frame, area: Rect, window: &mut CrewWindow, free: bool, live: &Live) {
    let width = usize::from(area.width);
    let gone = window.refusal_gone();
    let prompt = if window.refusing.is_some() { " why not ❯ " } else { " ❯ " };
    let left = Span::raw(prompt).width();
    let input = Wrapped::new(&window.input, width.saturating_sub(left + 1));
    let height = usize::from(area.height);
    let input_rows = input.len().min((height / 3).clamp(1, 8));
    let ruled = height >= RULED;
    let air = usize::from(height >= usize::from(AIR));
    // Without the line, a row of the conversation, the rules and the air.
    let room = height.saturating_sub(input_rows + 1 + air + 2 * usize::from(ruled));
    let max_popup = room.min(10);
    let mut entries = Vec::new();
    let mut below = if let Some(selected) = window.mode_picker {
        mode_picker_lines(selected, window.current_mode(), width, max_popup)
    } else if let Some(picker) = window.picker.filter(|_| !matches!(window.page, Page::Aside(_))) {
        let (lines, names) = picker_lines(window, picker, live, width, max_popup);
        entries = names;
        lines
    } else if window.slash_visible() {
        let (lines, names) = slash_list_lines(window, width, max_popup);
        entries = names;
        lines
    } else if window.names_visible() {
        let (lines, names) = name_list_lines(window, width, max_popup);
        entries = names;
        lines
    } else {
        match (window.mode, window.asks()) {
            _ if matches!(window.page, Page::Aside(_)) => Vec::new(),
            _ if window.confirms() => crew_talk::marked(" ! ", "bypass: the agents ask for nothing, outside the project too", warn(), width, 2),
            _ if gone => crew_talk::marked(" ! ", "the question is gone: this was not sent", warn(), width, 2),
            (_, Some((id, role, card))) => {
                let more = window.cards().count() - 1;
                let mut lines = crew_card::lines(&window.view.def, window.class(*id, card), role, card, width, room.saturating_sub(usize::from(more > 0)));
                if more > 0 { lines.push(Line::styled(format!("   {} after this one", ui::plural(more, "more question", "more questions")), dim())); }
                lines
            }
            _ => Vec::new(),
        }
    };
    let mut keys_ruled = 0;
    if ruled {
        let kept = if matches!(window.page, Page::Aside(_)) { 0 } else { window.post.kept.len() };
        if kept > 0 { below.push(Line::styled(format!("   {} not sent: back here once the line is empty", ui::plural(kept, "text", "texts")), dim())); }
        let asks = window.shows_cards() && window.asks().is_some() && !window.picking() && !window.slash_visible() && !window.names_visible();
        // What is above the line never runs into it.
        if !below.is_empty() {
            below.push(Line::styled("─".repeat(width), theme::line()));
            keys_ruled = 1;
        }
        below.insert(0, Line::styled("─".repeat(width), if asks { warn() } else { theme::line() }));
    }
    let [talk, card, line, _] = Layout::vertical([Constraint::Min(1), Constraint::Length(below.len() as u16), Constraint::Length(input_rows as u16), Constraint::Length(air as u16)]).areas(area);
    // The buttons of a card.
    if let Some(id) = window.card.id() && window.refusing.is_none() && window.mode.is_none() {
        for (at, line) in below[..below.len() - keys_ruled].iter().enumerate().filter(|(_, line)| line.spans.iter().any(|span| span.style == theme::pill())) {
            mouse::card_hints(mouse::row(card, at), line, id);
        }
    }
    for (at, name) in entries.into_iter().enumerate() { mouse::hit(mouse::row(card, at + usize::from(ruled)), Target::Slash(name)); }
    f.render_widget(Paragraph::new(below), card);
    f.render_widget(Paragraph::new(Span::styled(prompt, key())), line);
    input.draw(f, Rect { x: line.x + (left as u16).min(line.width), width: line.width.saturating_sub(left as u16), ..line }, free);

    if let Page::Aside(aside) = &window.page {
        let lines = aside.lines(width.saturating_sub(2));
        return draw_text(f, talk, window, lines);
    }
    let word = window.word();
    let waiting = window.post.pending().filter_map(|command| match command {
        Command::Message(text) | Command::RunCommand { typed: Some(text), .. } => Some((text.as_str(), Vec::new())),
        Command::Images { text, images, numbers } => Some((text.as_str(), images::numbered(text, images, numbers))),
        _ => None,
    });
    let rows = crew_talk::rows(&window.view, (word, window.runs), waiting, width.saturating_sub(2), (&window.unfolded, &window.notes, &window.points), &mut window.rows_made);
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
    window.unfold();
    let end = window.end();
    let first = window.top.map_or(end, |top| top.min(end));
    let mut doc = Document::default();
    for row in &rows {
        if row.live { doc.skip(); } else { doc.extend(std::slice::from_ref(&row.line), 1); }
    }
    selection::register(Region::Crew, talk, first, doc.into());
    for (y, row) in rows.into_iter().skip(first).take(window.height).enumerate() {
        let area = mouse::row(talk, y);
        pictures::show(&row.line);
        // Below the line that folds them the points are text to be read.
        let folds = |(item, rows): &(Item, Range<usize>)| !matches!(item, Item::Open(_)) || rows.start == first + y;
        if let Some(at) = row.item.and_then(|item| window.items.iter().position(|(known, _)| *known == item)).filter(|at| folds(&window.items[*at])) {
            mouse::hit(area, Target::Row(at, format!("{:?}", row.item)));
        }
        // Painted later, so the name of a file wins over its row. The mark of the choice stands before the line.
        for (at, path) in row.files { mouse::hit(mouse::part(area, 1 + at.start, at.len()), Target::File(path)); }
        let chosen = row.item.is_some() && row.item == window.selected;
        let mut line = row.line;
        line.spans.insert(0, if chosen { Span::styled("▌", accent()) } else { Span::raw(" ") });
        if line.style.bg.is_some() { f.render_widget(ratatui::widgets::Block::new().style(line.style), area); }
        f.render_widget(Paragraph::new(line), area);
    }
}

/// A value as the list of a picker names it.
fn shown_choice(value: &str) -> &str { if value.is_empty() { "default" } else { value } }

/// Solo's list of models or efforts with whose it is below, and the entries its rows show.
fn picker_lines(window: &CrewWindow, picker: Picker, live: &Live, width: usize, max_rows: usize) -> (Vec<Line<'static>>, Vec<String>) {
    if max_rows == 0 { return Default::default(); }
    let who = window.picked(picker).map_or_else(String::new, |row| crew_roles::wanted(&window.view, &window.roles()).title(&row.name));
    let what = format!("{who} · {}", if picker.effort { "effort" } else { "model" });
    let notice = |text: String| Line::styled(format!("   {}", ui::head_fit(&text, width.saturating_sub(4))), dim());
    let (choices, now) = match window.choices(picker, live) {
        Ok(found) => found,
        Err(why) => return (vec![notice(format!("{what} · {why}"))], Vec::new()),
    };
    let items: Vec<_> = choices.iter().map(|(value, about)| (shown_choice(value).to_owned(), about.as_str(), key())).collect();
    let at = picker.at.unwrap_or(now).min(items.len().saturating_sub(1));
    let (mut lines, first) = pick_lines(&items, at, true, width, max_rows.saturating_sub(1).max(1));
    let names = items.iter().skip(first).take(lines.len()).map(|(value, ..)| value.clone()).collect();
    if max_rows > 1 { lines.push(notice(what)); }
    (lines, names)
}

/// Rows of a list with the chosen one in sight, and the first of them. `strong`: enter takes it.
fn pick_lines(items: &[(String, &str, Style)], sel: usize, strong: bool, width: usize, rows: usize) -> (Vec<Line<'static>>, usize) {
    let first = sel.saturating_sub(rows.saturating_sub(1));
    let slice = &items[first.min(items.len())..(first + rows).min(items.len())];
    // The end of a path tells more than its beginning.
    let name_cap = (width / 2).clamp(8, 40);
    let names: Vec<String> = slice.iter().map(|(name, ..)| ui::head_fit(name, name_cap)).collect();
    let size = |name: &String| Span::raw(name.as_str()).width();
    let col = names.iter().map(size).max().unwrap_or(0);
    let lines = slice.iter().zip(names).enumerate().map(|(offset, ((_, about, own), name))| {
        let (mark, mark_style, name_style) = match (first + offset == sel, strong) {
            (true, false) => (" ❯ ", dim(), theme::plain()),
            (true, true) => (" ❯ ", accent().patch(bold()), bold()),
            _ => ("   ", dim(), *own),
        };
        let pad = col - size(&name) + 2;
        let room = width.saturating_sub(3 + col + 2 + 1);
        let mut spans = vec![Span::styled(mark, mark_style), Span::styled(name, name_style)];
        if room >= 4 && !about.is_empty() { spans.extend([Span::raw(" ".repeat(pad)), Span::styled(ui::head_fit(about, room), dim())]); }
        Line::from(spans)
    }).collect();
    (lines, first)
}

/// The list for the `@` word, likewise.
fn name_list_lines(window: &CrewWindow, width: usize, max_rows: usize) -> (Vec<Line<'static>>, Vec<String>) {
    let Some(names) = window.names.as_ref().filter(|_| max_rows > 0) else { return Default::default() };
    let notice = if names.loading() { Some("loading…") } else if names.entries().is_empty() { Some("a skill, or a path: src/  ~/  /") } else { None };
    let rows = max_rows.saturating_sub(usize::from(notice.is_some()));
    let items: Vec<_> = names.entries().iter().map(|entry| {
        (entry.name.clone(), entry.about.as_str(), if entry.kind == mentions::Kind::Skill { key() } else { theme::plain() })
    }).collect();
    let (mut lines, first) = pick_lines(&items, names.marked(), names.takes(), width, rows);
    let shown = names.entries().iter().skip(first).take(lines.len()).map(|entry| entry.name.clone()).collect();
    if let Some(notice) = notice { lines.push(Line::styled(format!("   {notice}"), dim())); }
    (lines, shown)
}

/// The list with a notice below it, and the entries its first rows show.
fn slash_list_lines(window: &CrewWindow, width: usize, max_rows: usize) -> (Vec<Line<'static>>, Vec<String>) {
    if max_rows == 0 || !window.slash_visible() { return Default::default(); }
    let menu = window.slash_menu();
    let agent = window.view.def.roles.get(COORDINATOR).map_or("the agent", |role| role.agent.name());
    let waking = window.is_waking() || window.slash.as_ref().is_some_and(|s| s.wake.is_some());
    let notice = match window.live() {
        None if menu.len() < max_rows && waking => Some(format!("loading {agent}'s own commands… · @ lists the skills")),
        // Below the entries, where there is a row left for it.
        None if menu.len() < max_rows => Some(format!("{agent}'s own commands show here once it runs · @ lists the skills")),
        _ if menu.is_empty() => Some("no such command · @ lists the skills".to_owned()),
        _ => None,
    };
    let long = menu.len() > max_rows && max_rows > 3;
    let entry_rows = max_rows.saturating_sub(usize::from(notice.is_some() || long));
    let picked = window.chosen_slash(&menu);
    // Dim where only tab would take it.
    let strong = picked.is_some() || menu.first().is_some_and(|first| window.input.text()[1..] == first.name);
    let about: Vec<_> = menu.iter().map(|entry| if entry.own { format!("{agent} · {}", entry.description) } else { entry.description.clone() }).collect();
    let items: Vec<_> = menu.iter().zip(&about).map(|(entry, about)| (format!("/{}", entry.name), about.as_str(), key())).collect();
    let (mut lines, first) = pick_lines(&items, picked.unwrap_or(0), strong, width, entry_rows);
    let names = menu.iter().skip(first).take(lines.len()).map(|entry| entry.name.clone()).collect();
    let more = match window.live() {
        None if waking => format!(" · loading {agent}'s own…"),
        None => format!(" · {agent}'s own once it runs"),
        Some(_) => String::new(),
    };
    let notice = notice.or_else(|| long.then(|| format!("{}–{} of {}{more} · ↑↓ or type on", first + 1, first + lines.len(), menu.len())));
    lines.extend(notice.map(|text| Line::styled(format!("   {}", ui::head_fit(&text, width.saturating_sub(4))), dim())));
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
