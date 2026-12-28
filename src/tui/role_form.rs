//! What the Settings Crew tab and `/roles` of a crew ask: the form of a role, a new name, a yes or no.

use super::input::Input;
use super::ui::grapheme_cells;
use crate::crew::def::{Access, COORDINATOR, CrewDef, NAME_RULE, RoleDef, RunRule, valid_name};
use crate::live::{ModelInfo, State, shown_spec};
use crate::model::AgentKind;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::cell::Cell;

/// A step that waits for a yes.
pub enum Ask {
    Bypass(String),
    /// Bypass for Solo, and the mode it has now.
    SoloBypass(crate::crew::def::Mode),
    RemoveRole { crew: String, role: String },
    RemoveCrew(String),
    /// Turning crews off stops this many that run.
    CrewsOff(usize),
    RemoveWorkspace { name: String, pending: Vec<crate::sync::PendingRemoval> },
}

pub enum NewName {
    /// A role of this crew.
    Role(String),
    /// A copy of this crew.
    Copy(String),
    /// A preset with the roles a running crew has now.
    Preset,
}

/// The name of a new role or crew, checked while it is typed.
pub struct NameForm {
    pub what: NewName,
    pub input: Input,
    taken: Vec<String>,
}

impl NameForm {
    pub fn new(what: NewName, taken: Vec<String>) -> Self {
        Self { what, input: Input::default(), taken }
    }

    pub fn label(&self) -> String {
        match &self.what {
            NewName::Role(crew) => format!("New role of {crew}:"),
            NewName::Copy(from) => format!("Copy {from} as:"),
            NewName::Preset => "Save these roles as the preset:".into(),
        }
    }

    /// Why the name cannot be used.
    pub fn problem(&self) -> Option<String> {
        let name = self.input.text();
        if !valid_name(name) {
            Some(NAME_RULE.into())
        } else {
            self.taken.iter().any(|taken| taken == name).then(|| format!("'{name}' exists already"))
        }
    }
}

/// The rows of `text` on the screen, as byte ranges without the line break: broken at `\n` and
/// wrapped at `width` columns, after a space where there is one. A space the row has no room for stays at its end, out of sight:
/// no row begins with one.
pub fn rows(text: &str, width: usize) -> Vec<(usize, usize)> {
    let (mut rows, mut start, mut used, mut space) = (Vec::new(), 0, 0, None);
    for (at, cells) in grapheme_cells(text) {
        let c = text[at..].chars().next();
        if c == Some('\n') || text[at..].starts_with("\r\n") {
            rows.push((start, at));
            let end = at + text[at..].find('\n').unwrap_or(0) + 1;
            (start, used, space) = (end, 0, None);
            continue;
        }
        if used + cells > width && at > start && c == Some(' ') {
            space = Some(at + 1);
            continue;
        }
        if used + cells > width && at > start {
            let cut = space.filter(|&cut| cut > start).unwrap_or(at);
            rows.push((start, cut));
            start = cut;
            used = grapheme_cells(&text[start..at]).iter().map(|(_, cells)| cells).sum();
            space = None;
        }
        used += cells;
        if c == Some(' ') {
            space = Some(at + 1);
        }
    }
    rows.push((start, text.len()));
    rows
}

