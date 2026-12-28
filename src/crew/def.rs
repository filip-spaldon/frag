//! Crews as data: the roles of a crew, what each may do, and the mode of all of them.

use crate::config::Config;
use crate::model::AgentKind;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The role the user talks to; every crew has it.
pub const COORDINATOR: &str = "coordinator";
/// The second agent of Solo. The first one has the place of the Coordinator, but nobody calls it so.
/// The name of a Solo session where a crew has that of its preset.
pub const SOLO: &str = "solo";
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
    /// The same place with another agent, which has models of its own.
    fn of(self, agent: AgentKind) -> Self {
        if self.agent == agent { return self; }
        RoleDef { agent, model: String::new(), effort: String::new(), subagents: true, ..self }
    }

    /// Its agent, with the model and the effort that are set: `Claude opus high`.
    pub fn spec(&self) -> String {
        [self.agent.name(), &self.model, &self.effort].into_iter().filter(|word| !word.is_empty()).collect::<Vec<_>>().join(" ")
    }

    pub fn is_lean(&self) -> bool {
        self.lean.unwrap_or(self.access != Access::Write)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrewDef {
    /// One agent that does the work itself, with a helper. It runs like a crew, but there are no roles for the user.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub solo: bool,
    pub mode: Mode,
    pub roles: BTreeMap<String, RoleDef>,
}

/// What an agent works with when it helps, from `[solo.helpers.<agent>]`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SoloHelper {
    model: String,
    effort: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SoloTable {
    mode: Mode,
    agent: Option<AgentKind>,
    model: String,
    effort: String,
    helpers: BTreeMap<AgentKind, SoloHelper>,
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

/// Names in a sentence: `Claude, Codex and Agy`.
pub fn listed(names: &[String]) -> String {
    match names {
        [all @ .., last] if !all.is_empty() => format!("{} and {last}", all.join(", ")),
        names => names.concat(),
    }
}

/// `Agy is not installed: reviewer and tester go to Claude`, for each agent and who stands in for it. `why` stands behind the name.
pub fn stand_ins(changed: &[(String, AgentKind, AgentKind)], why: impl Fn(AgentKind) -> &'static str) -> Vec<String> {
    let mut pairs: Vec<(AgentKind, AgentKind)> = Vec::new();
    for (_, old, new) in changed { if !pairs.contains(&(*old, *new)) { pairs.push((*old, *new)); } }
    pairs.into_iter().map(|(old, new)| {
        let roles: Vec<String> = changed.iter().filter(|(_, was, is)| (*was, *is) == (old, new)).map(|(role, ..)| role.clone()).collect();
        format!("{} {}: {} {} to {}", old.name(), why(old), listed(&roles), if roles.len() == 1 { "goes" } else { "go" }, new.name())
    }).collect()
}

/// A role as the user reads it: `Executor`.
pub fn role_name(role: &str) -> String {
    let mut chars = role.chars();
    chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
}

impl CrewDef {
    /// The crew `default` when `config.toml` does not define one, with all agents.
    pub fn built_in() -> Self { Self::built_in_for(&AgentKind::ALL) }

    /// The same with these agents: each role has the first of its own that is there. Who changes files and who checks them
    /// are two agents as long as there are two.
    pub fn built_in_for(on: &[AgentKind]) -> Self {
        use Access::{Read, Tests, Write};
        use AgentKind::{Agy, Claude, Codex, Copilot};
        use RunRule::{AfterChanges, OnRequest};
        let roles = [
            (COORDINATOR, [Claude, Codex, Agy, Copilot], Write, OnRequest, ""),
            ("planner", [Claude, Codex, Agy, Copilot], Read, OnRequest, "Plans larger work: what to change, in which order, and what could go wrong."),
            ("executor", [Codex, Claude, Copilot, Agy], Write, OnRequest, "Implements a change and verifies it."),
            ("tester", [Claude, Codex, Agy, Copilot], Tests, AfterChanges, "Runs the checks for the change and reports what failed."),
            ("reviewer", [Agy, Copilot, Claude, Codex], Read, AfterChanges, "Reviews the diff for bugs and security problems."),
        ]
        .map(|(name, agents, access, run, job)| {
            let agent = agents.into_iter().find(|agent| on.contains(agent)).unwrap_or(agents[0]);
            let role = RoleDef { agent, model: String::new(), effort: String::new(), job: job.into(),
                access, run, subagents: true, lean: None };
            (name.to_string(), role)
        });
        CrewDef { solo: false, mode: Mode::Auto, roles: roles.into() }
    }

    /// The crew with agents that are there. A role whose own is not gets another one: a role that changes files that of the
    /// Coordinator, one that only looks or tests an agent that changes none, if there is one. Also the names of those roles, with the
    /// agent each had and the one it has now.
    pub fn standing_in(mut self, on: &[AgentKind]) -> (Self, Vec<(String, AgentKind, AgentKind)>) {
        let mut changed = Vec::new();
        let Some(&first) = on.first().filter(|_| !self.solo) else { return (self, changed) };
        let mut names: Vec<String> = self.roles.keys().cloned().collect();
        names.sort_by_key(|name| (name != COORDINATOR, self.roles[name].access != Access::Write));
        for name in names {
            let role = &self.roles[&name];
            if on.contains(&role.agent) { continue; }
            let lead = Some(self.roles[COORDINATOR].agent).filter(|lead| on.contains(lead)).unwrap_or(first);
            let writes = |agent: &AgentKind| self.roles.values().any(|role| role.access == Access::Write && role.agent == *agent);
            let new = if role.access == Access::Write { lead } else { on.iter().copied().find(|agent| !writes(agent)).unwrap_or(lead) };
            changed.push((name.clone(), role.agent, new));
            let role = role.clone().of(new);
            self.roles.insert(name, role);
        }
        (self, changed)
    }

    /// Solo as `config.toml` has it: one agent, Claude if nothing else is said, and every other one that is turned on as its helper.
    /// A helper has the name of its agent. With only one agent turned on that one helps itself.
    pub fn solo(cfg: &Config) -> Result<Self> { Self::solo_for(cfg, &cfg.enabled_agents()) }

    /// The same with only these of the agents that are turned on.
    pub fn solo_for(cfg: &Config, on: &[AgentKind]) -> Result<Self> {
        let table: SoloTable = cfg.solo.clone().try_into().context("[solo] in config.toml")?;
        ensure!(!on.is_empty(), "{}", Config::NO_AGENT);
        let role = |agent: AgentKind, SoloHelper { model, effort }: SoloHelper|
            RoleDef { agent, model, effort, job: String::new(), access: Access::Write, run: RunRule::OnRequest, subagents: true, lean: None };
        let wanted = table.agent.unwrap_or(AgentKind::Claude);
        let mut helpers = table.helpers;
        // The model of an agent that is turned off means nothing to the one that stands in for it, which keeps its own.
        let lead = if on.contains(&wanted) { wanted } else { on[0] };
        let own = if lead == wanted { SoloHelper { model: table.model, effort: table.effort } }
            else if on.len() == 1 { SoloHelper::default() } else { helpers.remove(&lead).unwrap_or_default() };
        let mut roles = BTreeMap::from([(COORDINATOR.to_owned(), role(lead, own))]);
        roles.extend(on.iter().filter(|agent| **agent != lead || on.len() == 1)
            .map(|&agent| (agent.as_str().to_owned(), role(agent, helpers.remove(&agent).unwrap_or_default()))));
        Ok(CrewDef { solo: true, mode: table.mode, roles })
    }

    /// Solo with this agent in its first place. It changes places with the one that was there.
    pub fn led_by(mut self, agent: AgentKind) -> Self {
        let Some(old) = self.roles.get(COORDINATOR).cloned().filter(|old| old.agent != agent) else { return self };
        let new = self.roles.remove(agent.as_str()).unwrap_or_else(|| old.clone().of(agent));
        self.roles.insert(old.agent.as_str().into(), old);
        self.roles.insert(COORDINATOR.into(), new);
        self
    }

    /// Solo with this model and effort for one of its agents. Another agent in the first place changes places with it.
    pub fn solo_with(self, name: &str, new: RoleDef) -> Self {
        let mut def = if name == COORDINATOR { self.led_by(new.agent) } else { self };
        if let Some(role) = def.roles.get_mut(name) { (role.model, role.effort) = (new.model, new.effort); }
        def
    }

    /// Those that help in Solo, in the order frag names the agents: each is named after its agent.
    pub fn helpers(&self) -> impl Iterator<Item = (&String, &RoleDef)> {
        AgentKind::ALL.into_iter().filter(|_| self.solo).filter_map(|agent| self.roles.get_key_value(agent.as_str()))
    }

    fn leads(&self, agent: &str) -> bool { self.roles.get(COORDINATOR).is_some_and(|lead| lead.agent.as_str() == agent) }

    /// In Solo the user calls each by its agent: the place that one has. Of the only one it is the helper.
    pub fn place<'a>(&self, name: &'a str) -> &'a str {
        if self.solo && !self.roles.contains_key(name) && self.leads(name) { COORDINATOR } else { name }
    }

    /// The only agent helps itself, so its name does not tell which of the two is meant.
    fn helps_itself(&self, role: &str) -> bool { self.solo && self.roles.contains_key(role) && self.leads(role) }

    /// What the user calls all of it, in the middle of a sentence.
    pub fn whole(&self) -> &'static str { if self.solo { "session" } else { "crew" } }

    /// Whom the user talks to, in the middle of a sentence.
    pub fn lead(&self) -> String {
        if !self.solo { return "the Coordinator".into(); }
        self.roles.get(COORDINATOR).map_or("the agent", |role| role.agent.name()).into()
    }

    /// The same at the start of a sentence.
    pub fn lead_first(&self) -> String {
        let lead = self.lead();
        lead.strip_prefix("the ").map_or(lead.clone(), |rest| format!("The {rest}"))
    }

    /// A role in a text of frag. Solo has none: there it is the agent itself, or the helper.
    pub fn called(&self, role: &str) -> String {
        match role {
            COORDINATOR if self.solo => self.lead(),
            role if self.helps_itself(role) => "the helper".into(),
            role if self.solo => role_name(role),
            role => role.into(),
        }
    }

    /// The same at the start of a sentence.
    pub fn called_first(&self, role: &str) -> String { if self.solo { self.title(role) } else { role.into() } }

    /// The name of one of frag's tools for the agents.
    pub fn tool<'a>(&self, name: &'a str) -> &'a str { super::calls::tool_name(self.solo, name) }

    /// A role as the user reads it at the head of something: `Executor`, or in Solo the name of the agent.
    pub fn title(&self, role: &str) -> String {
        if self.solo && role == COORDINATOR { return self.lead(); }
        if self.helps_itself(role) { "Helper".into() } else { role_name(role) }
    }

    /// The same with its agent.
    pub fn speaker(&self, role: &str) -> String {
        let title = self.title(role);
        match self.roles.get(role) {
            Some(spec) if title != spec.agent.name() => format!("{title} ({})", spec.agent.name()),
            _ => title,
        }
    }

    /// The same with an agent it has only now.
    pub fn speaker_with(&self, role: &str, agent: AgentKind) -> String {
        let title = if self.solo && role == COORDINATOR { agent.name().into() } else { self.title(role) };
        if title == agent.name() { title } else { format!("{title} ({})", agent.name()) }
    }

    /// An open item for the user: it begins with the name of its role.
    pub fn item(&self, item: &str) -> String {
        match item.split_once(": ") {
            Some((role, rest)) if self.solo && (role == COORDINATOR || AgentKind::parse(role).is_some()) => format!("{}: {rest}", self.title(role)),
            _ => item.into(),
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.solo {
            let whole = self.roles.len() > 1 && self.roles.contains_key(COORDINATOR) && self.roles.iter().all(|(name, role)|
                (name == COORDINATOR || name == role.agent.as_str()) && role.access == Access::Write && role.run == RunRule::OnRequest);
            ensure!(whole, "Solo is one agent and those that help it");
            return Ok(());
        }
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
            ensure!(role.subagents || role.agent.can_be_alone(),
                "role '{name}': {} cannot switch its subagents off, only Claude and Copilot can", role.agent.name());
        }
        Ok(())
    }

    /// The crews that exist: `default` first, then the other tables of `config.toml`.
    pub fn names(cfg: &Config) -> Vec<String> {
        let others = cfg.crews.keys().filter(|name| *name != "default").cloned();
        std::iter::once("default".to_string()).chain(others).collect()
    }

    pub fn load(cfg: &Config, name: &str) -> Result<Self> { Self::load_for(cfg, name, &cfg.enabled_agents()) }

    /// A crew as `config.toml` has it, whoever is there. Only the built-in one looks at these agents.
    pub fn load_for(cfg: &Config, name: &str, on: &[AgentKind]) -> Result<Self> {
        let Some(value) = cfg.crews.get(name) else {
            ensure!(name == "default", "no crew named '{name}' in config.toml");
            return Ok(Self::built_in_for(on));
        };
        let parse = || -> Result<Self> {
            let table: CrewTable = value.clone().try_into()?;
            let roles = table.roles.into_iter().map(|(name, role)| {
                let access = role.access.unwrap_or(if name == COORDINATOR { Access::Write } else { Access::Read });
                let role = RoleDef { agent: role.agent, model: role.model, effort: role.effort, job: role.job,
                    access, run: role.run, subagents: role.subagents.unwrap_or(true), lean: role.lean };
                (name, role)
            }).collect();
            let crew = CrewDef { solo: false, mode: table.mode, roles };
            crew.validate()?;
            Ok(crew)
        };
        parse().with_context(|| format!("crew '{name}' in config.toml"))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::{Config, Paths};
    use crate::model::AgentKind;

    /// The first word that tells of roles. Nothing the user or an agent reads in Solo has one.
    pub(crate) fn names_roles(text: &str) -> Option<&str> {
        text.split(|c: char| !c.is_alphanumeric()).find(|word| ["coordinator", "crew", "crews", "role", "roles"].contains(&word.to_lowercase().as_str()))
    }

    /// Who leads and who helps, with their models.
    fn agents(def: &CrewDef) -> Vec<(AgentKind, &str)> {
        std::iter::once(&def.roles[COORDINATOR]).chain(def.helpers().map(|(_, helper)| helper)).map(|role| (role.agent, role.model.as_str())).collect()
    }

    #[test]
    fn solo_is_one_agent_and_the_others_help_it() {
        use AgentKind::{Agy, Claude, Codex};
        let solo = |text: &str| { let def = CrewDef::solo(&config(&(if text.contains("[frag]") { "" } else { "[frag]\nagents = ['claude', 'codex', 'agy']\n" }.to_owned() + text))).unwrap(); def.validate().unwrap(); def };
        assert_eq!((agents(&solo("")), solo("").mode), (vec![(Claude, ""), (Codex, ""), (Agy, "")], Mode::Auto));
        let own = solo("[solo]\nmode = 'ask'\nagent = 'codex'\nmodel = 'x'\n[solo.helpers.claude]\nmodel = 'opus'\neffort = 'high'");
        assert_eq!((agents(&own), own.mode, own.roles["claude"].effort.as_str()), (vec![(Codex, "x"), (Claude, "opus"), (Agy, "")], Mode::Ask, "high"));
        // One that is turned off is never started, and its model means nothing to another.
        assert_eq!(agents(&solo("[frag]\nagents = ['codex', 'agy']\n[solo]\nmodel = 'opus'")), [(Codex, ""), (Agy, "")]);
        // The only one helps itself.
        let alone = solo("[frag]\nagents = ['codex']\n[solo]\nmodel = 'opus'");
        assert_eq!((agents(&alone), alone.title("codex"), alone.called("codex")), (vec![(Codex, ""), (Codex, "")], "Helper".into(), "the helper".into()));
        for bad in ["[solo]\nagents = 'x'", "[solo.helpers.nobody]\nmodel = 'x'", "[solo.helpers.codex]\nagent = 'agy'", "[frag]\nagents = []"] {
            assert!(CrewDef::solo(&config(bad)).is_err(), "{bad}");
        }
        assert!(CrewDef::load(&config("[solo]\nagents = 'x'"), "default").is_ok(), "a bad table breaks only itself");
    }

    #[test]
    fn the_agents_of_solo_change_places() {
        use AgentKind::{Agy, Claude, Codex};
        let solo = CrewDef::solo(&config("[frag]\nagents = ['claude', 'codex', 'agy']\n[solo]\nmodel = 'opus'\n[solo.helpers.codex]\nmodel = 'gpt'")).unwrap();
        let codex = solo.clone().led_by(Codex);
        codex.validate().unwrap();
        assert_eq!(agents(&codex), [(Codex, "gpt"), (Claude, "opus"), (Agy, "")]);
        assert_eq!(agents(&codex.led_by(Claude)), agents(&solo));
        assert_eq!(solo.clone().led_by(Claude), solo);
        let agy = solo.clone().solo_with(COORDINATOR, RoleDef { agent: Agy, model: "gemini".into(), ..solo.roles[COORDINATOR].clone() });
        assert_eq!(agents(&agy), [(Agy, "gemini"), (Claude, "opus"), (Codex, "gpt")]);
        assert_eq!((agy.place("agy"), agy.place("codex")), (COORDINATOR, "codex"));
        // Only one agent: its name means the one that helps.
        assert_eq!(CrewDef::solo(&config("[frag]\nagents = ['codex']")).unwrap().place("codex"), "codex");
    }

    #[test]
    fn solo_has_its_own_words() {
        let (solo, crew) = (CrewDef::solo(&Config::default()).unwrap(), CrewDef::built_in());
        assert_eq!((solo.lead(), solo.lead_first(), solo.title(COORDINATOR), solo.speaker(COORDINATOR)), ("Claude".into(), "Claude".into(), "Claude".into(), "Claude".into()));
        assert_eq!((solo.title("codex"), solo.speaker("codex"), solo.called("codex")), ("Codex".into(), "Codex".into(), "Codex".into()));
        assert_eq!((solo.item("coordinator: partial"), solo.item("codex: not done: x")), ("Claude: partial".into(), "Codex: not done: x".into()));
        assert_eq!((crew.lead(), crew.lead_first(), crew.speaker("executor"), crew.item("coordinator: partial")),
            ("the Coordinator".into(), "The Coordinator".into(), "Executor (Codex)".into(), "coordinator: partial".into()));
        // An older frag reads what a crew has written, and a crew without the word is none of Solo.
        assert!(!serde_json::to_string(&crew).unwrap().contains("solo"));
        assert_eq!(serde_json::from_str::<CrewDef>(&serde_json::to_string(&solo).unwrap()).unwrap(), solo);
    }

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

    /// Solo of a user with these three agents.
    pub(crate) fn solo_of_all() -> CrewDef { CrewDef::solo(&config("[frag]\nagents = ['claude', 'codex', 'agy']")).unwrap() }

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
        assert_eq!(CrewDef::load(&config("[frag]\nagents = ['claude', 'codex', 'agy']"), "default").unwrap(), crew);
        assert_eq!(crew.mode, Mode::Auto);
        assert_eq!(crew.roles.keys().collect::<Vec<_>>(), ["coordinator", "executor", "planner", "reviewer", "tester"]);
        let planner = &crew.roles["planner"];
        assert_eq!((planner.access, planner.run), (Access::Read, RunRule::OnRequest));
        assert!(CrewDef::load(&Config::default(), "other").is_err());
    }

    #[test]
    fn the_built_in_crew_takes_the_agents_that_are_there() {
        use AgentKind::{Agy, Claude, Codex};
        for (on, coordinator, executor, reviewer) in [
            (&[Claude][..], Claude, Claude, Claude), (&[Codex], Codex, Codex, Codex), (&[Agy], Agy, Agy, Agy),
            (&[Claude, Codex], Claude, Codex, Claude), (&[Claude, Agy], Claude, Claude, Agy), (&[Codex, Agy], Codex, Codex, Agy),
            (&[Claude, Codex, Agy], Claude, Codex, Agy),
        ] {
            let names: Vec<_> = on.iter().map(|agent| agent.as_str()).collect();
            let crew = CrewDef::load(&config(&format!("[frag]\nagents = {names:?}")), "default").unwrap();
            crew.validate().unwrap();
            assert!(crew.roles.values().all(|role| on.contains(&role.agent)), "{on:?}");
            assert_eq!(["coordinator", "executor", "reviewer"].map(|role| crew.roles[role].agent), [coordinator, executor, reviewer], "{on:?}");
            assert_eq!(CrewDef::built_in().standing_in(on).0.roles.values().filter(|role| !on.contains(&role.agent)).count(), 0);
        }
        assert_eq!(CrewDef::load(&config("[frag]\nagents = []"), "default").unwrap(), CrewDef::built_in());
    }

    #[test]
    fn another_agent_takes_the_roles_of_one_that_is_not_here() {
        use AgentKind::{Agy, Claude, Codex};
        let mut crew = CrewDef::built_in();
        for (role, model) in [("reviewer", "gemini"), ("tester", "haiku")] { crew.roles.get_mut(role).unwrap().model = model.into(); }
        crew.roles.get_mut("tester").unwrap().subagents = false;
        assert_eq!(crew.clone().standing_in(&AgentKind::ALL), (crew.clone(), Vec::new()));
        let (now, changed) = crew.clone().standing_in(&[Codex, Agy]);
        now.validate().unwrap();
        assert_eq!(["coordinator", "planner", "executor", "tester", "reviewer"].map(|role| now.roles[role].agent), [Codex, Agy, Codex, Agy, Agy]);
        assert_eq!((now.roles["tester"].model.as_str(), now.roles["reviewer"].model.as_str()), ("", "gemini"), "a model goes with its agent");
        assert_eq!(stand_ins(&changed, |_| "is not installed"), ["Claude is not installed: coordinator goes to Codex", "Claude is not installed: planner and tester go to Agy"]);
        let (alone, changed) = crew.standing_in(&[Claude]);
        assert_eq!(stand_ins(&changed, |_| "is turned off"), ["Codex is turned off: executor goes to Claude", "Agy is turned off: reviewer goes to Claude"]);
        assert!(alone.roles["tester"].model == "haiku" && !alone.roles["tester"].subagents);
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
        assert_eq!(CrewDef::load(&cfg, "default").unwrap(), CrewDef::built_in_for(&cfg.enabled_agents()));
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
