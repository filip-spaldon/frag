//! `/context` of the crew window: how full the context of each role is, and when it made room.

use super::crew_chosen::Chosen;
use super::crew_motion;
use super::crew_progress::filled;
use super::crew_talk::{COLUMNS, marked};
use super::mouse::{self, Target};
use super::theme::{self, accent, bold, dim};
use super::ui::{self, head_fit};
use crate::crew::db::Command;
use crate::crew::def::{COORDINATOR, RoleDef};
use crate::crew::view::View;
use crate::model::AgentKind;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

/// Columns from which a role gets two lines.
const WIDE: usize = 64;

#[derive(Default)]
pub(super) struct Contexts {
    pub sel: Chosen,
    top: usize,
}

/// The roles of the crew, the Coordinator first.
pub(super) fn roles(view: &View) -> Vec<(&str, AgentKind)> {
    let mut roles: Vec<_> = view.def.roles.iter().map(|(name, def)| (name.as_str(), def.agent)).collect();
    roles.sort_by_key(|(name, _)| *name != COORDINATOR);
    roles
}

/// Their names, in the same order.
pub(super) fn names(view: &View) -> Vec<String> { roles(view).into_iter().map(|(name, _)| name.to_owned()).collect() }

impl Contexts {
    pub fn step(&mut self, view: &View, down: bool) { self.sel.step(&names(view), down); }

    /// Returns how many rows there are and how many fit. `sent`: the commands the crew has not done yet.
    pub fn draw<'a>(
        &mut self, f: &mut Frame, area: Rect, view: &View, sent: impl Iterator<Item = &'a Command>, shown: &dyn Fn(&RoleDef) -> (String, String),
    ) -> (usize, usize) {
        let area = Rect { x: area.x + 1, width: area.width.saturating_sub(2), ..area };
        let names = names(view);
        let sel = self.sel.shown(&names);
        let asked: Vec<&str> = sent.filter_map(|command| if let Command::MakeRoom { role } = command { Some(role.as_str()) } else { None }).collect();
        let height = usize::from(area.height);
        let lines = lines(view, &asked, sel, (usize::from(area.width), height), shown);
        // The introduction only goes when it has to.
        let at = lines.iter().position(|(_, role)| *role == Some(sel)).unwrap_or(0);
        self.top = self.top.max((at + 1).saturating_sub(height)).min(if sel == 0 && at < height { 0 } else { at }).min(lines.len().saturating_sub(height));
        let count = lines.len();
        for (y, (line, role)) in lines.into_iter().skip(self.top).take(height).enumerate() {
            let place = mouse::row(area, y);
            if let Some(role) = role { mouse::hit(place, Target::Row(role, format!("context {}", names[role]))); }
            f.render_widget(Paragraph::new(line), place);
        }
        (count, height)
    }
}

/// A role as the page shows it.
struct Row {
    /// Agent, model and effort.
    spec: [String; 3],
    /// Used and size, once both are known.
    share: Option<f64>,
    text: String,
    made: String,
    /// It makes room now, or is told to.
    makes: bool,
}

/// The bar of the usage. Something is never none, and only all of it is all.
fn bar(share: f64, cells: usize) -> Vec<Span<'static>> {
    let one = 1.0 / cells as f64;
    let drawn = if share <= 0.0 || share >= 1.0 { share } else { share.clamp(one, 1.0 - one) };
    ui::quota_bar(share, drawn, cells)
}

impl Row {
    fn percent(&self) -> Span<'static> {
        self.share.map_or_else(|| Span::raw("    "), |share| Span::styled(format!("{:>3}%", (share * 100.0).round() as u64), theme::quota(share)))
    }

    /// When it made room, or that it does.
    fn state(&self) -> Vec<Span<'static>> {
        if !self.makes { return vec![Span::styled(self.made.clone(), dim())]; }
        let mut spans = vec![Span::styled(format!("{} ", crew_motion::mark(crew_motion::step())), accent())];
        spans.extend(crew_motion::lit("makes room", crew_motion::step()));
        spans
    }

    fn state_width(&self) -> usize { self.state().iter().map(Span::width).sum() }
}

fn mark(chosen: bool) -> Span<'static> { if chosen { Span::styled("▌ ", accent()) } else { Span::raw("  ") } }

