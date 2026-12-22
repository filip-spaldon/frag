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
use std::path::{Path, PathBuf};

/// Max bytes read from one `SKILL.md` file when scanning skill folders.
const MAX_SKILL_BYTES: u64 = 256 * 1024;
/// Max characters kept in a single-line menu description.
const MAX_DESCRIPTION: usize = 240;

/// Frag's own crew commands (design §6.5).
pub const FRAG_COMMANDS: [(&str, &str); 4] = [
    ("mode", "Change the crew's permission mode"),
    ("roles", "Show or edit the crew's roles"),
    ("changes", "Show files changed by the crew"),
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
    /// Present when skills could not be read: `"skills unavailable: <reason>"`.
    pub unavailable: Option<String>,
}

/// Live skill catalog of the Coordinator's agent: from its protocol when running, or from its skill folders.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Skills {
    Available(Vec<AgentCommand>),
    Unavailable(String),
}

impl Skills {
    pub fn from_result(result: Result<Vec<AgentCommand>>) -> Self {
        match result {
            Ok(list) => Self::Available(list),
            Err(error) => Self::Unavailable(format!("{error:#}")),
        }
    }

    /// `"skills unavailable: <reason>"` when live skills could not be read.
    pub fn unavailable_notice(&self) -> Option<String> {
        match self {
            Self::Available(_) => None,
            Self::Unavailable(reason) => Some(unavailable_message(reason)),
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
}

/// What a submitted input line resolves to.
#[derive(Clone, Debug, PartialEq)]
pub enum Resolved {
    /// Send to the crew runner inbox (`db::send`).
    Runner(Command),
    /// Handle locally in the crew window.
    Window(WindowCommand),
}

/// Reads the live skill folders of `agent` for `cwd` (read-only, no cache).
pub fn discover_skills(paths: &Paths, agent: AgentKind, cwd: &Path) -> Skills {
    Skills::from_result(discover_skills_inner(paths, agent, cwd))
}

/// Lists frag's own commands first and then matching skills for `prefix` (with or without leading `/`).
pub fn entries(prefix: &str, skills: &Skills) -> SlashMenu {
    let raw = prefix.strip_prefix('/').unwrap_or(prefix);
    let unavailable = skills.unavailable_notice();
    if raw.chars().any(char::is_whitespace) {
        return SlashMenu { entries: Vec::new(), unavailable };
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

    if let Skills::Available(list) = skills {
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

    SlashMenu { entries: out, unavailable }
}

/// Turns a typed or chosen line into a runner `Command` or a `WindowCommand`.
/// Frag's own commands win any name clash; clashing skills stay reachable as `/skill:NAME`.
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
        "stop" => {
            ensure!(args.is_empty(), "/stop takes no arguments");
            return Ok(Resolved::Runner(Command::Stop));
        }
        _ => {}
    }

    let list = match skills {
        Skills::Available(list) => list,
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

fn discover_skills_inner(paths: &Paths, agent: AgentKind, cwd: &Path) -> Result<Vec<AgentCommand>> {
    let folders = skill_folders(paths, agent, cwd)?;
    let mut found: BTreeMap<String, AgentCommand> = BTreeMap::new();
    for dir in folders {
        scan_folder(&dir, &mut found)?;
    }
    Ok(found.into_values().collect())
}

fn skill_folders(paths: &Paths, agent: AgentKind, cwd: &Path) -> Result<Vec<PathBuf>> {
    let shared = paths.home.join(".agents/skills");
    let proj_shared = cwd.join(".agents/skills");
    let mut folders = match agent {
        AgentKind::Claude => vec![
            cwd.join(".claude/skills"),
            proj_shared,
            paths.agent_root(AgentKind::Claude).join("skills"),
            shared,
        ],
        AgentKind::Codex => vec![
            proj_shared,
            cwd.join(".codex/skills"),
            paths.agent_root(AgentKind::Codex).join("skills"),
            shared,
        ],
        AgentKind::Agy => {
            let mut list = vec![proj_shared, cwd.join(".gemini/skills")];
            list.extend(agy_skills_json(paths, cwd)?);
            list.push(paths.agent_root(AgentKind::Agy).join("config/skills"));
            list.push(shared);
            list
        }
    };
    let mut seen = BTreeSet::new();
    folders.retain(|path| seen.insert(path.clone()));
    Ok(folders)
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

fn scan_folder(dir: &Path, found: &mut BTreeMap<String, AgentCommand>) -> Result<()> {
    let meta = match fs::metadata(dir) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", dir.display())),
    };
    ensure!(meta.is_dir(), "{} is not a directory", dir.display());

    // An entry may point directly at one skill directory containing SKILL.md.
    let direct = dir.join("SKILL.md");
    if let Some(content) = read_skill_file(&direct)? {
        let fallback = dir.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        insert_skill(found, &content, fallback);
        return Ok(());
    }

    let entries = fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("reading {}", dir.display()))?;
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else { continue };
        if name_str.starts_with('.') { continue; }
        let path = entry.path();
        match fs::metadata(&path) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => continue,
            // Ignore broken symlinks so one removed shared skill does not hide the rest.
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
        }
        let skill_md = path.join("SKILL.md");
        if let Some(content) = read_skill_file(&skill_md)? {
            insert_skill(found, &content, name_str);
        }
    }
    Ok(())
}

fn read_skill_file(path: &Path) -> Result<Option<String>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let mut buf = Vec::new();
    file.take(MAX_SKILL_BYTES).read_to_end(&mut buf)
        .with_context(|| format!("reading {}", path.display()))?;
    let text = String::from_utf8(buf)
        .with_context(|| format!("{} is not valid UTF-8", path.display()))?;
    Ok(Some(text))
}

