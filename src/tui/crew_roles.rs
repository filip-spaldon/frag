//! `/roles` and `/agent` of the crew window: who works here, and what the user changes about it.

use super::crew_chosen::Chosen;
use super::crew_list::{self, MARK};
use super::role_form::{Field, NameForm, RoleForm};
use super::theme::{self, bold, dim, key, plain, warn};
use super::ui::head_fit;
use crate::crew::db::{Command, JobState, State};
use crate::crew::def::{COORDINATOR, CrewDef, RoleDef, RunRule};
use crate::crew::view::View;
use crate::model::AgentKind;
use anyhow::Result;
use ratatui::style::{Modifier, Style};
use ratatui::text::Span;
use std::collections::BTreeMap;
use unicode_width::UnicodeWidthStr;

#[derive(Default)]
pub(super) struct Roles {
    pub sel: Chosen,
    /// The value `←→` has chosen.
    pub col: Col,
    /// The list of values that is open.
    pub values: Option<Values>,
    /// What the role is told to do, which needs room.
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
    let mut sent = sent.filter_map(|command| if let Command::SetRole { name, role } = command { Some((name.clone(), role.clone())) } else { None });
    let mut next = view.next_roles.clone();
    // Those that come only with the change of another one.
    let mut come = BTreeMap::new();
    if view.def.solo {
        let mut def = view.def.clone();
        for (name, role) in next { match role { Some(role) => _ = def.roles.insert(name, role), None => _ = def.roles.remove(&name) } }
        for (name, role) in sent.by_ref() { if let Some(role) = role { def = def.solo_with(&name, role); } }
        next = view.def.roles.iter().map(|(name, role)| (name, role, def.roles.get(name)))
            .filter(|(_, role, wanted)| Some(*role) != *wanted).map(|(name, _, wanted)| (name.clone(), wanted.cloned())).collect();
        come = def.roles.into_iter().filter(|(name, _)| !view.def.roles.contains_key(name)).collect();
    }
    // Turned on again a role that is still to be turned off is what the user wanted last.
    let mut again = view.off_roles.clone();
    if !view.def.solo {
        for (name, role) in sent {
            if role.is_none() && let Some(Some(last)) = next.get(&name) { again.insert(name.clone(), last.clone()); }
            next.insert(name, role);
        }
    }
    let again = |name: &String| again.get(name).cloned();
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

/// A row of the list: a role, or an agent of Solo, as the user wants it, and what it was before a change that is not done yet.
pub(super) struct Entry {
    pub name: String,
    pub title: String,
    pub def: RoleDef,
    pub on: bool,
    /// Whether the user talks to it.
    pub leads: bool,
    was: RoleDef,
    was_on: bool,
    led: bool,
}

/// The one the user talks to first.
pub(super) fn entries(view: &View, rows: &[Row]) -> Vec<Entry> {
    if !view.def.solo {
        return rows.iter().map(|row| {
            let ((def, on), leads) = (row.wanted(), row.name == COORDINATOR);
            Entry { name: row.name.clone(), title: view.def.title(&row.name), def: def.clone(), on, leads, was: row.def.clone(), was_on: row.on, led: leads }
        }).collect();
    }
    let def = wanted(view, rows);
    let mut all: Vec<Entry> = def.roles.into_iter().map(|(name, def)| {
        // The same agent, also when it changes its place.
        let now = view.def.roles.get(&name).filter(|now| now.agent == def.agent).map(|now| (&name, now))
            .or_else(|| view.def.roles.iter().find(|(_, now)| now.agent == def.agent));
        let leads = name == COORDINATOR;
        let (led, was) = now.map_or_else(|| (leads, def.clone()), |(name, now)| (name == COORDINATOR, now.clone()));
        Entry { title: def.agent.name().into(), name, def, on: true, leads, was, was_on: true, led }
    }).collect();
    all.sort_by_key(|entry| (!entry.leads, AgentKind::ALL.iter().position(|agent| *agent == entry.def.agent)));
    all
}

pub(super) fn entry_names(entries: &[Entry]) -> Vec<String> { entries.iter().map(|entry| entry.name.clone()).collect() }

/// The values of a row that `←→` goes through.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub(super) enum Col { Agent, Lead, #[default] Model, Effort, More }

const SOLO: [Col; 3] = [Col::Lead, Col::Model, Col::Effort];
const CREW: [Col; 4] = [Col::Agent, Col::Model, Col::Effort, Col::More];

impl Col {
    pub fn all(solo: bool) -> &'static [Self] { if solo { &SOLO } else { &CREW } }

