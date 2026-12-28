//! XDG paths and `~/.config/frag/config.toml`.

use crate::crew::def::{Access, COORDINATOR, CrewDef, RoleDef, RunRule, SOLO};
use crate::model::AgentKind;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

#[derive(Clone, Debug)]
pub struct Paths {
    pub home: PathBuf,
    /// `~/.config/frag`: git-versioned shared layer and config.
    pub config_dir: PathBuf,
    /// `~/.local/share/frag`: database, generated artifacts, trash. Never in git.
    pub data_dir: PathBuf,
    /// `~/.local/state/frag`: logs.
    pub state_dir: PathBuf,
    pub db: PathBuf,
    pub generated: PathBuf,
    pub trash: PathBuf,
    /// Asked for once and only when needed: the account helper may take seconds.
    agent_roots: Arc<[OnceLock<PathBuf>; AgentKind::ALL.len()]>,
    /// `CLAUDE_CONFIG_DIR` names the Claude home: Claude then keeps `.claude.json` inside it.
    claude_dir_set: bool,
    /// `PATH`, where the agents' programs are looked for; unset in tests.
    programs: Option<std::ffi::OsString>,
}

fn xdg(var: &str, home: &Path, fallback: &str) -> PathBuf {
    match std::env::var_os(var) {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => home.join(fallback),
    }
}

