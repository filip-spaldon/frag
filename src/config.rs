//! XDG paths and `~/.config/frag/config.toml`.

use crate::model::AgentKind;
use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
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
    pub transfers: PathBuf,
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
            transfers: data_dir.join("transfers"),
            trash: data_dir.join("trash"),
            config_dir,
            data_dir,
            state_dir,
        }
    }

    /// Creates frag's own directories. The data dir is private (0700).
    pub fn ensure(&self) -> Result<()> {
        for d in [&self.data_dir, &self.generated, &self.transfers, &self.trash, &self.state_dir, &self.claude_root(), &self.codex_root()] {
            fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
        }
        fs::set_permissions(&self.data_dir, fs::Permissions::from_mode(0o700))?;
        Ok(())
    }

    pub fn memory_dir(&self) -> PathBuf {
        self.config_dir.join("memory")
    }

    pub fn skills_dir(&self) -> PathBuf {
        self.config_dir.join("skills")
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
        match std::env::var_os("CODEX_HOME") {
            Some(v) if !v.is_empty() && Path::new(&v) != self.codex_root() => PathBuf::from(v),
            _ => self.home.join(".codex"),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct Config {
    pub frag: FragCfg,
    pub transfer: TransferCfg,
    pub agents: AgentsCfg,
    pub skills: BTreeMap<String, SkillCfg>,
    /// Scope of the shared subagents (`agents/*.md`), by file stem.
    pub subagents: BTreeMap<String, SkillCfg>,
    pub trash: TrashCfg,
    pub noise: NoiseCfg,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct TransferCfg {
    /// `auto` | `native` | `seeded`
    pub mode: String,
    pub budget_pct: f64,
    pub max_tokens: u64,
    pub recent_turns: usize,
    /// Assumed target overhead (system prompt, tools, instructions) in tokens.
    pub overhead_tokens: u64,
    pub summary_command: Vec<String>,
    pub fallback_summary_command: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct AgentCfg {
    /// Executable name or path.
    pub binary: String,
    pub default_model: String,
    pub default_effort: String,
    pub chars_per_token: f64,
    /// Context window per model name; unknown models fall back to the adapter's logic.
    pub context_windows: BTreeMap<String, u64>,
    /// Models offered in the TUI (empty = adapter discovers them).
    pub models: Vec<String>,
    pub efforts: Vec<String>,
    /// Claude: offer the bypass-permissions mode in the shift+tab cycle (not on by default):
    /// `--allow-dangerously-skip-permissions`.
    pub allow_bypass_permissions: bool,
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

impl Default for TransferCfg {
    fn default() -> Self {
        TransferCfg {
            mode: "auto".into(),
            budget_pct: 0.60,
            max_tokens: 200_000,
            recent_turns: 10,
            overhead_tokens: 30_000,
            summary_command: vec!["claude".into(), "-p".into(), "--model".into(), "haiku".into()],
            fallback_summary_command: vec!["codex".into(), "exec".into(), "--ephemeral".into(), "--skip-git-repo-check".into()],
        }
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
                context_windows: BTreeMap::from([
                    ("opus".into(), 1_000_000),
                    ("sonnet".into(), 200_000),
                    ("haiku".into(), 200_000),
                ]),
                models: vec!["opus".into(), "sonnet".into(), "haiku".into()],
                efforts: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into(), "max".into()],
                allow_bypass_permissions: false,
            },
            codex: AgentCfg {
                binary: "codex".into(),
                default_model: String::new(),
                default_effort: "low".into(),
                chars_per_token: 3.5,
                context_windows: BTreeMap::new(),
                models: Vec::new(),
                efforts: vec!["minimal".into(), "low".into(), "medium".into(), "high".into(), "xhigh".into()],
                allow_bypass_permissions: false,
            },
            agy: AgentCfg {
                binary: "agy".into(),
                default_model: String::new(),
                default_effort: String::new(),
                chars_per_token: 3.0,
                context_windows: BTreeMap::new(),
                models: Vec::new(),
                efforts: ["", "low", "medium", "high", "xhigh", "max"].into_iter().map(str::to_string).collect(),
                allow_bypass_permissions: false,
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

impl Default for Config {
    fn default() -> Self {
        Config {
            transfer: TransferCfg::default(),
            agents: AgentsCfg::default(),
            frag: FragCfg::default(),
            skills: BTreeMap::new(),
            subagents: BTreeMap::new(),
            trash: TrashCfg::default(),
            noise: NoiseCfg::default(),
        }
    }
}

impl Config {
    /// Loads `config.toml`; a missing file yields defaults. Agent tables merge over defaults
    /// field by field only for fields present in the file (serde `default` per struct).
    pub fn load(paths: &Paths) -> Result<Self> {
        let file = paths.config_dir.join("config.toml");
        if !file.exists() {
            let mut cfg = Config::default();
            cfg.use_saved_codex_model(paths)?;
            return Ok(cfg);
        }
        let text = fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
        let mut cfg: Config = toml::from_str(&text).with_context(|| format!("parsing {}", file.display()))?;
        cfg.frag.configured = toml::from_str::<toml::Table>(&text).is_ok_and(|t| t.contains_key("frag"));
        // Agent sections given partially fall back to the per-agent defaults, not Claude's.
        let defaults = AgentsCfg::default();
        fill_agent(&mut cfg.agents.codex, &defaults.codex, &text, "codex");
        fill_agent(&mut cfg.agents.claude, &defaults.claude, &text, "claude");
        fill_agent(&mut cfg.agents.agy, &defaults.agy, &text, "agy");
        cfg.use_saved_codex_model(paths)?;
        Ok(cfg)
    }

    fn use_saved_codex_model(&mut self, paths: &Paths) -> Result<()> {
        if !self.agents.codex.default_model.is_empty() {
            return Ok(());
        }
        let read = |p: PathBuf| -> Result<toml::Table> {
            if !p.exists() { return Ok(toml::Table::new()); }
            toml::from_str(&fs::read_to_string(&p)?).with_context(|| format!("parsing {}", p.display()))
        };
        let shared = read(paths.config_dir.join("codex/config.toml"))?;
        let native = read(paths.codex_root().join("config.toml"))?;
        let last = read(paths.generated.join("codex/config.last.toml"))?;
        // Match home sync: a native /model change wins over the last rendered value.
        let model = if native.get("model") != last.get("model") {
            native.get("model")
        } else {
            shared.get("model")
        };
        self.agents.codex.default_model = model.and_then(toml::Value::as_str).unwrap_or_default().to_string();
        Ok(())
    }

    /// Whether frag runs this agent (`[frag] agents`).
    pub fn agent_enabled(&self, kind: AgentKind) -> bool {
        self.frag.agents.iter().any(|a| a == kind.as_str())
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
}

fn scoped(s: Option<&SkillCfg>, kind: AgentKind) -> bool {
    match s.and_then(|s| s.agents.as_ref()) {
        Some(list) => list.iter().any(|a| a == kind.as_str()),
        None => true,
    }
}

/// `AgentCfg::default()` is Claude's; when the file defines `[agents.codex]` partially, serde
/// fills missing fields with Claude defaults. Re-apply the right defaults for keys not present.
fn fill_agent(agent: &mut AgentCfg, def: &AgentCfg, text: &str, name: &str) {
    let table: toml::Table = match toml::from_str(text) {
        Ok(t) => t,
        Err(_) => return,
    };
    let present = table
        .get("agents")
        .and_then(|a| a.get(name))
        .and_then(|v| v.as_table())
        .cloned()
        .unwrap_or_default();
    if !present.contains_key("binary") {
        agent.binary = def.binary.clone();
    }
    if !present.contains_key("default_model") {
        agent.default_model = def.default_model.clone();
    }
    if !present.contains_key("default_effort") {
        agent.default_effort = def.default_effort.clone();
    }
    if !present.contains_key("chars_per_token") {
        agent.chars_per_token = def.chars_per_token;
    }
    if !present.contains_key("context_windows") {
        agent.context_windows = def.context_windows.clone();
    }
    if !present.contains_key("models") {
        agent.models = def.models.clone();
    }
    if !present.contains_key("efforts") {
        agent.efforts = def.efforts.clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn codex_uses_saved_model_unless_explicitly_pinned() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        fs::create_dir_all(paths.config_dir.join("codex")).unwrap();
        fs::create_dir_all(paths.codex_root()).unwrap();
        fs::create_dir_all(paths.generated.join("codex")).unwrap();
        fs::write(paths.config_dir.join("codex/config.toml"), "model = \"saved-model\"\n").unwrap();
        assert_eq!(Config::load(&paths).unwrap().agents.codex.default_model, "saved-model");
        fs::write(paths.codex_root().join("config.toml"), "model = \"new-choice\"\n").unwrap();
        fs::write(paths.generated.join("codex/config.last.toml"), "model = \"saved-model\"\n").unwrap();
        assert_eq!(Config::load(&paths).unwrap().agents.codex.default_model, "new-choice");
        fs::write(paths.config_dir.join("config.toml"), "[agents.codex]\ndefault_model = \"pinned\"\n").unwrap();
        assert_eq!(Config::load(&paths).unwrap().agents.codex.default_model, "pinned");
    }

}