/// The lines with the role each belongs to. `asked`: the roles the user has told to make room. `shown` names the model and
/// the effort of a role. Like the usage, two lines for each role, or one when they do not all fit.
fn lines(view: &View, asked: &[&str], sel: usize, (width, height): (usize, usize), shown: &dyn Fn(&RoleDef) -> (String, String)) -> Vec<(Line<'static>, Option<usize>)> {
    let intro = if view.def.solo { "How much each agent has in its head. It makes room by itself when it gets full." } else { "How much each role has in its head. An agent makes room by itself when it gets full." };
    let mut lines: Vec<_> = marked("", intro, dim(), width, usize::MAX).into_iter().map(|line| (line, None)).collect();
    lines.push((Line::default(), None));
    let roles = roles(view);
    let now = crate::model::now_ms();
    let rows: Vec<Row> = roles.iter().map(|(name, agent)| {
        let context = view.contexts.get(*name).copied().unwrap_or_default();
        let (model, effort) = view.def.roles.get(*name).map(shown).unwrap_or_default();
        Row {
            spec: [agent.name().into(), model, effort],
            share: context.used.zip(context.size.filter(|size| *size > 0)).map(|(used, size)| used as f64 / size as f64),
            text: filled(&context).unwrap_or_else(|| "not known yet".into()),
            made: context.room_at.map_or_else(String::new, |at| format!("made room {}", theme::head_time(at, &mut Some(chrono::Local::now().date_naive()), now))),
            makes: asked.contains(name) || view.rooms.values().any(|role| role == name),
        }
    }).collect();
    let left = height.saturating_sub(lines.len());
    if width >= WIDE && left >= rows.len() * 2 {
        let width = width.min(COLUMNS);
        let ruled = left >= rows.len() * 3 - 1;
        for (at, ((name, agent), row)) in roles.iter().zip(&rows).enumerate() {
            if at > 0 && ruled { lines.push((Line::styled(format!("  {}", "┄".repeat(width - 2)), theme::line()), None)); }
            let mut head = vec![mark(at == sel), Span::styled(view.def.title(name), bold()), Span::styled(format!(" · {}", row.spec[0]), theme::agent(*agent))];
            let room = width.saturating_sub(head.iter().map(Span::width).sum::<usize>() + row.state_width() + 2);
            let model = row.spec[1..].iter().filter(|part| !part.is_empty()).map(|part| format!(" · {part}")).collect::<String>();
            head.push(Span::styled(head_fit(&model, room), dim()));
            let used: usize = head.iter().map(Span::width).sum();
            head.push(Span::raw(" ".repeat(width.saturating_sub(used + row.state_width()))));
            head.extend(row.state());
            lines.push((Line::from(head), Some(at)));
            let mut line = vec![mark(at == sel)];
            if let Some(share) = row.share { line.extend(bar(share, 30)); line.extend([Span::raw(" "), row.percent(), Span::raw("  ")]); }
            line.push(Span::styled(row.text.clone(), dim()));
            lines.push((Line::from(line), Some(at)));
        }
        return lines;
    }
    let (names, agents) = (roles.iter().map(|(name, _)| name.width()).max().unwrap_or(0), rows.iter().map(|row| row.spec[0].width()).max().unwrap_or(0));
    let texts = rows.iter().map(|row| row.text.width()).max().unwrap_or(0);
    let last = rows.iter().map(Row::state_width).max().unwrap_or(0);
    // What gives way: the agent, then half of the bar, then when it made room, then the bar.
    let size = |cells: usize, agent: bool, last: usize| 2 + names + 2 + if agent { agents + 2 } else { 0 } + if cells > 0 { cells + 1 } else { 0 } + 6 + texts + if last > 0 { last + 3 } else { 0 };
    let (cells, agent, last) = [(20, true, last), (20, false, last), (10, false, last), (10, false, 0)].into_iter()
        .find(|(cells, agent, last)| size(*cells, *agent, *last) <= width).unwrap_or((0, false, 0));
    for (at, ((name, kind), row)) in roles.iter().zip(&rows).enumerate() {
        let mut spans = vec![mark(at == sel), Span::styled(format!("{:<names$}  ", view.def.title(name)), bold())];
        if agent { spans.push(Span::styled(format!("{:<agents$}  ", row.spec[0]), theme::agent(*kind))); }
        if cells > 0 {
            match row.share { Some(share) => spans.extend(bar(share, cells)), None => spans.push(Span::raw(" ".repeat(cells))) }
            spans.push(Span::raw(" "));
        }
        spans.extend([row.percent(), Span::raw("  "), Span::styled(format!("{:<texts$}", row.text), dim())]);
        if last > 0 { spans.push(Span::raw("   ")); spans.extend(row.state()); }
        lines.push((Line::from(spans), Some(at)));
    }
    lines
}
