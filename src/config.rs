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
    pub transfer: TransferCfg,
    pub agents: AgentsCfg,
    pub skills: BTreeMap<String, SkillCfg>,
    /// Scope of the shared subagents (`agents/*.md`), by file stem.
    pub subagents: BTreeMap<String, SkillCfg>,
    pub trash: TrashCfg,
    pub noise: NoiseCfg,
    #[serde(default)]
    pub memory: MemoryCfg,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct TransferCfg {
    /// `native` | `seeded`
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

impl Default for TransferCfg {
    fn default() -> Self {
        TransferCfg {
            mode: "native".into(),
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
                pinned_model: false,
                pinned_effort: false,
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
                pinned_model: false,
                pinned_effort: false,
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

impl Config {
    /// Loads `config.toml`; a missing file yields defaults. Agent tables merge over defaults
    /// field by field only for fields present in the file (serde `default` per struct).
    pub fn load(paths: &Paths) -> Result<Self> {
        let file = paths.config_dir.join("config.toml");
        if !file.exists() {
            return Ok(Config::default());
        }
        let text = fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
        let mut cfg: Config = toml::from_str(&text).with_context(|| format!("parsing {}", file.display()))?;
        cfg.frag.configured = toml::from_str::<toml::Table>(&text).is_ok_and(|t| t.contains_key("frag"));
        // Agent sections given partially fall back to the per-agent defaults, not Claude's.
        let defaults = AgentsCfg::default();
        fill_agent(&mut cfg.agents.codex, &defaults.codex, &text, "codex");
        fill_agent(&mut cfg.agents.claude, &defaults.claude, &text, "claude");
        fill_agent(&mut cfg.agents.agy, &defaults.agy, &text, "agy");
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

}