    pub fn step(self, solo: bool, right: bool) -> Self {
        let all = Self::all(solo);
        let at = all.iter().position(|col| *col == self).unwrap_or(0);
        all[if right { (at + 1).min(all.len() - 1) } else { at.saturating_sub(1) }]
    }

    /// What enter does with it.
    pub fn enter(self) -> &'static str {
        match self {
            Self::Agent => "Change agent",
            Self::Lead => "Make it lead",
            Self::Model => "Change model",
            Self::Effort => "Change effort",
            Self::More => "More",
        }
    }
}

/// What a list that opens over the one of the roles is about.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum What { More, Value(Field) }

/// The values one can be chosen from, for one role.
pub(super) struct Values {
    pub what: What,
    /// The role.
    pub name: String,
    /// The chosen value. None: the one in use.
    pub sel: Option<Chosen>,
    /// There was nothing to choose from when it was drawn.
    pub none: bool,
    /// The session it was opened for: Solo, and led by this agent. Another window can change that.
    pub solo: bool,
    pub lead: Option<AgentKind>,
}

impl Values {
    /// The list to go back to. None: the roles.
    pub fn back(mut self, def: &RoleDef) -> Option<Self> {
        let What::Value(field) = self.what else { return None };
        if !more(&self.name, def).contains(&field) { return None; }
        (self.sel, self.what) = (Some(Chosen::named(label(field))), What::More);
        Some(self)
    }
}

/// What a role has besides its agent, its model and its effort.
pub(super) fn more(name: &str, def: &RoleDef) -> Vec<Field> {
    let form = RoleForm::new(String::new(), name.into(), def.clone());
    form.fields().into_iter().filter(|field| !matches!(field, Field::Agent | Field::Model | Field::Effort)).collect()
}

pub(super) fn label(field: Field) -> &'static str {
    match field {
        Field::Agent => "agent",
        Field::Model => "model",
        Field::Effort => "effort",
        Field::Access => "access",
        Field::Run => "run",
        Field::Subagents => "own subagents",
        Field::Lean => "lean",
        Field::Job => "job",
    }
}

/// The number of a place in the list, for a click: a row, or one of its values.
pub(super) fn place(at: usize, col: Option<Col>) -> usize { at * PLACES + col.map_or(0, |col| col as usize + 1) }

const PLACES: usize = 8;

pub(super) fn placed(place: usize) -> (usize, Option<Col>) {
    (place / PLACES, [Col::Agent, Col::Lead, Col::Model, Col::Effort, Col::More].into_iter().find(|col| *col as usize + 1 == place % PLACES))
}

/// A value, with the one before it when it is to change.
struct Cell { was: String, now: String, style: Style }

impl Cell {
    fn width(&self) -> usize { self.was.width() + self.now.width() }
}

/// `short`: for a phone.
fn cell(entry: &Entry, col: Col, short: bool, shown: &dyn Fn(&RoleDef) -> (String, String)) -> Cell {
    let effort = |def: &RoleDef| {
        let effort = shown(def).1;
        let own = effort.strip_prefix("default (").and_then(|text| text.strip_suffix(')'));
        own.filter(|_| short).map_or_else(|| effort.clone(), str::to_owned)
    };
    let lead = |leads: bool| match (leads, short) { (true, false) => "leads", (true, true) => "lead", (false, false) => "helper", (false, true) => "help" }.to_owned();
    let more = |name: &str, def: &RoleDef| {
        let after = if name != COORDINATOR && def.run == RunRule::AfterChanges { ", after changes" } else { "" };
        format!("{}{after}", def.access.as_str())
    };
    let (was, now, style) = match col {
        Col::Agent => (entry.was.agent.name().into(), entry.def.agent.name().into(), theme::agent(entry.def.agent)),
        Col::Lead => (lead(entry.led), lead(entry.leads), if entry.leads { plain() } else { dim() }),
        Col::Model => (shown(&entry.was).0, shown(&entry.def).0, plain()),
        Col::Effort => (effort(&entry.was), effort(&entry.def), dim()),
        Col::More => (more(&entry.name, &entry.was), more(&entry.name, &entry.def), dim()),
    };
    if was == now { return Cell { was: String::new(), now, style }; }
    Cell { was: if short { "→ ".into() } else { format!("{was} → ") }, now, style: key() }
}

