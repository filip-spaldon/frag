//! `/roles` of the crew window: who plays which role in this crew, and what the user changes about it.

use super::{crew_motion, crew_talk};
use super::crew_chosen::Chosen;
use super::role_form::{NameForm, RoleForm};
use super::theme::{self, accent, bold, dim, warn};
use crate::crew::db::{Command, JobState, State};
use crate::crew::def::{COORDINATOR, CrewDef, RoleDef, RunRule};
use crate::crew::view::View;
use crate::model::AgentKind;
use anyhow::Result;
use ratatui::text::{Line, Span};
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Roles {
    pub sel: Chosen,
    /// The first line shown.
    pub top: usize,
    pub form: Option<Box<RoleForm>>,
    /// The name of the preset these roles are saved as.
    pub name: Option<Box<NameForm>>,
}

/// A role as it is now, and what the user has made of it since.
pub(super) struct Row {
    pub name: String,
    pub def: RoleDef,
    pub on: bool,
    /// None: it stays. Without a definition it is turned off.
    next: Option<Option<RoleDef>>,
    again: Option<RoleDef>,
    /// It works at this moment.
    works: bool,
}

impl Row {
    /// What it is once every change is done.
    pub fn wanted(&self) -> (&RoleDef, bool) {
        match &self.next {
            Some(Some(def)) => (def, true),
            Some(None) => (self.again.as_ref().unwrap_or(&self.def), false),
            None => (&self.def, self.on),
        }
    }
}

impl Row {
    /// It works at this moment: a change takes effect from its next turn.
    pub fn works(&self) -> bool { self.works }

    pub fn agents(&self) -> Vec<AgentKind> { [self.def.agent, self.wanted().0.agent].into() }
}

/// The Coordinator first, then the others with those that are turned off. `sent`: the commands the crew has not done yet.
pub(super) fn rows<'a>(view: &View, sent: impl Iterator<Item = &'a Command>) -> Vec<Row> {
    let sent = sent.filter_map(|command| if let Command::SetRole { name, role } = command { Some((name.clone(), role.clone())) } else { None });
    let mut next = view.next_roles.clone();
    // Those that come only with the change of another one.
    let mut come = BTreeMap::new();
    if view.def.solo {
        let mut def = view.def.clone();
        for (name, role) in next { match role { Some(role) => _ = def.roles.insert(name, role), None => _ = def.roles.remove(&name) } }
        for (name, role) in sent { if let Some(role) = role { def = def.solo_with(&name, role); } }
        next = view.def.roles.iter().map(|(name, role)| (name, role, def.roles.get(name)))
            .filter(|(_, role, wanted)| Some(*role) != *wanted).map(|(name, _, wanted)| (name.clone(), wanted.cloned())).collect();
        come = def.roles.into_iter().filter(|(name, _)| !view.def.roles.contains_key(name)).collect();
    } else { next.extend(sent); }
    // Turned on again a role that is still to be turned off is what the user wanted last.
    let again = |name: &String| view.off_roles.get(name).cloned();
    let all: BTreeMap<&String, (&RoleDef, bool)> = view.off_roles.iter().map(|(name, def)| (name, (def, false)))
        .chain(view.def.roles.iter().map(|(name, def)| (name, (def, true)))).collect();
    let runs = |name: &str| view.jobs.values().any(|job| job.job.state == JobState::Runs && job.job.role == name);
    let any = view.jobs.values().any(|job| job.job.state == JobState::Runs);
    let works = |name: &str| view.state == State::Works && if name == COORDINATOR { !any } else { runs(name) };
    let mut rows: Vec<Row> = all.into_iter().map(|(name, (def, on))| Row { name: name.clone(), def: def.clone(), on, next: next.remove(name), again: again(name), works: works(name) }).collect();
    rows.extend(come.into_iter().map(|(name, def)| Row { name, def, on: true, next: None, again: None, works: false }));
    rows.sort_by_key(|row| (row.name != COORDINATOR, view.def.solo.then(|| AgentKind::ALL.iter().position(|agent| *agent == row.def.agent))));
    rows
}

pub(super) fn names(rows: &[Row]) -> Vec<String> { rows.iter().map(|row| row.name.clone()).collect() }

