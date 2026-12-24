//! Slash commands and live Coordinator skills for the crew window (no drawing).

use super::db::Command;
use super::def::Mode;
use super::driver::AgentCommand;
use crate::config::Paths;
use crate::model::AgentKind;
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Max bytes read from one `SKILL.md` file when scanning skill folders.
const MAX_SKILL_BYTES: u64 = 256 * 1024;
/// Max characters kept in a single-line menu description.
const MAX_DESCRIPTION: usize = 240;
/// Max characters kept in a one-line warning about skipped skills.
const MAX_WARNING: usize = 160;

/// Frag's own crew commands (design §6.5).
pub const FRAG_COMMANDS: [(&str, &str); 7] = [
    ("mode", "Change the crew's permission mode"),
    ("roles", "Show the crew's roles"),
    ("changes", "Show files changed by the crew"),
    ("usage", "Show the limits and the usage of every agent"),
    ("context", "Show how full the context of every role is, and make room"),
    ("rename", "Rename the session; without a text a model names it by its content"),
    ("stop", "Stop the running turn and drop waiting messages"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandKind {
    Frag,
    Skill,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlashEntry {
    /// Text after `/` (e.g. `"mode"`, `"review"`, or `"skill:stop"` on a name clash).
    pub name: String,
    /// Single-line description.
    pub description: String,
    pub kind: CommandKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlashMenu {
    pub entries: Vec<SlashEntry>,
    /// Present when skills could not be read at all: `"skills unavailable: <reason>"`.
    pub unavailable: Option<String>,
    /// Present when one or more broken/unreadable skills were skipped while others loaded (one line).
    pub warning: Option<String>,
}

impl SlashMenu {
    /// Single notice line for the slash list: unavailable error or skipped-skill summary.
    pub fn notice(&self) -> Option<&str> {
        self.unavailable.as_deref().or(self.warning.as_deref())
    }
}

/// Where the live skill catalog came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkillSource {
    /// Authoritative live list reported by the Coordinator's running agent protocol.
    Protocol,
    /// Read-only scan of the agent's skill folders (built-in or plugin skills may not appear).
    Folders,
}

/// Live skill catalog of the Coordinator's agent: from its protocol when running, or from its skill folders.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Skills {
    Available {
        list: Vec<AgentCommand>,
        source: SkillSource,
        warning: Option<String>,
    },
    Unavailable(String),
}

impl Skills {
    pub fn from_protocol(list: Vec<AgentCommand>) -> Self {
        Self::Available { list, source: SkillSource::Protocol, warning: None }
    }

    pub fn from_folders(list: Vec<AgentCommand>, warning: Option<String>) -> Self {
        Self::Available { list, source: SkillSource::Folders, warning }
    }

    pub fn from_result(result: Result<Vec<AgentCommand>>) -> Self {
        match result {
            Ok(list) => Self::from_protocol(list),
            Err(error) => Self::Unavailable(format!("{error:#}")),
        }
    }

    pub fn list(&self) -> &[AgentCommand] { if let Self::Available { list, .. } = self { list } else { &[] } }

    pub fn source(&self) -> Option<SkillSource> {
        match self {
            Self::Available { source, .. } => Some(*source),
            Self::Unavailable(_) => None,
        }
    }

    /// `"skills unavailable: <reason>"` when live skills could not be read.
    pub fn unavailable_notice(&self) -> Option<String> {
        match self {
            Self::Available { .. } => None,
            Self::Unavailable(reason) => Some(unavailable_message(reason)),
        }
    }

    /// One-line summary when some broken or unreadable skills were skipped.
    pub fn warning(&self) -> Option<&str> {
        match self {
            Self::Available { warning, .. } => warning.as_deref(),
            Self::Unavailable(_) => None,
        }
    }
}

/// A frag command handled directly by the crew window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowCommand {
    /// `/mode` without an argument: open the mode selector.
    Mode,
    /// `/roles`: open the roles view.
    Roles,
    /// `/changes`: open the changes view.
    Changes,
    /// `/usage`: open the usage dialog.
    Usage,
    /// `/context`: open the page with the context of each role.
    Context,
}

/// What a submitted input line resolves to.
#[derive(Clone, Debug, PartialEq)]
pub enum Resolved {
    /// Send to the crew runner inbox (`db::send`).
    Runner(Command),
    /// Handle locally in the crew window.
    Window(WindowCommand),
    /// `/rename`: the new title of the session. None: made of what it is about.
    Rename(Option<String>),
}

/// Reads the live skill folders of `agent` for `cwd` (read-only, no cache).
/// Skips individual unreadable or broken `SKILL.md` files without hiding the rest.
pub fn discover_skills(paths: &Paths, agent: AgentKind, cwd: &Path) -> Skills {
    let mut skipped_files = Vec::new();
    let mut folder_errors = Vec::new();
    let found = scan_folders(paths, agent, cwd, &mut skipped_files, &mut folder_errors);
    if found.is_empty() && !folder_errors.is_empty() {
        return Skills::Unavailable(one_line(&folder_errors.join("; ")));
    }
    let mut issues = skipped_files;
    issues.extend(folder_errors);
    let warning = if issues.is_empty() {
        None
    } else if issues.len() == 1 {
        Some(super::report::clip(&format!("skipped {}", one_line(&issues[0])), MAX_WARNING))
    } else {
        Some(super::report::clip(&format!("skipped {} skills: {}", issues.len(), one_line(&issues.join(", "))), MAX_WARNING))
    };
    Skills::from_folders(found.into_values().map(|(skill, _)| skill).collect(), warning)
}

/// The skills in the folders of `agent` by their names, each with its `SKILL.md`.
pub fn skill_files(paths: &Paths, agent: AgentKind, cwd: &Path) -> Found {
    scan_folders(paths, agent, cwd, &mut Vec::new(), &mut Vec::new())
}

pub type Found = BTreeMap<String, (AgentCommand, PathBuf)>;

fn scan_folders(paths: &Paths, agent: AgentKind, cwd: &Path, skipped: &mut Vec<String>, folder_errors: &mut Vec<String>) -> Found {
    let mut found = Found::new();
    for dir in skill_folders(paths, agent, cwd, folder_errors) { scan_folder(&dir, &mut found, skipped, folder_errors); }
    found
}

/// Lists frag's own commands first and then matching skills for `prefix` (with or without leading `/`).
pub fn entries(prefix: &str, skills: &Skills) -> SlashMenu {
    let raw = prefix.strip_prefix('/').unwrap_or(prefix);
    let unavailable = skills.unavailable_notice();
    let warning = skills.warning().map(str::to_owned);
    if raw.chars().any(char::is_whitespace) {
        return SlashMenu { entries: Vec::new(), unavailable, warning };
    }
    let query = raw.to_ascii_lowercase();
    let explicit_skill = query.strip_prefix("skill:");
    let mut out = Vec::new();

    if explicit_skill.is_none() {
        for &(name, description) in &FRAG_COMMANDS {
            if name.starts_with(&query) {
                out.push(SlashEntry { name: name.into(), description: description.into(), kind: CommandKind::Frag });
            }
        }
    }

    if let Skills::Available { list, .. } = skills {
        let mut seen = BTreeSet::new();
        for cmd in list {
            let raw_name = cmd.name.trim_start_matches('/');
            if raw_name.is_empty() || raw_name.chars().any(char::is_whitespace) || !seen.insert(raw_name.to_owned()) {
                continue;
            }
            let raw_lower = raw_name.to_ascii_lowercase();
            let (matches, display_name) = if let Some(skill_query) = explicit_skill {
                let display = if raw_name.starts_with("skill:") { raw_name.to_owned() } else { format!("skill:{raw_name}") };
                (raw_lower.starts_with(skill_query) || display.to_ascii_lowercase().starts_with(&query), display)
            } else {
                let display = if is_frag_command(raw_name) { format!("skill:{raw_name}") } else { raw_name.to_owned() };
                let matches = display.to_ascii_lowercase().starts_with(&query) || raw_lower.starts_with(&query);
                (matches, display)
            };
            if matches {
                out.push(SlashEntry {
                    name: display_name,
                    description: one_line(&cmd.about),
                    kind: CommandKind::Skill,
                });
            }
        }
    }

    SlashMenu { entries: out, unavailable, warning }
}

/// Turns a typed or chosen line into a runner `Command` or a `WindowCommand`.
/// Frag's own commands win any name clash; clashing skills stay reachable as `/skill:NAME`.
/// When the skill list comes only from folders, an unknown `/name` is forwarded as `RunCommand`
/// so the Coordinator's driver decides (covering built-in and plugin skills).
pub fn resolve(line: &str, skills: &Skills) -> Result<Resolved> {
    if !line.starts_with('/') {
        ensure!(!line.trim().is_empty(), "the message is empty");
        return Ok(Resolved::Runner(Command::Message(line.to_owned())));
    }
    let rest = &line[1..];
    let (head, args) = match rest.find(char::is_whitespace) {
        Some(at) => (&rest[..at], rest[at..].trim()),
        None => (rest, ""),
    };
    ensure!(!head.is_empty(), "empty slash command");

    match head {
        "mode" => {
            if args.is_empty() { return Ok(Resolved::Window(WindowCommand::Mode)); }
            return Ok(Resolved::Runner(Command::Mode(parse_mode(args)?)));
        }
        "roles" => {
            ensure!(args.is_empty(), "/roles takes no arguments");
            return Ok(Resolved::Window(WindowCommand::Roles));
        }
        "changes" => {
            ensure!(args.is_empty(), "/changes takes no arguments");
            return Ok(Resolved::Window(WindowCommand::Changes));
        }
        "usage" => {
            ensure!(args.is_empty(), "/usage takes no arguments");
            return Ok(Resolved::Window(WindowCommand::Usage));
        }
        "context" => {
            ensure!(args.is_empty(), "/context takes no arguments");
            return Ok(Resolved::Window(WindowCommand::Context));
        }
        "rename" => return Ok(Resolved::Rename((!args.is_empty()).then(|| args.to_owned()))),
        "stop" => {
            ensure!(args.is_empty(), "/stop takes no arguments");
            return Ok(Resolved::Runner(Command::Stop));
        }
        _ => {}
    }

    let (list, source) = match skills {
        Skills::Available { list, source, .. } => (list, *source),
        Skills::Unavailable(reason) => bail!("{}", unavailable_message(reason)),
    };
    let find = |wanted: &str| list.iter().find(|cmd| cmd.name.trim_start_matches('/') == wanted);
    if let Some(wanted) = head.strip_prefix("skill:") {
        ensure!(!wanted.is_empty(), "missing skill name after /skill:");
        if let Some(cmd) = find(wanted).or_else(|| find(head)) {
            let name = cmd.name.trim_start_matches('/').to_owned();
            return Ok(Resolved::Runner(Command::RunCommand {
                name,
                args: args.to_owned(),
                typed: Some(line.to_owned()),
            }));
        }
        if source == SkillSource::Folders {
            return Ok(Resolved::Runner(Command::RunCommand {
                name: wanted.to_owned(),
                args: args.to_owned(),
                typed: Some(line.to_owned()),
            }));
        }
        bail!("unknown skill '{wanted}'");
    }
    if let Some(cmd) = find(head) {
        let name = cmd.name.trim_start_matches('/').to_owned();
        return Ok(Resolved::Runner(Command::RunCommand {
            name,
            args: args.to_owned(),
            typed: Some(line.to_owned()),
        }));
    }
    if source == SkillSource::Folders {
        return Ok(Resolved::Runner(Command::RunCommand {
            name: head.to_owned(),
            args: args.to_owned(),
            typed: Some(line.to_owned()),
        }));
    }
    bail!("unknown command or skill '/{head}'")
}

fn is_frag_command(name: &str) -> bool {
    FRAG_COMMANDS.iter().any(|&(cmd, _)| cmd == name)
}

fn unavailable_message(reason: &str) -> String {
    let reason = reason.trim();
    if reason.is_empty() { "skills unavailable".into() } else { format!("skills unavailable: {reason}") }
}

fn parse_mode(text: &str) -> Result<Mode> {
    let lower = text.to_ascii_lowercase();
    Mode::ALL.into_iter().find(|mode| mode.as_str() == lower)
        .with_context(|| format!("unknown mode '{text}' (use ask, edits, auto, plan, or bypass)"))
}

fn one_line(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    super::report::clip(&flat, MAX_DESCRIPTION)
}

fn skill_folders(paths: &Paths, agent: AgentKind, cwd: &Path, folder_errors: &mut Vec<String>) -> Vec<PathBuf> {
    let shared = paths.home.join(".agents/skills");
    let proj_shared = cwd.join(".agents/skills");
    let mut folders = match agent {
        // Claude Code reads no other folder: a skill it does not know would fail as a command.
        AgentKind::Claude => vec![cwd.join(".claude/skills"), paths.agent_root(AgentKind::Claude).join("skills")],
        AgentKind::Codex => vec![
            proj_shared,
            cwd.join(".codex/skills"),
            paths.agent_root(AgentKind::Codex).join("skills"),
            shared,
        ],
        AgentKind::Agy => {
            let mut list = vec![proj_shared, cwd.join(".gemini/skills")];
            match agy_skills_json(paths, cwd) {
                Ok(extra) => list.extend(extra),
                Err(error) => folder_errors.push(format!("skills.json ({error:#})")),
            }
            list.push(paths.agent_root(AgentKind::Agy).join("config/skills"));
            list.push(shared);
            list
        }
    };
    let mut seen = BTreeSet::new();
    folders.retain(|path| seen.insert(path.clone()));
    folders
}

fn agy_skills_json(paths: &Paths, cwd: &Path) -> Result<Vec<PathBuf>> {
    let file = paths.agent_root(AgentKind::Agy).join("config/skills.json");
    let text = match fs::read_to_string(&file) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", file.display())),
    };
    let parsed: Value = serde_json::from_str(&text)
        .with_context(|| format!("parsing {}", file.display()))?;
    let mut dirs = Vec::new();
    if let Some(entries) = parsed.get("entries") {
        let entries = entries.as_array().with_context(|| format!("{} 'entries' is not a list", file.display()))?;
        for entry in entries {
            let Some(raw) = entry.get("path").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            let path = if let Some(rest) = raw.strip_prefix("~/") {
                paths.home.join(rest)
            } else if raw == "~" {
                paths.home.clone()
            } else {
                let p = Path::new(raw);
                if p.is_absolute() { p.to_owned() } else { cwd.join(p) }
            };
            dirs.push(path);
        }
    }
    Ok(dirs)
}

