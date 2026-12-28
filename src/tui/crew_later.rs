//! What the crew goes on with by itself: its goal and the messages that come later.

use super::crew_chosen::Chosen;
use super::crew_list::{self, MARK, Row};
use super::theme::{dim, plain, warn};
use super::ui;
use crate::crew::amount;
use crate::crew::db::Command;
use crate::crew::later::{GOAL_ROUNDS, Goal};
use crate::crew::view::View;
use ratatui::text::Span;
use unicode_width::UnicodeWidthStr;

#[derive(Default)]
pub(super) struct Later {
    /// The goal, if there is one, comes first.
    pub sel: Chosen,
}

/// What tells the entries apart: a timer has its own number, whatever it says and whenever it comes.
pub(super) fn names(view: &View) -> Vec<String> {
    view.goal.iter().map(|goal| format!("goal {}", goal.text)).chain(view.timers.iter().map(|timer| timer.made.to_string())).collect()
}

struct Entry { when: String, text: String, next: String, waits: bool }

fn entries(view: &View) -> Vec<Entry> {
    let goal = view.goal.iter().map(|goal| Entry { when: "goal".into(), text: goal.text.clone(), next: progress(goal), waits: goal.held });
    let now = crate::model::now_ms();
    let timers = view.timers.iter().map(|timer| Entry { when: timer.rhythm(), text: timer.text.clone(), next: time(timer.at, now), waits: false });
    goal.chain(timers).collect()
}

fn progress(goal: &Goal) -> String {
    if goal.held { return "waits for you".into(); }
    let used = if goal.tokens > 0 { format!(" · {} tokens", amount(goal.tokens)) } else { String::new() };
    format!("round {} of {GOAL_ROUNDS}{used}", goal.rounds)
}

/// `18:00`, on another day with the date. What is due already comes as soon as the work rests.
fn time(at: i64, now: i64) -> String {
    if at <= now { return "as soon as the work rests".into(); }
    let (at, now) = (crate::model::local_time(at), crate::model::local_time(now));
    match (at.split_once(' '), now.split_once(' ')) {
        (Some((day, time)), Some((today, _))) if day == today => time.to_owned(),
        _ => at,
    }
}

/// For the head of the window: `goal 3/10`, `next 18:00`.
pub(super) fn short(view: &View) -> String {
    let goal = view.goal.as_ref().map(|goal| if goal.held { " · goal waits".into() } else { format!(" · goal {}/{GOAL_ROUNDS}", goal.rounds) });
    let now = crate::model::now_ms();
    let next = view.timers.iter().map(|timer| timer.at).min().map(|at| if at <= now { " · next now".into() } else { format!(" · next {}", time(at, now)) });
    goal.into_iter().chain(next).collect()
}

impl Later {
    pub fn step(&mut self, view: &View, down: bool) { self.sel.step(&names(view), down); }

    /// What takes the chosen one back.
    pub fn remove(&self, view: &View) -> Option<Command> {
        let at = self.sel.now(&names(view))?;
        let Some(at) = at.checked_sub(usize::from(view.goal.is_some())) else { return Some(Command::Goal(None)) };
        view.timers.get(at).map(|timer| Command::DropLater { made: timer.made })
    }

    /// The rows and the chosen entry.
    pub fn rows(&mut self, view: &View, width: usize) -> (Vec<Row>, usize) {
        let width = width.saturating_sub(MARK + 1);
        let entries = entries(view);
        let sel = self.sel.shown(&names(view));
        let columns = |of: fn(&Entry) -> &str| entries.iter().map(|entry| of(entry).width()).max().unwrap_or(0);
        let (when, next) = (columns(|entry| &entry.when), columns(|entry| &entry.next));
        // Too narrow for one row each: the time stands below the text.
        let one = width >= when + 2 + 20 + 3 + next;
        let rows = entries.iter().enumerate().flat_map(|(at, entry)| {
            let style = if entry.waits { warn() } else { dim() };
            let own = crew_list::name(at == sel, plain());
            let text = crate::cli::plain(&entry.text).replace('\n', " ");
            if one {
                let room = width - (when + 2 + 3 + next);
                let text = ui::head_fit(&text, room);
                let gap = " ".repeat(room.saturating_sub(text.width()) + 3);
                return vec![Row::of(at, vec![Span::styled(format!("{:<when$}  ", entry.when), dim()), Span::styled(text, own), Span::raw(gap), Span::styled(entry.next.clone(), style)])];
            }
            vec![Row::of(at, vec![Span::styled(ui::head_fit(&text, width), own)]), Row::of(at, vec![Span::styled(ui::head_fit(&format!("{} · {}", entry.when, entry.next), width), style)])]
        }).collect();
        (rows, sel)
    }
}

/// What the list is about, or why nothing of it comes.
pub(super) fn about(view: &View, width: usize) -> &'static str {
    let none = view.goal.is_none() && view.timers.is_empty();
    if none && width < 90 { "nothing planned · /goal /loop /schedule" }
    else if none { "nothing comes by itself · /goal TEXT, /loop 30m TEXT, /schedule 18:00 TEXT" }
    else if view.state == crate::crew::db::State::Paused { "paused · nothing of this comes until the work goes on" }
    else { "comes by itself · while this computer runs" }
}
