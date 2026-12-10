//! Agent adapters: everything agent-specific lives behind the `Adapter` trait.

pub mod agy;
pub mod claude;
pub mod codex;

use crate::config::{AgentCfg, Paths};
use crate::model::{AgentKind, ParseOutput, TransferDoc};
use anyhow::{Context, Result, bail};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;

/// What frag injects into one launch (SPEC §9). Everything is per process; nothing is written
/// into agent configuration.
#[derive(Clone, Debug, Default)]
pub struct Injection {
    /// Rendered shared instructions file (Claude: `--append-system-prompt-file`).
    pub instructions_file: Option<PathBuf>,
    /// Rendered shared instructions text (Codex: `-c developer_instructions=...`).
    pub instructions_text: Option<String>,
    /// Claude plugin directory with shared skills and subagents (`--plugin-dir`).
    pub plugin_dir: Option<PathBuf>,
    /// Shared memory directory (`~/.config/frag/memory`).
    pub memory_dir: Option<PathBuf>,
    /// frag executable used as the MCP server: `<frag_bin> mcp --session <id>`.
    pub frag_bin: Option<PathBuf>,
    /// Shared MCP servers for this agent (`mcp.toml`), already filtered.
    pub mcp: Vec<(String, crate::settings::McpServer)>,
    /// Optional `0600` file holding the rendered Claude `--mcp-config` JSON (keeps secrets out of argv).
    pub mcp_config_file: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct LaunchRequest {
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Native session id to resume; `None` starts a new session.
    pub resume: Option<String>,
    /// Pre-assigned native id for a new session (Claude `--session-id`); ignored by Codex.
    pub new_native_id: Option<String>,
    /// frag session id (env `FRAG_SESSION_ID`, MCP `--session`).
    pub frag_session: String,
    pub injection: Injection,
    /// Optional first prompt (used by seeded transfers).
    pub initial_prompt: Option<String>,
    /// Non-interactive mode (`claude -p`, `codex exec`): stdout is captured by the caller.
    pub print: bool,
    /// Active team workspace name (`None` or `Some("personal")` for personal).
    pub workspace: Option<String>,
    /// Per-launch isolated agent home override (Codex: `CODEX_HOME`, Agy: `HOME`).
    pub home_override: Option<PathBuf>,
}

pub(crate) fn active_workspace(ws: Option<&str>) -> Option<&str> {
    ws.map(str::trim)
        .filter(|w| !w.is_empty() && !w.eq_ignore_ascii_case("personal"))
}

/// A model offered in the TUI, with what the picker shows about it.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelInfo {
    /// What the agent's model flag gets.
    pub id: String,
    /// Display name, e.g. `GPT-6.2-Sol`, `Opus 5.5`.
    pub label: String,
    /// What the model is for, one line.
    pub about: String,
    /// Capability within the agent's lineup, 1 (light) to 5 (strongest); 0 when unknown.
    pub strength: u8,
    /// `(major, minor)`, to list the newest first; `(0, 0)` when unknown.
    pub version: (u32, u32),
    /// An older generation, shown dimmed.
    pub legacy: bool,
    /// Effective context window in tokens, when known.
    pub window: Option<u64>,
    /// Efforts the model supports, lightest first; empty means the configured list.
    pub efforts: Vec<String>,
    pub default_effort: Option<String>,
}

impl ModelInfo {
    /// A model known by name only.
    pub fn named(id: &str) -> Self {
        ModelInfo {
            id: id.to_string(),
            label: id.to_string(),
            about: String::new(),
            strength: 0,
            version: version_of(id),
            legacy: false,
            window: None,
            efforts: Vec::new(),
            default_effort: None,
        }
    }
}

/// A model id without a Claude Code option suffix: `opus[1m]` is `opus`.
pub fn base_id(id: &str) -> &str {
    id.split('[').next().unwrap_or(id)
}

/// `(major, minor)` of the first number in a model id: `gpt-6.2-sol` (6, 2), `claude-opus-5-5`
/// (5, 5), `gpt-6-astra` (6, 0); `(0, 0)` without a number. A `[1m]` suffix is no version.
pub fn version_of(id: &str) -> (u32, u32) {
    let id = base_id(id);
    let b = id.as_bytes();
    let Some(start) = b.iter().position(u8::is_ascii_digit) else { return (0, 0) };
    let num = |from: usize| -> (u32, usize) {
        let end = b[from..].iter().position(|c| !c.is_ascii_digit()).map_or(b.len(), |e| from + e);
        (id[from..end].parse().unwrap_or(0), end)
    };
    let (major, end) = num(start);
    // A minor version is short: `-5-5` is 5.5, but `-5-20250929` is a date.
    let minor = match b.get(end) {
        Some(b'.' | b'-') if b.get(end + 1).is_some_and(u8::is_ascii_digit) => {
            let (m, e) = num(end + 1);
            if e - end - 1 <= 2 { m } else { 0 }
        }
        _ => 0,
    };
    (major, minor)
}