/// The rows of the list. `shown` names the model and the effort of a role.
pub(super) fn list(entries: &[Entry], solo: bool, sel: usize, chosen: Col, width: usize, shown: &dyn Fn(&RoleDef) -> (String, String)) -> Vec<crew_list::Row> {
    let room = width.saturating_sub(MARK + 1);
    let titles = entries.iter().map(|entry| entry.title.width()).max().unwrap_or(0).min(room.saturating_sub(8).max(4));
    let on = |entry: &&Entry| entry.on;
    let sizes = |cols: &[Col], short: bool| -> Vec<usize> { cols.iter().map(|col| entries.iter().filter(on).map(|entry| cell(entry, *col, short, shown).width()).max().unwrap_or(0)).collect() };
    // On a phone the columns beside the chosen one: `←→` brings the others.
    let narrow: &[Col] = match chosen { _ if solo => &SOLO, Col::Agent => &CREW[..2], Col::More => &CREW[2..], _ => &CREW[1..3] };
    let whole = |sizes: &[usize]| titles + sizes.iter().map(|size| size + 2).sum::<usize>();
    let one = [Col::all(solo).iter().copied().find(|col| *col == chosen).unwrap_or_default()];
    let tries = [(Col::all(solo), false), (Col::all(solo), true), (narrow, true)];
    let (cols, short) = tries.into_iter().find(|(cols, short)| whole(&sizes(cols, *short)) <= room).unwrap_or_else(|| {
        let least: Vec<usize> = sizes(narrow, true).iter().zip(narrow).map(|(size, col)| if *col == Col::Model { 6.min(*size) } else { *size }).collect();
        (if whole(&least) <= room { narrow } else { &one }, true)
    });
    let mut sizes = sizes(cols, short);
    // A long name of a model gives way.
    let over = whole(&sizes).saturating_sub(room);
    if let Some(at) = cols.iter().position(|col| *col == Col::Model) { sizes[at] = sizes[at].saturating_sub(over).max(6); }
    entries.iter().enumerate().map(|(at, entry)| {
        let own = if !entry.on { dim() } else if solo { theme::agent(entry.def.agent) } else { bold() };
        let mut spans = vec![Span::styled(format!("{:<titles$}", head_fit(&entry.title, titles)), crew_list::name(at == sel, own))];
        let mut cells = Vec::new();
        if !entry.on {
            spans.push(Span::styled(if entry.was_on { "  → off" } else { "  off" }, warn()));
            return crew_list::Row::of(at, spans);
        }
        let mut x = titles;
        for (n, (col, size)) in cols.iter().zip(&sizes).enumerate() {
            let mut cell = cell(entry, *col, short, shown);
            if n == 0 && !entry.was_on { cell.was = format!("off → {}", cell.was); }
            let now = head_fit(&cell.now, size.saturating_sub(cell.was.width()).max(1));
            let used = cell.was.width() + now.width();
            let style = if at == sel && *col == chosen { key().add_modifier(Modifier::UNDERLINED) } else { cell.style };
            spans.extend([Span::raw("  "), Span::styled(cell.was, dim()), Span::styled(now, style), Span::raw(" ".repeat(size.saturating_sub(used)))]);
            cells.push((x + 2..x + 2 + used, place(at, Some(*col))));
            x += 2 + used.max(*size);
        }
        crew_list::Row { at, spans, cells }
    }).collect()
}
