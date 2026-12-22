//! The form of one crew role on the Settings Crew tab.

use super::input::Input;
use crate::crew::def::{Access, COORDINATOR, RoleDef, RunRule};
use crate::live::{ModelInfo, State};
use crate::model::AgentKind;
use crossterm::event::{KeyCode, KeyEvent};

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
    pub crew: String,
    pub role: String,
    def: RoleDef,
    pub job: Input,
    pub field: Field,
    pub error: Option<String>,
}

/// The value `by` steps from `current`, around the ends; an unknown one steps to the first.
fn step<T: PartialEq + Clone>(options: &[T], current: &T, by: isize) -> T {
    let n = options.len() as isize;
    let at = options.iter().position(|o| o == current).map_or(0, |i| (i as isize + by).rem_euclid(n));
    options[at as usize].clone()
}

impl RoleForm {
    pub fn new(crew: String, role: String, def: RoleDef) -> Self {
        let job = Input::from(def.job.clone());
        Self { crew, role, def, job, field: Field::Agent, error: None }
    }

    pub fn agent(&self) -> AgentKind {
        self.def.agent
    }

    /// The fields that can change: the Coordinator always writes and is never lean, and only
    /// Claude's subagents can be switched off.
    pub fn fields(&self) -> Vec<Field> {
        use Field::*;
        let lead = self.role == COORDINATOR;
        [Agent, Model, Effort, Access, Run, Subagents, Lean, Job].into_iter().filter(|field| match field {
            Access | Run | Lean => !lead,
            Subagents => self.def.agent == AgentKind::Claude,
            _ => true,
        }).collect()
    }

    /// The role as the form has it.
    pub fn result(&self) -> RoleDef {
        RoleDef { job: self.job.trim().to_string(), ..self.def.clone() }
    }

    /// What a field shows, with the state of the agent's catalog for model and effort.
    pub fn value(&self, field: Field, catalog: &State<Vec<ModelInfo>>) -> String {
        let def = &self.def;
        let own = |value: &str| {
            let value = if value.is_empty() { "default" } else { value };
            match catalog {
                State::Ready(..) => value.to_string(),
                State::Loading => format!("{value} · loading"),
                State::Unavailable(reason) => format!("{value} · unavailable: {reason}"),
            }
        };
        let yes = |on: bool| if on { "yes" } else { "no" };
        match field {
            Field::Agent => def.agent.name().into(),
            Field::Model => own(&def.model),
            Field::Effort => own(&def.effort),
            Field::Access => def.access.as_str().into(),
            Field::Run => def.run.as_str().replace('_', " "),
            Field::Subagents => yes(def.subagents).into(),
            Field::Lean => match def.lean {
                Some(on) => yes(on).into(),
                None => format!("default ({})", yes(def.is_lean())),
            },
            Field::Job => self.job.to_string(),
        }
    }

    /// Up, down and the changes of a field; `agents` are the ones to choose from.
    pub fn key(&mut self, key: KeyEvent, agents: &[AgentKind], catalog: &State<Vec<ModelInfo>>) {
        let fields = self.fields();
        let at = fields.iter().position(|f| *f == self.field).unwrap_or(0);
        match key.code {
            KeyCode::Up | KeyCode::BackTab => self.field = fields[at.saturating_sub(1)],
            KeyCode::Down | KeyCode::Tab => self.field = fields[(at + 1).min(fields.len() - 1)],
            _ if self.field == Field::Job => {
                self.job.key_line(key);
                self.error = None;
            }
            KeyCode::Left => self.change(-1, agents, catalog),
            KeyCode::Right | KeyCode::Char(' ') => self.change(1, agents, catalog),
            _ => {}
        }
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
                    def.subagents |= agent != AgentKind::Claude;
                }
            }
            Field::Model if !models.is_empty() => {
                let ids: Vec<String> = std::iter::once(String::new()).chain(models.iter().map(|m| m.id.clone())).collect();
                def.model = step(&ids, &def.model, by);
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

/// The default and the efforts of `model`, or of the agent's default model.
fn efforts(models: &[ModelInfo], model: &str) -> Vec<String> {
    let found = models.iter().find(|m| if model.is_empty() { m.default } else { m.id == model });
    std::iter::once(String::new()).chain(found.into_iter().flat_map(|m| m.efforts.clone())).collect()
}
