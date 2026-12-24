//! `/context` of the crew window: how full the context of each role is, and when it made room.

use super::crew_motion;
use super::crew_progress::{bar, filled};
use super::crew_talk::{marked, role_name};
use super::mouse::{self, Target};
use super::theme::{self, accent, dim, plain};
use crate::crew::db::Command;
use crate::crew::def::COORDINATOR;
use crate::crew::view::View;
use crate::model::AgentKind;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

#[derive(Default)]
pub(super) struct Contexts {
    /// The chosen role, by its place.
    pub sel: usize,
    top: usize,
}

/// The roles of the crew, the Coordinator first.
pub(super) fn roles(view: &View) -> Vec<(&str, AgentKind)> {
    let mut roles: Vec<_> = view.def.roles.iter().map(|(name, def)| (name.as_str(), def.agent)).collect();
    roles.sort_by_key(|(name, _)| *name != COORDINATOR);
    roles
}

impl Contexts {
    pub fn step(&mut self, view: &View, down: bool) {
        self.sel = if down { (self.sel + 1).min(view.def.roles.len().saturating_sub(1)) } else { self.sel.saturating_sub(1) };
    }

    /// Returns how many rows there are and how many fit. `sent`: the commands the crew has not done yet.
    pub fn draw<'a>(&mut self, f: &mut Frame, area: Rect, view: &View, sent: impl Iterator<Item = &'a Command>) -> (usize, usize) {
        let area = Rect { x: area.x + 1, width: area.width.saturating_sub(2), ..area };
        self.sel = self.sel.min(view.def.roles.len().saturating_sub(1));
        let asked: Vec<&str> = sent.filter_map(|command| if let Command::MakeRoom { role } = command { Some(role.as_str()) } else { None }).collect();
        let lines = lines(view, &asked, self.sel, usize::from(area.width));
        let height = usize::from(area.height);
        // The introduction only goes when it has to.
        let at = lines.iter().position(|(_, role)| *role == Some(self.sel)).unwrap_or(0);
        self.top = self.top.max((at + 1).saturating_sub(height)).min(if self.sel == 0 && at < height { 0 } else { at }).min(lines.len().saturating_sub(height));
        let count = lines.len();
        for (y, (line, role)) in lines.into_iter().skip(self.top).take(height).enumerate() {
            let place = mouse::row(area, y);
            if let Some(role) = role { mouse::hit(place, Target::Row(role, "crew".into())); }
            f.render_widget(Paragraph::new(line), place);
        }
        (count, height)
    }
}

/// The lines with the role each belongs to. `asked`: the roles the user has told to make room.
fn lines(view: &View, asked: &[&str], sel: usize, width: usize) -> Vec<(Line<'static>, Option<usize>)> {
    let intro = "How much each role has in its head. An agent makes room by itself when it gets full.";
    let mut lines: Vec<_> = marked("", intro, dim(), width, usize::MAX).into_iter().map(|line| (line, None)).collect();
    lines.push((Line::default(), None));
    let roles = roles(view);
    let (names, agents) = (roles.iter().map(|(name, _)| name.width()).max().unwrap_or(0), roles.iter().map(|(_, agent)| agent.name().width()).max().unwrap_or(0));
    let now = crate::model::now_ms();
    let rows: Vec<_> = roles.iter().map(|(name, _)| {
        let context = view.contexts.get(*name).copied().unwrap_or_default();
        let made = context.room_at.map_or_else(String::new, |at| format!("made room {}", theme::head_time(at, &mut Some(chrono::Local::now().date_naive()), now)));
        (context, filled(&context).unwrap_or_else(|| "not known yet".into()), made, asked.contains(name) || view.rooms.values().any(|role| role == name))
    }).collect();
    let texts = rows.iter().map(|(_, text, ..)| text.width()).max().unwrap_or(0);
    let last = rows.iter().map(|(.., made, makes)| if *makes { "makes room".len() + 2 } else { made.width() }).max().unwrap_or(0);
    // What gives way: the agent, then half of the bar, then when it made room, then the bar.
    let size = |cells: usize, agent: bool, last: usize| 2 + names + 2 + if agent { agents + 2 } else { 0 } + if cells > 0 { cells + 1 } else { 0 } + 7 + texts + if last > 0 { last + 3 } else { 0 };
    let (cells, agent, last) = [(20, true, last), (20, false, last), (10, false, last), (10, false, 0)].into_iter()
        .find(|(cells, agent, last)| size(*cells, *agent, *last) <= width).unwrap_or((0, false, 0));
    for (at, ((name, kind), (context, text, made, makes))) in roles.iter().zip(rows).enumerate() {
        let mut spans = vec![if at == sel { Span::styled("▌ ", accent()) } else { Span::raw("  ") }, Span::styled(format!("{:<names$}  ", role_name(name)), plain())];
        if agent { spans.push(Span::styled(format!("{:<agents$}  ", kind.name()), dim())); }
        let share = context.used.zip(context.size.filter(|size| *size > 0));
        if cells > 0 {
            match share { Some((used, size)) => spans.extend(bar(used, size, cells)), None => spans.push(Span::raw(" ".repeat(cells))) }
            spans.push(Span::raw(" "));
        }
        spans.push(Span::styled(format!("{:>4}   ", share.map_or_else(String::new, |(used, size)| format!("{}%", (used * 100 + size / 2) / size))), plain()));
        spans.push(Span::styled(format!("{text:<texts$}"), dim()));
        if last > 0 && makes {
            spans.push(Span::styled(format!("   {} ", crew_motion::mark(crew_motion::step())), accent()));
            spans.extend(crew_motion::lit("makes room", crew_motion::step()));
        } else if last > 0 && !made.is_empty() {
            spans.push(Span::styled(format!("   {made}"), dim()));
        }
        lines.push((Line::from(spans), Some(at)));
    }
    lines
}