impl Paths {
    /// Real paths: `$HOME`, the XDG_* variables, and each agent's active native home.
    pub fn from_env() -> Result<Self> {
        let home = PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?);
        let paths = Self::with_bases(
            &home,
            xdg("XDG_CONFIG_HOME", &home, ".config"),
            xdg("XDG_DATA_HOME", &home, ".local/share"),
            xdg("XDG_STATE_HOME", &home, ".local/state"),
            Default::default(),
        )
        .claude_variable(std::env::var_os("CLAUDE_CONFIG_DIR").as_deref());
        Ok(Paths { programs: std::env::var_os("PATH"), ..paths })
    }

    /// Paths relative to a home directory only, ignoring the environment and running no helper
    /// (used by tests, so a test can never touch the real config or agent homes).
    #[cfg(test)]
    pub fn with_home(home: &Path) -> Self {
        let agent_roots = AgentKind::ALL.map(|agent| crate::homes::resolve(home, agent, None, None).into());
        Self::with_bases(
            home,
            home.join(".config"),
            home.join(".local/share"),
            home.join(".local/state"),
            agent_roots,
        )
    }

    fn claude_variable(mut self, value: Option<&std::ffi::OsStr>) -> Self {
        self.claude_dir_set = value.is_some_and(crate::homes::usable);
        self
    }

    #[cfg(test)]
    pub fn with_agent_root(mut self, agent: AgentKind, root: PathBuf) -> Self {
        let mut roots = AgentKind::ALL.map(|a| OnceLock::from(self.agent_root(a).to_path_buf()));
        roots[agent.index()] = root.into();
        self.agent_roots = Arc::new(roots);
        self
    }

    fn with_bases(
        home: &Path,
        config: PathBuf,
        data: PathBuf,
        state: PathBuf,
        agent_roots: [OnceLock<PathBuf>; AgentKind::ALL.len()],
    ) -> Self {
        let config_dir = config.join("frag");
        let data_dir = data.join("frag");
        let state_dir = state.join("frag");
        Paths {
            home: home.to_path_buf(),
            db: data_dir.join("frag.db"),
            generated: data_dir.join("generated"),
            trash: data_dir.join("trash"),
            config_dir,
            data_dir,
            state_dir,
            agent_roots: Arc::new(agent_roots),
            claude_dir_set: false,
            programs: None,
        }
    }

    /// Creates frag's own directories. The data and state dirs are private (0700).
    pub fn ensure(&self) -> Result<()> {
        for d in [&self.data_dir, &self.generated, &self.trash, &self.state_dir] {
            fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
        }
        for d in [&self.data_dir, &self.state_dir] {
            fs::set_permissions(d, fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }

    /// The memory all agents share. Write into it only through `fs_safe::memory_file`.
    pub fn memory_dir(&self) -> PathBuf {
        self.home.join(".agents/memory")
    }

    pub fn memory_episodes_dir(&self) -> PathBuf {
        self.data_dir.join("memory/episodes")
    }

    pub fn effective_episodes_dir(&self, cfg: &Config) -> PathBuf {
        if cfg.memory.episodes_in_config {
            self.memory_dir().join("auto/episodes")
        } else {
            self.memory_episodes_dir()
        }
    }

    pub fn workspace_tokens_file(&self) -> PathBuf {
        self.config_dir.join("workspaces.local.toml")
    }

    pub fn workspace_dir(&self, ws: &str) -> PathBuf {
        self.data_dir.join("workspaces").join(ws)
    }

    pub fn quarantine_dir(&self) -> PathBuf {
        self.data_dir.join("quarantine")
    }

    pub fn active_sessions_dir(&self) -> PathBuf {
        self.data_dir.join("session-active")
    }

    /// Active native home for `agent` (`~/.claude`, `~/.codex`, `~/.gemini`, or the active
    /// override for Claude/Codex).
    pub fn agent_root(&self, agent: AgentKind) -> &Path {
        self.agent_roots[agent.index()].get_or_init(|| crate::homes::resolve_from_env(&self.home, agent))
    }

    /// `~/.claude.json` for the default Claude home without `CLAUDE_CONFIG_DIR`, else
    /// `<root>/.claude.json`.
    pub fn claude_json(&self) -> PathBuf {
        let root = self.agent_root(AgentKind::Claude);
        if !self.claude_dir_set && root == self.home.join(".claude") {
            self.home.join(".claude.json")
        } else {
            root.join(".claude.json")
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub frag: FragCfg,
    pub agents: AgentsCfg,
    pub trash: TrashCfg,
    pub noise: NoiseCfg,
    #[serde(default)]
    pub memory: MemoryCfg,
    #[serde(default)]
    pub keys: KeysCfg,
    #[serde(default)]
    pub workspaces: WorkspacesCfg,
    /// `[crews.<name>]` as written; `CrewDef::load` reads one, so a bad crew breaks only itself.
    pub crews: toml::Table,
    /// `[solo]` as written; `CrewDef::solo` reads it.
    pub solo: toml::Table,
    pub btw: Option<crate::crew::aside::Settings>,
    /// `config.toml` still has the `[crew]` table of earlier versions.
    #[serde(skip)]
    old_crew: bool,
    /// Agents that `[frag] agents` names and whose program is not here. None of them runs.
    #[serde(skip)]
    missing: Vec<AgentKind>,
    /// `[frag] agents` is not set: the list holds what is installed.
    #[serde(skip)]
    found: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct AgentCfg {
    /// Executable name or path.
    pub binary: String,
    pub default_model: String,
    pub default_effort: String,
    pub chars_per_token: f64,
    /// `default_model` / `default_effort` set in `config.toml`: no last-used override.
    #[serde(skip)]
    pub pinned_model: bool,
    #[serde(skip)]
    pub pinned_effort: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct AgentsCfg {
    pub claude: AgentCfg,
    pub codex: AgentCfg,
    pub agy: AgentCfg,
    pub copilot: AgentCfg,
}

/// `[frag]`: general TUI and enabled-agent configuration.
#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct FragCfg {
    pub mouse: bool,
    /// Off: no session can be made as a crew, and none that is a crew goes on as one.
    pub crew: bool,
    /// Agents frag runs (`claude`, `codex`, `agy`, `copilot`); without the key those that are installed.
    pub agents: Vec<String>,
}

impl Default for FragCfg {
    fn default() -> Self {
        FragCfg { mouse: true, crew: true, agents: vec!["claude".into(), "codex".into()] }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct TrashCfg {
    pub purge_after_days: u32,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct NoiseCfg {
    /// Extra regexes; a dialog text matching any of them is treated as injected context.
    pub extra_patterns: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct MemoryCfg {
    pub auto_capture: bool,
    /// `auto` | `manual` | `off`
    pub llm_extract: String,
    /// Commands for LLM extraction and consolidation, tried in order.
    pub llm_command: Vec<String>,
    pub llm_fallback_command: Vec<String>,
    pub min_turns: usize,
    pub min_llm_turns: usize,
    pub episodes_in_config: bool,
    pub half_life_days: f64,
    pub cold_threshold: f64,
    pub hard_delete_after_days: u32,
    pub redact_patterns: Vec<String>,
    pub embeddings: EmbeddingsCfg,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct EmbeddingsCfg {
    pub endpoint: String,
    pub model: String,
    pub timeout_ms: u64,
    pub allow_remote: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccessRole {
    Ro,
    Rw,
    Admin,
}

impl AccessRole {

    pub fn as_str(self) -> &'static str {
        match self {
            AccessRole::Ro => "ro",
            AccessRole::Rw => "rw",
            AccessRole::Admin => "admin",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ro" => Some(AccessRole::Ro),
            "rw" => Some(AccessRole::Rw),
            "admin" => Some(AccessRole::Admin),
            _ => None,
        }
    }
}

impl fmt::Display for AccessRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutoPublishMode {
    #[default]
    Live,
    Review,
    Manual,
}

impl AutoPublishMode {

    pub fn as_str(self) -> &'static str {
        match self {
            AutoPublishMode::Live => "live",
            AutoPublishMode::Review => "review",
            AutoPublishMode::Manual => "manual",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "live" => Some(AutoPublishMode::Live),
            "review" => Some(AutoPublishMode::Review),
            "manual" => Some(AutoPublishMode::Manual),
            _ => None,
        }
    }
}

impl fmt::Display for AutoPublishMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RemoteWorkspaceCfg {
    pub name: String,
    pub url: String,
    pub topics: Vec<String>,
    pub projects: Vec<String>,
    pub auto_sync_mins: u32,
    pub role: String,
    pub auto_publish: AutoPublishMode,
    pub ca_cert: Option<String>,
    pub allow_insecure_http: bool,
}

impl Default for RemoteWorkspaceCfg {
    fn default() -> Self {
        RemoteWorkspaceCfg {
            name: String::new(),
            url: String::new(),
            topics: Vec::new(),
            projects: Vec::new(),
            auto_sync_mins: 5,
            role: AccessRole::Ro.as_str().to_string(),
            auto_publish: AutoPublishMode::Live,
            ca_cert: None,
            allow_insecure_http: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspacesCfg {
    pub remote: Vec<RemoteWorkspaceCfg>,
}

impl EmbeddingsCfg {

    pub fn to_embed_config(&self) -> crate::memory::embed::EmbedConfig {
        crate::memory::embed::EmbedConfig {
            endpoint: self.endpoint.clone(),
            model: self.model.clone(),
            timeout_ms: self.timeout_ms,
            allow_remote: self.allow_remote,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum KeyAction {
    Rename,
    Search,
    Filter,
    View,
    Sort,
    SortDir,
    Details,
    Usage,
    Archive,
    Reopen,
    Delete,
    Pick,
    Refresh,
    Settings,
    Help,
    Quit,
    Workspace,
    Share,
    New,
    Stop,
}

impl KeyAction {
    pub const ALL: [KeyAction; 20] = [
        KeyAction::Rename,
        KeyAction::Search,
        KeyAction::Filter,
        KeyAction::View,
        KeyAction::Sort,
        KeyAction::SortDir,
        KeyAction::Details,
        KeyAction::Usage,
        KeyAction::Archive,
        KeyAction::Reopen,
        KeyAction::Delete,
        KeyAction::Pick,
        KeyAction::Refresh,
        KeyAction::Settings,
        KeyAction::Help,
        KeyAction::Quit,
        KeyAction::Workspace,
        KeyAction::Share,
        KeyAction::New,
        KeyAction::Stop,
    ];

    pub fn toml_key(self) -> &'static str {
        match self {
            KeyAction::Rename => "rename",
            KeyAction::Search => "search",
            KeyAction::Filter => "filter",
            KeyAction::View => "view",
            KeyAction::Sort => "sort",
            KeyAction::SortDir => "sort_dir",
            KeyAction::Details => "details",
            KeyAction::Usage => "usage",
            KeyAction::Archive => "archive",
            KeyAction::Reopen => "reopen",
            KeyAction::Delete => "delete",
            KeyAction::Pick => "pick",
            KeyAction::Refresh => "refresh",
            KeyAction::Settings => "settings",
            KeyAction::Help => "help",
            KeyAction::Quit => "quit",
            KeyAction::Workspace => "workspace",
            KeyAction::Share => "share",
            KeyAction::New => "new",
            KeyAction::Stop => "stop",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            KeyAction::Rename => "Rename session",
            KeyAction::Search => "Search",
            KeyAction::Filter => "Filter",
            KeyAction::View => "Switch view",
            KeyAction::Sort => "Sort column",
            KeyAction::SortDir => "Reverse sort",
            KeyAction::Details => "Session details",
            KeyAction::Usage => "Usage & quotas",
            KeyAction::Archive => "Archive",
            KeyAction::Reopen => "Reopen / restore",
            KeyAction::Delete => "Delete",
            KeyAction::Pick => "Attach a segment",
            KeyAction::Refresh => "Refresh index",
            KeyAction::Settings => "Settings",
            KeyAction::Help => "Help",
            KeyAction::Quit => "Quit",
            KeyAction::Workspace => "Switch workspace",
            KeyAction::Share => "Share / recovery",
            KeyAction::New => "New session",
            KeyAction::Stop => "Stop a background agent",
        }
    }

    pub fn default_key(self) -> &'static str {
        match self {
            KeyAction::Rename => "e",
            KeyAction::Search => "/",
            KeyAction::Filter => "f",
            KeyAction::View => "tab",
            KeyAction::Sort => "s",
            KeyAction::SortDir => "S",
            KeyAction::Details => "v",
            KeyAction::Usage => "u",
            KeyAction::Archive => "a",
            KeyAction::Reopen => "r",
            KeyAction::Delete => "d",
            KeyAction::Pick => "m",
            KeyAction::Refresh => "R",
            KeyAction::Settings => ",",
            KeyAction::Help => "?",
            KeyAction::Quit => "q",
            KeyAction::Workspace => "w",
            KeyAction::Share => "p",
            KeyAction::New => "n",
            KeyAction::Stop => "x",
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct KeysCfg {
    pub rename: String,
    pub search: String,
    pub filter: String,
    pub view: String,
    pub sort: String,
    pub sort_dir: String,
    pub details: String,
    pub usage: String,
    pub archive: String,
    pub reopen: String,
    pub delete: String,
    pub pick: String,
    pub refresh: String,
    pub settings: String,
    pub help: String,
    pub quit: String,
    pub workspace: String,
    pub share: String,
    pub new: String,
    pub stop: String,
    /// Returns from an agent to the list; a control key such as `ctrl+]`, not one of the list's.
    pub detach: String,
}

impl Default for KeysCfg {
    fn default() -> Self {
        KeysCfg {
            rename: KeyAction::Rename.default_key().into(),
            search: KeyAction::Search.default_key().into(),
            filter: KeyAction::Filter.default_key().into(),
            view: KeyAction::View.default_key().into(),
            sort: KeyAction::Sort.default_key().into(),
            sort_dir: KeyAction::SortDir.default_key().into(),
            details: KeyAction::Details.default_key().into(),
            usage: KeyAction::Usage.default_key().into(),
            archive: KeyAction::Archive.default_key().into(),
            reopen: KeyAction::Reopen.default_key().into(),
            delete: KeyAction::Delete.default_key().into(),
            pick: KeyAction::Pick.default_key().into(),
            refresh: KeyAction::Refresh.default_key().into(),
            settings: KeyAction::Settings.default_key().into(),
            help: KeyAction::Help.default_key().into(),
            quit: KeyAction::Quit.default_key().into(),
            workspace: KeyAction::Workspace.default_key().into(),
            share: KeyAction::Share.default_key().into(),
            new: KeyAction::New.default_key().into(),
            stop: KeyAction::Stop.default_key().into(),
            detach: "ctrl+]".into(),
        }
    }
}

impl KeysCfg {
    pub fn get(&self, a: KeyAction) -> &str {
        match a {
            KeyAction::Rename => &self.rename,
            KeyAction::Search => &self.search,
            KeyAction::Filter => &self.filter,
            KeyAction::View => &self.view,
            KeyAction::Sort => &self.sort,
            KeyAction::SortDir => &self.sort_dir,
            KeyAction::Details => &self.details,
            KeyAction::Usage => &self.usage,
            KeyAction::Archive => &self.archive,
            KeyAction::Reopen => &self.reopen,
            KeyAction::Delete => &self.delete,
            KeyAction::Pick => &self.pick,
            KeyAction::Refresh => &self.refresh,
            KeyAction::Settings => &self.settings,
            KeyAction::Help => &self.help,
            KeyAction::Quit => &self.quit,
            KeyAction::Workspace => &self.workspace,
            KeyAction::Share => &self.share,
            KeyAction::New => &self.new,
            KeyAction::Stop => &self.stop,
        }
    }

    pub fn set(&mut self, a: KeyAction, spec: String) {
        let slot = match a {
            KeyAction::Rename => &mut self.rename,
            KeyAction::Search => &mut self.search,
            KeyAction::Filter => &mut self.filter,
            KeyAction::View => &mut self.view,
            KeyAction::Sort => &mut self.sort,
            KeyAction::SortDir => &mut self.sort_dir,
            KeyAction::Details => &mut self.details,
            KeyAction::Usage => &mut self.usage,
            KeyAction::Archive => &mut self.archive,
            KeyAction::Reopen => &mut self.reopen,
            KeyAction::Delete => &mut self.delete,
            KeyAction::Pick => &mut self.pick,
            KeyAction::Refresh => &mut self.refresh,
            KeyAction::Settings => &mut self.settings,
            KeyAction::Help => &mut self.help,
            KeyAction::Quit => &mut self.quit,
            KeyAction::Workspace => &mut self.workspace,
            KeyAction::Share => &mut self.share,
            KeyAction::New => &mut self.new,
            KeyAction::Stop => &mut self.stop,
        };
        *slot = spec;
    }

    /// Returns whether `k` triggers `action`. Falls back to the default key if a user-edited
    /// spec in `config.toml` cannot be parsed.
    pub fn matches(&self, action: KeyAction, k: crossterm::event::KeyEvent) -> bool {
        let spec = self.get(action);
        let parsed = parse_key_spec(spec).or_else(|| parse_key_spec(action.default_key()));
        let Some((code, mods)) = parsed else { return false };
        key_matches(code, mods, k)
    }

    /// Returns another action already bound to the same key spec, if any.
    pub fn conflict(&self, action: KeyAction, spec: &str) -> Option<KeyAction> {
        let target = parse_key_spec(spec)?;
        KeyAction::ALL
            .into_iter()
            .filter(|&other| other != action)
            .find(|&other| parse_key_spec(self.get(other)) == Some(target))
    }
}

pub fn parse_key_spec(spec: &str) -> Option<(crossterm::event::KeyCode, crossterm::event::KeyModifiers)> {
    use crossterm::event::{KeyCode, KeyModifiers};
    let s = spec.trim();
    if s.is_empty() {
        return None;
    }
    let mut mods = KeyModifiers::NONE;
    let mut rest = s;
    loop {
        if let Some(r) = rest.strip_prefix("ctrl+").or_else(|| rest.strip_prefix("Ctrl+")).or_else(|| rest.strip_prefix("C-")) {
            mods |= KeyModifiers::CONTROL;
            rest = r;
        } else if let Some(r) = rest.strip_prefix("alt+").or_else(|| rest.strip_prefix("Alt+")).or_else(|| rest.strip_prefix("M-")) {
            mods |= KeyModifiers::ALT;
            rest = r;
        } else {
            break;
        }
    }
    let code = match rest.to_lowercase().as_str() {
        "tab" => KeyCode::Tab,
        "enter" => KeyCode::Enter,
        "esc" => KeyCode::Esc,
        "space" => KeyCode::Char(' '),
        "backspace" => KeyCode::Backspace,
        "delete" | "del" => KeyCode::Delete,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageup" | "pgup" => KeyCode::PageUp,
        "pagedown" | "pgdn" => KeyCode::PageDown,
        s if s.starts_with('f') && (2..=3).contains(&s.len()) && s[1..].chars().all(|c| c.is_ascii_digit()) => {
            let n: u8 = s[1..].parse().ok()?;
            if (1..=12).contains(&n) { KeyCode::F(n) } else { return None }
        }
        _ => {
            let mut chars = rest.chars();
            let c = chars.next()?;
            if chars.next().is_some() || c.is_control() {
                return None;
            }
            if mods.contains(KeyModifiers::CONTROL) {
                KeyCode::Char(c.to_ascii_lowercase())
            } else {
                KeyCode::Char(c)
            }
        }
    };
    Some((code, mods))
}

pub fn format_key_event(k: crossterm::event::KeyEvent) -> Option<String> {
    use crossterm::event::{KeyCode, KeyModifiers};
    let mut prefix = String::new();
    if k.modifiers.contains(KeyModifiers::CONTROL) {
        prefix.push_str("ctrl+");
    }
    if k.modifiers.contains(KeyModifiers::ALT) {
        prefix.push_str("alt+");
    }
    let body = match k.code {
        KeyCode::Char(' ') => "space".into(),
        KeyCode::Char(c) if !c.is_control() => {
            if k.modifiers.contains(KeyModifiers::CONTROL) {
                c.to_ascii_lowercase().to_string()
            } else {
                c.to_string()
            }
        }
        KeyCode::Tab => "tab".into(),
        KeyCode::Backspace => "backspace".into(),
        KeyCode::Delete => "del".into(),
        KeyCode::F(n) if (1..=12).contains(&n) => format!("f{n}"),
        _ => return None,
    };
    Some(format!("{prefix}{body}"))
}

fn key_matches(code: crossterm::event::KeyCode, mods: crossterm::event::KeyModifiers, k: crossterm::event::KeyEvent) -> bool {
    use crossterm::event::{KeyCode, KeyModifiers};
    let actual_mods = k.modifiers & (KeyModifiers::CONTROL | KeyModifiers::ALT);
    if actual_mods != mods {
        return false;
    }
    match (code, k.code) {
        (KeyCode::Char(a), KeyCode::Char(b)) if mods.contains(KeyModifiers::CONTROL) => a.eq_ignore_ascii_case(&b),
        (a, b) => a == b,
    }
}

impl Default for AgentsCfg {
    fn default() -> Self {
        AgentsCfg {
            claude: AgentCfg {
                binary: "claude".into(),
                default_model: "opus".into(),
                default_effort: "high".into(),
                chars_per_token: 2.3,
                pinned_model: false,
                pinned_effort: false,
            },
            codex: AgentCfg {
                binary: "codex".into(),
                default_model: String::new(),
                default_effort: "low".into(),
                chars_per_token: 3.5,
                pinned_model: false,
                pinned_effort: false,
            },
            agy: AgentCfg {
                binary: "agy".into(),
                default_model: String::new(),
                default_effort: String::new(),
                chars_per_token: 3.0,
                pinned_model: false,
                pinned_effort: false,
            },
            copilot: AgentCfg {
                binary: "copilot".into(),
                default_model: String::new(),
                default_effort: String::new(),
                chars_per_token: 3.5,
                pinned_model: false,
                pinned_effort: false,
            },
        }
    }
}

impl Default for AgentCfg {
    fn default() -> Self {
        AgentsCfg::default().claude
    }
}

impl Default for TrashCfg {
    fn default() -> Self {
        TrashCfg { purge_after_days: 30 }
    }
}

impl Default for MemoryCfg {
    fn default() -> Self {
        MemoryCfg {
            auto_capture: true,
            llm_extract: "auto".into(),
            llm_command: vec!["claude".into(), "-p".into(), "--model".into(), "haiku".into()],
            llm_fallback_command: vec!["codex".into(), "exec".into(), "--ephemeral".into(), "--skip-git-repo-check".into()],
            min_turns: 2,
            min_llm_turns: 4,
            episodes_in_config: false,
            half_life_days: 45.0,
            cold_threshold: 0.20,
            hard_delete_after_days: 180,
            redact_patterns: Vec::new(),
            embeddings: EmbeddingsCfg::default(),
        }
    }
}

impl Default for EmbeddingsCfg {
    fn default() -> Self {
        EmbeddingsCfg {
            endpoint: String::new(),
            model: String::new(),
            timeout_ms: 2000,
            allow_remote: false,
        }
    }
}

pub(crate) const LEGACY_MEMORY_COMMAND_KEYS: [(&str, &str); 2] = [
    ("summary_command", "llm_command"),
    ("fallback_summary_command", "llm_fallback_command"),
];

impl Config {
    /// Loads `config.toml`; a missing file yields defaults. Agent tables merge over defaults
    /// field by field only for fields present in the file (serde `default` per struct).
    pub fn load(paths: &Paths) -> Result<Self> {
        let file = paths.config_dir.join("config.toml");
        // A link to a missing file counts as none here; an edit refuses it.
        if fs::metadata(&file).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
            let mut cfg = Config::default();
            cfg.find_agents(paths);
            cfg.find_small_models([false; 2]);
            return Ok(cfg);
        }
        let text = fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
        let parse_context = || format!("parsing {}", file.display());
        let table: toml::Table = toml::from_str(&text).with_context(parse_context)?;
        let mut cfg: Config = toml::from_str(&text).with_context(parse_context)?;
        let memory = table.get("memory").and_then(toml::Value::as_table);
        let mut own = LEGACY_MEMORY_COMMAND_KEYS.map(|(_, new)| memory.is_some_and(|m| m.contains_key(new)));
        if let Some(transfer) = table.get("transfer").and_then(toml::Value::as_table) {
            for (((old, _), command), own) in LEGACY_MEMORY_COMMAND_KEYS.into_iter().zip([
                &mut cfg.memory.llm_command,
                &mut cfg.memory.llm_fallback_command,
            ]).zip(&mut own) {
                if !*own && let Some(value) = transfer.get(old) {
                    *command = value.clone().try_into().with_context(|| {
                        format!("parsing [transfer] {old} in {}", file.display())
                    })?;
                    *own = true;
                }
            }
        }
        cfg.old_crew = table.contains_key("crew");
        // Agent sections given partially fall back to the per-agent defaults, not Claude's.
        let defaults = AgentsCfg::default();
        fill_agent(&mut cfg.agents.codex, &defaults.codex, &table, "codex");
        fill_agent(&mut cfg.agents.claude, &defaults.claude, &table, "claude");
        fill_agent(&mut cfg.agents.agy, &defaults.agy, &table, "agy");
        fill_agent(&mut cfg.agents.copilot, &defaults.copilot, &table, "copilot");
        if table.get("frag").and_then(|frag| frag.get("agents")).is_none() {
            cfg.find_agents(paths);
        } else {
            cfg.find_missing(paths);
        }
        cfg.find_small_models(own);
        Ok(cfg)
    }

    /// What to say where a session needs an agent and there is none.
    pub const NO_AGENT: &str = "no agent is here: install Claude Code, Codex, Antigravity (agy) or GitHub Copilot, or name it in [frag] agents of config.toml";

    /// The user's own list can name an agent that is not on this computer.
    fn find_missing(&mut self, paths: &Paths) {
        let named = self.enabled_agents();
        self.missing = named.into_iter().filter(|&agent| !self.is_installed(paths, agent)).collect();
    }

    /// Whether the program of an agent is there.
    pub fn is_installed(&self, paths: &Paths, agent: AgentKind) -> bool {
        paths.programs.as_ref().is_none_or(|path| installed(&self.agent(agent).binary, path))
    }

    /// The commands for small questions that `[memory]` does not set: those of the first two agents that are turned on.
    fn find_small_models(&mut self, own: [bool; 2]) {
        let mut small: std::collections::VecDeque<_> = self.enabled_agents().into_iter().map(|agent| self.small_command(agent)).collect();
        if !own[0] { self.memory.llm_command = small.pop_front().unwrap_or_default(); }
        if !own[1] {
            let agent = |command: &[String]| command.first().and_then(|program| self.agent_of(program));
            let first = agent(&self.memory.llm_command);
            self.memory.llm_fallback_command = small.into_iter().find(|command| agent(command) != first).unwrap_or_default();
        }
    }

    /// How an agent answers one small question at a low price. `llm::run_command` takes its tools away.
    fn small_command(&self, agent: AgentKind) -> Vec<String> {
        let words: &[&str] = match agent {
            AgentKind::Claude => &["-p", "--model", "haiku"],
            AgentKind::Codex => &["exec", "--ephemeral", "--skip-git-repo-check", "-c", "model_reasoning_effort=\"low\""],
            AgentKind::Agy => &["--effort", "low"],
            AgentKind::Copilot => &["--silent", "--model", "auto"],
        };
        std::iter::once(self.agent(agent).binary.as_str()).chain(words.iter().copied()).map(String::from).collect()
    }

    /// The commands for a small question of frag's own, the first one to ask first: those of the memory whose agents are not turned
    /// off, then those of the other agents that are turned on.
    pub fn small_models(&self) -> Vec<Vec<String>> {
        let own = [&self.memory.llm_command, &self.memory.llm_fallback_command].into_iter()
            .map(|command| (command, command.first().and_then(|program| self.agent_of(program))))
            .filter(|(command, agent)| !command.is_empty() && agent.is_none_or(|agent| self.agent_enabled(agent)));
        let (mut commands, asked): (Vec<Vec<String>>, Vec<Option<AgentKind>>) = own.map(|(command, agent)| (command.clone(), agent)).unzip();
        commands.extend(self.enabled_agents().into_iter().filter(|agent| !asked.contains(&Some(*agent))).map(|agent| self.small_command(agent)));
        commands
    }

    /// The agent whose program this is: as it is set for an agent, or by its usual name.
    pub fn agent_of(&self, program: &str) -> Option<AgentKind> {
        AgentKind::ALL.into_iter().find(|agent| self.agent(*agent).binary == program)
            .or_else(|| AgentKind::parse(Path::new(program).file_name()?.to_str()?))
    }

    /// Without `[frag] agents` frag offers every agent whose program is installed.
    fn find_agents(&mut self, paths: &Paths) {
        let Some(path) = &paths.programs else { return };
        self.frag.agents = AgentKind::ALL.into_iter().filter(|&agent| installed(&self.agent(agent).binary, path))
            .map(|agent| agent.as_str().to_string()).collect();
        self.found = true;
    }

    /// What to tell the user once about `config.toml`.
    pub fn crew_notice(&self) -> Option<&'static str> {
        self.old_crew.then_some("config.toml: the old [crew] table is ignored; crews are [crews.<name>] (Settings, Crew)")
    }

    /// Model and effort default to the agent's most recent segment (a pick in frag or a
    /// native /model change), unless `config.toml` sets `default_model` / `default_effort`.
    pub fn apply_last_used(&mut self, store: &crate::store::Store, paths: &Paths) {
        for kind in AgentKind::ALL {
            let mut choice = store.last_choice(kind).ok().flatten();
            // Codex writes no session file before the first prompt, so a `/model` in a session
            // left without one only survives in its home config.toml (`model`,
            // `model_reasoning_effort`). It wins when it changed after the last segment.
            // Agy saves `/model` in antigravity-cli/settings.json, likewise before any prompt. It is
            // a label, shown as it is until `resolve_agy_label` knows the live models.
            let native = match kind {
                AgentKind::Codex => native_codex_choice(paths),
                AgentKind::Agy => agy_label(paths).map(|(label, ms)| (Some(label), None, ms)),
                AgentKind::Claude | AgentKind::Copilot => None,
            };
            if let Some(native) = native
                && choice.as_ref().is_none_or(|c| native.2 > c.2)
            {
                choice = Some(native);
            }
            let Some((model, effort, _)) = choice else { continue };
            let a = self.agent_mut(kind);
            if !a.pinned_model && let Some(m) = model {
                a.default_model = m;
            }
            if !a.pinned_effort && let Some(e) = effort {
                a.default_effort = e;
            }
        }
    }

    /// Replaces the label Agy saved as its model by the model id and effort.
    pub fn resolve_agy_label(&mut self, models: &[crate::live::ModelInfo]) {
        let agy = &mut self.agents.agy;
        if let Some((id, effort)) = crate::adapters::agy::catalog::resolve_label(models, &agy.default_model) {
            agy.default_model = id;
            if !agy.pinned_effort && let Some(effort) = effort { agy.default_effort = effort; }
        }
    }

    fn agent_mut(&mut self, kind: AgentKind) -> &mut AgentCfg {
        match kind {
            AgentKind::Claude => &mut self.agents.claude,
            AgentKind::Codex => &mut self.agents.codex,
            AgentKind::Agy => &mut self.agents.agy,
            AgentKind::Copilot => &mut self.agents.copilot,
        }
    }

    /// Whether frag runs this agent (`[frag] agents`), and its program is there.
    pub fn agent_enabled(&self, kind: AgentKind) -> bool {
        self.frag.agents.iter().any(|a| a == kind.as_str()) && !self.missing.contains(&kind)
    }

    /// Why frag does not run an agent, behind its name.
    pub fn why_off(&self, kind: AgentKind) -> &'static str {
        if self.missing.contains(&kind) || !self.frag.agents.iter().any(|a| a == kind.as_str()) && self.found { "is not installed" } else { "is turned off" }
    }

    pub fn enabled_agents(&self) -> Vec<AgentKind> {
        AgentKind::ALL.into_iter().filter(|&a| self.agent_enabled(a)).collect()
    }

    pub fn agent(&self, kind: AgentKind) -> &AgentCfg {
        match kind {
            AgentKind::Claude => &self.agents.claude,
            AgentKind::Codex => &self.agents.codex,
            AgentKind::Agy => &self.agents.agy,
            AgentKind::Copilot => &self.agents.copilot,
        }
    }

    /// The workspace a project belongs to. Only one that names one of `keys` in `projects` counts;
    /// with two of them none does, so nothing goes to a team by guessing.
    pub fn workspace_for(&self, keys: &[String]) -> Option<&RemoteWorkspaceCfg> {
        match self.workspaces_for_project(keys)[..] {
            [one] => Some(one),
            _ => None,
        }
    }

    /// Remote workspaces that name one of `project_keys` in `projects`.
    pub fn workspaces_for_project(&self, project_keys: &[String]) -> Vec<&RemoteWorkspaceCfg> {
        self.workspaces
            .remote
            .iter()
            .filter(|ws| {
                ws.projects.iter().any(|wp| {
                    let wp_trim = wp.trim();
                    !wp_trim.is_empty()
                        && project_keys.iter().any(|pk| wp_trim.eq_ignore_ascii_case(pk.trim()))
                })
            })
            .collect()
    }
}

/// Whether `binary`, a path or a name in `path`, is a program that can be started.
fn installed(binary: &str, path: &std::ffi::OsStr) -> bool {
    let runs = |file: &Path| fs::metadata(file).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    if binary.contains('/') { runs(Path::new(binary)) } else { std::env::split_paths(path).any(|dir| runs(&dir.join(binary))) }
}

/// The text of a file the user keeps, `None` only if there is none: one that cannot be read is an error, never empty.
pub(crate) fn read_text(path: &Path) -> Result<Option<String>> {
    match fs::metadata(path) {
        Ok(meta) => anyhow::ensure!(meta.is_file(), "{} is not a regular file", path.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            anyhow::ensure!(!path.is_symlink(), "{} is a link to a missing file", path.display());
            return Ok(None);
        }
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    }
    let bytes = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    String::from_utf8(bytes).map(Some).with_context(|| format!("{} is not UTF-8", path.display()))
}

/// One frag at a time edits its settings files, so that no edit is lost.
fn settings_lock(paths: &Paths) -> Result<fs::File> {
    fs::create_dir_all(&paths.data_dir)?;
    let lock = fs::OpenOptions::new().create(true).truncate(false).write(true).open(paths.data_dir.join("config.lock"))?;
    lock.lock()?;
    Ok(lock)
}

/// The only way to change config.toml: whole or not at all, with a backup of the original text. A link to it stays,
/// and so does its mode.
pub(crate) fn edit_config(paths: &Paths, change: impl FnOnce(&mut toml_edit::DocumentMut) -> Result<()>) -> Result<()> {
    let _lock = settings_lock(paths)?;
    let path = paths.config_dir.join("config.toml");
    let previous = read_text(&path)?;
    let parsing = || format!("parsing {}", path.display());
    let mut doc: toml_edit::DocumentMut = previous.as_deref().unwrap_or_default().parse().with_context(parsing)?;
    change(&mut doc)?;
    let text = doc.to_string();
    if text == previous.as_deref().unwrap_or_default() {
        return Ok(());
    }
    toml::from_str::<Config>(&text).with_context(parsing)?;
    let real = if previous.is_some() { path.canonicalize()? } else { path.clone() };
    write_config(&path, &real, previous.as_deref(), &text)
}

/// Writes config.toml at `real`, where `path` led when `previous` was read there. A backup is made only of what is replaced.
fn write_config(path: &Path, real: &Path, previous: Option<&str>, text: &str) -> Result<()> {
    let mode = if previous.is_some() { fs::metadata(real)?.permissions().mode() & 0o777 } else { 0o600 };
    let unchanged = || {
        let there = read_text(path)?.as_deref() == previous && (previous.is_none() || path.canonicalize()? == real);
        anyhow::ensure!(there, "{} changed meanwhile", path.display());
        anyhow::Ok(())
    };
    replace_file(real, text, mode, || {
        unchanged()?;
        previous.map_or(Ok(()), |previous| backup_text(path, previous))?;
        unchanged()
    })
}

pub fn set_mouse(paths: &Paths, enabled: bool) -> Result<()> {
    edit_config(paths, |doc| {
        let frag = doc.entry("frag").or_insert(toml_edit::table());
        frag.as_table_like_mut().context("invalid frag table")?.insert("mouse", toml_edit::value(enabled));
        Ok(())
    })
}

pub fn set_crew(paths: &Paths, enabled: bool) -> Result<()> {
    edit_config(paths, |doc| {
        let frag = doc.entry("frag").or_insert(toml_edit::table());
        set_value(frag.as_table_like_mut().context("invalid frag table")?, "crew", Some(enabled.into()));
        Ok(())
    })
}

/// What a way into a crew says while crews are off.
pub const CREWS_OFF: &str = "crews are off; turn them on in Settings, Crew";

/// Whether crews are on, as config.toml says now: a window can be older than the switch.
pub fn crews_on(paths: &Paths) -> Result<bool> { Ok(Config::load(paths)?.frag.crew) }

/// Whether a session of frag's own window may go on. Solo does not hang on the switch of the crews.
pub fn goes_on(paths: &Paths, solo: bool) -> Result<bool> { Ok(solo || crews_on(paths)?) }

/// Writes Solo to `[solo]`. `original`: what the form began with; the file may say something else by now.
pub fn save_solo(paths: &Paths, solo: &CrewDef, original: &CrewDef) -> Result<()> {
    solo.validate()?;
    edit_config(paths, |doc| {
        let mut cfg: Config = toml::from_str(&doc.to_string())?;
        // As `Config::load` does.
        if doc.get("frag").and_then(|frag| frag.get("agents")).is_none() { cfg.find_agents(paths); } else { cfg.find_missing(paths); }
        anyhow::ensure!(CrewDef::solo(&cfg)? == *original, "config.toml changed [solo] meanwhile; esc and open it again");
        let table = doc.entry(SOLO).or_insert_with(toml_edit::table).as_table_like_mut().context("solo is not a table")?;
        let write = |table: &mut dyn toml_edit::TableLike, role: &RoleDef| {
            set_text(table, "model", &role.model);
            set_text(table, "effort", &role.effort);
        };
        // Only what was changed: an agent that stands in for one that is turned off does not take its place in the file.
        let changed = |name: &str| original.roles.get(name) != solo.roles.get(name);
        if solo.mode != original.mode { set_value(table, "mode", Some(solo.mode.as_str().into())); }
        let help = |table: &mut dyn toml_edit::TableLike, name: &str, model: &str, effort: &str| -> Result<()> {
            let mut helpers = toml_edit::Table::new();
            helpers.set_implicit(true);
            let helpers = table.entry("helpers").or_insert(helpers.into()).as_table_like_mut().context("solo.helpers is not a table")?;
            if helpers.get(name).is_none() && model.is_empty() && effort.is_empty() { return Ok(()); }
            let helper = helpers.entry(name).or_insert_with(toml_edit::table).as_table_like_mut().with_context(|| format!("solo.helpers.{name} is not a table"))?;
            set_text(helper, "model", model);
            set_text(helper, "effort", effort);
            Ok(())
        };
        let text = |table: &dyn toml_edit::TableLike, key: &str| table.get(key).and_then(|value| value.as_str()).unwrap_or_default().to_owned();
        let (lead, was) = (&solo.roles[COORDINATOR], original.roles[COORDINATOR].agent);
        // Whom the file wants in the first place. When that one is turned off, another stands in for it, and it keeps what it has.
        let wanted = AgentKind::parse(&text(table, "agent")).unwrap_or(AgentKind::Claude);
        if changed(COORDINATOR) {
            // The only one helps itself too, so its place among the helpers is taken.
            if lead.agent == was && was != wanted && !solo.roles.contains_key(was.as_str()) { help(table, was.as_str(), &lead.model, &lead.effort)?; } else {
                if was != wanted { let (model, effort) = (text(table, "model"), text(table, "effort")); help(table, wanted.as_str(), &model, &effort)?; }
                set_value(table, "agent", Some(lead.agent.as_str().into()));
                write(table, lead);
            }
        }
        // The one that led helps now, with what it had.
        for (name, role) in solo.helpers().filter(|(name, _)| changed(name)) { help(table, name, &role.model, &role.effort)?; }
        Ok(())
    })
}

pub fn save_btw(paths: &Paths, role: &RoleDef, original: Option<&RoleDef>) -> Result<()> {
    edit_config(paths, |doc| {
        let cfg: Config = toml::from_str(&doc.to_string())?;
        anyhow::ensure!(cfg.btw == original.map(crate::crew::aside::Settings::from), "config.toml changed btw meanwhile; esc and open it again");
        let table = doc.entry("btw").or_insert_with(toml_edit::table).as_table_like_mut().context("btw is not a table")?;
        set_value(table, "agent", Some(role.agent.as_str().into()));
        set_text(table, "model", &role.model);
        set_text(table, "effort", &role.effort);
        Ok(())
    })
}

/// Writes the crew to `[crews.<name>]`. Only values that differ are touched, so comments stay.
pub fn save_crew(paths: &Paths, name: &str, crew: &CrewDef) -> Result<()> {
    crew.validate()?;
    edit_config(paths, |doc| {
        let crews = doc.entry("crews").or_insert_with(implicit_table);
        let table = crews.as_table_like_mut().context("`crews` is not a table")?
            .entry(name).or_insert_with(toml_edit::table)
            .as_table_like_mut().context("the crew is not a table")?;
        set_value(table, "mode", Some(crew.mode.as_str().into()));
        let roles = table.entry("roles").or_insert_with(implicit_table)
            .as_table_like_mut().context("`roles` is not a table")?;
        let gone: Vec<String> = roles.iter().map(|(key, _)| key.to_string())
            .filter(|key| !crew.roles.contains_key(key)).collect();
        for key in gone {
            roles.remove(&key);
        }
        for (role_name, role) in &crew.roles {
            let new = !roles.contains_key(role_name);
            let table = roles.entry(role_name).or_insert_with(toml_edit::table)
                .as_table_like_mut().context("the role is not a table")?;
            set_value(table, "agent", Some(role.agent.as_str().into()));
            set_text(table, "model", &role.model);
            set_text(table, "effort", &role.effort);
            // Missing keys mean these defaults; a new table says them all the same.
            let default_access = if role_name == COORDINATOR { Access::Write } else { Access::Read };
            let say = |key: &str, default: bool| new || table.contains_key(key) || !default;
            let access = say("access", role.access == default_access);
            let run = say("run", role.run == RunRule::OnRequest);
            let subagents = table.contains_key("subagents") || !role.subagents;
            set_value(table, "access", access.then(|| role.access.as_str().into()));
            set_value(table, "run", run.then(|| role.run.as_str().into()));
            set_value(table, "subagents", subagents.then(|| role.subagents.into()));
            set_value(table, "lean", role.lean.map(Into::into));
            set_text(table, "job", &role.job);
        }
        Ok(())
    })
}

/// Removes `[crews.<name>]` with its roles. Without its table `default` is the built-in crew.
pub fn remove_crew(paths: &Paths, name: &str) -> Result<()> {
    edit_config(paths, |doc| {
        let crews = doc.get_mut("crews").and_then(toml_edit::Item::as_table_like_mut);
        crews.and_then(|crews| crews.remove(name)).with_context(|| format!("config.toml has no crew '{name}' now"))?;
        Ok(())
    })
}

fn implicit_table() -> toml_edit::Item {
    let mut table = toml_edit::Table::new();
    table.set_implicit(true);
    toml_edit::Item::Table(table)
}

/// An empty text is a missing key, unless the file says it is empty.
fn set_text(table: &mut dyn toml_edit::TableLike, key: &str, text: &str) {
    let said = table.get(key).and_then(toml_edit::Item::as_str) == Some(text);
    set_value(table, key, (said || !text.is_empty()).then(|| text.into()));
}

fn set_value(table: &mut dyn toml_edit::TableLike, key: &str, value: Option<toml_edit::Value>) {
    let Some(mut value) = value else {
        table.remove(key);
        return;
    };
    let old = table.get(key).and_then(toml_edit::Item::as_value);
    let same = old.is_some_and(|old| old.as_str() == value.as_str() && old.as_bool() == value.as_bool());
    if !same {
        // With the spaces and the comment around the old value.
        if let Some(old) = old { *value.decor_mut() = old.decor().clone(); }
        table.insert(key, toml_edit::Item::Value(value));
    }
}

pub(crate) fn backup_text(path: &Path, text: &str) -> Result<()> {
    let epoch = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos();
    let mut name = path.file_name().context("backup path has no file name")?.to_os_string();
    name.push(format!(".bak.{epoch}"));
    let mut output = crate::adapters::create_private(&path.with_file_name(name))?;
    output.write_all(text.as_bytes())?;
    output.sync_all()?;
    Ok(())
}

/// Writes a file only the user can read (0600), whole or not at all.
pub(crate) fn write_private_file(path: &Path, text: &str) -> Result<()> {
    replace_file(path, text, 0o600, || Ok(()))
}

/// Writes a new file beside `path` and puts it there after a last look.
fn replace_file(path: &Path, text: &str, mode: u32, look: impl FnOnce() -> Result<()>) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("private");
    let nonce = &uuid::Uuid::new_v4().simple().to_string()[..8];
    let tmp = parent.join(format!(".{name}.tmp.{}.{nonce}", std::process::id()));
    let write_res = (|| -> Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(text.as_bytes())
            .with_context(|| format!("writing {}", tmp.display()))?;
        f.set_permissions(fs::Permissions::from_mode(mode))
            .with_context(|| format!("setting permissions on {}", tmp.display()))?;
        f.sync_all()
            .with_context(|| format!("flushing {}", tmp.display()))?;
        look()
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err)
            .with_context(|| format!("renaming {} to {}", tmp.display(), path.display()));
    }
    Ok(())
}

pub fn load_workspace_tokens(paths: &Paths) -> Result<BTreeMap<String, String>> {
    let file = paths.workspace_tokens_file();
    let text = read_text(&file)?.unwrap_or_default();
    // The error of the parser would quote the line, and with it a token.
    let table = toml::from_str::<toml::Table>(&text).map_err(|_| anyhow::anyhow!("{} is not valid TOML", file.display()))?;
    Ok(table
        .into_iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string())))
        .collect())
}

fn edit_tokens(paths: &Paths, change: impl FnOnce(&mut toml_edit::DocumentMut)) -> Result<()> {
    let _lock = settings_lock(paths)?;
    let file = paths.workspace_tokens_file();
    let text = read_text(&file)?.unwrap_or_default();
    let mut doc: toml_edit::DocumentMut = text.parse().map_err(|_| anyhow::anyhow!("{} is not valid TOML", file.display()))?;
    change(&mut doc);
    if doc.to_string() == text { Ok(()) } else { write_private_file(&file, &doc.to_string()) }
}

pub fn save_workspace_token(paths: &Paths, workspace: &str, token: &str) -> Result<()> {
    let name = workspace.trim();
    if name.is_empty() {
        anyhow::bail!("workspace name cannot be empty");
    }
    edit_tokens(paths, |doc| { doc.insert(name, toml_edit::value(token)); })
}

pub fn remove_workspace_token(paths: &Paths, workspace: &str) -> Result<()> {
    edit_tokens(paths, |doc| { doc.remove(workspace.trim()); })
}

fn populate_remote_workspace_table(t: &mut toml_edit::Table, ws: &RemoteWorkspaceCfg) {
    t.insert("name", toml_edit::value(ws.name.as_str()));
    t.insert("url", toml_edit::value(ws.url.as_str()));
    let topics: toml_edit::Array = ws.topics.iter().map(String::as_str).collect();
    t.insert("topics", toml_edit::value(topics));
    let projects: toml_edit::Array = ws.projects.iter().map(String::as_str).collect();
    t.insert("projects", toml_edit::value(projects));
    t.insert("auto_sync_mins", toml_edit::value(i64::from(ws.auto_sync_mins)));
    t.insert("role", toml_edit::value(ws.role.as_str()));
    t.insert("auto_publish", toml_edit::value(ws.auto_publish.as_str()));
    match ws.ca_cert.as_deref() {
        Some(cert) if !cert.is_empty() => {
            t.insert("ca_cert", toml_edit::value(cert));
        }
        _ => {
            t.remove("ca_cert");
        }
    }
    t.insert("allow_insecure_http", toml_edit::value(ws.allow_insecure_http));
}

pub fn save_remote_workspace(paths: &Paths, ws: &RemoteWorkspaceCfg) -> Result<()> {
    if ws.name.trim().is_empty() {
        anyhow::bail!("remote workspace name cannot be empty");
    }
    edit_config(paths, |doc| {
        let ws_item = doc.entry("workspaces").or_insert(toml_edit::table());
        if let Some(t) = ws_item.as_table_mut()
            && t.is_empty()
        {
            t.set_implicit(true);
        }
        let ws_table = ws_item.as_table_like_mut().context("`workspaces` is not a table")?;
        if !ws_table.contains_key("remote") {
            ws_table.insert("remote", toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new()));
        }
        let arr = ws_table.get_mut("remote").and_then(toml_edit::Item::as_array_of_tables_mut)
            .context("`workspaces.remote` is not an array of tables")?;
        if let Some(existing) = arr.iter_mut().find(|t| t.get("name").and_then(|v| v.as_str()) == Some(ws.name.as_str())) {
            populate_remote_workspace_table(existing, ws);
        } else {
            let mut tbl = toml_edit::Table::new();
            populate_remote_workspace_table(&mut tbl, ws);
            arr.push(tbl);
        }
        Ok(())
    })
}

pub fn remove_remote_workspace(paths: &Paths, name: &str) -> Result<()> {
    edit_config(paths, |doc| {
        if let Some(arr) = doc.get_mut("workspaces").and_then(|v| v.as_table_like_mut())
            .and_then(|t| t.get_mut("remote")).and_then(toml_edit::Item::as_array_of_tables_mut)
        {
            arr.retain(|t| t.get("name").and_then(|v| v.as_str()) != Some(name));
        }
        Ok(())
    })
}

/// Model, effort and modification time (ms) of Codex's home config.toml.
fn native_codex_choice(paths: &Paths) -> Option<(Option<String>, Option<String>, i64)> {
    let file = paths.agent_root(AgentKind::Codex).join("config.toml");
    let mtime = fs::metadata(&file).ok()?.modified().ok()?;
    let ms = mtime.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as i64;
    let (model, effort) = codex_choice(paths);
    model.is_some().then_some((model, effort, ms))
}

/// The model and the effort the user has set in Codex itself.
pub fn codex_choice(paths: &Paths) -> (Option<String>, Option<String>) {
    let file = paths.agent_root(AgentKind::Codex).join("config.toml");
    let table: toml::Table = fs::read_to_string(file).ok().and_then(|text| toml::from_str(&text).ok()).unwrap_or_default();
    let get = |key: &str| table.get(key).and_then(toml::Value::as_str).filter(|value| !value.is_empty()).map(str::to_owned);
    (get("model"), get("model_reasoning_effort"))
}

/// The model label and modification time (ms) of Agy's settings.
pub fn agy_label(paths: &Paths) -> Option<(String, i64)> {
    let file = paths.agent_root(AgentKind::Agy).join("antigravity-cli/settings.json");
    let ms = fs::metadata(&file).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as i64;
    let doc: serde_json::Value = serde_json::from_str(&fs::read_to_string(&file).ok()?).ok()?;
    doc.get("model")?.as_str().filter(|label| !label.is_empty()).map(|label| (label.to_owned(), ms))
}

/// `AgentCfg::default()` is Claude's; when the file defines `[agents.codex]` partially, serde
/// fills missing fields with Claude defaults. Re-apply the right defaults for keys not present.
fn fill_agent(agent: &mut AgentCfg, def: &AgentCfg, table: &toml::Table, name: &str) {
    let present = table
        .get("agents")
        .and_then(|a| a.get(name))
        .and_then(|v| v.as_table())
        .cloned()
        .unwrap_or_default();
    if !present.contains_key("binary") {
        agent.binary = def.binary.clone();
    }
    agent.pinned_model = present.contains_key("default_model");
    agent.pinned_effort = present.contains_key("default_effort");
    if !present.contains_key("default_model") {
        agent.default_model = def.default_model.clone();
    }
    if !present.contains_key("default_effort") {
        agent.default_effort = def.default_effort.clone();
    }
    if !present.contains_key("chars_per_token") {
        agent.chars_per_token = def.chars_per_token;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_and_state_are_private() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        fs::create_dir_all(&paths.state_dir).unwrap();
        fs::set_permissions(&paths.state_dir, fs::Permissions::from_mode(0o755)).unwrap();
        paths.ensure().unwrap();
        for dir in [&paths.data_dir, &paths.state_dir] {
            assert_eq!(fs::metadata(dir).unwrap().permissions().mode() & 0o777, 0o700, "{}", dir.display());
        }
    }

    #[test]
    fn saving_a_crew_keeps_the_comments_of_its_values() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        fs::create_dir_all(&paths.config_dir).unwrap();
        let file = paths.config_dir.join("config.toml");
        let text = "[crews.default]\nmode = \"ask\" # careful\n\n[crews.default.roles.coordinator]\nagent = \"claude\"\n\n\
            [crews.default.roles.executor]\nagent = \"codex\"\nmodel = \"\"   # the agent's own\naccess = \"write\"          # read | tests | write\n\
            subagents = true          # may use its own subagents\n";
        fs::write(&file, text).unwrap();
        let mut crew = CrewDef::load(&Config::load(&paths).unwrap(), "default").unwrap();
        save_crew(&paths, "default", &crew).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), text);
        crew.mode = crate::crew::def::Mode::Edits;
        let role = crew.roles.get_mut("executor").unwrap();
        (role.agent, role.access, role.subagents) = (AgentKind::Claude, Access::Read, false);
        save_crew(&paths, "default", &crew).unwrap();
        let changed = text.replace("\"ask\"", "\"edits\"").replace("codex", "claude").replace("\"write\" ", "\"read\" ")
            .replace("subagents = true", "subagents = false");
        assert_eq!(fs::read_to_string(&file).unwrap(), changed);
    }

    #[test]
    fn memory_commands_fall_back_to_legacy_keys_independently() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        fs::create_dir_all(&paths.config_dir).unwrap();
        let file = paths.config_dir.join("config.toml");
        let legacy = "[transfer]\nsummary_command = ['old']\nfallback_summary_command = ['old-fallback']\n";
        let current = "[memory]\nllm_command = ['new']\nllm_fallback_command = ['new-fallback']\n";
        for (contents, expected_command, expected_fallback) in [
            (legacy.to_string(), &["old"][..], &["old-fallback"][..]),
            (current.to_string(), &["new"][..], &["new-fallback"][..]),
            (format!("{legacy}{current}"), &["new"][..], &["new-fallback"][..]),
            ("[transfer]\nsummary_command = []\nfallback_summary_command = []\n".into(), &[][..], &[][..]),
            (format!("{legacy}[memory]\nllm_command = []\n"), &[][..], &["old-fallback"][..]),
            (format!("{legacy}[memory]\nllm_fallback_command = []\n"), &["old"][..], &[][..]),
        ] {
            fs::write(&file, &contents).unwrap();
            let cfg = Config::load(&paths).unwrap();
            assert_eq!(cfg.memory.llm_command, expected_command, "{contents}");
            assert_eq!(cfg.memory.llm_fallback_command, expected_fallback, "{contents}");
        }
    }

    #[test]
    fn partial_codex_section_keeps_codex_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        fs::create_dir_all(&paths.config_dir).unwrap();
        fs::write(paths.config_dir.join("config.toml"), "[agents.codex]\ndefault_effort = \"high\"\n").unwrap();
        let cfg = Config::load(&paths).unwrap();
        assert_eq!(cfg.agents.codex.binary, "codex");
        assert_eq!(cfg.agents.codex.default_effort, "high");
        assert_eq!(cfg.agents.codex.chars_per_token, 3.5);
        assert_eq!(cfg.agents.claude.default_model, "opus");
    }

    #[test]
    fn without_a_list_frag_offers_the_installed_agents() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let paths = Paths { programs: Some(std::env::join_paths([Path::new("/nonexistent"), &bin]).unwrap()), ..Paths::with_home(dir.path()) };
        let program = |name: &str, mode: u32| {
            fs::write(bin.join(name), "").unwrap();
            fs::set_permissions(bin.join(name), fs::Permissions::from_mode(mode)).unwrap();
        };
        let offered = || Config::load(&paths).unwrap().enabled_agents();
        assert_eq!(offered(), []);
        program("claude", 0o755);
        program("agy", 0o755);
        program("copilot", 0o755);
        program("codex", 0o644);
        assert_eq!(offered(), [AgentKind::Claude, AgentKind::Agy, AgentKind::Copilot], "a file that is no program does not count");
        fs::create_dir_all(&paths.config_dir).unwrap();
        let write = |text: String| fs::write(paths.config_dir.join("config.toml"), text).unwrap();
        // A program elsewhere, in a file with the keys of earlier versions.
        write(format!("[frag]\nmouse = false\n[agents.codex]\nbinary = '{}'\n[workspaces]\nactive = 'eng'\n[skills.caveman]\nagents = ['codex']\n",
            bin.join("claude").display()));
        assert_eq!(offered(), AgentKind::ALL);
        for (list, agents) in [("['claude']", vec![AgentKind::Claude]), ("['claude', 'codex']", vec![AgentKind::Claude]), ("[]", vec![])] {
            write(format!("[frag]\nagents = {list}\n"));
            assert_eq!(offered(), agents, "the user's own list, as far as it is there");
        }
        write("[frag]\nagents = ['claude', 'codex']\n".into());
        let cfg = Config::load(&paths).unwrap();
        assert_eq!([AgentKind::Codex, AgentKind::Agy].map(|agent| cfg.why_off(agent)), ["is not installed", "is turned off"]);
        write(String::new());
        assert_eq!(Config::load(&paths).unwrap().why_off(AgentKind::Codex), "is not installed");
    }

    #[test]
    fn small_questions_go_to_an_agent_that_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        fs::create_dir_all(&paths.config_dir).unwrap();
        let load = |text: &str| {
            fs::write(paths.config_dir.join("config.toml"), text).unwrap();
            Config::load(&paths).unwrap()
        };
        let programs = |cfg: &Config| [&cfg.memory.llm_command, &cfg.memory.llm_fallback_command].map(|command| command.first().cloned().unwrap_or_default());
        for (agents, first, second) in [("'claude', 'codex', 'agy'", "claude", "codex"), ("'codex', 'agy'", "codex", "agy"), ("'agy'", "agy", ""), ("", "", "")] {
            let cfg = load(&format!("[frag]\nagents = [{agents}]\n"));
            assert_eq!(programs(&cfg), [first, second], "{agents}");
            let all: Vec<String> = cfg.small_models().into_iter().map(|command| command[0].clone()).collect();
            assert_eq!(all, agents.split(", ").map(|agent| agent.trim_matches('\'').to_owned()).filter(|agent| !agent.is_empty()).collect::<Vec<_>>(), "each once");
        }
        // What the user wrote stays. Only an agent that is turned off is not asked for frag's own questions.
        let cfg = load("[frag]\nagents = ['codex']\n[memory]\nllm_command = ['claude', '-p']\n");
        let asked = |cfg: &Config| cfg.small_models().into_iter().map(|command| command[0].clone()).collect::<Vec<_>>().join(" ");
        assert_eq!((programs(&cfg), asked(&cfg).as_str()), (["claude".into(), "codex".into()], "codex"));
        let cfg = load("[frag]\nagents = ['claude']\n[memory]\nllm_command = ['ollama', 'run', 'x']\n");
        assert_eq!((programs(&cfg), asked(&cfg).as_str()), (["ollama".into(), "claude".into()], "ollama claude"));
        let cfg = load("[frag]\nagents = ['codex']\n[memory]\nllm_command = []\nllm_fallback_command = []\n");
        assert_eq!((programs(&cfg), asked(&cfg).as_str()), ([String::new(), String::new()], "codex"));
        // A program with another name is still its agent.
        let cfg = load("[frag]\nagents = ['claude', 'codex']\n[agents.claude]\nbinary = '/opt/cc-wrapper'\n");
        assert_eq!((cfg.agent_of("/opt/cc-wrapper"), cfg.agent_of("/usr/bin/codex"), cfg.agent_of("ollama")), (Some(AgentKind::Claude), Some(AgentKind::Codex), None));
        assert_eq!(asked(&cfg), "/opt/cc-wrapper codex");
    }

    #[test]
    fn memory_cfg_defaults_and_effective_episodes_dir() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        let def = Config::load(&paths).unwrap();
        assert!(def.memory.auto_capture);
        assert_eq!(def.memory.llm_extract, "auto");
        assert_eq!(def.memory.min_turns, 2);
        assert_eq!(def.memory.min_llm_turns, 4);
        assert!(!def.memory.episodes_in_config);
        assert_eq!(def.memory.half_life_days, 45.0);
        assert_eq!(def.memory.cold_threshold, 0.20);
        assert_eq!(def.memory.hard_delete_after_days, 180);
        assert!(def.memory.redact_patterns.is_empty());
        assert_eq!(def.memory.embeddings.timeout_ms, 2000);
        assert!(!def.memory.embeddings.allow_remote);
        assert!(!def.memory.embeddings.to_embed_config().enabled());
        assert_eq!(paths.effective_episodes_dir(&def), paths.data_dir.join("memory/episodes"));

        fs::create_dir_all(&paths.config_dir).unwrap();
        fs::write(
            paths.config_dir.join("config.toml"),
            "[memory]\nepisodes_in_config = true\nmin_turns = 5\n[memory.embeddings]\nendpoint = \"http://127.0.0.1:11434/v1/embeddings\"\nmodel = \"bge-m3\"\n",
        )
        .unwrap();
        let cfg = Config::load(&paths).unwrap();
        assert!(cfg.memory.episodes_in_config);
        assert_eq!(cfg.memory.min_turns, 5);
        assert_eq!(cfg.memory.half_life_days, 45.0);
        assert_eq!(paths.effective_episodes_dir(&cfg), paths.memory_dir().join("auto/episodes"));
        let ecfg = cfg.memory.embeddings.to_embed_config();
        assert!(ecfg.enabled());
        assert_eq!(ecfg.model, "bge-m3");
        assert_eq!(ecfg.timeout_ms, 2000);
    }

    #[test]
    fn workspace_tokens_permissions_and_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        assert!(load_workspace_tokens(&paths).unwrap().is_empty());

        save_workspace_token(&paths, "team-a", "tok_alpha").unwrap();
        save_workspace_token(&paths, "team-b", "tok_beta").unwrap();

        let tok_file = paths.workspace_tokens_file();
        let mode = fs::metadata(&tok_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Pre-existing looser permissions are tightened back to 0600 on update.
        fs::set_permissions(&tok_file, fs::Permissions::from_mode(0o644)).unwrap();
        save_workspace_token(&paths, "team-a", "tok_alpha_v2").unwrap();
        let mode_after = fs::metadata(&tok_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode_after, 0o600);

        let loaded = load_workspace_tokens(&paths).unwrap();
        assert_eq!(loaded.get("team-a").map(String::as_str), Some("tok_alpha_v2"));
        assert_eq!(loaded.get("team-b").map(String::as_str), Some("tok_beta"));

        remove_workspace_token(&paths, "team-a").unwrap();
        let after_rm = load_workspace_tokens(&paths).unwrap();
        assert!(!after_rm.contains_key("team-a"));
        assert_eq!(after_rm.get("team-b").map(String::as_str), Some("tok_beta"));
    }

    #[test]
    fn write_private_file_replaces_symlink_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        fs::create_dir_all(&paths.config_dir).unwrap();

        let victim = dir.path().join("victim.txt");
        fs::write(&victim, "keep_me_untouched\n").unwrap();
        fs::set_permissions(&victim, fs::Permissions::from_mode(0o644)).unwrap();

        let tok_file = paths.workspace_tokens_file();
        std::os::unix::fs::symlink(&victim, &tok_file).unwrap();

        write_private_file(&tok_file, "team-a = \"tok_secret\"\n").unwrap();

        let meta = fs::symlink_metadata(&tok_file).unwrap();
        assert!(!meta.file_type().is_symlink());
        assert!(meta.file_type().is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read_to_string(&tok_file).unwrap(), "team-a = \"tok_secret\"\n");

        // Original symlink target must remain unmodified with original permissions.
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep_me_untouched\n");
        assert_eq!(fs::metadata(&victim).unwrap().permissions().mode() & 0o777, 0o644);

        // No stray temp files remain in config_dir.
        let entries: Vec<String> = fs::read_dir(&paths.config_dir)
            .unwrap()
            .filter_map(|e| e.ok().and_then(|d| d.file_name().into_string().ok()))
            .collect();
        assert_eq!(entries, vec!["workspaces.local.toml".to_string()]);

        // Also verify save_workspace_token replaces a symlink without writing through it.
        let decoy = dir.path().join("decoy.toml");
        fs::write(&decoy, "decoy = \"orig\"\n").unwrap();
        fs::remove_file(&tok_file).unwrap();
        std::os::unix::fs::symlink(&decoy, &tok_file).unwrap();

        save_workspace_token(&paths, "team-c", "tok_gamma").unwrap();
        assert!(!fs::symlink_metadata(&tok_file).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&decoy).unwrap(), "decoy = \"orig\"\n");
        let loaded = load_workspace_tokens(&paths).unwrap();
        assert_eq!(loaded.get("team-c").map(String::as_str), Some("tok_gamma"));
        assert_eq!(loaded.get("decoy").map(String::as_str), Some("orig"));
    }

    #[test]
    fn a_settings_file_that_cannot_be_read_is_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        fs::create_dir_all(&paths.config_dir).unwrap();
        let (config, tokens) = (paths.config_dir.join("config.toml"), paths.workspace_tokens_file());
        let ws = RemoteWorkspaceCfg { name: "eng".into(), url: "http://127.0.0.1:9".into(), ..Default::default() };
        for broken in [&b"team-a = \"\xff\"\n"[..], b"team-a = \n"] {
            fs::write(&config, broken).unwrap();
            fs::write(&tokens, broken).unwrap();
            assert!(Config::load(&paths).is_err() && load_workspace_tokens(&paths).is_err());
            assert!(save_workspace_token(&paths, "eng", "tok").is_err() && remove_workspace_token(&paths, "eng").is_err());
            assert!(save_remote_workspace(&paths, &ws).is_err() && remove_remote_workspace(&paths, "eng").is_err());
            assert!(set_mouse(&paths, false).is_err());
            let mut cfg = Config::default();
            assert!(crate::settings::set_keybind(&paths, &mut cfg, KeyAction::ALL[0], Some("F9")).is_err());
            assert_eq!((fs::read(&config).unwrap(), fs::read(&tokens).unwrap()), (broken.to_vec(), broken.to_vec()));
        }
        assert_eq!(fs::read_dir(&paths.config_dir).unwrap().count(), 2, "nothing else is left there");
    }

    #[test]
    fn crews_are_on_until_config_turns_them_off() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        fs::create_dir_all(&paths.config_dir).unwrap();
        assert!(crews_on(&paths).unwrap(), "no file");
        let file = paths.config_dir.join("config.toml");
        fs::write(&file, "# mine\n[frag]\nmouse = false\n").unwrap();
        assert!(crews_on(&paths).unwrap(), "no key");
        set_crew(&paths, false).unwrap();
        let text = fs::read_to_string(&file).unwrap();
        assert!(!crews_on(&paths).unwrap() && text.contains("crew = false") && text.contains("# mine") && text.contains("mouse = false"), "{text}");
        set_crew(&paths, true).unwrap();
        assert!(crews_on(&paths).unwrap());
    }

    #[test]
    fn the_crew_switch_keeps_the_comment_of_its_line() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        fs::create_dir_all(&paths.config_dir).unwrap();
        let file = paths.config_dir.join("config.toml");
        fs::write(&file, "[frag]\ncrew = true # off on the laptop\n").unwrap();
        set_crew(&paths, false).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "[frag]\ncrew = false # off on the laptop\n");
    }

    #[test]
    fn config_edits_keep_the_link_the_mode_and_a_backup() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        fs::create_dir_all(&paths.config_dir).unwrap();
        let (file, real) = (paths.config_dir.join("config.toml"), dir.path().join("frag.toml"));
        fs::write(&real, "# mine\n[frag]\nmouse = true # on\n").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o640)).unwrap();
        std::os::unix::fs::symlink(&real, &file).unwrap();
        let ws = RemoteWorkspaceCfg { name: "eng".into(), url: "http://127.0.0.1:9".into(), ..Default::default() };
        let backups = || fs::read_dir(&paths.config_dir).unwrap().filter(|e| e.as_ref().unwrap().file_name() != "config.toml").count();
        save_remote_workspace(&paths, &ws).unwrap();
        crate::settings::set_keybind(&paths, &mut Config::default(), KeyAction::ALL[0], Some("F9")).unwrap();
        set_mouse(&paths, false).unwrap();
        assert_eq!(backups(), 3);
        // Nothing to change, nothing written.
        set_mouse(&paths, false).unwrap();
        remove_remote_workspace(&paths, "other").unwrap();
        assert_eq!(backups(), 3);
        assert_eq!(fs::read_link(&file).unwrap(), real);
        assert_eq!(fs::metadata(&real).unwrap().permissions().mode() & 0o777, 0o640);
        let text = fs::read_to_string(&real).unwrap();
        assert!(text.starts_with("# mine\n") && text.contains("name = \"eng\"") && text.contains("mouse = false") && text.contains("F9"), "{text}");
        // An edit by somebody else during ours wins.
        let error = edit_config(&paths, |doc| { fs::write(&real, "# theirs\n")?; doc.remove("frag"); Ok(()) }).unwrap_err();
        assert!(format!("{error:#}").contains("changed meanwhile"), "{error:#}");
        assert_eq!(fs::read_to_string(&real).unwrap(), "# theirs\n");
        // A link to nothing is not a missing file.
        fs::remove_file(&real).unwrap();
        assert!(set_mouse(&paths, false).is_err() && file.is_symlink());
    }

    #[test]
    fn a_config_link_moved_during_an_edit_stops_it_without_a_backup() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        fs::create_dir_all(&paths.config_dir).unwrap();
        let file = paths.config_dir.join("config.toml");
        let (one, two) = (dir.path().join("one.toml"), dir.path().join("two.toml"));
        for name in [&one, &two] { fs::write(name, "# mine\n").unwrap(); }
        // It led to the first one when the edit began.
        std::os::unix::fs::symlink(&two, &file).unwrap();
        let error = write_config(&file, &one, Some("# mine\n"), "# new\n").unwrap_err();
        assert!(format!("{error:#}").contains("changed meanwhile"), "{error:#}");
        assert_eq!((fs::read_to_string(&one).unwrap(), fs::read_to_string(&two).unwrap()), ("# mine\n".into(), "# mine\n".into()));
        assert_eq!(fs::read_dir(&paths.config_dir).unwrap().count(), 1);
    }

    #[test]
    fn workspaces_config_save_remove_and_for_project() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        let def = Config::load(&paths).unwrap();
        assert!(def.workspaces.remote.is_empty());

        assert_eq!(AccessRole::parse("RW"), Some(AccessRole::Rw));
        assert_eq!(AccessRole::Admin.as_str(), "admin");
        assert_eq!(AutoPublishMode::default(), AutoPublishMode::Live);
        assert_eq!(AutoPublishMode::parse("Review"), Some(AutoPublishMode::Review));

        let global_ws = RemoteWorkspaceCfg {
            name: "global-ws".into(),
            url: "https://sync.example.com".into(),
            topics: vec!["rust".into()],
            projects: Vec::new(),
            auto_sync_mins: 10,
            role: "rw".into(),
            auto_publish: AutoPublishMode::Review,
            ca_cert: Some("/etc/ssl/team.pem".into()),
            allow_insecure_http: false,
        };
        let proj_ws = RemoteWorkspaceCfg {
            name: "frag-team".into(),
            url: "http://127.0.0.1:8080".into(),
            topics: vec!["frag".into(), "sqlite".into()],
            projects: vec!["frag".into()],
            auto_sync_mins: 5,
            role: "admin".into(),
            auto_publish: AutoPublishMode::Manual,
            ca_cert: None,
            allow_insecure_http: true,
        };
        save_remote_workspace(&paths, &global_ws).unwrap();
        save_remote_workspace(&paths, &proj_ws).unwrap();

        let mut updated_global = global_ws.clone();
        updated_global.ca_cert = None;
        updated_global.auto_sync_mins = 15;
        save_remote_workspace(&paths, &updated_global).unwrap();

        let cfg = Config::load(&paths).unwrap();
        assert_eq!(cfg.workspaces.remote.len(), 2);
        assert_eq!(cfg.workspaces.remote[0], updated_global);
        assert_eq!(cfg.workspaces.remote[1], proj_ws);

        let for_frag: Vec<&str> = cfg
            .workspaces_for_project(&["FRAG".into()])
            .into_iter()
            .map(|w| w.name.as_str())
            .collect();
        // A workspace without projects binds nothing.
        assert_eq!(for_frag, vec!["frag-team"]);
        assert_eq!(cfg.workspace_for(&["FRAG".into()]).map(|w| w.name.as_str()), Some("frag-team"));
        assert_eq!(cfg.workspace_for(&["other".into()]), None);
        // Two workspaces naming one project: neither.
        let mut two = cfg.clone();
        two.workspaces.remote[0].projects = vec!["frag".into()];
        assert_eq!(two.workspace_for(&["frag".into()]), None);

        let for_other: Vec<&str> = cfg
            .workspaces_for_project(&["other".into()])
            .into_iter()
            .map(|w| w.name.as_str())
            .collect();
        assert!(for_other.is_empty());
        assert_eq!(cfg.workspace_for(&["frag".into()]).map(|w| w.name.as_str()), Some("frag-team"));
        assert!(cfg.workspace_for(&["other".into()]).is_none(), "a workspace without projects binds nothing");

        remove_remote_workspace(&paths, "global-ws").unwrap();
        let cfg_after = Config::load(&paths).unwrap();
        assert_eq!(cfg_after.workspaces.remote.len(), 1);
        assert_eq!(cfg_after.workspaces.remote[0].name, "frag-team");
    }

    #[test]
    fn keys_default_workspace_and_share_no_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        assert_eq!(paths.workspace_dir("eng"), paths.data_dir.join("workspaces/eng"));
        assert_eq!(paths.quarantine_dir(), paths.data_dir.join("quarantine"));
        assert_eq!(paths.agent_root(AgentKind::Claude), dir.path().join(".claude"));
        assert_eq!(paths.agent_root(AgentKind::Codex), dir.path().join(".codex"));
        assert_eq!(paths.agent_root(AgentKind::Agy), dir.path().join(".gemini"));
        assert_eq!(paths.claude_json(), dir.path().join(".claude.json"));
        let alt = dir.path().join("work-claude");
        let switched = paths.clone().with_agent_root(AgentKind::Claude, alt.clone());
        assert_eq!(switched.claude_json(), alt.join(".claude.json"));

        // The variable moves the file even when it names the default home.
        let root = dir.path().join(".claude");
        let set = paths.clone().claude_variable(Some(root.as_os_str()));
        assert_eq!(set.claude_json(), root.join(".claude.json"));
        for unusable in ["", "rel"] {
            let paths = paths.clone().claude_variable(Some(std::ffi::OsStr::new(unusable)));
            assert_eq!(paths.claude_json(), dir.path().join(".claude.json"));
        }

        let keys = KeysCfg::default();
        assert_eq!(KeyAction::Workspace.toml_key(), "workspace");
        assert_eq!(KeyAction::Workspace.title(), "Switch workspace");
        assert_eq!(KeyAction::Workspace.default_key(), "w");
        assert_eq!(keys.get(KeyAction::Workspace), "w");

        assert_eq!(KeyAction::Share.toml_key(), "share");
        assert_eq!(KeyAction::Share.title(), "Share / recovery");
        assert_eq!(KeyAction::Share.default_key(), "p");
        assert_eq!(keys.get(KeyAction::Share), "p");

        for action in KeyAction::ALL {
            assert_eq!(
                keys.conflict(action, keys.get(action)),
                None,
                "default key conflict on {:?}",
                action
            );
        }

        fs::create_dir_all(&paths.config_dir).unwrap();
        fs::write(
            paths.config_dir.join("config.toml"),
            "[keys]\nworkspace = \"W\"\nshare = \"P\"\n",
        )
        .unwrap();
        let loaded = Config::load(&paths).unwrap();
        assert_eq!(loaded.keys.get(KeyAction::Workspace), "W");
        assert_eq!(loaded.keys.get(KeyAction::Share), "P");
    }

}
