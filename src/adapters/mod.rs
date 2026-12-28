//! Agent adapters: everything agent-specific lives behind the `Adapter` trait.

pub mod agy;
pub mod claude;
pub mod codex;
pub mod copilot;

use crate::config::Paths;
use crate::model::{AgentKind, ParseOutput};
use anyhow::{Context, Result};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::crew::driver::{RoleServers, RoleStart};
use std::process::Command;

pub(crate) fn role_command(binary: &str, role: &RoleStart<'_>) -> Result<(Command, RoleServers)> {
    let servers = crate::launch::role_injection(crate::launch::frag_exe()?);
    anyhow::ensure!(role.cwd.to_str().is_some(), "role working directory must be UTF-8");
    anyhow::ensure!(servers.program.to_str().is_some(), "frag executable path must be UTF-8");
    let agent = role.def.agent;
    let mut command = Command::new(binary);
    command.current_dir(role.cwd)
        .envs(role.environment())
        .env_remove("FRAG_WORKSPACE");
    if !role.in_crew() {
        for key in ["FRAG_CREW", "FRAG_ROLE", "FRAG_CREW_DRIVER", "FRAG_SESSION_ID", "FRAG_CWD", "FRAG_AGENT"] { command.env_remove(key); }
    }

    anyhow::ensure!(role.def.model.is_empty() || valid_model(&role.def.model), "invalid role model");
    anyhow::ensure!(role.def.effort.is_empty() || valid_model(&role.def.effort), "invalid role effort");
    anyhow::ensure!(role.resume.is_none_or(valid_native_id), "invalid role resume id");

    match agent {
        AgentKind::Claude => claude::role_command(&mut command, role)?,
        AgentKind::Codex => codex::role_command(&mut command, role)?,
        AgentKind::Agy => {
            crate::launch::agy_sign_in(&mut command);
            agy::role_command(&mut command);
        }
        AgentKind::Copilot => copilot::role_command(&mut command, role),
    }
    Ok((command, servers))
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
    let root = paths.agent_root(kind).to_path_buf();
    match kind {
        AgentKind::Claude => Box::new(claude::ClaudeAdapter::new(root)),
        AgentKind::Codex => Box::new(codex::CodexAdapter::new(root)),
        AgentKind::Agy => Box::new(agy::AgyAdapter::new(root)),
        AgentKind::Copilot => Box::new(copilot::CopilotAdapter::new(root)),
    }
}

/// The user's allow rules that an agent applies before it asks anyone, so frag cannot overrule them, as
/// `command(<start of a command>)`, `mcp(<server>/<tool>)` or what else Agy names. In Claude frag's hook
/// comes first.
pub fn own_allow_rules(agent: AgentKind, paths: &Paths) -> Vec<String> {
    let root = paths.agent_root(agent);
    match agent {
        AgentKind::Claude => Vec::new(),
        AgentKind::Codex => codex::own_allow_rules(root),
        AgentKind::Agy => agy::own_allow_rules(root),
        AgentKind::Copilot => copilot::own_allow_rules(root),
    }
}

/// A rule frag does not understand. The user has to look at it.
fn unreadable_rule(file: &Path) -> String {
    format!("unreadable rule in {}", file.file_name().unwrap_or_default().to_string_lossy())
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

    #[test]
    fn own_allow_rules_are_listed() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(home.path());
        for agent in AgentKind::ALL { assert!(own_allow_rules(agent, &paths).is_empty()); }
        let files = [
            // Codex writes the first form itself; the others are the user's.
            (".codex/rules/default.rules", r#"prefix_rule(pattern=["git", "tag"], decision="allow")
prefix_rule(pattern=["bash", "-lc", "cargo test"], decision="allow")
"#),
            (".codex/rules/mine.rules", r##"
# prefix_rule(pattern=["commented"], decision="allow")
prefix_rule(
    pattern = ["npm", ["test", 'publish']],  # allow is the default
    match = ["npm test", "x = prefix_rule(1)"],
    justification = """Says "no" (often)""",
)
prefix_rule(pattern=["rm"], decision="forbidden")
prefix_rule(pattern=["curl"], decision="prompt")
prefix_rule(pattern=TOOLS, decision="allow")
"##),
            (".codex/rules/notes.txt", r#"prefix_rule(pattern=["no"], decision="allow")"#),
            (".gemini/antigravity-cli/settings.json", r#"{"permissions":{
                "allow":["command(git push)","mcp(frag/history_show)","mcp(frag/memory_write)","mcp(notes/read)"],
                "deny":["command(rm)"]}}"#),
            (".claude/settings.json", r#"{"permissions":{"allow":["Bash(git:*)"]}}"#),
        ];
        for (file, text) in files {
            let file = home.path().join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }
        // In Claude frag's hook stands above the rules.
        assert!(own_allow_rules(AgentKind::Claude, &paths).is_empty());
        assert_eq!(own_allow_rules(AgentKind::Codex, &paths), ["command(git tag)", "command(bash -lc 'cargo test')",
            "command(npm test)", "command(npm publish)", "unreadable rule in mine.rules"]);
        // Setup's own rules for frag's reading tools are no news.
        assert_eq!(own_allow_rules(AgentKind::Agy, &paths), ["command(git push)", "mcp(frag/memory_write)", "mcp(notes/read)"]);
        let copilot = |file: &str, text: &str| {
            std::fs::create_dir_all(home.path().join(".copilot")).unwrap();
            std::fs::write(home.path().join(".copilot").join(file), text).unwrap();
            own_allow_rules(AgentKind::Copilot, &paths)
        };
        assert!(copilot("permissions-config.json", "{}").is_empty());
        assert_eq!(copilot("settings.json", r#"{"model":"auto","allowedUrls":["https://example.com"]}"#), ["url(https://example.com)"]);
        assert_eq!(copilot("permissions-config.json", r#"{"locations":{}}"#), ["url(https://example.com)", "unreadable rule in permissions-config.json"]);
        assert_eq!(copilot("settings.json", "{")[0], "unreadable rule in settings.json");
        std::fs::write(home.path().join(".gemini/antigravity-cli/settings.json"), "{").unwrap();
        assert_eq!(own_allow_rules(AgentKind::Agy, &paths), ["unreadable rule in settings.json"]);
    }
}
