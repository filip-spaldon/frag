//! `/context` of the crew window: how full the context of each role is, and when it made room.

use super::crew_chosen::Chosen;
use super::crew_list::{self, MARK};
use super::crew_motion;
use super::crew_progress::filled;
use super::theme::{self, accent, bold, dim};
use super::ui;
use crate::crew::db::Command;
use crate::crew::def::COORDINATOR;
use crate::crew::view::View;
use crate::model::AgentKind;
use ratatui::text::Span;
use unicode_width::UnicodeWidthStr;

#[derive(Default)]
pub(super) struct Contexts { pub sel: Chosen }

/// The roles in the order of `/roles` and `/agent`.
pub(super) fn roles(view: &View) -> Vec<(&str, AgentKind)> {
    let mut roles: Vec<_> = view.def.roles.iter().map(|(name, def)| (name.as_str(), def.agent)).collect();
    roles.sort_by_key(|(name, agent)| (*name != COORDINATOR, view.def.solo.then(|| AgentKind::ALL.iter().position(|known| known == agent))));
    roles
}

/// Their names, in the same order.
pub(super) fn names(view: &View) -> Vec<String> { roles(view).into_iter().map(|(name, _)| name.to_owned()).collect() }

impl Contexts {
    pub fn step(&mut self, view: &View, down: bool) { self.sel.step(&names(view), down); }

    /// The rows and the chosen role. `sent`: the commands the crew has not done yet.
    pub fn rows<'a>(&mut self, view: &View, sent: impl Iterator<Item = &'a Command>, width: usize) -> (Vec<crew_list::Row>, usize) {
        let sel = self.sel.shown(&names(view));
        let asked: Vec<&str> = sent.filter_map(|command| if let Command::MakeRoom { role } = command { Some(role.as_str()) } else { None }).collect();
        let now = crate::model::now_ms();
        let roles: Vec<Role> = roles(view).into_iter().map(|(name, agent)| {
            let context = view.contexts.get(name).copied().unwrap_or_default();
            Role {
                title: view.def.title(name),
                agent,
                share: context.used.zip(context.size.filter(|size| *size > 0)).map(|(used, size)| used as f64 / size as f64),
                text: filled(&context).unwrap_or_else(|| UNKNOWN.into()),
                made: context.room_at.map_or_else(String::new, |at| format!("made room {}", theme::head_time(at, &mut Some(chrono::Local::now().date_naive()), now))),
                makes: asked.contains(&name) || view.rooms.values().any(|role| role == name),
            }
        }).collect();
        (rows(&roles, view.def.solo, sel, width), sel)
    }
}

const UNKNOWN: &str = "not known yet";

/// A role as the list shows it.
struct Role {
    title: String,
    agent: AgentKind,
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

impl Role {
    /// When it made room, or that it does.
    fn state(&self) -> Vec<Span<'static>> {
        if !self.makes { return vec![Span::styled(self.made.clone(), dim())]; }
        let mut spans = vec![Span::styled(format!("{} ", crew_motion::mark(crew_motion::step())), accent())];
        spans.extend(crew_motion::lit("makes room", crew_motion::step()));
        spans
    }
}

fn size(spans: &[Span]) -> usize { spans.iter().map(Span::width).sum() }

fn rows(roles: &[Role], solo: bool, sel: usize, width: usize) -> Vec<crew_list::Row> {
    let widest = |of: &dyn Fn(&Role) -> usize| roles.iter().map(of).max().unwrap_or(0);
    let (titles, agents) = (widest(&|role| role.title.width()), widest(&|role| role.agent.name().len()));
    let (texts, last) = (widest(&|role| if role.share.is_some() { role.text.width() } else { 0 }), widest(&|role| size(&role.state())));
    // What gives way: the agent, then half of the bar, then when it made room, then the bar.
    let whole = |cells: usize, agent: bool, last: usize| MARK + titles + 2 + if agent { agents + 2 } else { 0 } + cells + 5 + 2 + texts + if last > 0 { last + 2 } else { 0 };
    let (cells, agent, last) = [(20, !solo, last), (20, false, last), (10, false, last), (10, false, 0)].into_iter()
        .find(|(cells, agent, last)| whole(*cells, *agent, *last) <= width).unwrap_or((0, false, 0));
    roles.iter().enumerate().map(|(at, role)| {
        // Solo's agents go by their names, and by their colors.
        let own = if solo { theme::agent(role.agent) } else { bold() };
        let mut spans = vec![Span::styled(format!("{:<titles$}  ", role.title), crew_list::name(at == sel, own))];
        if agent { spans.push(Span::styled(format!("{:<agents$}  ", role.agent.name()), theme::agent(role.agent))); }
        let before = size(&spans);
        let used = match role.share {
            Some(share) => {
                spans.extend(if cells > 0 { bar(share, cells) } else { Vec::new() });
                spans.push(Span::styled(format!("{:>4}%", (share * 100.0).round() as u64), theme::quota(share)));
                spans.push(Span::raw("  "));
                Span::styled(role.text.clone(), dim())
            }
            None => Span::styled(role.text.clone(), dim()),
        };
        // Without a place for it, what it does now matters more than how much there was.
        if last == 0 && role.makes { spans.extend(role.state()); return crew_list::Row::of(at, spans); }
        spans.push(used);
        if last > 0 {
            let end = before + cells + 5 + 2 + texts + 2;
            spans.push(Span::raw(" ".repeat(end.saturating_sub(size(&spans)))));
            spans.extend(role.state());
        }
        crew_list::Row::of(at, spans)
    }).collect()
}
