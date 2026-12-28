//! Slash commands of frag and of the Coordinator's agent, and its live skills, for the crew window (no drawing).

use super::db::Command;
use super::def::Mode;
use super::driver::AgentCommand;
use super::later::{self, Timer};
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
pub const FRAG_COMMANDS: [(&str, &str); 16] = [
    ("mode", "Change the crew's permission mode"),
    ("roles", "Show the crew's roles"),
    ("changes", "Show files changed by the crew"),
    ("usage", "Show the limits and the usage of every agent"),
    ("context", "Show how full the context of every role is, and make room"),
    ("compact", "Free the context of the Coordinator, of a ROLE or of all, by summing up what is in it"),
    ("next", "Put TEXT behind the work as a task of its own; without a text show what waits"),
    ("btw", "Ask about the work without disturbing the crew"),
    ("goal", "Work until TEXT is done; without a text show the goal"),
    ("loop", "Repeat a message or a command: /loop 30m TEXT"),
    ("schedule", "Send a message or a command later: /schedule 18:00 TEXT"),
    ("plan", "Plan TEXT before anything changes"),
    ("review", "Review the changes that are not committed, or what TEXT says"),
    ("init", "Write the project's instructions for agents"),
    ("rename", "Rename the session; without a text a model names it by its content"),
    ("stop", "Stop the running turn, the goal and waiting messages"),
];

/// The same in Solo: the agents stand where the roles are, and no description speaks of them.
pub const SOLO_COMMANDS: [(&str, &str); 18] = [
    ("mode", "Change the permission mode"),
    ("agent", "Choose the agent, and the models of those that help it"),
    ("model", "Choose the model: /model [AGENT] [MODEL]"),
    ("effort", "Choose the effort: /effort [AGENT] [EFFORT]"),
    ("changes", "Show the files that changed"),
    ("usage", "Show the limits and the usage of every agent"),
    ("context", "Show how full the context is, and make room"),
    ("compact", "Free the context by summing up what is in it: /compact [AGENT|all]"),
    ("next", "Put TEXT behind the work as a task of its own; without a text show what waits"),
    ("btw", "Ask about the work without disturbing it"),
    ("goal", "Work until TEXT is done; without a text show the goal"),
    ("loop", "Repeat a message or a command: /loop 30m TEXT"),
    ("schedule", "Send a message or a command later: /schedule 18:00 TEXT"),
    ("plan", "Plan TEXT before anything changes"),
    ("review", "Review the changes that are not committed, or what TEXT says"),
    ("init", "Write the project's instructions for agents"),
    ("rename", "Rename the session; without a text a model names it by its content"),
    ("stop", "Stop the running turn, the goal and waiting messages"),
];

/// Commands every agent gets: its own of that name, else frag tells it what to do (`prompts::instead`).
pub const FOR_EVERY_AGENT: [&str; 3] = ["plan", "review", "init"];

/// Of the commands built into Claude Code, those that work in a crew. The others change its session, its settings or its
/// window, which here are frag's, or go on after the turn.
pub const CLAUDE_COMMANDS: [&str; 12] = ["claude-api", "code-review", "dataviz", "deep-research", "init", "insights", "recap", "run",
    "security-review", "simplify", "team-onboarding", "verify"];

/// Commands of Agy that cannot work in a crew: jobs begin when the Coordinator's turn ends, which a goal puts off, and nobody
/// hears a timer between two turns. frag has its own for all agents.
pub const AGY_LEFT_OUT: [&str; 2] = ["goal", "schedule"];

/// Of the commands of Copilot, those that work in a crew. The others change its permissions, its session or its settings, or plan
/// work for later. Its own `plan` would leave the session in a mode that changes nothing; frag has one for all agents.
pub const COPILOT_COMMANDS: [&str; 5] = ["blame", "chronicle", "research", "rubber-duck", "security-review"];

/// A command in the list for `/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlashEntry {
    /// Text after `/`.
    pub name: String,
    pub description: String,
    /// Of the Coordinator's agent, not frag's.
    pub own: bool,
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
    /// `/roles`: open the roles view. In Solo `/agent`: the same page with the agents.
    Roles,
    /// `/changes`: open the changes view.
    Changes,
    /// `/usage`: open the usage dialog.
    Usage,
    /// `/context`: open the page with the context of each role.
    Context,
    /// `/goal`, `/loop` or `/schedule` without an argument: what the crew goes on with by itself.
    Later,
    /// `/next` without an argument: the tasks that wait.
    Next,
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
    Btw(String),
    /// Solo's `/model` and `/effort`, of the agent the user talks to or of a named one. No value: a list to choose from.
    Spec { effort: bool, of: Option<AgentKind>, value: Option<String> },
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

/// No command of Solo, also not when its agent has one of this name.
const ROLES: &str = "roles";