#[cfg(test)]
mod model_tests {
    use super::*;

    #[test]
    fn versions_and_aliases() {
        assert_eq!(version_of("gpt-6.2-sol"), (6, 2));
        assert_eq!(version_of("gpt-6-astra"), (6, 0));
        assert_eq!(version_of("claude-opus-5-5"), (5, 5));
        assert_eq!(version_of("claude-sonnet-4-5-20250929"), (4, 5));
        assert_eq!(version_of("claude-opus-5-20251101"), (5, 0));
        assert_eq!(version_of("claude-fable-5-2[1m]"), (5, 2));
        assert_eq!(version_of("opus[1m]"), (0, 0));
        assert_eq!(version_of("opus"), (0, 0));
    }
}

/// `5.5`, or `6` for a version without a minor number.
pub fn version_text(v: (u32, u32)) -> String {
    if v.1 == 0 { v.0.to_string() } else { format!("{}.{}", v.0, v.1) }
}

/// The newest first; within one version the strongest first. Stable otherwise.
pub fn sort_newest(list: &mut [ModelInfo]) {
    list.sort_by_key(|m| std::cmp::Reverse((m.version, m.strength)));
}

#[derive(Debug)]
pub struct NativeWrite {
    pub native_id: String,
    pub path: PathBuf,
    pub bytes: u64,
    /// Imported bytes for JSONL, or imported step count for SQLite.
    pub import_offset: u64,
    /// A native SQLite file stays hidden from indexing until the segment is registered.
    pub staged: Option<PathBuf>,
}

impl NativeWrite {
    pub fn file(&self) -> &Path {
        self.staged.as_deref().unwrap_or(&self.path)
    }

    pub fn publish(&self) -> Result<()> {
        if let Some(staged) = &self.staged {
            std::fs::hard_link(staged, &self.path).context("publishing native transcript")?;
        }
        Ok(())
    }
}

impl Drop for NativeWrite {
    fn drop(&mut self) {
        if let Some(staged) = &self.staged {
            let _ = std::fs::remove_file(staged);
        }
    }
}

pub trait Adapter: Send + Sync {
    fn kind(&self) -> AgentKind;

    /// Top-level native transcripts (never subagent transcripts).
    fn discover(&self) -> Result<Vec<PathBuf>>;

    /// Native session id encoded in a transcript path, if any.
    fn native_id_from_path(&self, path: &Path) -> Option<String>;

    /// Parses complete lines starting at byte offset `from`. Must leave a partial last line
    /// unconsumed and must ignore (and count) unknown record types.
    fn parse(&self, path: &Path, from: u64) -> Result<ParseOutput>;

    /// Effective context window in tokens for a model.
    fn context_window(&self, model: &str, cfg: &AgentCfg) -> u64;

    /// Models offered in the TUI, newest first.
    fn models(&self, cfg: &AgentCfg) -> Vec<ModelInfo>;

    /// Builds the command for a new or resumed session (SPEC §8, §9).
    fn launch_command(&self, req: &LaunchRequest, cfg: &AgentCfg) -> Result<Command>;

    /// Finds the native session created by a launch started at `since_ms` in `cwd`,
    /// skipping native ids already claimed by other launches.
    fn identify_new(&self, cwd: &Path, since_ms: i64, claimed: &[String]) -> Result<Option<(String, PathBuf)>>;

    /// Transcript path when it is known in advance (Claude pre-assigned ids).
    fn transcript_path(&self, _cwd: &Path, _native_id: &str) -> Option<PathBuf> {
        None
    }

    /// Writes a transfer as a new native session (native transfer mode, SPEC §10.6).
    fn write_native(&self, doc: &TransferDoc) -> Result<NativeWrite>;
}

