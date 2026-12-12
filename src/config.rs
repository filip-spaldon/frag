//! XDG paths and `~/.config/frag/config.toml`.

use crate::model::AgentKind;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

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
}

fn xdg(var: &str, home: &Path, fallback: &str) -> PathBuf {
    match std::env::var_os(var) {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => home.join(fallback),
    }
}

impl Paths {
    /// Real paths: `$HOME` plus the XDG_* variables.
    pub fn from_env() -> Result<Self> {
        let home = PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?);
        Ok(Self::with_bases(
            &home,
            xdg("XDG_CONFIG_HOME", &home, ".config"),
            xdg("XDG_DATA_HOME", &home, ".local/share"),
            xdg("XDG_STATE_HOME", &home, ".local/state"),
        ))
    }

    /// Paths relative to a home directory only, ignoring XDG_* variables (used by tests, so a
    /// test can never touch the real config).
    #[allow(dead_code)] // used by tests
    pub fn with_home(home: &Path) -> Self {
        Self::with_bases(home, home.join(".config"), home.join(".local/share"), home.join(".local/state"))
    }

    fn with_bases(home: &Path, config: PathBuf, data: PathBuf, state: PathBuf) -> Self {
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
        }
    }

    /// Creates frag's own directories. The data dir is private (0700).
    pub fn ensure(&self) -> Result<()> {
        for d in [&self.data_dir, &self.generated, &self.trash, &self.state_dir, &self.claude_root(), &self.codex_root()] {
            fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
        }
        fs::set_permissions(&self.data_dir, fs::Permissions::from_mode(0o700))?;
        Ok(())
    }

    pub fn memory_dir(&self) -> PathBuf {
        self.config_dir.join("memory")
    }

    #[allow(dead_code)] // Phase 1; wired via memory::index / Phase 2 CLI & MCP
    pub fn memory_episodes_dir(&self) -> PathBuf {
        self.data_dir.join("memory/episodes")
    }

    #[allow(dead_code)] // Phase 1; wired via memory::index / Phase 2 CLI & MCP
    pub fn effective_episodes_dir(&self, cfg: &Config) -> PathBuf {
        if cfg.memory.episodes_in_config {
            self.memory_dir().join("auto/episodes")
        } else {
            self.memory_episodes_dir()
        }
    }

    pub fn skills_dir(&self) -> PathBuf {
        self.config_dir.join("skills")
    }

    #[allow(dead_code)] // Phase 1; wired in Phase 2
    pub fn workspace_tokens_file(&self) -> PathBuf {
        self.config_dir.join("workspaces.local.toml")
    }

    pub fn workspace_dir(&self, ws: &str) -> PathBuf {
        self.data_dir.join("workspaces").join(ws)
    }

    pub fn workspace_env_root(&self, ws: &str) -> PathBuf {
        self.data_dir.join("env-ws").join(ws)
    }

    pub fn quarantine_dir(&self) -> PathBuf {
        self.data_dir.join("quarantine")
    }

    pub fn active_sessions_dir(&self) -> PathBuf {
        self.data_dir.join("session-active")
    }

    /// frag's own Claude Code home (`CLAUDE_CONFIG_DIR` of launched agents): its settings,
    /// login and sessions. The user's own `~/.claude` is never used by frag-launched agents.
    pub fn claude_root(&self) -> PathBuf {
        self.data_dir.join("env/claude")
    }

    /// frag's own Codex home (`CODEX_HOME` of launched agents).
    pub fn codex_root(&self) -> PathBuf {
        self.data_dir.join("env/codex")
    }

    /// The user's own Claude Code home: read by `frag setup` and the settings, never written.
    pub fn agy_home(&self) -> PathBuf {
        self.data_dir.join("env/agy")
    }

    pub fn agy_root(&self) -> PathBuf {
        self.agy_home().join(".gemini")
    }

    pub fn original_agy_root(&self) -> PathBuf {
        self.home.join(".gemini")
    }

    pub fn original_claude_root(&self) -> PathBuf {
        self.home.join(".claude")
    }

    /// The user's own Codex home (`$CODEX_HOME` unless it is frag's, else `~/.codex`).
    pub fn original_codex_root(&self) -> PathBuf {
        // Unit tests use their own home, never the caller's `CODEX_HOME`.
        if cfg!(test) {
            return self.home.join(".codex");
        }
        match std::env::var_os("CODEX_HOME") {
            Some(v) if !v.is_empty() && Path::new(&v) != self.codex_root() => PathBuf::from(v),
            _ => self.home.join(".codex"),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub frag: FragCfg,
    pub agents: AgentsCfg,
    pub skills: BTreeMap<String, SkillCfg>,
    /// Scope of the shared subagents (`agents/*.md`), by file stem.
    pub subagents: BTreeMap<String, SkillCfg>,
    pub trash: TrashCfg,
    pub crew: crate::crew::config::CrewConfig,
    pub noise: NoiseCfg,
    #[serde(default)]
    pub memory: MemoryCfg,
    #[serde(default)]
    pub keys: KeysCfg,
    #[serde(default)]
    #[allow(dead_code)] // Phase 1; wired in Phase 2
    pub workspaces: WorkspacesCfg,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct AgentCfg {
    /// Executable name or path.
    pub binary: String,
    pub default_model: String,
    pub default_effort: String,
    pub chars_per_token: f64,
    /// Claude: offer the bypass-permissions mode in the shift+tab cycle (not on by default):
    /// `--allow-dangerously-skip-permissions`.
    pub allow_bypass_permissions: bool,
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
}

/// `[frag]`: written by `frag setup`.
#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct FragCfg {
    /// Agents frag runs (`claude`, `codex`).
    pub agents: Vec<String>,
    /// False until `frag setup` ran (no `[frag]` table yet).
    #[serde(skip)]
    pub configured: bool,
}

impl Default for FragCfg {
    fn default() -> Self {
        FragCfg { agents: vec!["claude".into(), "codex".into()], configured: false }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct SkillCfg {
    /// Agents it is offered to; missing = all agents, empty = none.
    pub agents: Option<Vec<String>>,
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
#[allow(dead_code)] // Phase 1; CLI/MCP/capture wired in Phase 2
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
#[allow(dead_code)] // Phase 1; CLI/MCP/capture wired in Phase 2
pub struct EmbeddingsCfg {
    pub endpoint: String,
    pub model: String,
    pub timeout_ms: u64,
    pub allow_remote: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[allow(dead_code)] // Phase 1; wired in Phase 2
pub enum AccessRole {
    Ro,
    Rw,
    Admin,
}

impl AccessRole {
    #[allow(dead_code)] // Phase 1; wired in Phase 2
    pub fn as_str(self) -> &'static str {
        match self {
            AccessRole::Ro => "ro",
            AccessRole::Rw => "rw",
            AccessRole::Admin => "admin",
        }
    }

    #[allow(dead_code)] // Phase 1; wired in Phase 2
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
#[allow(dead_code)] // Phase 1; wired in Phase 2
pub enum AutoPublishMode {
    #[default]
    Live,
    Review,
    Manual,
}

impl AutoPublishMode {
    #[allow(dead_code)] // Phase 1; wired in Phase 2
    pub fn as_str(self) -> &'static str {
        match self {
            AutoPublishMode::Live => "live",
            AutoPublishMode::Review => "review",
            AutoPublishMode::Manual => "manual",
        }
    }

    #[allow(dead_code)] // Phase 1; wired in Phase 2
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
#[allow(dead_code)] // Phase 1; wired in Phase 2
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[allow(dead_code)] // Phase 1; wired in Phase 2
pub struct WorkspacesCfg {
    pub active: String,
    pub remote: Vec<RemoteWorkspaceCfg>,
}

impl Default for WorkspacesCfg {
    fn default() -> Self {
        WorkspacesCfg {
            active: "personal".into(),
            remote: Vec::new(),
        }
    }
}

impl EmbeddingsCfg {
    #[allow(dead_code)] // Phase 1; wired via memory::index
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
    New,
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
    /// Stops the selected background agent; only acts on a `[bg]` session.
    Stop,
    /// Raw-byte detach key inside a running agent; never matched by TUI dispatch.
    Detach,
}

impl KeyAction {
    pub const ALL: [KeyAction; 21] = [
        KeyAction::New,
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
        KeyAction::Stop,
        KeyAction::Detach,
    ];

    pub fn toml_key(self) -> &'static str {
        match self {
            KeyAction::New => "new",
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
            KeyAction::Stop => "stop",
            KeyAction::Detach => "detach",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            KeyAction::New => "New session",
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
            KeyAction::Pick => "Pick folder",
            KeyAction::Refresh => "Refresh index",
            KeyAction::Settings => "Settings",
            KeyAction::Help => "Help",
            KeyAction::Quit => "Quit",
            KeyAction::Workspace => "Switch workspace",
            KeyAction::Share => "Share / recovery",
            KeyAction::Stop => "Stop background agent",
            KeyAction::Detach => "Detach agent (background)",
        }
    }

    pub fn default_key(self) -> &'static str {
        match self {
            KeyAction::New => "n",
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
            KeyAction::Stop => "k",
            KeyAction::Detach => "ctrl+]",
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct KeysCfg {
    pub new: String,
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
    pub stop: String,
    pub detach: String,
}

impl Default for KeysCfg {
    fn default() -> Self {
        KeysCfg {
            new: KeyAction::New.default_key().into(),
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
            stop: KeyAction::Stop.default_key().into(),
            detach: KeyAction::Detach.default_key().into(),
        }
    }
}

impl KeysCfg {
    pub fn get(&self, a: KeyAction) -> &str {
        match a {
            KeyAction::New => &self.new,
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
            KeyAction::Stop => &self.stop,
            KeyAction::Detach => &self.detach,
        }
    }

    pub fn set(&mut self, a: KeyAction, spec: String) {
        let slot = match a {
            KeyAction::New => &mut self.new,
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
            KeyAction::Stop => &mut self.stop,
            KeyAction::Detach => &mut self.detach,
        };
        *slot = spec;
    }

    /// Returns whether `k` triggers `action`. Falls back to the default key if a user-edited
    /// spec in `config.toml` cannot be parsed.
    pub fn matches(&self, action: KeyAction, k: crossterm::event::KeyEvent) -> bool {
        if action == KeyAction::Detach {
            return false;
        }
        let spec = self.get(action);
        let parsed = parse_key_spec(spec).or_else(|| parse_key_spec(action.default_key()));
        let Some((code, mods)) = parsed else { return false };
        key_matches(code, mods, k)
    }

    /// The raw-byte detach key; falls back to the default if the configured spec is invalid.
    pub fn detach_key(&self) -> crate::detach::DetachKey {
        crate::detach::DetachKey::parse(&self.detach).unwrap_or_default()
    }

    /// Returns another action already bound to the same key spec, if any. Detach lives in a
    /// different context (raw bytes inside an agent), so it never conflicts.
    pub fn conflict(&self, action: KeyAction, spec: &str) -> Option<KeyAction> {
        if action == KeyAction::Detach {
            return None;
        }
        let target = parse_key_spec(spec)?;
        KeyAction::ALL
            .into_iter()
            .filter(|&other| other != action && other != KeyAction::Detach)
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
                allow_bypass_permissions: false,
                pinned_model: false,
                pinned_effort: false,
            },
            codex: AgentCfg {
                binary: "codex".into(),
                default_model: String::new(),
                default_effort: "low".into(),
                chars_per_token: 3.5,
                allow_bypass_permissions: false,
                pinned_model: false,
                pinned_effort: false,
            },
            agy: AgentCfg {
                binary: "agy".into(),
                default_model: String::new(),
                default_effort: String::new(),
                chars_per_token: 3.0,
                allow_bypass_permissions: false,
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
        if !file.exists() {
            return Ok(Config::default());
        }
        let text = fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
        let parse_context = || format!("parsing {}", file.display());
        let table: toml::Table = toml::from_str(&text).with_context(parse_context)?;
        let mut cfg: Config = toml::from_str(&text).with_context(parse_context)?;
        cfg.frag.configured = table.contains_key("frag");
        cfg.crew.validate().with_context(parse_context)?;
        let memory = table.get("memory").and_then(toml::Value::as_table);
        if let Some(transfer) = table.get("transfer").and_then(toml::Value::as_table) {
            for ((old, new), command) in LEGACY_MEMORY_COMMAND_KEYS.into_iter().zip([
                &mut cfg.memory.llm_command,
                &mut cfg.memory.llm_fallback_command,
            ]) {
                if !memory.is_some_and(|m| m.contains_key(new)) && let Some(value) = transfer.get(old) {
                    *command = value.clone().try_into().with_context(|| {
                        format!("parsing [transfer] {old} in {}", file.display())
                    })?;
                }
            }
        }
        // Agent sections given partially fall back to the per-agent defaults, not Claude's.
        let defaults = AgentsCfg::default();
        fill_agent(&mut cfg.agents.codex, &defaults.codex, &table, "codex");
        fill_agent(&mut cfg.agents.claude, &defaults.claude, &table, "claude");
        fill_agent(&mut cfg.agents.agy, &defaults.agy, &table, "agy");
        Ok(cfg)
    }

    /// Model and effort default to the agent's most recent segment (a pick in frag or a
    /// native /model change), unless `config.toml` sets `default_model` / `default_effort`.
    pub fn apply_last_used(&mut self, store: &crate::store::Store, paths: &Paths) {
        for kind in [AgentKind::Claude, AgentKind::Codex, AgentKind::Agy] {
            let mut choice = store.last_choice(kind).ok().flatten();
            // Codex writes no session file before the first prompt, so a `/model` in a session
            // left without one only survives in its home config.toml (`model`,
            // `model_reasoning_effort`). It wins when it changed after the last segment.
            // Agy saves `/model` in antigravity-cli/settings.json, likewise before any prompt.
            let native = match kind {
                AgentKind::Codex => native_codex_choice(paths),
                AgentKind::Agy => native_agy_choice(paths),
                AgentKind::Claude => None,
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

    fn agent_mut(&mut self, kind: AgentKind) -> &mut AgentCfg {
        match kind {
            AgentKind::Claude => &mut self.agents.claude,
            AgentKind::Codex => &mut self.agents.codex,
            AgentKind::Agy => &mut self.agents.agy,
        }
    }

    /// Whether frag runs this agent (`[frag] agents`).
    pub fn agent_enabled(&self, kind: AgentKind) -> bool {
        self.frag.agents.iter().any(|a| a == kind.as_str())
    }

    pub fn enabled_agents(&self) -> Vec<AgentKind> {
        AgentKind::ALL.into_iter().filter(|&a| self.agent_enabled(a)).collect()
    }

    pub fn agent(&self, kind: AgentKind) -> &AgentCfg {
        match kind {
            AgentKind::Claude => &self.agents.claude,
            AgentKind::Codex => &self.agents.codex,
            AgentKind::Agy => &self.agents.agy,
        }
    }

    /// Whether a shared skill is offered to an agent.
    pub fn skill_enabled(&self, skill: &str, kind: AgentKind) -> bool {
        scoped(self.skills.get(skill), kind)
    }

    /// Whether a shared subagent is offered to an agent.
    pub fn subagent_enabled(&self, name: &str, kind: AgentKind) -> bool {
        scoped(self.subagents.get(name), kind)
    }

    /// Remote workspaces matching any of `project_keys` (or global workspaces with empty `projects`).
    #[allow(dead_code)] // Phase 1; wired in Phase 2
    pub fn workspaces_for_project(&self, project_keys: &[String]) -> Vec<&RemoteWorkspaceCfg> {
        self.workspaces
            .remote
            .iter()
            .filter(|ws| {
                ws.projects.is_empty()
                    || ws.projects.iter().any(|wp| {
                        let wp_trim = wp.trim();
                        !wp_trim.is_empty()
                            && project_keys
                                .iter()
                                .any(|pk| wp_trim.eq_ignore_ascii_case(pk.trim()))
                    })
            })
            .collect()
    }
}

pub fn save_crew_preset(paths: &Paths, name: &str, roles: &crate::crew::config::Roles) -> Result<()> {
    anyhow::ensure!(!name.is_empty() && name.len() <= 60 &&
        name.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')),
        "use 1–60 letters, digits, hyphens or underscores for the preset name");
    anyhow::ensure!(!matches!(name, "default" | "cheap" | "review-only"), "use a user preset name");
    crate::crew::config::validate_roles(roles)?;
    let path = paths.config_dir.join("config.toml");
    let previous = match fs::read_to_string(&path) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let mut doc: toml_edit::DocumentMut = previous.as_deref().unwrap_or_default().parse()?;
    let mut item = doc.as_item_mut();
    for key in ["crew", "presets", name] {
        let inline = item.is_inline_table();
        let table = item.as_table_like_mut().with_context(|| format!("invalid preset table at {key}"))?;
        let empty = if inline { toml_edit::value(toml_edit::InlineTable::new()) } else { toml_edit::table() };
        item = table.entry(key).or_insert(empty);
    }
    let table = item.as_table_like_mut().context("invalid preset table")?;
    for role in crate::crew::model::Role::ALL {
        let value = roles.get(&role).and_then(Option::as_ref).map_or_else(
            || "off".to_owned(), |spec| {
                let subagents = if spec.subagents.is_empty() { String::new() } else { format!(":{}", spec.subagents.join(",")) };
                format!("{}:{}:{}{subagents}", spec.agent.as_str(), spec.model, spec.effort)
            });
        table.insert(&role.to_string(), toml_edit::value(value));
    }
    let text = doc.to_string();
    let config: Config = toml::from_str(&text)?;
    config.crew.validate()?;
    if let Some(previous) = previous { backup_text(&path, &previous)?; }
    write_private_file(&path, &text)
}

/// Applies `change` to `config.toml` through toml_edit, checks that the result still parses and
/// that `[crew]` is valid, backs the old text up as `config.toml.bak.<epoch>` and writes it.
fn edit_config(paths: &Paths, change: impl FnOnce(&mut toml_edit::DocumentMut) -> Result<()>) -> Result<()> {
    let path = paths.config_dir.join("config.toml");
    let previous = match fs::read_to_string(&path) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let mut doc: toml_edit::DocumentMut = previous.as_deref().unwrap_or_default().parse()?;
    change(&mut doc)?;
    let text = doc.to_string();
    let config: Config = toml::from_str(&text)?;
    config.crew.validate()?;
    if let Some(previous) = previous { backup_text(&path, &previous)?; }
    write_private_file(&path, &text)
}

/// The `[crew.presets]` table of a document, when there is one.
fn preset_table(doc: &mut toml_edit::DocumentMut) -> Option<&mut dyn toml_edit::TableLike> {
    doc.get_mut("crew")?.as_table_like_mut()?.get_mut("presets")?.as_table_like_mut()
}

/// Sets (or, with `None`, removes) a role's default spec in `[crew.roles.<role>]`. `default`
/// and the roles of user presets without their own value follow it. Other keys of the table
/// (the role's `subagents`) stay.
pub fn save_crew_role_default(paths: &Paths, role: crate::crew::model::Role, spec: Option<&crate::crew::config::RoleConfig>) -> Result<()> {
    edit_config(paths, |doc| {
        let key = role.to_string();
        let Some(spec) = spec else {
            if let Some(roles) = doc.get_mut("crew").and_then(|c| c.as_table_like_mut()).and_then(|c| c.get_mut("roles")).and_then(|r| r.as_table_like_mut()) {
                roles.remove(&key);
            }
            return Ok(());
        };
        let mut item = doc.as_item_mut();
        for name in ["crew", "roles", key.as_str()] {
            let inline = item.is_inline_table();
            let table = item.as_table_like_mut().with_context(|| format!("invalid table at {name}"))?;
            let empty = if inline { toml_edit::value(toml_edit::InlineTable::new()) } else { toml_edit::table() };
            item = table.entry(name).or_insert(empty);
        }
        let table = item.as_table_like_mut().context("invalid role table")?;
        table.insert("agent", toml_edit::value(spec.agent.as_str()));
        table.insert("model", toml_edit::value(spec.model.as_str()));
        table.insert("effort", toml_edit::value(spec.effort.as_str()));
        Ok(())
    })
}

/// Renames a user preset (`[crew.presets.<name>]`). The new name follows the save rules.
pub fn rename_crew_preset(paths: &Paths, old: &str, new: &str) -> Result<()> {
    anyhow::ensure!(!new.is_empty() && new.len() <= 60 && new.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')),
        "use 1–60 letters, digits, hyphens or underscores for the preset name");
    anyhow::ensure!(!matches!(new, "default" | "cheap" | "review-only"), "use a user preset name");
    anyhow::ensure!(old != new, "the name is the same");
    edit_config(paths, |doc| {
        let table = preset_table(doc).context("no user presets")?;
        anyhow::ensure!(!table.contains_key(new), "preset {new} exists");
        let item = table.remove(old).with_context(|| format!("no preset {old}"))?;
        table.insert(new, item);
        Ok(())
    })
}

/// Deletes a user preset. The built-in presets cannot be deleted.
pub fn delete_crew_preset(paths: &Paths, name: &str) -> Result<()> {
    edit_config(paths, |doc| {
        let table = preset_table(doc).context("no user presets")?;
        table.remove(name).with_context(|| format!("no preset {name}"))?;
        Ok(())
    })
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

fn write_private_file(path: &Path, text: &str) -> Result<()> {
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
        f.flush()
            .with_context(|| format!("flushing {}", tmp.display()))?;
        f.set_permissions(fs::Permissions::from_mode(0o600))
            .with_context(|| format!("setting permissions on {}", tmp.display()))?;
        Ok(())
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

#[allow(dead_code)] // Phase 1; wired in Phase 2
pub fn load_workspace_tokens(paths: &Paths) -> BTreeMap<String, String> {
    let file = paths.workspace_tokens_file();
    let Ok(text) = fs::read_to_string(&file) else {
        return BTreeMap::new();
    };
    let Ok(table) = toml::from_str::<toml::Table>(&text) else {
        return BTreeMap::new();
    };
    table
        .into_iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string())))
        .collect()
}

#[allow(dead_code)] // Phase 1; wired in Phase 2
pub fn save_workspace_token(paths: &Paths, workspace: &str, token: &str) -> Result<()> {
    let name = workspace.trim();
    if name.is_empty() {
        anyhow::bail!("workspace name cannot be empty");
    }
    let file = paths.workspace_tokens_file();
    let text = fs::read_to_string(&file).unwrap_or_default();
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .with_context(|| format!("parsing {}", file.display()))?;
    doc.insert(name, toml_edit::value(token));
    write_private_file(&file, &doc.to_string())
}

#[allow(dead_code)] // Phase 1; wired in Phase 2
pub fn remove_workspace_token(paths: &Paths, workspace: &str) -> Result<()> {
    let file = paths.workspace_tokens_file();
    if !file.exists() {
        return Ok(());
    }
    let text = fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .with_context(|| format!("parsing {}", file.display()))?;
    doc.remove(workspace.trim());
    write_private_file(&file, &doc.to_string())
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

#[allow(dead_code)] // Phase 1; wired in Phase 2
pub fn save_remote_workspace(paths: &Paths, ws: &RemoteWorkspaceCfg) -> Result<()> {
    if ws.name.trim().is_empty() {
        anyhow::bail!("remote workspace name cannot be empty");
    }
    fs::create_dir_all(&paths.config_dir)
        .with_context(|| format!("creating {}", paths.config_dir.display()))?;
    let file = paths.config_dir.join("config.toml");
    let text = fs::read_to_string(&file).unwrap_or_default();
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .with_context(|| format!("parsing {}", file.display()))?;
    let ws_item = doc.entry("workspaces").or_insert(toml_edit::table());
    if let Some(t) = ws_item.as_table_mut()
        && t.is_empty()
    {
        t.set_implicit(true);
    }
    let ws_table = ws_item
        .as_table_like_mut()
        .with_context(|| format!("{}: `workspaces` is not a table", file.display()))?;
    if !ws_table.contains_key("remote") {
        ws_table.insert(
            "remote",
            toml_edit::Item::ArrayOfTables(toml_edit::ArrayOfTables::new()),
        );
    }
    let remote_item = ws_table
        .get_mut("remote")
        .with_context(|| format!("{}: missing `workspaces.remote`", file.display()))?;
    let arr = remote_item
        .as_array_of_tables_mut()
        .with_context(|| format!("{}: `workspaces.remote` is not an array of tables", file.display()))?;
    if let Some(existing) = arr
        .iter_mut()
        .find(|t| t.get("name").and_then(|v| v.as_str()) == Some(ws.name.as_str()))
    {
        populate_remote_workspace_table(existing, ws);
    } else {
        let mut tbl = toml_edit::Table::new();
        populate_remote_workspace_table(&mut tbl, ws);
        arr.push(tbl);
    }
    fs::write(&file, doc.to_string()).with_context(|| format!("writing {}", file.display()))
}

#[allow(dead_code)] // Phase 1; wired in Phase 2
pub fn remove_remote_workspace(paths: &Paths, name: &str) -> Result<()> {
    let file = paths.config_dir.join("config.toml");
    if !file.exists() {
        return Ok(());
    }
    let text = fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .with_context(|| format!("parsing {}", file.display()))?;
    let mut changed = false;
    if let Some(ws_tbl) = doc
        .get_mut("workspaces")
        .and_then(|v| v.as_table_like_mut())
    {
        if ws_tbl.get("active").and_then(|v| v.as_str()) == Some(name) {
            ws_tbl.insert("active", toml_edit::value("personal"));
            changed = true;
        }
        if let Some(arr) = ws_tbl
            .get_mut("remote")
            .and_then(|r| r.as_array_of_tables_mut())
        {
            let mut idx = arr.len();
            while idx > 0 {
                idx -= 1;
                if arr.get(idx).and_then(|t| t.get("name")).and_then(|v| v.as_str()) == Some(name) {
                    arr.remove(idx);
                    changed = true;
                }
            }
        }
    }
    if changed {
        fs::write(&file, doc.to_string()).with_context(|| format!("writing {}", file.display()))?;
    }
    Ok(())
}

fn scoped(s: Option<&SkillCfg>, kind: AgentKind) -> bool {
    match s.and_then(|s| s.agents.as_ref()) {
        Some(list) => list.iter().any(|a| a == kind.as_str()),
        None => true,
    }
}

/// Model, effort and modification time (ms) of frag's Codex home config.toml.
fn native_codex_choice(paths: &Paths) -> Option<(Option<String>, Option<String>, i64)> {
    let file = paths.codex_root().join("config.toml");
    let mtime = fs::metadata(&file).ok()?.modified().ok()?;
    let ms = mtime.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as i64;
    let table: toml::Table = toml::from_str(&fs::read_to_string(&file).ok()?).ok()?;
    let get = |k: &str| table.get(k).and_then(toml::Value::as_str).filter(|v| !v.is_empty()).map(str::to_string);
    let model = get("model");
    model.is_some().then(|| (model, get("model_reasoning_effort"), ms))
}

/// Model, effort and modification time (ms) of frag's Agy settings (`model` is a label).
fn native_agy_choice(paths: &Paths) -> Option<(Option<String>, Option<String>, i64)> {
    let root = paths.agy_root();
    let file = root.join("antigravity-cli/settings.json");
    let ms = fs::metadata(&file).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as i64;
    let doc: serde_json::Value = serde_json::from_str(&fs::read_to_string(&file).ok()?).ok()?;
    let label = doc.get("model")?.as_str()?;
    let (id, effort) = crate::adapters::agy::catalog::id_for_label(&root, label)?;
    Some((Some(id), effort, ms))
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
    fn saved_crew_preset_keeps_role_subagents() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        fs::create_dir_all(&paths.config_dir).unwrap();
        let mut roles = Config::default().crew.preset("default").unwrap();
        roles.get_mut(&crate::crew::model::Role::Executor).unwrap().as_mut().unwrap().subagents = vec!["reviewer-lite".into(), "scout".into()];
        save_crew_preset(&paths, "mine", &roles).unwrap();
        let loaded = Config::load(&paths).unwrap().crew.preset("mine").unwrap();
        let executor = loaded[&crate::crew::model::Role::Executor].as_ref().unwrap();
        assert_eq!(executor.subagents, ["reviewer-lite", "scout"]);
        assert_eq!(executor.effort, roles[&crate::crew::model::Role::Executor].as_ref().unwrap().effort);
    }

    #[test]
    fn role_defaults_presets_rename_and_delete_back_up_config_toml() {
        use crate::crew::{config::RoleConfig, model::Role};
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        fs::create_dir_all(&paths.config_dir).unwrap();
        let file = paths.config_dir.join("config.toml");
        fs::write(&file, "# mine\n[frag]\nagents = ['claude']\n").unwrap();
        let backups = || fs::read_dir(&paths.config_dir).unwrap().flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("config.toml.bak.")).count();
        let spec = RoleConfig { agent: AgentKind::Codex, model: "m1".into(), effort: "low".into(), subagents: Vec::new() };
        save_crew_role_default(&paths, Role::Planner, Some(&spec)).unwrap();
        assert_eq!(backups(), 1);
        let text = fs::read_to_string(&file).unwrap();
        assert!(text.starts_with("# mine\n") && text.contains("[crew.roles.planner]"), "{text}");
        let crew = Config::load(&paths).unwrap().crew;
        let planner = |crew: &crate::crew::config::CrewConfig, preset: &str| crew.preset(preset).unwrap()[&Role::Planner].clone().unwrap();
        assert_eq!((planner(&crew, "default").agent, planner(&crew, "default").model.as_str()), (AgentKind::Codex, "m1"));
        assert!(crew.preset("cheap").unwrap()[&Role::Planner].is_none(), "built-in presets stay");
        // Changing it again keeps the table's other keys and the comment.
        save_crew_role_default(&paths, Role::Planner, Some(&RoleConfig { effort: "high".into(), ..spec.clone() })).unwrap();
        assert_eq!(planner(&Config::load(&paths).unwrap().crew, "default").effort, "high");
        save_crew_role_default(&paths, Role::Planner, None).unwrap();
        assert_eq!(planner(&Config::load(&paths).unwrap().crew, "default").agent, AgentKind::Claude);
        let mut roles = Config::default().crew.preset("default").unwrap();
        save_crew_preset(&paths, "mine", &roles).unwrap();
        assert!(Config::load(&paths).unwrap().crew.presets.contains_key("mine"));
        assert!(rename_crew_preset(&paths, "mine", "cheap").is_err());
        assert!(rename_crew_preset(&paths, "mine", "bad name").is_err());
        rename_crew_preset(&paths, "mine", "better").unwrap();
        let crew = Config::load(&paths).unwrap().crew;
        assert!(crew.presets.contains_key("better") && !crew.presets.contains_key("mine"));
        roles.clear();
        save_crew_preset(&paths, "other", &Config::default().crew.preset("cheap").unwrap()).unwrap();
        assert!(rename_crew_preset(&paths, "better", "other").is_err(), "no overwrite");
        delete_crew_preset(&paths, "better").unwrap();
        assert!(delete_crew_preset(&paths, "better").is_err());
        let crew = Config::load(&paths).unwrap().crew;
        assert!(!crew.presets.contains_key("better") && crew.presets.contains_key("other"));
        assert!(fs::read_to_string(&file).unwrap().starts_with("# mine\n"));
        assert!(backups() >= 5);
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
        assert!(load_workspace_tokens(&paths).is_empty());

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

        let loaded = load_workspace_tokens(&paths);
        assert_eq!(loaded.get("team-a").map(String::as_str), Some("tok_alpha_v2"));
        assert_eq!(loaded.get("team-b").map(String::as_str), Some("tok_beta"));

        remove_workspace_token(&paths, "team-a").unwrap();
        let after_rm = load_workspace_tokens(&paths);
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
        let loaded = load_workspace_tokens(&paths);
        assert_eq!(loaded.get("team-c").map(String::as_str), Some("tok_gamma"));
        assert_eq!(loaded.get("decoy").map(String::as_str), Some("orig"));
    }

    #[test]
    fn workspaces_config_save_remove_and_for_project() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        let def = Config::load(&paths).unwrap();
        assert_eq!(def.workspaces.active, "personal");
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
        assert_eq!(cfg.workspaces.active, "personal");
        assert_eq!(cfg.workspaces.remote.len(), 2);
        assert_eq!(cfg.workspaces.remote[0], updated_global);
        assert_eq!(cfg.workspaces.remote[1], proj_ws);

        let for_frag: Vec<&str> = cfg
            .workspaces_for_project(&["FRAG".into()])
            .into_iter()
            .map(|w| w.name.as_str())
            .collect();
        assert_eq!(for_frag, vec!["global-ws", "frag-team"]);

        let for_other: Vec<&str> = cfg
            .workspaces_for_project(&["other".into()])
            .into_iter()
            .map(|w| w.name.as_str())
            .collect();
        assert_eq!(for_other, vec!["global-ws"]);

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
        assert_eq!(paths.workspace_env_root("eng"), paths.data_dir.join("env-ws/eng"));
        assert_eq!(paths.quarantine_dir(), paths.data_dir.join("quarantine"));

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
