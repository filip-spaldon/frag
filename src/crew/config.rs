#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn always_checks_parse_validate_and_round_trip() -> anyhow::Result<()> {
        let cfg: CrewConfig = toml::from_str("test = \"always\"\nreview = \"always\"")?;
        cfg.validate()?;
        assert_eq!((cfg.test, cfg.review), (Check::Always, Check::Always));
        let saved: CrewConfig = toml::from_str(&toml::to_string(&cfg)?)?;
        assert_eq!((saved.test, saved.review), (cfg.test, cfg.review));
        Ok(())
    }

    #[test]
    fn memory_mode_defaults_to_auto_and_rejects_unknown_values() -> anyhow::Result<()> {
        assert_eq!(toml::from_str::<CrewConfig>("")?.memory, Memory::Auto);
        assert_eq!(toml::from_str::<CrewConfig>("memory = 'auto'")?.memory, Memory::Auto);
        assert_eq!(toml::from_str::<CrewConfig>("memory = 'off'")?.memory, Memory::Off);
        assert!(toml::from_str::<CrewConfig>("memory = 'always'").is_err());
        Ok(())
    }

    #[test]
    fn stall_and_fresh_context_default_and_validate() -> anyhow::Result<()> {
        let cfg: CrewConfig = toml::from_str("")?;
        assert_eq!((cfg.stall_minutes, cfg.fresh_context_pct), (10, 70));
        let cfg: CrewConfig = toml::from_str("stall_minutes = 0\nfresh_context_pct = 0")?;
        assert_eq!((cfg.stall_minutes, cfg.fresh_context_pct), (0, 0));
        cfg.validate()?;
        assert!(toml::from_str::<CrewConfig>("fresh_context_pct = 101")?.validate().is_err());
        assert!(toml::from_str::<CrewConfig>("stall_minute = 5").is_err());
        Ok(())
    }

    #[test]
    fn removed_budget_keys_load_and_are_never_written() -> anyhow::Result<()> {
        let cfg: crate::config::Config = toml::from_str("[crew]\nbudget_tokens = 600000\nbudget_minutes = 0\nmax_tries = 2\n")?;
        cfg.crew.validate()?;
        assert_eq!(cfg.crew.max_tries, 2);
        assert!(!toml::to_string(&cfg.crew)?.contains("budget"));
        assert!(!serde_json::to_string(&cfg.crew)?.contains("budget"));
        assert!(toml::from_str::<CrewConfig>("budget_hours = 1").is_err());
        Ok(())
    }

    #[test]
    fn role_specs_allow_agent_defaults_and_keep_named_overrides() -> Result<()> {
        for preset in ["default", "cheap", "review-only"] {
            let roles = CrewConfig::default().preset(preset)?;
            validate_roles(&roles)?;
            for spec in roles.values().flatten().filter(|spec| spec.agent != AgentKind::Claude) {
                assert!(spec.model.is_empty());
            }
        }
        let cfg: CrewConfig = toml::from_str("[roles.executor]\nagent='codex'\neffort='low'\n[presets.mine]\nreviewer='agy:gemini-custom:high'")?;
        cfg.validate()?;
        let roles = cfg.preset("mine")?;
        assert_eq!(roles[&Role::Executor].as_ref().unwrap().model, "");
        assert_eq!(roles[&Role::Reviewer].as_ref().unwrap().model, "gemini-custom");
        assert_eq!(RoleConfig::parse("codex::")?.unwrap().effort, "");
        assert!(RoleConfig::parse("codex:bad/model:medium").is_err());
        Ok(())
    }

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
        // A role default never turns on a role the built-in preset has off.
        let cfg: CrewConfig = toml::from_str("[presets.cheap]\ncoordinator='claude:haiku:low'\n[roles.planner]\nagent='codex'\nmodel='m'\neffort='low'\n")?;
        assert!(cfg.preset("cheap")?[&Role::Planner].is_none() && cfg.preset("cheap")?[&Role::Tester].is_none());
        assert_eq!(cfg.preset("default")?[&Role::Planner].as_ref().unwrap().model, "m");
        Ok(())
    }
}

use super::model::{Approvals, Changes, Check, Questions, Role};
use crate::model::AgentKind;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::IgnoredAny};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RoleConfig {
    pub agent: AgentKind,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub effort: String,
    #[serde(default)]
    pub subagents: Vec<String>,
}

/// `subagents` entry that stands for "no subagents": the empty list means all enabled ones.
pub const NO_SUBAGENTS: &str = "-";