/// The commands that begin with `prefix` (with or without leading `/`): frag's, then those of the Coordinator's agent among
/// `live`. The skills have their list behind `@`.
pub fn entries(solo: bool, prefix: &str, live: &[AgentCommand]) -> Vec<SlashEntry> {
    let commands: &[(&str, &str)] = if solo { &SOLO_COMMANDS } else { &FRAG_COMMANDS };
    let query = prefix.strip_prefix('/').unwrap_or(prefix).to_ascii_lowercase();
    // Of a plugin's command, `plugin:command`, both names count.
    let begins = |name: &str| name.to_ascii_lowercase().starts_with(&query) || name.split_once(':').is_some_and(|(_, own)| own.to_ascii_lowercase().starts_with(&query));
    let frag = commands.iter().filter(|(name, _)| begins(name))
        .map(|&(name, about)| SlashEntry { name: name.into(), description: about.into(), own: false });
    let own = live.iter().filter(|command| !command.skill && begins(&command.name) && !(solo && command.name == ROLES) && !commands.iter().any(|(name, _)| *name == command.name))
        .map(|command| SlashEntry { name: command.name.clone(), description: one_line(&command.about), own: true });
    frag.chain(own).collect()
}

/// Whether `name` is a command among those of an agent.
pub fn check(name: &str, known: &[AgentCommand]) -> Result<()> {
    if known.iter().any(|command| !command.skill && command.name == name) { return Ok(()); }
    ensure!(!known.iter().any(|command| command.name == name), "'/{name}' is a skill: name it with @{name}");
    bail!("unknown command '/{name}': / lists the commands that work here, @ the skills")
}

/// Turns a typed or chosen line into a runner `Command` or a `WindowCommand`. frag's own commands win a name clash. `live`:
/// what the Coordinator's agent knows while it runs; until then only its start can tell. A skill is named with `@`.
pub fn resolve(line: &str, live: Option<&[AgentCommand]>) -> Result<Resolved> { resolve_in(false, line, live) }

