//! Agent adapters: everything agent-specific lives behind the `Adapter` trait.

pub mod claude;
pub mod codex;

use crate::config::{AgentCfg, Paths};
use crate::model::{AgentKind, ParseOutput, TransferDoc};
use anyhow::{Context, Result};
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
}

#[derive(Clone, Debug)]
pub struct NativeWrite {
    pub native_id: String,
    pub path: PathBuf,
    /// Bytes written; ingest skips them (`segments.import_bytes`).
    pub bytes: u64,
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

    /// Models offered in the TUI.
    fn models(&self, cfg: &AgentCfg) -> Vec<String>;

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
        AgentKind::Codex => Box::new(codex::CodexAdapter::new(paths.codex_root())),
    }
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
}
