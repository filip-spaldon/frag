//! Crews as data: the roles of a crew, what each may do, and the mode of all of them.

use crate::config::Config;
use crate::model::AgentKind;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The role the user talks to; every crew has it.
pub const COORDINATOR: &str = "coordinator";
pub const MAX_ROLES: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Ask,
    Edits,
    #[default]
    Auto,
    Plan,
    Bypass,
}

impl Mode {
    pub const ALL: [Mode; 5] = [Mode::Ask, Mode::Edits, Mode::Auto, Mode::Plan, Mode::Bypass];

    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Ask => "ask",
            Mode::Edits => "edits",
            Mode::Auto => "auto",
            Mode::Plan => "plan",
            Mode::Bypass => "bypass",
        }
    }

    /// How much runs without a question: a higher number is less strict.
    pub fn freedom(self) -> u8 {
        match self {
            Mode::Plan => 0,
            Mode::Ask => 1,
            Mode::Edits => 2,
            Mode::Auto => 3,
            Mode::Bypass => 4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    Read,
    Tests,
    Write,
}

impl Access {
    pub const ALL: [Access; 3] = [Access::Read, Access::Tests, Access::Write];

    pub fn as_str(self) -> &'static str {
        match self {
            Access::Read => "read",
            Access::Tests => "tests",
            Access::Write => "write",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunRule {
    #[default]
    OnRequest,
    AfterChanges,
}

impl RunRule {
    pub fn as_str(self) -> &'static str {
        match self {
            RunRule::OnRequest => "on_request",
            RunRule::AfterChanges => "after_changes",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleDef {
    pub agent: AgentKind,
    /// Empty: the agent's default, as is `effort`.
    pub model: String,
    pub effort: String,
    pub job: String,
    pub access: Access,
    pub run: RunRule,
    pub subagents: bool,
    /// None: decided by `access`, see [`RoleDef::is_lean`].
    pub lean: Option<bool>,
}

impl RoleDef {
    pub fn is_lean(&self) -> bool {
        self.lean.unwrap_or(self.access != Access::Write)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrewDef {
    pub mode: Mode,
    pub roles: BTreeMap<String, RoleDef>,
}

/// A `[crews.<name>]` table as written.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CrewTable {
    #[serde(default)]
    mode: Mode,
    #[serde(default)]
    roles: BTreeMap<String, RoleTable>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoleTable {
    agent: AgentKind,
    #[serde(default)]
    model: String,
    #[serde(default)]
    effort: String,
    #[serde(default)]
    job: String,
    access: Option<Access>,
    #[serde(default)]
    run: RunRule,
    subagents: Option<bool>,
    lean: Option<bool>,
}

/// What a role name has to be; crews made in Settings are held to it too.
pub const NAME_RULE: &str = "a-z, 0-9, '-'; starts with a letter; at most 24";

pub fn valid_name(name: &str) -> bool {
    name.len() <= 24
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// A role as the user reads it: `Executor`.
pub fn role_name(role: &str) -> String {
    let mut chars = role.chars();
    chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

impl CrewDef {
    /// The crew `default` when `config.toml` does not define one.
    pub fn built_in() -> Self {
        use Access::{Read, Tests, Write};
        use AgentKind::{Agy, Claude, Codex};
        use RunRule::{AfterChanges, OnRequest};
        let roles = [
            (COORDINATOR, Claude, Write, OnRequest, ""),
            ("planner", Claude, Read, OnRequest, "Plans larger work: what to change, in which order, and what could go wrong."),
            ("executor", Codex, Write, OnRequest, "Implements a change and verifies it."),
            ("tester", Claude, Tests, AfterChanges, "Runs the checks for the change and reports what failed."),
            ("reviewer", Agy, Read, AfterChanges, "Reviews the diff for bugs and security problems."),
        ]
        .map(|(name, agent, access, run, job)| {
            let role = RoleDef { agent, model: String::new(), effort: String::new(), job: job.into(),
                access, run, subagents: true, lean: None };
            (name.to_string(), role)
        });
        CrewDef { mode: Mode::Auto, roles: roles.into() }
    }

    pub fn validate(&self) -> Result<()> {
        let lead = self.roles.get(COORDINATOR).context("a crew needs the role 'coordinator'")?;
        ensure!(lead.access == Access::Write, "the coordinator needs access 'write'");
        ensure!(lead.lean != Some(true), "the coordinator is never lean");
        ensure!(self.roles.len() <= MAX_ROLES, "a crew has at most {MAX_ROLES} roles");
        for (name, role) in &self.roles {
            if !valid_name(name) {
                bail!("role name '{name}': {NAME_RULE}");
            }
            ensure!(role.run != RunRule::AfterChanges || role.access != Access::Write,
                "role '{name}': after_changes with access 'write' could loop");
            ensure!(role.subagents || role.agent == AgentKind::Claude,
                "role '{name}': {} cannot switch its subagents off, only Claude can", role.agent.name());
        }
        Ok(())
    }

    /// The crews that exist: `default` first, then the other tables of `config.toml`.
    pub fn names(cfg: &Config) -> Vec<String> {
        let others = cfg.crews.keys().filter(|name| *name != "default").cloned();
        std::iter::once("default".to_string()).chain(others).collect()
    }

    pub fn load(cfg: &Config, name: &str) -> Result<Self> {
        let Some(value) = cfg.crews.get(name) else {
            ensure!(name == "default", "no crew named '{name}' in config.toml");
            return Ok(Self::built_in());
        };
        let parse = || -> Result<Self> {
            let table: CrewTable = value.clone().try_into()?;
            let roles = table.roles.into_iter().map(|(name, role)| {
                let access = role.access.unwrap_or(if name == COORDINATOR { Access::Write } else { Access::Read });
                let role = RoleDef { agent: role.agent, model: role.model, effort: role.effort, job: role.job,
                    access, run: role.run, subagents: role.subagents.unwrap_or(true), lean: role.lean };
                (name, role)
            }).collect();
            let crew = CrewDef { mode: table.mode, roles };
            crew.validate()?;
            Ok(crew)
        };
        parse().with_context(|| format!("crew '{name}' in config.toml"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, Paths};
    use crate::model::AgentKind;

    /// Design 6.1, verbatim.
    const EXAMPLE: &str = r#"
[crews.default]
mode = "auto"

[crews.default.roles.coordinator]
agent = "claude"

[crews.default.roles.executor]
agent = "codex"
access = "write"          # read | tests | write
run = "on_request"        # on_request | after_changes
subagents = true          # may use its own subagents
job = "Implements a change and verifies it."

[crews.default.roles.tester]
agent = "claude"
access = "tests"
run = "after_changes"
job = "Runs the checks for the change and reports what failed."

[crews.default.roles.reviewer]
agent = "agy"
access = "read"
run = "after_changes"
job = "Reviews the diff for bugs and security problems."
"#;

    fn config(text: &str) -> Config {
        toml::from_str(text).unwrap()
    }

    fn load(text: &str) -> Result<CrewDef> {
        CrewDef::load(&config(text), "default")
    }

    fn refused(text: &str) -> String {
        format!("{:#}", load(text).unwrap_err())
    }

    #[test]
    fn example_from_the_design_parses() {
        let crew = load(EXAMPLE).unwrap();
        assert_eq!(crew.mode, Mode::Auto);
        assert_eq!(crew.roles.keys().collect::<Vec<_>>(), ["coordinator", "executor", "reviewer", "tester"]);
        let lead = &crew.roles[COORDINATOR];
        assert_eq!((lead.agent, lead.access, lead.run, lead.subagents), (AgentKind::Claude, Access::Write, RunRule::OnRequest, true));
        assert_eq!((lead.model.as_str(), lead.effort.as_str(), lead.job.as_str(), lead.lean), ("", "", "", None));
        let tester = &crew.roles["tester"];
        assert_eq!((tester.agent, tester.access, tester.run), (AgentKind::Claude, Access::Tests, RunRule::AfterChanges));
        assert_eq!(tester.job, "Runs the checks for the change and reports what failed.");
        let executor = &crew.roles["executor"];
        assert_eq!((executor.agent, executor.access, executor.run), (AgentKind::Codex, Access::Write, RunRule::OnRequest));
    }

    #[test]
    fn built_in_crew_is_valid_and_used_without_a_table() {
        let crew = CrewDef::built_in();
        crew.validate().unwrap();
        assert_eq!(CrewDef::load(&Config::default(), "default").unwrap(), crew);
        assert_eq!(crew.mode, Mode::Auto);
        assert_eq!(crew.roles.keys().collect::<Vec<_>>(), ["coordinator", "executor", "planner", "reviewer", "tester"]);
        let planner = &crew.roles["planner"];
        assert_eq!((planner.access, planner.run), (Access::Read, RunRule::OnRequest));
        assert!(CrewDef::load(&Config::default(), "other").is_err());
    }

    #[test]
    fn validate() {
        let lead = "[crews.default.roles.coordinator]\nagent = \"claude\"\n";
        let role = |name: &str, more: &str| format!("{lead}[crews.default.roles.{name}]\nagent = \"codex\"\n{more}");
        assert!(refused("[crews.default]\nmode = \"auto\"\n").contains("coordinator"));
        assert!(refused(&format!("{lead}access = \"read\"\n")).contains("write"));
        for name in ["a", "a-1", "abcdefghijklmnopqrstuvwx"] {
            load(&role(name, "")).unwrap();
        }
        for name in ["1a", "-a", "A", "a_b", "\"a b\"", "\"\"", "\"á\"", "abcdefghijklmnopqrstuvwxy"] {
            assert!(refused(&role(name, "")).contains("role name"), "{name}");
        }
        let many = |n: usize| (1..n).fold(lead.to_string(), |text, i| format!("{text}[crews.default.roles.r{i}]\nagent = \"codex\"\n"));
        load(&many(8)).unwrap();
        assert!(refused(&many(9)).contains("8 roles"));
        assert!(refused(&role("w", "access = \"write\"\nrun = \"after_changes\"\n")).contains("after_changes"));
        load(&role("w", "access = \"tests\"\nrun = \"after_changes\"\n")).unwrap();
        // Without access a role only reads.
        assert_eq!(load(&role("w", "")).unwrap().roles["w"].access, Access::Read);
        load(&format!("{lead}subagents = false\n")).unwrap();
        for agent in ["codex", "agy"] {
            let text = format!("{lead}[crews.default.roles.w]\nagent = \"{agent}\"\nsubagents = false\n");
            assert!(refused(&text).contains("cannot switch"), "{agent}");
        }
        assert!(refused(&format!("{lead}lean = true\n")).contains("lean"));
        assert!(refused(&role("w", "acces = \"read\"\n")).contains("acces"));
    }

    #[test]
    fn lean_unless_the_role_writes() {
        let crew = CrewDef::built_in();
        assert!(!crew.roles[COORDINATOR].is_lean() && !crew.roles["executor"].is_lean());
        assert!(crew.roles["planner"].is_lean() && crew.roles["tester"].is_lean());
        let mut tester = crew.roles["tester"].clone();
        tester.lean = Some(false);
        assert!(!tester.is_lean());
    }

    #[test]
    fn old_crew_table_is_ignored_with_one_notice() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        let file = paths.config_dir.join("config.toml");
        std::fs::write(&file, "[crew]\napprovals = \"ask\"\n[crew.roles.tester]\nagent = \"codex\"\n").unwrap();
        let cfg = Config::load(&paths).unwrap();
        assert_eq!(CrewDef::load(&cfg, "default").unwrap(), CrewDef::built_in());
        assert!(cfg.crew_notice().unwrap().contains("[crew]"));
        assert_eq!(Config::default().crew_notice(), None);

        // Saving keeps the old table, and what the user wrote around the new one.
        let mut crew = CrewDef::built_in();
        crew.mode = Mode::Plan;
        crate::config::save_crew(&paths, "default", &crew).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("[crew]\napprovals = \"ask\"") && text.contains("[crew.roles.tester]"), "{text}");
        assert_eq!(CrewDef::load(&Config::load(&paths).unwrap(), "default").unwrap(), crew);
    }

    #[test]
    fn saving_changes_only_what_changed() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        let file = paths.config_dir.join("config.toml");
        std::fs::write(&file, EXAMPLE).unwrap();
        let mut crew = CrewDef::load(&Config::load(&paths).unwrap(), "default").unwrap();
        let tester = crew.roles.get_mut("tester").unwrap();
        (tester.model, tester.lean) = ("opus".into(), Some(false));
        crate::config::save_crew(&paths, "default", &crew).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("access = \"write\"          # read | tests | write"), "{text}");
        assert!(text.contains("model = \"opus\"") && text.contains("lean = false"), "{text}");
        assert_eq!(CrewDef::load(&Config::load(&paths).unwrap(), "default").unwrap(), crew);

        // Back to the defaults, the keys are gone again.
        let tester = crew.roles.get_mut("tester").unwrap();
        (tester.model, tester.lean) = (String::new(), None);
        crate::config::save_crew(&paths, "default", &crew).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(!text.contains("model") && !text.contains("lean"), "{text}");

        // An invalid crew is not written.
        crew.roles.remove(COORDINATOR);
        assert!(crate::config::save_crew(&paths, "default", &crew).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
    }
}
