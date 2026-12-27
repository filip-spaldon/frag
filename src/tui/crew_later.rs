//! What the crew goes on with by itself: its goal and the messages that come later.

use super::crew_chosen::Chosen;
use super::crew_talk::marked;
use super::mouse::{self, Target};
use super::theme::{accent, dim, plain, warn};
use super::ui;
use crate::crew::amount;
use crate::crew::db::Command;
use crate::crew::later::{GOAL_ROUNDS, Goal};
use crate::crew::view::View;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

#[derive(Default)]
pub(super) struct Later {
    /// The goal, if there is one, comes first.
    pub sel: Chosen,
    top: usize,
}

/// What tells the entries apart: a timer has its own number, whatever it says and whenever it comes.
pub(super) fn names(view: &View) -> Vec<String> {
    view.goal.iter().map(|_| "goal".into()).chain(view.timers.iter().map(|timer| timer.made.to_string())).collect()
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

/// `18:00`, on another day with the date. What is due already comes as soon as the crew rests.
fn time(at: i64, now: i64) -> String {
    if at <= now { return "as soon as the crew rests".into(); }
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

    /// Returns how many rows there are and how many fit.
    pub fn draw(&mut self, f: &mut Frame, area: Rect, view: &View) -> (usize, usize) {
        let area = Rect { x: area.x + 1, width: area.width.saturating_sub(2), ..area };
        let (width, height) = (usize::from(area.width), usize::from(area.height));
        let entries = entries(view);
        let names = names(view);
        let sel = self.sel.shown(&names);
        let intro = if entries.is_empty() { "Nothing comes by itself. /goal TEXT works until it is done, /loop 30m TEXT repeats something, /schedule 18:00 TEXT does it later." }
            else { "What the crew goes on with by itself, in its present mode. What comes later needs this computer to run." };
        let intro = if !entries.is_empty() && view.state == crate::crew::db::State::Paused { "The crew is paused. Nothing of this comes until it goes on." } else { intro };
        let mut lines: Vec<(Line<'static>, Option<usize>)> = marked("", intro, dim(), width, usize::MAX).into_iter().map(|line| (line, None)).collect();
        lines.push((Line::default(), None));
        let columns = |of: fn(&Entry) -> &str| entries.iter().map(|entry| of(entry).width()).max().unwrap_or(0);
        let (when, next) = (columns(|entry| &entry.when), columns(|entry| &entry.next));
        // Too narrow for one row each: the time stands below the text.
        let one = width >= 2 + when + 2 + 20 + 3 + next;
        for (at, entry) in entries.iter().enumerate() {
            let mark = |first: bool| if at != sel { Span::raw("  ") } else if first || !one { Span::styled("▌ ", accent()) } else { Span::raw("  ") };
            let style = if entry.waits { warn() } else { dim() };
            let text = crate::cli::plain(&entry.text).replace('\n', " ");
            if one {
                let room = width - (2 + when + 2 + 3 + next);
                let text = ui::head_fit(&text, room);
                let gap = " ".repeat(room.saturating_sub(text.width()) + 3);
                lines.push((Line::from(vec![mark(true), Span::styled(format!("{:<when$}  ", entry.when), dim()), Span::styled(text, plain()), Span::raw(gap), Span::styled(entry.next.clone(), style)]), Some(at)));
            } else {
                lines.push((Line::from(vec![mark(true), Span::styled(ui::head_fit(&text, width.saturating_sub(2)), plain())]), Some(at)));
                lines.push((Line::from(vec![mark(false), Span::styled(ui::head_fit(&format!("{} · {}", entry.when, entry.next), width.saturating_sub(2)), style)]), Some(at)));
            }
        }
        let first = lines.iter().position(|(_, of)| *of == Some(sel)).unwrap_or(0);
        let last = lines.iter().rposition(|(_, of)| *of == Some(sel)).unwrap_or(0);
        self.top = self.top.max((last + 1).saturating_sub(height)).min(if sel == 0 && last < height { 0 } else { first }).min(lines.len().saturating_sub(height));
        let count = lines.len();
        for (y, (line, of)) in lines.into_iter().skip(self.top).take(height).enumerate() {
            let place = mouse::row(area, y);
            if let Some(of) = of { mouse::hit(place, Target::Row(of, format!("later {}", names[of]))); }
            f.render_widget(Paragraph::new(line), place);
        }
        (count, height)
    }
}