/// The same in a session that is Solo or not.
pub fn resolve_in(solo: bool, line: &str, live: Option<&[AgentCommand]>) -> Result<Resolved> {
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

    if solo {
        match head {
            ROLES => bail!("unknown command '/roles': / lists the commands that work here, @ the skills"),
            "agent" => {
                ensure!(args.is_empty(), "/agent takes no arguments");
                return Ok(Resolved::Window(WindowCommand::Roles));
            }
            "model" | "effort" => {
                let mut words = args.split_whitespace().peekable();
                let of = words.peek().and_then(|word| AgentKind::parse(&word.to_lowercase()));
                if of.is_some() { words.next(); }
                let value = words.next().map(str::to_owned);
                ensure!(words.next().is_none(), "/{head} takes one word, or an agent and one word");
                return Ok(Resolved::Spec { effort: head == "effort", of, value });
            }
            "compact" => return Ok(Resolved::Runner(match args.to_lowercase().as_str() {
                "" => Command::MakeRoom { role: super::def::COORDINATOR.into() },
                "all" => Command::MakeRoomAll,
                agent if AgentKind::parse(agent).is_some() => Command::MakeRoom { role: agent.into() },
                _ => bail!("/compact takes nothing, an agent or all"),
            })),
            _ => {}
        }
    }

    match head {
        "btw" => Ok(Resolved::Btw(args.to_owned())),
        "mode" => {
            if args.is_empty() { return Ok(Resolved::Window(WindowCommand::Mode)); }
            Ok(Resolved::Runner(Command::Mode(parse_mode(args)?)))
        }
        "roles" => {
            ensure!(args.is_empty(), "/roles takes no arguments");
            Ok(Resolved::Window(WindowCommand::Roles))
        }
        "changes" => {
            ensure!(args.is_empty(), "/changes takes no arguments");
            Ok(Resolved::Window(WindowCommand::Changes))
        }
        "usage" => {
            ensure!(args.is_empty(), "/usage takes no arguments");
            Ok(Resolved::Window(WindowCommand::Usage))
        }
        "context" => {
            ensure!(args.is_empty(), "/context takes no arguments");
            Ok(Resolved::Window(WindowCommand::Context))
        }
        "compact" => Ok(Resolved::Runner(match args.to_lowercase().as_str() {
            "" => Command::MakeRoom { role: super::def::COORDINATOR.into() },
            "all" => Command::MakeRoomAll,
            role => Command::MakeRoom { role: role.into() },
        })),
        "goal" => Ok(match args.to_ascii_lowercase().as_str() {
            "" => Resolved::Window(WindowCommand::Later),
            "stop" | "off" | "clear" => Resolved::Runner(Command::Goal(None)),
            _ => Resolved::Runner(Command::Goal(Some(args.to_owned()))),
        }),
        "loop" | "schedule" if args.is_empty() => Ok(Resolved::Window(WindowCommand::Later)),
        "loop" | "schedule" => {
            let now = crate::model::now_ms();
            // A loop begins at once.
            let (at, every, text) = if head == "loop" {
                let (every, text) = later::parse_loop(args)?;
                (now, Some(every), text)
            } else {
                later::parse_schedule(args, now)?
            };
            let command = match resolve_in(solo, text, live)? {
                Resolved::Runner(command @ (Command::Message(_) | Command::RunCommand { .. } | Command::MakeRoom { .. } | Command::MakeRoomAll | Command::Goal(Some(_)))) => command,
                _ => bail!("'{text}' cannot come later: only a message, a goal, /compact and the commands of the agent can"),
            };
            Ok(Resolved::Runner(Command::Later(Box::new(Timer { text: text.to_owned(), command, at, every, made: now }))))
        }
        "next" => {
            if args.is_empty() { return Ok(Resolved::Window(WindowCommand::Next)); }
            Ok(Resolved::Runner(Command::Next { text: args.to_owned(), images: Vec::new(), numbers: Vec::new() }))
        }
        "rename" => Ok(Resolved::Rename((!args.is_empty()).then(|| args.to_owned()))),
        "stop" => {
            ensure!(args.is_empty(), "/stop takes no arguments");
            Ok(Resolved::Runner(Command::Stop))
        }
        _ => {
            if !FOR_EVERY_AGENT.contains(&head) { live.map_or(Ok(()), |live| check(head, live))?; }
            Ok(Resolved::Runner(Command::RunCommand { name: head.to_owned(), args: args.to_owned(), typed: Some(line.to_owned()) }))
        }
    }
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
        AgentKind::Copilot => {
            let root = paths.agent_root(AgentKind::Copilot);
            let mut list = vec![cwd.join(".github/skills"), proj_shared, cwd.join(".claude/skills"), root.join("skills")];
            // With a home elsewhere it leaves the shared ones out.
            if root == paths.home.join(".copilot") { list.push(shared); }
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
    found.entry(name.clone()).or_insert((AgentCommand { name, about, skill: true }, file));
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
        AgentCommand { name: name.into(), about: about.into(), skill: true }
    }

    fn command(name: &str, about: &str) -> AgentCommand { AgentCommand { skill: false, ..skill(name, about) } }

    #[test]
    fn slash_lists_frags_commands_and_those_of_the_agent() {
        let live = [command("grill-me", "Interview\n me"), skill("omarchy", "The desktop"), command("usage", "Agy's own"), command("team:lint", ""), command("review", "Agy's own")];
        let names = |prefix: &str, live: &[AgentCommand]| entries(false, prefix, live).into_iter().map(|entry| entry.name).collect::<Vec<_>>();
        let frag = ["mode", "roles", "changes", "usage", "context", "compact", "next", "btw", "goal", "loop", "schedule", "plan", "review", "init", "rename", "stop"];
        assert_eq!(names("/", &[]), frag);
        // A skill is not in it, and of two with one name frag's stays.
        assert_eq!(names("/", &live), [&frag[..], &["grill-me", "team:lint"]].concat());
        let own = &entries(false, "/gr", &live)[0];
        assert_eq!((own.description.as_str(), own.own, entries(false, "/m", &live)[0].own), ("Interview me", true, false));
        // Filtered while typing, also without the slash and in capitals; arguments close the list.
        assert_eq!(names("/r", &live), ["roles", "review", "rename"]);
        assert_eq!(names("/li", &live), ["team:lint"]);
        assert_eq!(names("ST", &live), ["stop"]);
        assert!(names("/mode auto", &live).is_empty() && names("/oma", &live).is_empty());

        let run = |line: &str, name: &str, args: &str| Resolved::Runner(Command::RunCommand { name: name.into(), args: args.into(), typed: Some(line.into()) });
        assert_eq!(resolve("/grill-me  the plan ", Some(&live)).unwrap(), run("/grill-me  the plan ", "grill-me", "the plan"));
        let refused = |line: &str| resolve(line, Some(&live)).unwrap_err().to_string();
        assert!(refused("/omarchy now").contains("is a skill: name it with @omarchy"));
        assert!(refused("/swarm x").contains("unknown command '/swarm'"));
        // These every agent has, by itself or from frag.
        assert_eq!(resolve("/plan the page", Some(&live)).unwrap(), run("/plan the page", "plan", "the page"));
        // While the agent does not run, its start tells.
        assert_eq!(resolve("/omarchy", None).unwrap(), run("/omarchy", "omarchy", ""));

        let resolve = |line: &str| resolve(line, Some(&live));
        assert_eq!(resolve("/usage").unwrap(), Resolved::Window(WindowCommand::Usage));
        assert_eq!(resolve("/compact").unwrap(), Resolved::Runner(Command::MakeRoom { role: "coordinator".into() }));
        assert_eq!(resolve("/compact all").unwrap(), Resolved::Runner(Command::MakeRoomAll));
        assert_eq!(resolve("/compact Executor").unwrap(), Resolved::Runner(Command::MakeRoom { role: "executor".into() }));
        assert_eq!(resolve("/goal all tests pass").unwrap(), Resolved::Runner(Command::Goal(Some("all tests pass".into()))));
        assert_eq!(resolve("/goal stop").unwrap(), Resolved::Runner(Command::Goal(None)));
        for line in ["/goal", "/loop", "/schedule"] { assert_eq!(resolve(line).unwrap(), Resolved::Window(WindowCommand::Later)); }
        // What comes later is checked now.
        let timed = |line: &str| match resolve(line).unwrap() { Resolved::Runner(Command::Later(timer)) => (timer.text, timer.command, timer.every), other => panic!("{other:?}") };
        assert_eq!(timed("/loop 30m look"), ("look".into(), Command::Message("look".into()), Some(later::Every::Ms(1_800_000))));
        assert_eq!(timed("/loop 1d /compact all").1, Command::MakeRoomAll);
        assert_eq!(timed("/schedule 2h /goal it works"), ("/goal it works".into(), Command::Goal(Some("it works".into())), None));
        for wrong in ["/loop look", "/loop 5m /stop", "/loop 5m /loop 5m x", "/loop 5m /mode auto", "/schedule 2h /omarchy", "/schedule look"] { assert!(resolve(wrong).is_err(), "{wrong}"); }
        assert_eq!(resolve("/rename").unwrap(), Resolved::Rename(None));
        assert_eq!(resolve("/rename  Omni PR 19 ").unwrap(), Resolved::Rename(Some("Omni PR 19".into())));
        assert_eq!(resolve("/stop").unwrap(), Resolved::Runner(Command::Stop));
        assert_eq!(resolve("/mode auto").unwrap(), Resolved::Runner(Command::Mode(Mode::Auto)));
        assert_eq!(resolve("/roles").unwrap(), Resolved::Window(WindowCommand::Roles));
        assert_eq!(resolve("/changes").unwrap(), Resolved::Window(WindowCommand::Changes));
        assert_eq!(resolve("/context").unwrap(), Resolved::Window(WindowCommand::Context));
        assert!(resolve("/context now").is_err());
    }

    #[test]
    fn solo_has_an_agent_and_a_helper_where_a_crew_has_roles() {
        let names: Vec<_> = entries(true, "/", &[command("roles", ""), command("model", "")]).into_iter().map(|entry| entry.name).collect();
        assert_eq!(names, SOLO_COMMANDS.map(|(name, _)| name), "frag's /model stays, and /roles does not work here");
        for (_, about) in SOLO_COMMANDS { assert_eq!(crate::crew::def::tests::names_roles(about), None, "{about}"); }
        let run = |line: &str| resolve_in(true, line, None);
        assert_eq!(run("/agent").unwrap(), Resolved::Window(WindowCommand::Roles));
        let spec = |effort, of, value: Option<&str>| Resolved::Spec { effort, of, value: value.map(str::to_owned) };
        assert_eq!(["/model", "/model opus", "/model Codex", "/effort agy high"].map(|line| run(line).unwrap()),
            [spec(false, None, None), spec(false, None, Some("opus")), spec(false, Some(AgentKind::Codex), None), spec(true, Some(AgentKind::Agy), Some("high"))]);
        assert_eq!(run("/compact codex").unwrap(), Resolved::Runner(Command::MakeRoom { role: "codex".into() }));
        for wrong in ["/roles", "/compact executor", "/agent x", "/model a b", "/loop 5m /model opus"] {
            let error = run(wrong).unwrap_err().to_string();
            assert!(!error.to_lowercase().contains("role "), "{wrong}: {error}");
        }
        assert!(run("/roles").unwrap_err().to_string().contains("unknown command"));
        assert!(matches!(resolve("/model opus", None).unwrap(), Resolved::Runner(Command::RunCommand { .. })), "a crew has no such command");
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
        assert!(partial.list().iter().any(|known| known.name == "agy-only"));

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
        assert!(skills.list().iter().any(|known| known.name == "good"));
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
        // Valid skill is NOT hidden by broken ones.
        assert!(skills.list().iter().any(|known| known.name == "good-skill"), "{skills:?}");
        // One-line notice names what was skipped (not unavailable).
        assert_eq!(skills.unavailable_notice(), None);
        let warning = skills.warning().expect("expected skip warning");
        assert!(!warning.contains('\n') && warning.contains("skipped") && warning.contains("bad-utf8") && warning.contains("bad-fm"), "{warning}");
    }
}
