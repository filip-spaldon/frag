//! Agent adapters: everything agent-specific lives behind the `Adapter` trait.

pub mod agy;
pub mod claude;
pub mod codex;

use crate::config::Paths;
use crate::model::{AgentKind, ParseOutput};
use anyhow::{Context, Result};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// What frag injects into one launch (SPEC §9). Everything is per process; nothing is written
/// into agent configuration.
#[derive(Clone, Debug, Default)]
pub struct Injection {
    /// Rendered shared instructions file (Claude: `--append-system-prompt-file`).
    pub instructions_file: Option<PathBuf>,
    /// frag executable used as the MCP server: `<frag_bin> mcp`.
    pub frag_bin: Option<PathBuf>,
    /// Shared MCP servers for this agent (`mcp.toml`), already filtered.
    pub mcp: Vec<(String, crate::settings::McpServer)>,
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