fn scan_folder(dir: &Path, found: &mut Found, skipped: &mut Vec<String>, folder_errors: &mut Vec<String>) {
    let meta = match fs::metadata(dir) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return,
        Err(error) => {
            folder_errors.push(format!("{}: {error}", dir.display()));
            return;
        }
    };
    if !meta.is_dir() {
        folder_errors.push(format!("{} is not a directory", dir.display()));
        return;
    }

    // An entry may point directly at one skill directory containing SKILL.md.
    let direct = dir.join("SKILL.md");
    let direct_name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("skill");
    match read_skill_file(&direct) {
        Ok(Some(content)) => {
            insert_skill(found, &content, direct_name, direct.clone(), skipped);
            return;
        }
        Ok(None) => {}
        Err(error) => {
            skipped.push(format!("{direct_name} ({error})"));
            return;
        }
    }

    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) => {
            folder_errors.push(format!("{}: {error}", dir.display()));
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                skipped.push(format!("{} ({error})", dir.display()));
                continue;
            }
        };
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else { continue };
        if name_str.starts_with('.') { continue; }
        let path = entry.path();
        match fs::metadata(&path) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => continue,
            // Ignore broken symlinks so one removed shared skill does not hide the rest.
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => {
                skipped.push(format!("{name_str} ({error})"));
                continue;
            }
        }
        let skill_md = path.join("SKILL.md");
        match read_skill_file(&skill_md) {
            Ok(Some(content)) => insert_skill(found, &content, name_str, skill_md, skipped),
            Ok(None) => {}
            Err(error) => skipped.push(format!("{name_str} ({error})")),
        }
    }
}

