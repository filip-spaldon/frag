//! `/roles` of the crew window: who plays which role in this crew, and what the user changes about it.

use super::crew_talk;
use super::role_form::RoleForm;
use super::theme::{self, accent, bold, dim, warn};
use crate::crew::db::Command;
use crate::crew::def::{COORDINATOR, CrewDef, RoleDef, RunRule};
use crate::crew::view::View;
use anyhow::Result;
use ratatui::text::{Line, Span};
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Roles {
    /// The chosen row.
    pub sel: usize,
    /// The first line shown.
    pub top: usize,
    pub form: Option<Box<RoleForm>>,
}

/// A role as it is now, and what the user has made of it since.
pub(super) struct Row {
    pub name: String,
    pub def: RoleDef,
    pub on: bool,
    /// None: it stays. Without a definition it is turned off.
    next: Option<Option<RoleDef>>,
    again: Option<RoleDef>,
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

/// The Coordinator first, then the others with those that are turned off. `sent`: the commands the crew has not done yet.
pub(super) fn rows<'a>(view: &View, sent: impl Iterator<Item = &'a Command>) -> Vec<Row> {
    let mut next = view.next_roles.clone();
    next.extend(sent.filter_map(|command| if let Command::SetRole { name, role } = command { Some((name.clone(), role.clone())) } else { None }));
    // Turned on again a role that is still to be turned off is what the user wanted last.
    let again = |name: &String| view.off_roles.get(name).cloned();
    let all: BTreeMap<&String, (&RoleDef, bool)> = view.off_roles.iter().map(|(name, def)| (name, (def, false)))
        .chain(view.def.roles.iter().map(|(name, def)| (name, (def, true)))).collect();
    let mut rows: Vec<Row> = all.into_iter().map(|(name, (def, on))| Row { name: name.clone(), def: def.clone(), on, next: next.remove(name), again: again(name) }).collect();
    rows.sort_by_key(|row| row.name != COORDINATOR);
    rows
}

/// Whether the crew is still whole with this change. The crew itself checks it again.
pub(super) fn check(view: &View, rows: &[Row], name: &str, role: Option<&RoleDef>) -> Result<()> {
    let mut roles: BTreeMap<String, RoleDef> = rows.iter().map(|row| (row, row.wanted())).filter(|(_, (_, on))| *on)
        .map(|(row, (def, _))| (row.name.clone(), def.clone())).collect();
    match role { Some(role) => _ = roles.insert(name.into(), role.clone()), None => _ = roles.remove(name) }
    CrewDef { mode: view.def.mode, roles }.validate()
}

fn or_default(value: &str) -> &str { if value.is_empty() { "default" } else { value } }

/// The lines with the row each belongs to.
pub(super) fn lines(rows: &[Row], sel: usize, width: usize) -> Vec<(Line<'static>, Option<usize>)> {
    let head = "Changes here are for this crew only. New crews take their roles from the settings.";
    let mut lines: Vec<_> = crew_talk::marked("", head, dim(), width, usize::MAX).into_iter().map(|line| (line, None)).collect();
    for (at, row) in rows.iter().enumerate() {
        let (name, def) = (&row.name, &row.def);
        lines.push((Line::default(), None));
        let mark = if at == sel { Span::styled("▌ ", accent()) } else { Span::raw("  ") };
        let mut title = vec![mark, Span::styled(crew_talk::role_name(name), if row.on { bold() } else { dim() }), Span::styled(" · ", dim()),
            Span::styled(def.agent.name(), if row.on { theme::agent(def.agent) } else { dim() })];
        if !row.on { title.push(Span::styled(" · off", warn())); }
        let mut text = vec![Line::from(title)];
        match &row.next {
            Some(Some(next)) => text.extend(crew_talk::marked("    → ", &format!("{} · model: {} · effort: {}, once its work has ended",
                next.agent.name(), or_default(&next.model), or_default(&next.effort)), accent(), width, usize::MAX)),
            Some(None) => text.extend(crew_talk::marked("    → ", "off, once its work has ended", accent(), width, usize::MAX)),
            None => {}
        }
        if row.on {
            let subagents = if def.subagents { "yes" } else { "no" };
            let spec = format!("model: {} · effort: {} · own subagents: {subagents}", or_default(&def.model), or_default(&def.effort));
            text.extend(crew_talk::marked("    ", &spec, theme::plain(), width, usize::MAX));
            if name != COORDINATOR || !def.job.is_empty() {
                let run = match def.run { RunRule::OnRequest => "on request", RunRule::AfterChanges => "after changes" };
                let mut detail = format!("access: {} · run: {run}", def.access.as_str());
                if !def.job.is_empty() { detail.push_str(&format!(" · {}", def.job)); }
                text.extend(crew_talk::marked("    ", &detail, dim(), width, usize::MAX));
            }
        }
        lines.extend(text.into_iter().map(|line| (line, Some(at))));
    }
    lines
}
