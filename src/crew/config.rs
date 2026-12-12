#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_validate_and_defaults_include_tester() -> anyhow::Result<()> {
        let cfg = CrewConfig::default();
        assert_eq!(cfg.preset("default")?[&Role::Tester].as_ref().unwrap().model, "sonnet");
        assert!(cfg.preset("cheap")?[&Role::Tester].is_none());
        assert_eq!(cfg.preset("review-only")?[&Role::Executor].as_ref().unwrap().effort, "low");
        let cfg: CrewConfig = toml::from_str("[presets.custom]\nexecutor='off'\n")?;
        assert!(cfg.validate().is_err());
        let cfg: CrewConfig = toml::from_str("[presets.cheap]\ntester='codex:gpt-6.1-sol:low'\n")?;
        assert!(cfg.preset("cheap")?[&Role::Tester].is_some());
        Ok(())
    }
}

use super::model::{Approvals, Changes, Check, Questions, Role};
use crate::model::AgentKind;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RoleConfig {
    pub agent: AgentKind,
    pub model: String,
    pub effort: String,
    #[serde(default)]
    pub subagents: Vec<String>,
}

impl RoleConfig {
    fn parse(value: &str) -> Result<Option<Self>> {
        if value == "off" {
            return Ok(None);
        }
        let (agent, tail) = value.split_once(':').context("expected agent:model:effort or off")?;
        let (model, tail) = tail.split_once(':').context("expected agent:model:effort or off")?;
        // An optional fourth part lists the role's subagents: agent:model:effort:name,name
        let (effort, subagents) = tail.split_once(':').map_or((tail, ""), |(effort, subagents)| (effort, subagents));
        let config = Self {
            agent: AgentKind::parse(agent).context("unknown crew agent")?,
            model: model.into(),
            effort: effort.into(),
            subagents: subagents.split(',').filter(|name| !name.is_empty()).map(String::from).collect(),
        };
        config.validate()?;
        Ok(Some(config))
    }

    fn validate(&self) -> Result<()> {
        for value in [&self.model, &self.effort] {
            ensure!(!value.is_empty() && !value.contains([':', '/', '\\'])
                && !value.chars().any(|c| c.is_whitespace() || c.is_control()), "invalid crew model or effort");
        }
        for name in &self.subagents {
            ensure!(!name.is_empty() && !name.contains([':', ',', '/', '\\'])
                && !name.chars().any(|c| c.is_whitespace() || c.is_control()), "invalid crew subagent name");
        }
        Ok(())
    }
}

pub type Roles = BTreeMap<Role, Option<RoleConfig>>;

pub fn validate_roles(roles: &Roles) -> Result<()> {
    for role in Role::ALL {
        match roles.get(&role).and_then(Option::as_ref) {
            Some(spec) => spec.validate().with_context(|| format!("{role}"))?,
            None => ensure!(!role.required(), "{role} is required"),
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct CrewConfig {
    pub approvals: Approvals,
    pub changes: Changes,
    pub test: Check,
    pub review: Check,
    pub questions: Questions,
    pub max_questions_per_task: u32,
    pub max_tries: u32,
    pub budget_tokens: u64,
    pub budget_minutes: u64,
    pub notify: bool,
    pub snapshot_max_files: usize,
    pub snapshot_max_file_mb: u64,
    pub roles: BTreeMap<Role, RoleConfig>,
    pub presets: BTreeMap<String, BTreeMap<Role, String>>,
}

impl Default for CrewConfig {
    fn default() -> Self {
        Self {
            approvals: Approvals::Auto, changes: Changes::Snapshots, test: Check::Auto, review: Check::Auto,
            questions: Questions::Ask, max_questions_per_task: 3, max_tries: 3, budget_tokens: 600_000,
            budget_minutes: 120, notify: false, snapshot_max_files: 20_000, snapshot_max_file_mb: 5,
            roles: BTreeMap::new(), presets: BTreeMap::new(),
        }
    }
}

impl CrewConfig {
    pub fn preset(&self, name: &str) -> Result<Roles> {
        let defaults = ["claude:haiku:low", "claude:opus:high", "codex:gpt-6.2-sol:medium",
            "claude:sonnet:medium", "agy:gemini-4-hydrogen:high"];
        let specs = match name {
            "default" => defaults,
            "cheap" => ["claude:haiku:low", "off", "codex:gpt-6.1-sol:medium", "off", "claude:sonnet:medium"],
            "review-only" => ["claude:haiku:low", "off", "codex:gpt-6.1-sol:low", "codex:gpt-6.1-sol:low", "claude:opus:high"],
            _ if self.presets.contains_key(name) => defaults,
            _ => anyhow::bail!("unknown crew preset {name}"),
        };
        let custom = self.presets.get(name);
        Role::ALL.into_iter().zip(specs).map(|(role, spec)| {
            let value = custom.and_then(|preset| preset.get(&role)).map_or(spec, String::as_str);
            let config = RoleConfig::parse(value).with_context(|| format!("crew preset {name}, role {role}"))?;
            ensure!(!role.required() || config.is_some(), "{role} is required");
            Ok((role, config))
        }).collect()
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(self.max_tries > 0 && self.max_questions_per_task > 0, "crew limits must be positive");
        ensure!(self.budget_tokens > 0 && self.budget_minutes > 0, "crew budgets must be positive");
        ensure!(self.snapshot_max_files > 0 && self.snapshot_max_file_mb > 0, "snapshot limits must be positive");
        for name in self.presets.keys() {
            self.preset(name)?;
        }
        for config in self.roles.values() {
            config.validate()?;
        }
        Ok(())
    }
}