/// TOML basic string (with quotes), escaped.
pub fn toml_string(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => o.push_str(&format!("\\u{:04X}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

pub fn adapter(kind: AgentKind, paths: &Paths) -> Box<dyn Adapter> {
    match kind {
        AgentKind::Claude => Box::new(claude::ClaudeAdapter::new(paths.claude_root())),
        AgentKind::Codex => Box::new(codex::CodexAdapter::new(paths.codex_root())
            .with_workspace_envs(paths.data_dir.join("env-ws"))),
        AgentKind::Agy => Box::new(agy::AgyAdapter::new(paths.agy_root())),
    }
}

/// A native session id: a hyphenated UUID, as in the agents' transcript names. Anything else
/// could reach an agent's command line as an option.
pub fn valid_native_id(id: &str) -> bool {
    id.len() == 36 && uuid::Uuid::try_parse(id).is_ok()
}

/// Safe model identifier for CLI flags: non-empty, <=128 bytes, no leading `-`, no control or whitespace chars.
pub fn valid_model(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('-')
        && !s.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// Safe effort level for CLI flags: non-empty, no leading `-`, ASCII alphanumeric/hyphen/underscore.
pub fn valid_effort(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && !s.starts_with('-')
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// Validates optional model and effort values before any side effects.
pub fn validate_model_effort(model: Option<&str>, effort: Option<&str>) -> Result<()> {
    if let Some(m) = model.filter(|m| !m.is_empty())
        && !valid_model(m)
    {
        bail!("invalid model name: {m:?}");
    }
    if let Some(e) = effort.filter(|e| !e.is_empty())
        && !valid_effort(e)
    {
        bail!("invalid effort level: {e:?}");
    }
    Ok(())
}

/// Creates a new native transcript readable only by its owner; fails if the file exists.
pub fn create_private(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)
}

/// Reads the complete lines of a file starting at byte offset `from`.
/// Returns `(line start offset, line text)` pairs and the offset after the last complete line.
/// A trailing chunk without `\n` is an in-progress write and is not consumed.
pub fn read_lines_from(path: &Path, from: u64) -> Result<(Vec<(u64, String)>, u64)> {
    let mut f = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let len = f.metadata()?.len();
    if from >= len {
        return Ok((Vec::new(), from.min(len)));
    }
    f.seek(SeekFrom::Start(from))?;
    let mut buf = Vec::with_capacity((len - from) as usize);
    f.read_to_end(&mut buf)?;
    let mut lines = Vec::new();
    let mut start = 0usize;
    for (i, b) in buf.iter().enumerate() {
        if *b == b'\n' {
            let line = &buf[start..i];
            if !line.iter().all(u8::is_ascii_whitespace) {
                lines.push((from + start as u64, String::from_utf8_lossy(line).into_owned()));
            }
            start = i + 1;
        }
    }
    Ok((lines, from + start as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_and_effort_validation_rejects_flags() {
        assert!(valid_model("claude-opus-5-5"));
        assert!(valid_model("claude-opus-4@20250514"));
        assert!(valid_model("model+variant"));
        assert!(valid_model("opus[1m]"));
        assert!(valid_model("gpt-6.2-sol"));
        assert!(!valid_model("-m"));
        assert!(!valid_model("--dangerously-skip-permissions"));
        assert!(!valid_model(""));
        assert!(!valid_model(&"a".repeat(129)));
        assert!(!valid_model("bad model"));
        assert!(!valid_model("bad\nmodel"));
        assert!(!valid_model("bad\x1bmodel"));
        assert!(valid_effort("high"));
        assert!(valid_effort("xhigh"));
        assert!(!valid_effort("-c"));
        assert!(!valid_effort("low;rm"));
        assert!(validate_model_effort(Some("claude-opus-4@20250514"), Some("high")).is_ok());
        assert!(validate_model_effort(Some(""), Some("")).is_ok());
        assert!(validate_model_effort(Some("-bad"), None).is_err());
        assert!(validate_model_effort(None, Some("-bad")).is_err());
    }

    #[test]
    fn toml_escaping() {
        assert_eq!(toml_string("a\"b\\c\nd\te\u{1}"), r#""a\"b\\c\nd\te\u0001""#);
    }

    #[test]
    fn partial_last_line_is_not_consumed() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.jsonl");
        std::fs::write(&p, "{\"a\":1}\n\n{\"b\":2}\n{\"c\":").unwrap();
        let (lines, off) = read_lines_from(&p, 0).unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1].0, 9);
        assert_eq!(off, 17);
        let (rest, off2) = read_lines_from(&p, off).unwrap();
        assert!(rest.is_empty());
        assert_eq!(off2, 17);
    }

    #[test]
    fn launch_commands_propagate_frag_workspace_and_claude_allowed_tools() {
        let cfg = crate::config::Config::default();
        let req = LaunchRequest {
            cwd: "/w".into(),
            model: Some("opus".into()),
            effort: Some("high".into()),
            resume: None,
            new_native_id: Some("11111111-1111-1111-1111-111111111111".into()),
            frag_session: "FS-WS".into(),
            injection: Injection {
                instructions_file: Some("/g/ws/frag-team/claude/instructions.md".into()),
                plugin_dir: Some("/g/ws/frag-team/claude-plugin".into()),
                frag_bin: Some("/bin/frag".into()),
                ..Default::default()
            },
            initial_prompt: None,
            print: false,
            workspace: Some("frag-team".into()),
            home_override: Some("/tmp/ws-override".into()),
        };

        // Claude: canonical CLAUDE_CONFIG_DIR preserved, FRAG_WORKSPACE set, --workspace in MCP args, all 12 tools allowed.
        let cl = claude::ClaudeAdapter::new("/canonical/claude".into());
        let cl_cmd = cl.launch_command(&req, &cfg.agents.claude).unwrap();
        assert!(cl_cmd.get_envs().any(|(k, v)| k == "CLAUDE_CONFIG_DIR" && v == Some(std::ffi::OsStr::new("/canonical/claude"))));
        assert!(cl_cmd.get_envs().any(|(k, v)| k == "FRAG_WORKSPACE" && v == Some(std::ffi::OsStr::new("frag-team"))));
        let cl_args: Vec<String> = cl_cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        let mcp_json = &cl_args[cl_args.iter().position(|x| x == "--mcp-config").unwrap() + 1];
        let parsed: serde_json::Value = serde_json::from_str(mcp_json).unwrap();
        assert_eq!(
            parsed["mcpServers"]["frag"]["args"],
            serde_json::json!(["mcp", "--session", "FS-WS", "--workspace", "frag-team"])
        );
        let allowed = &cl_args[cl_args.iter().position(|x| x == "--allowedTools").unwrap() + 1];
        let all_12 = [
            "history_sessions",
            "history_search",
            "history_show",
            "history_tool_output",
            "history_transfer",
            "memory_query",
            "memory_read",
            "memory_write",
            "memory_feedback",
            "memory_topic",
            "workspace_sessions",
            "workspace_session_read",
        ];
        for tool in all_12 {
            assert!(allowed.contains(&format!("mcp__frag__{tool}")), "missing {tool} in {allowed}");
        }

        // Codex: CODEX_HOME uses home_override, FRAG_WORKSPACE set, --workspace in MCP args.
        let cx = codex::CodexAdapter::new("/canonical/codex".into());
        let cx_cmd = cx.launch_command(&req, &cfg.agents.codex).unwrap();
        assert!(cx_cmd.get_envs().any(|(k, v)| k == "CODEX_HOME" && v == Some(std::ffi::OsStr::new("/tmp/ws-override"))));
        assert!(cx_cmd.get_envs().any(|(k, v)| k == "FRAG_WORKSPACE" && v == Some(std::ffi::OsStr::new("frag-team"))));
        let cx_args: Vec<String> = cx_cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(cx_args.windows(2).any(|w| w == ["-c", r#"mcp_servers.frag.args=["mcp", "--session", "FS-WS", "--workspace", "frag-team"]"#]));

        // Agy: HOME uses home_override, FRAG_WORKSPACE set.
        let agy = agy::AgyAdapter::new("/canonical/agy/.gemini".into());
        let agy_cmd = agy.launch_command(&req, &cfg.agents.agy).unwrap();
        assert!(agy_cmd.get_envs().any(|(k, v)| k == "HOME" && v == Some(std::ffi::OsStr::new("/tmp/ws-override"))));
        assert!(agy_cmd.get_envs().any(|(k, v)| k == "FRAG_WORKSPACE" && v == Some(std::ffi::OsStr::new("frag-team"))));

        // Personal workspace omits --workspace and does not set FRAG_WORKSPACE.
        let mut personal_req = req;
        personal_req.workspace = Some("personal".into());
        personal_req.home_override = None;
        let cl_p = cl.launch_command(&personal_req, &cfg.agents.claude).unwrap();
        assert!(!cl_p.get_envs().any(|(k, v)| k == "FRAG_WORKSPACE" && v.is_some()));
        let cl_p_args: Vec<String> = cl_p.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        let mcp_p = &cl_p_args[cl_p_args.iter().position(|x| x == "--mcp-config").unwrap() + 1];
        let parsed_p: serde_json::Value = serde_json::from_str(mcp_p).unwrap();
        assert_eq!(parsed_p["mcpServers"]["frag"]["args"], serde_json::json!(["mcp", "--session", "FS-WS"]));
        let cx_p = cx.launch_command(&personal_req, &cfg.agents.codex).unwrap();
        assert!(cx_p.get_envs().any(|(k, v)| k == "CODEX_HOME" && v == Some(std::ffi::OsStr::new("/canonical/codex"))));
        let agy_p = agy.launch_command(&personal_req, &cfg.agents.agy).unwrap();
        assert!(agy_p.get_envs().any(|(k, v)| k == "HOME" && v == Some(std::ffi::OsStr::new("/canonical/agy"))));
    }
}
