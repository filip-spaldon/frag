//! Agent adapters: everything agent-specific lives behind the `Adapter` trait.

pub mod agy;
pub mod claude;
pub mod codex;
#[cfg(test)]
mod headless_tests;

use crate::config::Paths;
use crate::crew::model::{Access, Approvals, Role};
use crate::model::{AgentKind, ParseOutput};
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
    /// frag executable used as the MCP server: `<frag_bin> mcp --session <id>`.
    pub frag_bin: Option<PathBuf>,
    /// Shared MCP servers for this agent (`mcp.toml`), already filtered.
    pub mcp: Vec<(String, crate::settings::McpServer)>,
    /// Optional `0600` file holding the rendered Claude `--mcp-config` JSON (keeps secrets out of argv).
    pub mcp_config_file: Option<PathBuf>,
    /// Optional `0600` file holding a crew role's full system prompt (Claude headless:
    /// `--append-system-prompt-file`, keeps the text out of argv).
    pub system_prompt_file: Option<PathBuf>,
    /// Shared subagents a crew role may use (name, file). Claude gets them in its plugin
    /// directory; Codex and Agy list them in the role instructions.
    pub subagents: Vec<(String, PathBuf)>,
    /// Subagent names to deny: Claude `--disallowedTools`; `*` denies every subagent (Codex then
    /// starts without its agent tools).
    pub denied_subagents: Vec<String>,
}

/// Launch parameters for a headless crew role. A native resume uses the same isolation and
/// access settings as a fresh launch.
#[derive(Clone, Debug)]
pub struct HeadlessRequest {
    pub cwd: PathBuf,
    pub model: String,
    pub effort: String,
    /// Crew session id (`FRAG_CREW`).
    pub crew: String,
    pub role: Role,
    /// frag session id of the role (`FRAG_SESSION_ID`, MCP `--session`).
    pub frag_session: String,
    /// ID of this live driver, for the role MCP connection.
    pub driver_id: String,
    /// Native session to continue with the agent's own resume; `None` starts a new one.
    pub resume: Option<String>,
    pub frag_paths: Paths,
    /// Role prompt appended to the shared instructions.
    pub role_prompt: String,
    pub access: Access,
    pub approvals: Approvals,
    pub injection: Injection,
}

/// What a role may do, from its access and the crew's approvals mode. Read-only roles never
/// get write permissions or bypass, whatever the approvals are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Grant {
    ReadOnly,
    /// Writes inside the workspace; `ask` makes the agent request each approval from frag.
    Write { ask: bool },
    Bypass,
}

impl HeadlessRequest {
    pub fn grant(&self) -> Grant {
        match (self.access, self.approvals) {
            (Access::ToolsOnly | Access::ReadOnly, _) => Grant::ReadOnly,
            (_, Approvals::Bypass) => Grant::Bypass,
            (_, Approvals::Ask) => Grant::Write { ask: true },
            (_, Approvals::Auto) => Grant::Write { ask: false },
        }
    }

    /// Environment of the agent process and of its `frag mcp` child.
    pub fn crew_env(&self, agent: AgentKind) -> Vec<(&'static str, String)> {
        vec![
            ("FRAG_CREW", self.crew.clone()),
            ("FRAG_CREW_DRIVER", self.driver_id.clone()),
            ("FRAG_ROLE", self.role.to_string()),
            ("FRAG_SESSION_ID", self.frag_session.clone()),
            ("FRAG_CWD", self.cwd.to_string_lossy().into_owned()),
            ("FRAG_AGENT", agent.as_str().to_string()),
        ]
    }

    /// The MCP child uses frag's paths even when the agent runs with a different HOME.
    pub fn mcp_env(&self, agent: AgentKind) -> Vec<(&'static str, String)> {
        let mut env = self.crew_env(agent);
        env.extend([
            ("HOME", self.frag_paths.home.as_path()),
            ("XDG_CONFIG_HOME", self.frag_paths.config_dir.parent().unwrap()),
            ("XDG_DATA_HOME", self.frag_paths.data_dir.parent().unwrap()),
            ("XDG_STATE_HOME", self.frag_paths.state_dir.parent().unwrap()),
        ].map(|(key, path)| (key, path.to_string_lossy().into_owned())));
        env
    }

    /// `frag mcp` command and arguments; crew tools need frag's own binary.
    pub fn frag_mcp(&self) -> Result<(String, Vec<String>)> {
        let bin = self.injection.frag_bin.as_ref().context("crew needs the frag executable for its MCP server")?;
        Ok((bin.to_string_lossy().into_owned(),
            vec!["mcp".into(), "--session".into(), self.frag_session.clone()]))
    }

    pub fn validate(&self) -> Result<()> {
        validate_model_effort(Some(&self.model), Some(&self.effort))?;
        if let Some(id) = &self.resume {
            anyhow::ensure!(!id.is_empty() && !id.starts_with('-') && !id.chars().any(|c| c.is_control() || c.is_whitespace()), "invalid resume session id");
        }
        Ok(())
    }

    fn apply_env(&self, cmd: &mut Command, agent: AgentKind) {
        for (k, v) in self.crew_env(agent) {
            cmd.env(k, v);
        }
        cmd.env_remove("FRAG_WORKSPACE");
        if !self.cwd.as_os_str().is_empty() {
            cmd.current_dir(&self.cwd);
        }
    }
}

pub(crate) fn active_workspace(ws: Option<&str>) -> Option<&str> {
    ws.map(str::trim)
        .filter(|w| !w.is_empty() && !w.eq_ignore_ascii_case("personal"))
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

}