fn read_skill_file(path: &Path) -> Result<Option<String>> {
    // A pipe of that name would hold up the reader for good.
    let file = match File::options().read(true).custom_flags(libc::O_NONBLOCK).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(file.metadata()?.is_file(), "no regular file");
    let mut buf = Vec::new();
    file.take(MAX_SKILL_BYTES).read_to_end(&mut buf)?;
    let text = String::from_utf8(buf).map_err(|_| anyhow::anyhow!("not valid UTF-8"))?;
    Ok(Some(text))
}

fn insert_skill(found: &mut Found, content: &str, fallback_name: &str, file: PathBuf, skipped: &mut Vec<String>) {
    let (name, about) = match parse_skill_md(content, fallback_name) {
        Ok(parsed) => parsed,
        Err(error) => {
            skipped.push(format!("{fallback_name} ({error})"));
            return;
        }
    };
    let name = name.trim_start_matches('/').to_owned();
    if name.is_empty() || name.chars().any(char::is_whitespace) { return; }
    found.entry(name.clone()).or_insert((AgentCommand { name, about }, file));
}

fn parse_skill_md(content: &str, fallback_name: &str) -> Result<(String, String)> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let lines: Vec<&str> = content.lines().map(|l| l.trim_end_matches('\r')).collect();
    if lines.first().map(|l| l.trim()) != Some("---") {
        return Ok((fallback_name.to_owned(), String::new()));
    }
    let end = lines.iter().skip(1).position(|l| matches!(l.trim(), "---" | "..."))
        .context("unclosed frontmatter")?;
    let fm = &lines[1..=end];
    let mut name: Option<String> = None;
    let mut desc: Option<String> = None;
    let mut i = 0;
    while i < fm.len() {
        let line = fm[i];
        if line.starts_with(' ') || line.starts_with('\t') || line.trim().is_empty() || line.trim_start().starts_with('#') {
            i += 1;
            continue;
        }
        let Some((key, rest)) = line.split_once(':') else {
            i += 1;
            continue;
        };
        let key = key.trim();
        let value = rest.trim();
        i += 1;
        match key {
            "name" => {
                let parsed = unquote(value);
                if !parsed.is_empty() { name = Some(parsed); }
            }
            "description" => {
                let block = matches!(value, "|" | ">" | "|-" | ">-" | "|+" | ">+" | "");
                let mut parts = Vec::new();
                if !block { parts.push(unquote(value)); }
                while i < fm.len() {
                    let next = fm[i];
                    if next.starts_with(' ') || next.starts_with('\t') {
                        let trimmed = next.trim();
                        if !trimmed.is_empty() { parts.push(trimmed.to_owned()); }
                        i += 1;
                    } else if next.trim().is_empty() && fm.get(i + 1).is_some_and(|l| l.starts_with(' ') || l.starts_with('\t')) {
                        i += 1;
                    } else {
                        break;
                    }
                }
                desc = Some(one_line(&parts.join(" ")));
            }
            _ => {}
        }
    }
    Ok((name.unwrap_or_else(|| fallback_name.to_owned()), desc.unwrap_or_default()))
}