/// The row of `cursor` and its column, at most `width`.
pub fn position(text: &str, rows: &[(usize, usize)], cursor: usize, width: usize) -> (usize, usize) {
    let row = rows.iter().rposition(|&(start, _)| start <= cursor).unwrap_or(0);
    let column = grapheme_cells(&text[rows[row].0..cursor]).iter().map(|(_, cells)| cells).sum::<usize>();
    (row, column.min(width))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Field {
    Agent,
    Model,
    Effort,
    Access,
    Run,
    Subagents,
    Lean,
    Job,
}

pub struct RoleForm {
    pub btw: bool,
    /// Of an agent of Solo: the definition as it was when the form opened.
    pub solo: Option<Box<CrewDef>>,
    pub crew: String,
    pub role: String,
    def: RoleDef,
    /// The role as it was when the form opened; None for a new one.
    pub original: Option<RoleDef>,
    pub job: Input,
    /// Columns of the job's text on the screen, for `↑↓`.
    pub job_width: Cell<usize>,
    pub field: Field,
    pub error: Option<String>,
}

/// The value `by` steps from `current`, around the ends; an unknown one steps to the first. Without
/// options it stays.
fn step<T: PartialEq + Clone>(options: &[T], current: &T, by: isize) -> T {
    if options.is_empty() {
        return current.clone();
    }
    let n = options.len() as isize;
    let at = options.iter().position(|o| o == current).map_or(0, |i| (i as isize + by).rem_euclid(n));
    options[at as usize].clone()
}

impl RoleForm {
    pub fn new(crew: String, role: String, def: RoleDef) -> Self {
        let job = Input::from(def.job.clone());
        let original = Some(def.clone());
        Self { btw: false, solo: None, crew, role, def, original, job, job_width: Cell::new(60), field: Field::Agent, error: None }
    }

    /// The form of an agent of Solo. `whose` stands behind the name: what a change is for.
    pub fn solo(whose: &str, role: &str, def: CrewDef) -> Option<Self> {
        let spec = def.roles.get(role)?.clone();
        let mut form = Self::new(whose.into(), role.into(), spec);
        // One that helps stays what it is: all agents are there already.
        if role != COORDINATOR { form.field = Field::Model; }
        form.solo = Some(Box::new(def));
        Some(form)
    }

    pub fn title(&self) -> String {
        if self.btw { return "btw · only reads".into(); }
        if self.solo.is_some() { return if self.role == COORDINATOR { format!("Agent · {}", self.crew) } else { format!("Helper {} · {}", self.def.agent.name(), self.crew) }; }
        let new = if self.original.is_none() { "new · " } else { "" };
        format!("{} · {new}crew {}", self.role, self.crew)
    }

    /// The form of a role that is not saved yet.
    pub fn added(crew: String, role: String) -> Self {
        let def = RoleDef { agent: AgentKind::Codex, model: String::new(), effort: String::new(), job: String::new(),
            access: Access::Read, run: RunRule::OnRequest, subagents: true, lean: None };
        Self { original: None, ..Self::new(crew, role, def) }
    }

    pub fn agent(&self) -> AgentKind {
        self.def.agent
    }

    /// The fields that can change: the Coordinator always writes and is never lean, and not every
    /// agent can switch its subagents off.
    pub fn fields(&self) -> Vec<Field> {
        use Field::*;
        let lead = self.role == COORDINATOR;
        if self.solo.is_some() && !lead { return vec![Model, Effort]; }
        if self.btw || self.solo.is_some() { return vec![Agent, Model, Effort]; }
        [Agent, Model, Effort, Access, Run, Subagents, Lean, Job].into_iter().filter(|field| match field {
            Access | Run | Lean => !lead,
            Subagents => self.def.agent.can_be_alone(),
            _ => true,
        }).collect()
    }

    /// The role as the form has it.
    pub fn result(&self) -> RoleDef {
        // An untouched job stays as written, also with the line break a TOML block ends with.
        let job = if self.job.text() == self.def.job { self.def.job.clone() } else { self.job.trim().to_string() };
        RoleDef { job, ..self.def.clone() }
    }

    /// What a field shows, with the state of the agent's catalog for model and effort.
    pub fn value(&self, field: Field, catalog: &State<Vec<ModelInfo>>) -> String {
        let def = &self.def;
        let (model, effort) = shown_spec(catalog, &def.model, &def.effort);
        let own = |value: String| {
            match catalog {
                State::Ready(..) => value,
                State::Loading => format!("{value} · loading"),
                State::Unavailable(reason) => format!("{value} · unavailable: {reason}"),
            }
        };
        let yes = |on: bool| if on { "yes" } else { "no" };
        match field {
            Field::Agent => def.agent.name().into(),
            Field::Model => own(model),
            Field::Effort => own(effort),
            Field::Access => def.access.as_str().into(),
            Field::Run => def.run.as_str().replace('_', " "),
            Field::Subagents => yes(def.subagents).into(),
            Field::Lean => match def.lean {
                Some(on) => yes(on).into(),
                None => format!("default ({})", yes(def.is_lean())),
            },
            Field::Job => self.job.text().replace(char::is_control, " "),
        }
    }

    /// Up, down and the changes of a field; `agents` are the ones to choose from.
    pub fn key(&mut self, key: KeyEvent, agents: &[AgentKind], catalog: &State<Vec<ModelInfo>>) {
        let fields = self.fields();
        let at = fields.iter().position(|f| *f == self.field).unwrap_or(0);
        let job = self.field == Field::Job;
        if !job && key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
            return;
        }
        match key.code {
            KeyCode::Up if job && self.job_row(-1) => {}
            KeyCode::Down if job => _ = self.job_row(1),
            KeyCode::Up | KeyCode::BackTab => self.field = fields[at.saturating_sub(1)],
            KeyCode::Down | KeyCode::Tab => self.field = fields[(at + 1).min(fields.len() - 1)],
            KeyCode::Enter if job => self.insert("\n"),
            KeyCode::Char('j') if job && key.modifiers.contains(KeyModifiers::CONTROL) => self.insert("\n"),
            _ if job => {
                self.job.key_line(key);
                self.error = None;
            }
            KeyCode::Left => self.change(-1, agents, catalog),
            KeyCode::Right | KeyCode::Char(' ') => self.change(1, agents, catalog),
            _ => {}
        }
    }

    fn insert(&mut self, text: &str) {
        let at = self.job.before_cursor().len();
        if self.job.replace(at..at, text) {
            self.error = None;
        }
    }

    /// Text pasted into the job keeps its lines.
    pub fn paste(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n").replace('\t', " ");
        self.insert(&text.replace(|c: char| c.is_control() && c != '\n', ""));
    }

    /// Moves the cursor a row up or down in the job; false when there is none.
    fn job_row(&mut self, by: isize) -> bool {
        let text = self.job.text();
        let rows = rows(text, self.job_width.get());
        let (row, column) = position(text, &rows, self.job.before_cursor().len(), self.job_width.get());
        let Some(to) = row.checked_add_signed(by).filter(|&to| to < rows.len()) else { return false };
        let (start, end) = rows[to];
        let mut used = 0;
        let cells = grapheme_cells(&text[start..end]);
        let at = cells.iter().find(|(_, cells)| {
            used += cells;
            used > column
        });
        // Where a row is only wrapped, its end is the start of the next one.
        let wrapped = rows.get(to + 1).is_some_and(|&(next, _)| next == end);
        let last = if wrapped { cells.last().map_or(0, |&(at, _)| at) } else { end - start };
        self.job.place(start + at.map_or(last, |&(at, _)| at));
        true
    }

    fn change(&mut self, by: isize, agents: &[AgentKind], catalog: &State<Vec<ModelInfo>>) {
        let models: &[ModelInfo] = match catalog {
            State::Ready(models, _) => models,
            _ => &[],
        };
        let def = &mut self.def;
        match self.field {
            Field::Agent => {
                let agent = step(agents, &def.agent, by);
                if agent != def.agent {
                    (def.agent, def.model, def.effort) = (agent, String::new(), String::new());
                    def.subagents |= !agent.can_be_alone();
                    // In Solo the other one comes over as it is, when the two change places.
                    if let Some(solo) = &self.solo {
                        let was = self.original.as_ref().filter(|was| was.agent == agent).or_else(|| solo.roles.get(agent.as_str()));
                        if let Some(was) = was { (def.model, def.effort) = (was.model.clone(), was.effort.clone()); }
                    }
                }
            }
            Field::Model if !models.is_empty() => {
                // The agent's default is one of them, so it needs no entry of its own, unless nobody knows it.
                let default = models.iter().find(|m| m.default).map_or("", |m| &m.id);
                let ids: Vec<String> = default.is_empty().then(String::new).into_iter().chain(models.iter().map(|m| m.id.clone())).collect();
                let now = if def.model.is_empty() { default } else { &def.model }.to_owned();
                let next = step(&ids, &now, by);
                // A role that followed the agent's default does so again when the user comes back to it.
                let followed = self.original.as_ref().is_none_or(|was| was.agent != def.agent || was.model.is_empty());
                def.model = if next == default && followed { String::new() } else { next };
                // An effort the new model does not have goes back to the default.
                if !efforts(models, &def.model).contains(&def.effort) {
                    def.effort.clear();
                }
            }
            Field::Effort if !models.is_empty() => def.effort = step(&efforts(models, &def.model), &def.effort, by),
            Field::Access => def.access = step(&Access::ALL, &def.access, by),
            Field::Run => def.run = step(&[RunRule::OnRequest, RunRule::AfterChanges], &def.run, by),
            Field::Subagents => def.subagents = !def.subagents,
            Field::Lean => def.lean = step(&[None, Some(true), Some(false)], &def.lean, by),
            _ => {}
        }
        self.error = None;
    }
}

