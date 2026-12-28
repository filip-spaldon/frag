//! The end of the conversation: messages that came while the crew works, and the tasks that wait behind the work.

use super::crew_chosen::Chosen;
use super::crew_list::{self, MARK, Row};
use super::crew_talk::{Item, Rows, ruled, time_of, yours};
use super::theme::{self, dim, plain, warn};
use super::ui::{head_fit, plural};
use crate::cli::plain as printable;
use crate::crew::db::{self, Command, Queued, State};
use crate::crew::def::COORDINATOR;
use crate::crew::queue::{Held, Place, Task};
use crate::crew::view::View;
use ratatui::text::{Line, Span};
use std::path::PathBuf;
use unicode_width::UnicodeWidthStr;

/// Rows of a message whose place is not known yet.
const MESSAGE: usize = 6;

/// Whether an enter lets the queue go on.
pub(super) fn is_held(view: &View) -> bool { view.queue.held.is_some() && !view.queue.tasks.is_empty() && view.state != State::Paused }

/// The images of a task with the numbers its text gives them.
fn images(task: &Task) -> Vec<(usize, PathBuf)> { db::images_of(&task.info, &task.text) }

/// All of a task, for its page.
pub(super) fn whole(view: &View, id: i64, width: usize) -> Vec<Line<'static>> {
    let Some(task) = view.queue.tasks.iter().find(|task| task.id == id) else { return vec![Line::styled("It does not wait any more.", dim())] };
    let mut lines = yours(&task.text, theme::chat_text(), width, usize::MAX, &time_of(task.at));
    lines.extend(super::crew_talk::images(&images(task), width).into_iter().map(|(line, _)| line));
    lines
}

/// What a key does with a task of the queue: `a` adds it to the work, `x` takes it out, shift with an arrow moves it.
pub(super) fn change(id: i64, key: Key) -> Command {
    Command::Queue(match key {
        Key::Add => Queued::Add(id),
        Key::Drop => Queued::Drop(id),
        Key::Up => Queued::Shift { id, up: true },
        Key::Down => Queued::Shift { id, up: false },
    })
}

#[derive(Clone, Copy)]
pub(super) enum Key { Add, Drop, Up, Down }

/// The tasks that wait, without those the user has just taken out. `sent`: the commands the crew has not done yet.
fn waiting<'a>(view: &'a View, sent: impl Iterator<Item = &'a Command>) -> Vec<(usize, &'a Task)> {
    let gone: Vec<i64> = sent.filter_map(|command| if let Command::Queue(Queued::Add(id) | Queued::Drop(id)) = command { Some(*id) } else { None }).collect();
    view.queue.tasks.iter().filter(|task| !gone.contains(&task.id)).enumerate().collect()
}

/// Their numbers, which stay the same whatever the order.
pub(super) fn names<'a>(view: &'a View, sent: impl Iterator<Item = &'a Command>) -> Vec<String> { waiting(view, sent).iter().map(|(_, task)| task.id.to_string()).collect() }

/// The rows of `/next`, the chosen task and what the list is about.
pub(super) fn rows<'a>(view: &'a View, sent: impl Iterator<Item = &'a Command>, sel: &mut Chosen, width: usize) -> (Vec<Row>, usize, String) {
    let tasks = waiting(view, sent);
    let chosen = sel.shown(&tasks.iter().map(|(_, task)| task.id.to_string()).collect::<Vec<_>>());
    let about = match (tasks.len(), why(view)) {
        (0, _) if width < 60 => "nothing waits · /next TEXT adds a task".into(),
        (0, _) => "nothing waits · /next TEXT puts a task behind the work".into(),
        (count, "") => format!("next · {}", plural(count, "task", "tasks")),
        (count, why) => format!("next · {} · {why}", plural(count, "task", "tasks")),
    };
    let numbers = tasks.len().to_string().len();
    let rows = tasks.iter().map(|(at, task)| {
        let time = time_of(task.at);
        let lead = format!("{:>numbers$}  ", at + 1);
        let room = width.saturating_sub(MARK + lead.width() + 2 + time.width() + 1);
        let text = one_line(task, room);
        let gap = " ".repeat(room.saturating_sub(text.width()) + 2);
        Row::of(*at, vec![Span::styled(lead, dim()), Span::styled(text, crew_list::name(*at == chosen, plain())), Span::raw(gap), Span::styled(time, dim())])
    }).collect();
    (rows, chosen, about)
}

fn one_line(task: &Task, room: usize) -> String {
    let text = printable(task.text.trim()).replace(['\n', '\t'], " ");
    if text.is_empty() { "(images)".into() } else { head_fit(&text, room) }
}

/// Why the tasks do not start by themselves.
fn why(view: &View) -> &'static str {
    match view.queue.held {
        Some(Held::Stopped) => "wait since the stop",
        Some(Held::Failed) => "wait, as the work before failed",
        None => "",
    }
}

impl Rows<'_> {
    /// What the user wrote meanwhile, until it is with an agent or in the queue.
    pub(super) fn arrived(&mut self) {
        for arrived in &self.view.queue.arrived {
            self.gap();
            self.add(None, yours(&arrived.task.text, theme::chat_text(), self.width, MESSAGE, &time_of(arrived.task.at)));
            let says = match &arrived.place {
                Place::Unknown => "looks whether it belongs to this work".into(),
                Place::Given(role) if role != COORDINATOR => format!("goes to this work: {}", self.view.def.title(role)),
                Place::Work | Place::Given(_) => "goes to this work".into(),
            };
            self.add(None, [Line::styled(head_fit(&format!("  └ {says}"), self.width), dim())]);
        }
    }

    pub(super) fn next_tasks(&mut self) {
        let queue = &self.view.queue;
        let count = queue.tasks.len();
        if count == 0 { return; }
        self.gap();
        let end = if count == 1 { "1 task".into() } else { format!("{count} tasks") };
        self.add(None, [ruled(vec![Span::styled(" Next", theme::key())], &end, self.width)]);
        let why = why(self.view);
        if !why.is_empty() {
            let goes = if is_held(self.view) { " · enter starts them" } else { "" };
            self.add(None, [Line::styled(head_fit(&format!("  {why}{goes}"), self.width), warn())]);
        }
        let names = count.to_string().len();
        for (at, task) in queue.tasks.iter().enumerate() {
            let lead = format!("  {:>names$}  ", at + 1);
            let time = if self.width >= 30 { time_of(task.at) } else { String::new() };
            let room = self.width.saturating_sub(lead.width() + time.width() + 2);
            let text = one_line(task, room);
            let gap = " ".repeat(room.saturating_sub(text.width()) + 2);
            self.add(Some(Item::Next(task.id)), [Line::from(vec![Span::styled(lead, dim()), Span::styled(text, plain()), Span::raw(gap), Span::styled(time, dim())])]);
        }
    }
}