fn unquote(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"')) || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        trimmed[1..trimmed.len() - 1].trim().to_owned()
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn skill(name: &str, about: &str) -> AgentCommand {
        AgentCommand { name: name.into(), about: about.into() }
    }

    #[test]
    fn slash_lists_frag_commands_then_skills() {
        let skills = Skills::from_protocol(vec![
            skill("review", "Review diff\nwith details"),
            skill("migrate", "Run DB\tmigrations"),
            skill("caveman:caveman", "Terse mode"),
        ]);

        // Empty prefix lists all of frag.s commands first, then all skills.
        let all = entries("/", &skills);
        assert_eq!(all.unavailable, None);
        let names: Vec<(&str, CommandKind)> = all.entries.iter().map(|e| (e.name.as_str(), e.kind)).collect();
        assert_eq!(names, [
            ("mode", CommandKind::Frag),
            ("roles", CommandKind::Frag),
            ("changes", CommandKind::Frag),
            ("usage", CommandKind::Frag),
            ("context", CommandKind::Frag),
            ("rename", CommandKind::Frag),
            ("stop", CommandKind::Frag),
            ("review", CommandKind::Skill),
            ("migrate", CommandKind::Skill),
            ("caveman:caveman", CommandKind::Skill),
        ]);
        // Descriptions are single-line.
        for entry in &all.entries {
            assert!(!entry.description.contains('\n') && !entry.description.contains('\t'), "{entry:?}");
        }
        assert_eq!(all.entries[7].description, "Review diff with details");
        assert_eq!(all.entries[8].description, "Run DB migrations");

        // Filtered while typing: frag command still precedes matching skill.
        let m = entries("/m", &skills);
        let m_names: Vec<(&str, CommandKind)> = m.entries.iter().map(|e| (e.name.as_str(), e.kind)).collect();
        assert_eq!(m_names, [("mode", CommandKind::Frag), ("migrate", CommandKind::Skill)]);

        // Prefix without leading slash works identically and is case-insensitive.
        assert_eq!(entries("REV", &skills).entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["review"]);

        // Typing arguments closes the slash list.
        assert!(entries("/review lib.rs", &skills).entries.is_empty());

        // Failed skill read shows "skills unavailable" with reason; frag commands stay usable.
        let failed = Skills::Unavailable("permission denied".into());
        let menu = entries("/", &failed);
        assert_eq!(menu.unavailable.as_deref(), Some("skills unavailable: permission denied"));
        assert_eq!(menu.entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["mode", "roles", "changes", "usage", "context", "rename", "stop"]);
        assert_eq!(resolve("/rename", &failed).unwrap(), Resolved::Rename(None));
        assert_eq!(resolve("/rename  Omni PR 19 ", &failed).unwrap(), Resolved::Rename(Some("Omni PR 19".into())));
        assert_eq!(resolve("/stop", &failed).unwrap(), Resolved::Runner(Command::Stop));
        assert_eq!(resolve("/mode auto", &failed).unwrap(), Resolved::Runner(Command::Mode(Mode::Auto)));
        assert_eq!(resolve("/roles", &failed).unwrap(), Resolved::Window(WindowCommand::Roles));
        assert_eq!(resolve("/changes", &failed).unwrap(), Resolved::Window(WindowCommand::Changes));
        assert_eq!(resolve("/context", &failed).unwrap(), Resolved::Window(WindowCommand::Context));
        assert!(resolve("/context now", &failed).is_err());
        let err = resolve("/review", &failed).unwrap_err().to_string();
        assert!(err.contains("skills unavailable") && err.contains("permission denied"), "{err}");
    }

    #[test]
    fn frag_command_wins_a_name_clash() {
        let skills = Skills::from_protocol(vec![
            skill("stop", "Agent stop skill"),
            skill("mode", "Agent mode skill"),
            skill("review", "Review code"),
        ]);

        // Frag command wins in the menu; clashing skills are listed under skill:NAME.
        let all = entries("/", &skills);
        let names: Vec<(&str, CommandKind)> = all.entries.iter().map(|e| (e.name.as_str(), e.kind)).collect();
        assert_eq!(names, [
            ("mode", CommandKind::Frag),
            ("roles", CommandKind::Frag),
            ("changes", CommandKind::Frag),
            ("usage", CommandKind::Frag),
            ("context", CommandKind::Frag),
            ("rename", CommandKind::Frag),
            ("stop", CommandKind::Frag),
            ("skill:stop", CommandKind::Skill),
            ("skill:mode", CommandKind::Skill),
            ("review", CommandKind::Skill),
        ]);

        // Typing /stop lists frag's stop first, with skill:stop discoverable after it.
        let stop_menu = entries("/stop", &skills);
        assert_eq!(
            stop_menu.entries.iter().map(|e| (e.name.as_str(), e.kind)).collect::<Vec<_>>(),
            [("stop", CommandKind::Frag), ("skill:stop", CommandKind::Skill)]
        );

        // Typing /skill:st filters to the clashing skill.
        let explicit_menu = entries("/skill:st", &skills);
        assert_eq!(
            explicit_menu.entries.iter().map(|e| (e.name.as_str(), e.kind)).collect::<Vec<_>>(),
            [("skill:stop", CommandKind::Skill)]
        );

        // Resolving /stop or /mode always chooses frag's own command.
        assert_eq!(resolve("/stop", &skills).unwrap(), Resolved::Runner(Command::Stop));
        assert_eq!(resolve("/mode", &skills).unwrap(), Resolved::Window(WindowCommand::Mode));
        assert_eq!(resolve("/mode plan", &skills).unwrap(), Resolved::Runner(Command::Mode(Mode::Plan)));

        // The clashing skill stays reachable via /skill:NAME and preserves exact typed text.
        assert_eq!(
            resolve("/skill:stop   now", &skills).unwrap(),
            Resolved::Runner(Command::RunCommand {
                name: "stop".into(),
                args: "now".into(),
                typed: Some("/skill:stop   now".into()),
            })
        );
        assert_eq!(
            resolve("/skill:mode", &skills).unwrap(),
            Resolved::Runner(Command::RunCommand {
                name: "mode".into(),
                args: String::new(),
                typed: Some("/skill:mode".into()),
            })
        );
        // Non-clashing skills work both directly and via /skill:NAME.
        assert_eq!(
            resolve("/review lib.rs", &skills).unwrap(),
            Resolved::Runner(Command::RunCommand {
                name: "review".into(),
                args: "lib.rs".into(),
                typed: Some("/review lib.rs".into()),
            })
        );
        assert_eq!(
            resolve("/skill:review lib.rs", &skills).unwrap(),
            Resolved::Runner(Command::RunCommand {
                name: "review".into(),
                args: "lib.rs".into(),
                typed: Some("/skill:review lib.rs".into()),
            })
        );
    }

    #[test]
    fn discover_skills_reads_live_folders_and_reports_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let cwd = home.join("project");
        fs::create_dir_all(&cwd).unwrap();
        let paths = Paths::with_home(home);

        // Shared skill in ~/.agents/skills
        let shared = home.join(".agents/skills/shared-one");
        fs::create_dir_all(&shared).unwrap();
        fs::write(shared.join("SKILL.md"), "---\nname: shared-one\ndescription: Shared\n  multiline\n---\nBody\n").unwrap();

        // Claude own skill + project skill
        let claude_own = home.join(".claude/skills/claude-only");
        fs::create_dir_all(&claude_own).unwrap();
        fs::write(claude_own.join("SKILL.md"), "---\nname: claude-only\ndescription: \"Claude skill\"\n---\n").unwrap();
        let proj = cwd.join(".claude/skills/proj-skill");
        fs::create_dir_all(&proj).unwrap();
        fs::write(proj.join("SKILL.md"), "---\ndescription: Project skill\n---\n").unwrap();

        let Skills::Available { list: claude_skills, source: SkillSource::Folders, warning: None } =
            discover_skills(&paths, AgentKind::Claude, &cwd) else {
            panic!("expected Claude skills");
        };
        assert_eq!(claude_skills, vec![
            skill("claude-only", "Claude skill"),
            skill("proj-skill", "Project skill"),
        ], "Claude Code does not read .agents/skills");

        // Codex own skill + project .agents/skills
        let codex_own = home.join(".codex/skills/codex-only");
        fs::create_dir_all(&codex_own).unwrap();
        fs::write(codex_own.join("SKILL.md"), "---\nname: codex-only\ndescription: Codex skill\n---\n").unwrap();
        let proj_agents = cwd.join(".agents/skills/repo-skill");
        fs::create_dir_all(&proj_agents).unwrap();
        fs::write(proj_agents.join("SKILL.md"), "---\nname: repo-skill\ndescription: Repo skill\n---\n").unwrap();

        let Skills::Available { list: codex_skills, source: SkillSource::Folders, warning: None } =
            discover_skills(&paths, AgentKind::Codex, &cwd) else {
            panic!("expected Codex skills");
        };
        assert_eq!(codex_skills, vec![
            skill("codex-only", "Codex skill"),
            skill("repo-skill", "Repo skill"),
            skill("shared-one", "Shared multiline"),
        ]);

        // Agy own config/skills + config/skills.json
        let agy_own = home.join(".gemini/config/skills/agy-only");
        fs::create_dir_all(&agy_own).unwrap();
        fs::write(agy_own.join("SKILL.md"), "---\nname: agy-only\ndescription: Agy skill\n---\n").unwrap();
        let extra = home.join("extra-skills/from-json");
        fs::create_dir_all(&extra).unwrap();
        fs::write(extra.join("SKILL.md"), "---\nname: from-json\ndescription: From JSON\n---\n").unwrap();
        fs::write(home.join(".gemini/config/skills.json"), r#"{"entries":[{"path":"~/extra-skills"}]}"#).unwrap();

        let Skills::Available { list: agy_skills, source: SkillSource::Folders, warning: None } =
            discover_skills(&paths, AgentKind::Agy, &cwd) else {
            panic!("expected Agy skills");
        };
        assert_eq!(agy_skills, vec![
            skill("agy-only", "Agy skill"),
            skill("from-json", "From JSON"),
            skill("repo-skill", "Repo skill"),
            skill("shared-one", "Shared multiline"),
        ]);

        // Corrupt skills.json does not hide other readable skills; reports warning.
        fs::write(home.join(".gemini/config/skills.json"), "{broken json").unwrap();
        let partial = discover_skills(&paths, AgentKind::Agy, &cwd);
        assert!(partial.warning().is_some_and(|w| w.contains("skills.json")), "{partial:?}");
        assert!(entries("/", &partial).entries.iter().any(|e| e.name == "agy-only"));

        // Block-scalar YAML description.
        let block = cwd.join(".claude/skills/block-desc");
        fs::create_dir_all(&block).unwrap();
        fs::write(block.join("SKILL.md"), "---\nname: block-desc\ndescription: >-\n  First line\n  second line\n---\n").unwrap();
        let Skills::Available { list: claude_more, .. } = discover_skills(&paths, AgentKind::Claude, &cwd) else {
            panic!("expected Claude skills");
        };
        assert!(claude_more.contains(&skill("block-desc", "First line second line")), "{claude_more:?}");

        // When no skills load and a folder root is broken, reports skills unavailable.
        let empty_home = tempfile::tempdir().unwrap();
        let empty_cwd = empty_home.path().join("project");
        fs::create_dir_all(&empty_cwd).unwrap();
        fs::create_dir_all(empty_home.path().join(".codex")).unwrap();
        fs::write(empty_home.path().join(".codex/skills"), "not a directory").unwrap();
        let bad_dir = discover_skills(&Paths::with_home(empty_home.path()), AgentKind::Codex, &empty_cwd);
        assert!(bad_dir.unavailable_notice().is_some_and(|m| m.contains("skills unavailable") && m.contains("not a directory")));
    }

    #[test]
    fn a_skill_file_that_is_a_pipe_does_not_hold_up_the_scan() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("project");
        for name in ["pipe", "good"] { fs::create_dir_all(cwd.join(".agents/skills").join(name)).unwrap(); }
        fs::write(cwd.join(".agents/skills/good/SKILL.md"), "---\nname: good\ndescription: Fine\n---\n").unwrap();
        let pipe = std::ffi::CString::new(cwd.join(".agents/skills/pipe/SKILL.md").to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        let (done, ready) = std::sync::mpsc::channel();
        let paths = Paths::with_home(tmp.path());
        std::thread::spawn(move || done.send(discover_skills(&paths, AgentKind::Codex, &cwd)));
        let skills = ready.recv_timeout(std::time::Duration::from_secs(3)).expect("the scan waits for the pipe");
        assert!(entries("/", &skills).entries.iter().any(|e| e.name == "good"));
        assert!(skills.warning().is_some_and(|w| w.contains("pipe") && w.contains("no regular file")), "{skills:?}");
    }

    #[test]
    fn broken_skill_md_is_skipped_without_hiding_others() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let cwd = home.join("project");
        fs::create_dir_all(&cwd).unwrap();
        let paths = Paths::with_home(home);

        // One valid skill, one invalid-UTF-8 SKILL.md, one unclosed frontmatter SKILL.md.
        let good = home.join(".agents/skills/good-skill");
        fs::create_dir_all(&good).unwrap();
        fs::write(good.join("SKILL.md"), "---\nname: good-skill\ndescription: Works fine\n---\nBody\n").unwrap();

        let bad_utf8 = home.join(".agents/skills/bad-utf8");
        fs::create_dir_all(&bad_utf8).unwrap();
        fs::write(bad_utf8.join("SKILL.md"), [0xff, 0xfe, 0xfd]).unwrap();

        let bad_fm = home.join(".agents/skills/bad-fm");
        fs::create_dir_all(&bad_fm).unwrap();
        fs::write(bad_fm.join("SKILL.md"), "---\nname: bad-fm\ndescription: unclosed\n").unwrap();

        let skills = discover_skills(&paths, AgentKind::Agy, &cwd);
        let menu = entries("/", &skills);
        // Valid skill is NOT hidden by broken ones.
        assert!(menu.entries.iter().any(|e| e.name == "good-skill" && e.kind == CommandKind::Skill), "{menu:?}");
        // One-line notice names what was skipped (not unavailable).
        assert_eq!(menu.unavailable, None);
        let warning = menu.warning.as_deref().expect("expected skip warning");
        assert!(!warning.contains('\n') && warning.contains("skipped") && warning.contains("bad-utf8") && warning.contains("bad-fm"), "{warning}");
        // Built-in / plugin skill not in folders is NOT refused in folder-only mode.
        assert_eq!(
            resolve("/grill-me now", &skills).unwrap(),
            Resolved::Runner(Command::RunCommand {
                name: "grill-me".into(),
                args: "now".into(),
                typed: Some("/grill-me now".into()),
            })
        );
        // In protocol mode, unknown skills ARE refused.
        let proto = Skills::from_protocol(vec![skill("good-skill", "Works fine")]);
        assert!(resolve("/grill-me now", &proto).is_err());
    }
}