/// The values a field of `def` can have, each with the role it makes. The model and the effort come from the agent's own list.
pub(super) fn options(def: &RoleDef, field: Field, agents: &[AgentKind]) -> Vec<(String, RoleDef)> {
    let yes = |on: bool| if on { "yes" } else { "no" }.to_owned();
    match field {
        // One that is turned off for new crews can stay.
        Field::Agent => AgentKind::ALL.into_iter().filter(|agent| *agent == def.agent || agents.contains(agent)).map(|agent| {
            if agent == def.agent { return (agent.name().into(), def.clone()); }
            (agent.name().into(), RoleDef { agent, model: String::new(), effort: String::new(), subagents: def.subagents || !agent.can_be_alone(), ..def.clone() })
        }).collect(),
        Field::Access => Access::ALL.into_iter().map(|access| (access.as_str().into(), RoleDef { access, ..def.clone() })).collect(),
        Field::Run => [RunRule::OnRequest, RunRule::AfterChanges].into_iter().map(|run| (run.as_str().replace('_', " "), RoleDef { run, ..def.clone() })).collect(),
        Field::Subagents => [true, false].into_iter().map(|subagents| (yes(subagents), RoleDef { subagents, ..def.clone() })).collect(),
        Field::Lean => [None, Some(true), Some(false)].into_iter().map(|lean| {
            let role = RoleDef { lean, ..def.clone() };
            (lean.map_or_else(|| format!("default ({})", yes(role.is_lean())), yes), role)
        }).collect(),
        Field::Model | Field::Effort | Field::Job => Vec::new(),
    }
}

/// The default and the efforts of `model`, or of the agent's default model.
pub(super) fn efforts(models: &[ModelInfo], model: &str) -> Vec<String> {
    let found = models.iter().find(|m| if model.is_empty() { m.default } else { m.id == model });
    std::iter::once(String::new()).chain(found.into_iter().flat_map(|m| m.efforts.clone())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coming_back_to_the_default_model_follows_the_agent_again() {
        let model = |id: &str, default| ModelInfo { id: id.into(), resolved: id.into(), default, ..ModelInfo::default() };
        let models = State::Ready(vec![model("opus", true), model("sonnet", false)], 0);
        for (was, back) in [("", ""), ("opus", "opus")] {
            let mut def = RoleForm::added("default".into(), "tester".into()).def;
            def.model = was.into();
            let mut form = RoleForm::new("default".into(), "tester".into(), def);
            form.field = Field::Model;
            form.change(1, &[], &models);
            assert_eq!(form.def.model, "sonnet");
            form.change(-1, &[], &models);
            assert_eq!(form.def.model, back);
        }
    }
}