fn insert_skill(found: &mut BTreeMap<String, AgentCommand>, content: &str, fallback_name: &str) {
    let (name, about) = parse_skill_md(content, fallback_name);
    let name = name.trim_start_matches('/').to_owned();
    if name.is_empty() || name.chars().any(char::is_whitespace) { return; }
    found.entry(name.clone()).or_insert(AgentCommand { name, about });
}

fn parse_skill_md(content: &str, fallback_name: &str) -> (String, String) {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let lines: Vec<&str> = content.lines().map(|l| l.trim_end_matches('\r')).collect();
    if lines.first().map(|l| l.trim()) != Some("---") {
        return (fallback_name.to_owned(), String::new());
    }
    let Some(end) = lines.iter().skip(1).position(|l| matches!(l.trim(), "---" | "...")) else {
        return (fallback_name.to_owned(), String::new());
    };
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
    (name.unwrap_or_else(|| fallback_name.to_owned()), desc.unwrap_or_default())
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
        let skills = Skills::Available(vec![
            skill("review", "Review diff\nwith details"),
            skill("migrate", "Run DB\tmigrations"),
            skill("caveman:caveman", "Terse mode"),
        ]);

        // Empty prefix lists all 4 frag commands first, then all skills.
        let all = entries("/", &skills);
        assert_eq!(all.unavailable, None);
        let names: Vec<(&str, CommandKind)> = all.entries.iter().map(|e| (e.name.as_str(), e.kind)).collect();
        assert_eq!(names, [
            ("mode", CommandKind::Frag),
            ("roles", CommandKind::Frag),
            ("changes", CommandKind::Frag),
            ("stop", CommandKind::Frag),
            ("review", CommandKind::Skill),
            ("migrate", CommandKind::Skill),
            ("caveman:caveman", CommandKind::Skill),
        ]);
        // Descriptions are single-line.
        for entry in &all.entries {
            assert!(!entry.description.contains('\n') && !entry.description.contains('\t'), "{entry:?}");
        }
        assert_eq!(all.entries[4].description, "Review diff with details");
        assert_eq!(all.entries[5].description, "Run DB migrations");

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
        assert_eq!(menu.entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["mode", "roles", "changes", "stop"]);
        assert_eq!(resolve("/stop", &failed).unwrap(), Resolved::Runner(Command::Stop));
        assert_eq!(resolve("/mode auto", &failed).unwrap(), Resolved::Runner(Command::Mode(Mode::Auto)));
        assert_eq!(resolve("/roles", &failed).unwrap(), Resolved::Window(WindowCommand::Roles));
        assert_eq!(resolve("/changes", &failed).unwrap(), Resolved::Window(WindowCommand::Changes));
        let err = resolve("/review", &failed).unwrap_err().to_string();
        assert!(err.contains("skills unavailable") && err.contains("permission denied"), "{err}");
    }

    #[test]
    fn frag_command_wins_a_name_clash() {
        let skills = Skills::Available(vec![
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

        let Skills::Available(claude_skills) = discover_skills(&paths, AgentKind::Claude, &cwd) else {
            panic!("expected Claude skills");
        };
        assert_eq!(claude_skills, vec![
            skill("claude-only", "Claude skill"),
            skill("proj-skill", "Project skill"),
            skill("shared-one", "Shared multiline"),
        ]);

        // Codex own skill + project .agents/skills
        let codex_own = home.join(".codex/skills/codex-only");
        fs::create_dir_all(&codex_own).unwrap();
        fs::write(codex_own.join("SKILL.md"), "---\nname: codex-only\ndescription: Codex skill\n---\n").unwrap();
        let proj_agents = cwd.join(".agents/skills/repo-skill");
        fs::create_dir_all(&proj_agents).unwrap();
        fs::write(proj_agents.join("SKILL.md"), "---\nname: repo-skill\ndescription: Repo skill\n---\n").unwrap();

        let Skills::Available(codex_skills) = discover_skills(&paths, AgentKind::Codex, &cwd) else {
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

        let Skills::Available(agy_skills) = discover_skills(&paths, AgentKind::Agy, &cwd) else {
            panic!("expected Agy skills");
        };
        assert_eq!(agy_skills, vec![
            skill("agy-only", "Agy skill"),
            skill("from-json", "From JSON"),
            skill("repo-skill", "Repo skill"),
            skill("shared-one", "Shared multiline"),
        ]);

        // Corrupt skills.json reports Unavailable with reason.
        fs::write(home.join(".gemini/config/skills.json"), "{broken json").unwrap();
        let broken = discover_skills(&paths, AgentKind::Agy, &cwd);
        let notice = broken.unavailable_notice().expect("expected unavailable");
        assert!(notice.starts_with("skills unavailable: "), "{notice}");

        // Block-scalar YAML description and non-directory skill root error.
        let block = cwd.join(".claude/skills/block-desc");
        fs::create_dir_all(&block).unwrap();
        fs::write(block.join("SKILL.md"), "---\nname: block-desc\ndescription: >-\n  First line\n  second line\n---\n").unwrap();
        let Skills::Available(claude_more) = discover_skills(&paths, AgentKind::Claude, &cwd) else { panic!("expected Claude skills") };
        assert!(claude_more.contains(&skill("block-desc", "First line second line")), "{claude_more:?}");

        fs::remove_dir_all(home.join(".codex/skills")).unwrap();
        fs::write(home.join(".codex/skills"), "not a directory").unwrap();
        let bad_dir = discover_skills(&paths, AgentKind::Codex, &cwd);
        assert!(bad_dir.unavailable_notice().is_some_and(|m| m.contains("skills unavailable") && m.contains("not a directory")));
    }
}