impl RoleConfig {
    /// Whether the role may use a shared subagent: an empty list allows all, `-` none.
    pub fn allows_subagent(&self, name: &str) -> bool {
        self.subagents.is_empty() || self.subagents.iter().any(|n| n == name)
    }

    /// Toggles one subagent of `available` (the names enabled for the role's agent). The list
    /// keeps its order; no names left becomes `-`, every name enabled becomes the empty list.
    pub fn toggle_subagent(&mut self, name: &str, available: &[String]) {
        let mut allowed: Vec<String> = available.iter().filter(|n| self.allows_subagent(n)).cloned().collect();
        if let Some(i) = allowed.iter().position(|n| n == name) { allowed.remove(i); } else { allowed.push(name.into()); }
        self.subagents = if allowed.len() == available.len() && !available.is_empty() { Vec::new() }
            else if allowed.is_empty() { vec![NO_SUBAGENTS.into()] } else { allowed };
    }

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
            ensure!(!value.contains([':', '/', '\\'])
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
    pub memory: Memory,
    pub changes: Changes,
    pub test: Check,
    pub review: Check,
    pub questions: Questions,
    pub max_questions_per_task: u32,
    pub max_tries: u32,
    pub notify: bool,
    /// Minutes without a driver event before a running crew pauses as stalled, or its memory pass
    /// ends; 0 turns it off, and then nothing bounds a hung turn or memory pass.
    pub stall_minutes: u64,
    /// Context use (percent of the window) past which a role's next turn starts a fresh seeded
    /// session; 0 turns it off.
    pub fresh_context_pct: u8,
    pub snapshot_max_files: usize,
    pub snapshot_max_file_mb: u64,
    pub roles: BTreeMap<Role, RoleConfig>,
    pub presets: BTreeMap<String, BTreeMap<Role, String>>,
    /// Removed limits. Saved crews and user configs may still have the keys: they load with any
    /// value, do nothing and are never written again.
    #[serde(rename = "budget_tokens", skip_serializing)]
    pub legacy_budget_tokens: IgnoredAny,
    #[serde(rename = "budget_minutes", skip_serializing)]
    pub legacy_budget_minutes: IgnoredAny,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Memory {
    #[default]
    Auto,
    Off,
}

impl Default for CrewConfig {
    fn default() -> Self {
        Self {
            approvals: Approvals::Auto, memory: Memory::Auto, changes: Changes::Snapshots, test: Check::Auto, review: Check::Auto,
            questions: Questions::Ask, max_questions_per_task: 3, max_tries: 3,
            notify: false, stall_minutes: 10, fresh_context_pct: 70, snapshot_max_files: 20_000, snapshot_max_file_mb: 5,
            roles: BTreeMap::new(), presets: BTreeMap::new(),
            legacy_budget_tokens: IgnoredAny, legacy_budget_minutes: IgnoredAny,
        }
    }
}

impl CrewConfig {
    pub fn preset(&self, name: &str) -> Result<Roles> {
        let defaults = ["claude:haiku:low", "claude:opus:high", "codex::medium",
            "claude:sonnet:medium", "agy::high"];
        let specs = match name {
            "default" => defaults,
            "cheap" => ["claude:haiku:low", "off", "codex::medium", "off", "claude:sonnet:medium"],
            "review-only" => ["claude:haiku:low", "off", "codex::low", "codex::low", "claude:opus:high"],
            _ if self.presets.contains_key(name) => defaults,
            _ => anyhow::bail!("unknown crew preset {name}"),
        };
        let custom = self.presets.get(name);
        // `default` and the roles a user preset leaves out follow `[crew.roles.<role>]` when set.
        let follows_roles = name == "default" || custom.is_some();
        Role::ALL.into_iter().zip(specs).map(|(role, spec)| {
            let value = custom.and_then(|preset| preset.get(&role));
            let config = match (value, self.roles.get(&role)) {
                // A role the built-in preset has off stays off: a role default only edits its spec.
                (None, Some(own)) if follows_roles && spec != "off" => Some(own.clone()),
                _ => RoleConfig::parse(value.map_or(spec, String::as_str)).with_context(|| format!("crew preset {name}, role {role}"))?,
            };
            ensure!(!role.required() || config.is_some(), "{role} is required");
            Ok((role, config))
        }).collect()
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(self.max_tries > 0 && self.max_questions_per_task > 0, "crew limits must be positive");
        ensure!(self.fresh_context_pct <= 100, "fresh_context_pct must be at most 100");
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