/// The crew as the user wants it: with the roles that are on, once every change is done.
pub(super) fn wanted(view: &View, rows: &[Row]) -> CrewDef {
    let roles = rows.iter().map(|row| (row, row.wanted())).filter(|(_, (_, on))| *on).map(|(row, (def, _))| (row.name.clone(), def.clone())).collect();
    CrewDef { roles, ..view.def.clone() }
}

/// Whether the crew is still whole with this change. The crew itself checks it again.
pub(super) fn check(view: &View, rows: &[Row], name: &str, role: Option<&RoleDef>) -> Result<()> {
    let mut def = wanted(view, rows);
    match role { Some(role) => _ = def.roles.insert(name.into(), role.clone()), None => _ = def.roles.remove(name) }
    def.validate()
}

/// The lines with the row each belongs to. `shown` names the model and the effort of a role.
/// `solo`: Solo as the user wants it, then the rows are its agents.
pub(super) fn lines(rows: &[Row], solo: Option<&CrewDef>, sel: usize, width: usize, shown: &dyn Fn(&RoleDef) -> (String, String)) -> Vec<(Line<'static>, Option<usize>)> {
    let head = if solo.is_some() { "Changes here are for this session only. Settings, Solo has what a new one starts with." }
        else { "Changes here are for this crew only. s saves them as a preset, which a new crew can start with." };
    let mut lines: Vec<_> = crew_talk::marked("", head, dim(), width, usize::MAX).into_iter().map(|line| (line, None)).collect();
    lines.push((Line::default(), None));
    let widest = |text: fn(&Row) -> usize| rows.iter().map(text).max().unwrap_or(0) + 2;
    let (names, agents) = (widest(|row| row.name.chars().count()) + 2, widest(|row| row.def.agent.name().len()));
    for (at, row) in rows.iter().enumerate() {
        let (name, def) = (&row.name, &row.def);
        let mark = if at == sel { Span::styled("▌ ", accent()) } else { Span::raw("  ") };
        // Solo's agent goes by its own name.
        let lead = solo.is_some() && name == COORDINATOR;
        let head = if lead { def.agent.name().to_owned() } else { solo.map_or_else(|| crate::crew::def::role_name(name), |solo| solo.title(name)) };
        let agent = match solo { Some(_) if lead => "", Some(_) => "helper", None => def.agent.name() };
        let mut title = vec![mark, Span::styled(head.clone(), if !row.on { dim() } else if lead { theme::agent(def.agent).patch(bold()) } else { bold() }),
            Span::styled(format!("{:<1$}", if row.works { format!(" {}", crew_motion::mark(crew_motion::step())) } else { String::new() }, names.saturating_sub(head.chars().count())), accent()),
            Span::styled(format!("{agent:<agents$}"), if row.on && solo.is_none() { theme::agent(def.agent) } else { dim() })];
        title.push(if row.on {
            let (model, effort) = shown(def);
            let spec = format!("model: {model} · effort: {effort}");
            Span::raw(super::ui::head_fit(&spec, width.saturating_sub(2 + names + agents)))
        } else { Span::styled("off", warn()) });
        let mut text = vec![Line::from(title)];
        match &row.next {
            Some(Some(next)) => {
                let (model, effort) = shown(next);
                let next = format!("{} · model: {model} · effort: {effort}, once its work has ended", next.agent.name());
                text.extend(crew_talk::marked("    → ", &next, accent(), width, usize::MAX));
            }
            Some(None) => text.extend(crew_talk::marked("    → ", "off, once its work has ended", accent(), width, usize::MAX)),
            None => {}
        }
        if solo.is_none() {
            let subagents = if def.subagents { "yes" } else { "no" };
            let run = match def.run { RunRule::OnRequest => "on request", RunRule::AfterChanges => "after changes" };
            let work = if name == COORDINATOR { String::new() } else { format!("access: {} · run: {run} · ", def.access.as_str()) };
            text.extend(crew_talk::marked("    ", &format!("{work}own subagents: {subagents}"), dim(), width, usize::MAX));
        }
        if !def.job.is_empty() { text.extend(crew_talk::marked("    ", &def.job, dim(), width, usize::MAX)); }
        if at > 0 { lines.push((Line::default(), None)); }
        lines.extend(text.into_iter().map(|line| (line, Some(at))));
    }
    lines
}
