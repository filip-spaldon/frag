//! `frag setup` (SPEC §16.2): registers frag once in the agents' own configs and takes it back.
//! This module holds the only code that writes there: `plan` reads, `show` prints what would change,
//! `apply` writes exactly that plan after the user's yes. `write` is private, only `plan` can build a
//! `SetupPlan`, and `apply` refuses every path that is not one of the few files setup is for. The guard
//! of all other code (`fs_safe`) knows no exception.

mod edit;
#[cfg(test)]
mod tests;

use crate::cli::{home_rel, plain};
use crate::config::{Config, Paths, backup_text, read_text as read};
use crate::model::AgentKind;
use anyhow::{Context, Result, bail, ensure};
use edit::{Format, Holder};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{IsTerminal, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt, fchown, symlink};
use std::path::{Path, PathBuf};

/// The tools of frag's MCP server that only read. Setup approves exactly these.
pub const READ_TOOLS: [&str; 8] = [
    "session_handoff",
    "project_brief",
    "skill_read",
    "history_search",
    "history_show",
    "history_tool_output",
    "memory_query",
    "memory_read",
];

const MEMORY: &str = ".agents/memory";
const SKILLS: &str = ".agents/skills";
const RULES: &str = ".agents/AGENTS.md";

#[derive(Debug)]
pub struct Change {
    pub path: PathBuf,
    /// Where it really is: the plan holds only for this place.
    real: PathBuf,
    pub before: Option<String>,
    pub after: String,
    pub why: &'static str,
    /// Undo of a file that only frag's keys were in: it goes away.
    remove: bool,
    /// Structured lines built from the edits themselves, never from neighbour lines in the file.
    edits: Vec<(Mark, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkState {
    Create,
    /// Leads to the shared skill already. In an undo plan: made by frag, will be removed.
    AlreadyOurs,
    /// A real folder or another target; stays as it is.
    Foreign,
}

#[derive(Debug)]
pub struct SetupPlan {
    pub changes: Vec<Change>,
    /// Link, shared skill, state.
    pub links: Vec<(PathBuf, PathBuf, LinkState)>,
    undo: bool,
    /// Folders setup makes, or undo removes when they are empty.
    dirs: Vec<PathBuf>,
    /// What undo leaves because the user changed it.
    stays: Vec<String>,
}

impl SetupPlan {
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty() && self.links_to_do().next().is_none()
    }

    fn links_to_do(&self) -> impl Iterator<Item = (&Path, &Path)> {
        let state = if self.undo { LinkState::AlreadyOurs } else { LinkState::Create };
        self.links.iter().filter(move |(.., s)| *s == state).map(|(link, target, _)| (link.as_path(), target.as_path()))
    }
}

// ---------- what setup adds ----------

/// One key or list element frag needs in a config.
struct Want {
    at: Vec<String>,
    /// An element of the list `at`.
    item: bool,
    value: Value,
    /// Whether a value that is there already does.
    enough: Box<dyn Fn(&Value) -> bool>,
}

struct Target {
    path: PathBuf,
    format: Format,
    why: &'static str,
    wants: Vec<Want>,
}

fn keys(at: &[&str]) -> Vec<String> {
    at.iter().map(|k| k.to_string()).collect()
}

fn key(at: &[&str], value: Value, enough: impl Fn(&Value) -> bool + 'static) -> Want {
    Want { at: keys(at), item: false, value, enough: Box::new(enough) }
}

fn element(at: &[&str], value: Value, enough: impl Fn(&Value) -> bool + 'static) -> Want {
    Want { at: keys(at), item: true, value, enough: Box::new(enough) }
}

fn exact(value: Value) -> impl Fn(&Value) -> bool {
    move |v| *v == value
}

/// The config that names an agent's MCP servers, and the key of frag's entry.
fn server_entry(paths: &Paths, agent: AgentKind) -> (PathBuf, Format, [&'static str; 2]) {
    let root = paths.agent_root(agent);
    match agent {
        AgentKind::Claude => (paths.claude_json(), Format::Json, ["mcpServers", "frag"]),
        AgentKind::Codex => (root.join("config.toml"), Format::Toml, ["mcp_servers", "frag"]),
        AgentKind::Agy => (root.join("config/mcp_config.json"), Format::Json, ["mcpServers", "frag"]),
        AgentKind::Copilot => (root.join("mcp-config.json"), Format::Json, ["mcpServers", "frag"]),
    }
}

/// The files of the table in design §3 and what frag puts into each.
fn targets(paths: &Paths, agent: AgentKind) -> Result<Vec<Target>> {
    let exe = crate::launch::frag_exe()?;
    let exe = exe.to_str().context("the path of frag is not UTF-8")?.to_string();
    let root = paths.agent_root(agent);
    let (file, format, at) = server_entry(paths, agent);
    let entry = match agent {
        AgentKind::Claude => json!({"type": "stdio", "command": exe, "args": ["mcp"], "env": {}}),
        AgentKind::Codex | AgentKind::Agy => json!({"command": exe, "args": ["mcp"]}),
        AgentKind::Copilot => json!({"type": "local", "command": exe, "args": ["mcp"], "tools": ["*"]}),
    };
    let server = key(&at, entry, move |v| serves(v) && (v["command"] == "frag" || v["command"] == exe.as_str()));
    let allow = |rule: fn(&str) -> String| {
        READ_TOOLS.map(|tool| json!(rule(tool))).into_iter().map(|rule| element(&["permissions", "allow"], rule.clone(), exact(rule)))
    };
    // `~/` and the whole path mean the same folder.
    let folder = |rel: &str| {
        let (short, whole) = (format!("~/{rel}"), paths.home.join(rel));
        (short.clone(), move |v: &Value| v.as_str().is_some_and(|v| v == short || Path::new(v) == whole))
    };
    Ok(match agent {
        AgentKind::Claude => {
            let (memory, same) = folder(MEMORY);
            let mut wants: Vec<Want> = allow(|tool| format!("mcp__frag__{tool}")).collect();
            wants.push(key(&["autoMemoryDirectory"], json!(memory), same));
            vec![
                Target { path: file, format, why: "frag's MCP server in every project", wants: vec![server] },
                Target {
                    path: root.join("settings.json"),
                    format: Format::Json,
                    why: "frag's read tools run without asking; notes go to the shared memory",
                    wants,
                },
            ]
        }
        AgentKind::Codex => vec![Target {
            path: file,
            format,
            why: "frag's MCP server; the shared memory instead of Codex's own",
            wants: vec![server, key(&["features", "memories"], json!(false), exact(json!(false)))],
        }],
        // It reads the shared skills by itself, and keeps what may run without a question for each folder.
        AgentKind::Copilot => vec![Target { path: file, format, why: "frag's MCP server", wants: vec![server] }],
        AgentKind::Agy => {
            let (skills, same) = folder(SKILLS);
            vec![
                Target { path: file, format, why: "frag's MCP server", wants: vec![server] },
                Target {
                    path: root.join("antigravity-cli/settings.json"),
                    format: Format::Json,
                    why: "frag's read tools run without asking",
                    wants: allow(|tool| format!("mcp(frag/{tool})")).collect(),
                },
                Target {
                    path: root.join("config/skills.json"),
                    format: Format::Json,
                    why: "the shared skills",
                    wants: vec![element(&["entries"], json!({"path": skills}), move |v| same(&v["path"]))],
                },
            ]
        }
    })
}

/// Starts `frag mcp` for no particular session and is not switched off.
fn serves(entry: &Value) -> bool {
    entry["args"] == json!(["mcp"]) && entry["enabled"] != false && entry["disabled"] != true
}

/// The registered `frag` command if it is a runnable `frag` program (by name or existing file).
fn registered_program(paths: &Paths, agent: AgentKind) -> Option<String> {
    let (file, format, at) = server_entry(paths, agent);
    let all = fs::read_to_string(file).ok().and_then(|text| edit::values(format, &text).ok())?;
    let command = edit::lookup(&all, &keys(&at)).filter(|entry| serves(entry)).and_then(|entry| entry["command"].as_str())?;
    let program = Path::new(command);
    let ok = command == "frag" || program.is_absolute() && program.is_file() && {
        program.ends_with("frag") || crate::launch::frag_exe().is_ok_and(|exe| exe == program)
    };
    ok.then(|| command.to_string())
}

/// Whether the agent, started by itself, gets frag's MCP server.
pub fn registered(paths: &Paths, agent: AgentKind) -> bool {
    registered_program(paths, agent).is_some()
}

/// The shared skills Claude needs links for; the other agents read the folder themselves.
fn skill_links(paths: &Paths) -> Result<Vec<(PathBuf, PathBuf)>> {
    let shared = paths.home.join(SKILLS);
    let mut found = Vec::new();
    for entry in fs::read_dir(&shared).into_iter().flatten() {
        let name = entry?.file_name();
        let target = shared.join(&name);
        if !name.as_encoded_bytes().starts_with(b".") && target.join("SKILL.md").is_file() {
            found.push((claude_skills(paths).join(&name), target));
        }
    }
    found.sort();
    Ok(found)
}

fn claude_skills(paths: &Paths) -> PathBuf {
    paths.agent_root(AgentKind::Claude).join("skills")
}

// ---------- what setup added ----------

/// `setup.json`: what undo takes back. Kept for every home frag was set up in.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Record {
    files: BTreeMap<PathBuf, Added>,
    links: BTreeMap<PathBuf, PathBuf>,
    dirs: BTreeSet<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Added {
    /// The file was not there before.
    created: bool,
    values: Vec<AddedValue>,
    holders: Vec<Holder>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct AddedValue {
    at: Vec<String>,
    item: bool,
    value: Value,
    /// The text of the value it replaced.
    was: Option<String>,
}

fn record_file(paths: &Paths) -> PathBuf {
    paths.state_dir.join("setup.json")
}

// ---------- plan ----------

/// What setup would change, or undo. Reads only.
pub fn plan(paths: &Paths, agents: &[AgentKind], undo: bool) -> Result<SetupPlan> {
    let mut plan = SetupPlan { changes: Vec::new(), links: Vec::new(), undo, dirs: Vec::new(), stays: Vec::new() };
    let file = record_file(paths);
    let kept = read(&file)?;
    let mut record: Record = match &kept {
        Some(text) => serde_json::from_str(text).with_context(|| format!("reading {}", file.display()))?,
        None => Record::default(),
    };
    for &agent in agents {
        let root = paths.agent_root(agent);
        if !root.is_dir() && !undo {
            continue;
        }
        for target in targets(paths, agent)? {
            let shown = home_rel(paths, &target.path.to_string_lossy());
            let change = if undo {
                plan_undo(paths, &target, &mut record, &mut plan.stays, &shown)
            } else {
                plan_add(paths, &target, &mut record)
            };
            let change = change.with_context(|| format!("frag cannot edit {shown}"))?;
            if !undo && change.as_ref().is_some_and(|c| c.before.is_none()) {
                plan.dirs.extend(missing_dirs(&target.path));
            }
            plan.changes.extend(change);
        }
        if agent == AgentKind::Claude {
            plan_links(paths, &mut record, &mut plan)?;
        }
        if undo {
            let (here, elsewhere): (BTreeSet<_>, _) = std::mem::take(&mut record.dirs).into_iter().partition(|dir| dir.starts_with(root));
            record.dirs = elsewhere;
            plan.dirs.extend(here);
        }
    }
    if undo {
        let others = record.files.keys().chain(record.links.keys())
            .map(|file| home_rel(paths, &file.to_string_lossy()));
        plan.stays.extend(others.map(|file| format!("{file} belongs to an agent home that is not active and stays")));
    } else {
        record.dirs.extend(plan.dirs.iter().cloned());
    }
    // A folder comes after the folders in it.
    plan.dirs.sort_by(|a, b| b.cmp(a));
    plan.dirs.dedup();
    let empty = record == Record::default();
    let after = if empty { String::new() } else { serde_json::to_string_pretty(&record)? + "\n" };
    if kept.as_deref().unwrap_or_default() != after {
        plan.changes.push(Change {
            real: destination(paths, &file)?, path: file, before: kept, after, why: "what frag setup --undo takes back", remove: empty, edits: Vec::new(),
        });
    }
    Ok(plan)
}

fn is_own_key(at: &[String]) -> bool {
    matches!(at.iter().map(String::as_str).collect::<Vec<_>>().as_slice(), ["mcpServers", "frag"] | ["mcp_servers", "frag"])
}

fn render_edit_lines(format: Format, at: &[String], item: bool, value: &Value) -> Vec<String> {
    if item {
        return vec![format!("{}: {}", at.join("."), serde_json::to_string(value).unwrap_or_default())];
    }
    let nested = at.iter().rev().fold(value.clone(), |inner, key| {
        let mut map = serde_json::Map::new();
        map.insert(key.clone(), inner);
        Value::Object(map)
    });
    let rendered = match format {
        Format::Json => serde_json::to_string_pretty(&nested).ok().map(|s| {
            let lines: Vec<&str> = s.lines().collect();
            let inner = if lines.len() >= 2 && lines.first() == Some(&"{") && lines.last() == Some(&"}") {
                &lines[1..lines.len() - 1]
            } else {
                &lines[..]
            };
            inner.iter().map(|l| (*l).to_string()).collect::<Vec<_>>()
        }),
        Format::Toml => toml::to_string(&nested).ok().map(|s| s.lines().map(str::to_string).collect()),
    };
    rendered.unwrap_or_else(|| vec![format!("{} = {}", at.join("."), serde_json::to_string(value).unwrap_or_default())])
}

fn push_edit_lines(edits: &mut Vec<(Mark, String)>, mark: Mark, format: Format, at: &[String], item: bool, value: &Value) {
    edits.extend(render_edit_lines(format, at, item, value).into_iter().map(|line| (mark, line)));
}

fn parse_restored(format: Format, at: &[String], raw: &str) -> Option<Value> {
    match format {
        Format::Json => serde_json::from_str::<Value>(raw).ok(),
        Format::Toml => at.last().and_then(|k| edit::values(Format::Toml, raw).ok()?.get(k).cloned()),
    }
}

fn ensure_writable(path: &Path) -> Result<()> {
    let real = if path.is_symlink() {
        match path.canonicalize() {
            Ok(p) => p,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        }
    } else {
        path.to_path_buf()
    };
    match fs::metadata(&real) {
        Ok(meta) => {
            let c_path = std::ffi::CString::new(real.as_os_str().as_encoded_bytes())?;
            let writable = !meta.permissions().readonly() && unsafe { libc::access(c_path.as_ptr(), libc::W_OK) } == 0;
            ensure!(writable, "{} is read-only", path.display());
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn missing_dirs(path: &Path) -> impl Iterator<Item = PathBuf> {
    path.ancestors().skip(1).take_while(|dir| !dir.exists()).map(Path::to_path_buf)
}

fn plan_add(paths: &Paths, target: &Target, record: &mut Record) -> Result<Option<Change>> {
    let before = read(&target.path)?;
    let mut added = match &before {
        Some(_) => record.files.get(&target.path).cloned().unwrap_or_default(),
        None => Added { created: true, ..Added::default() },
    };
    // A new JSON file ends with a newline; toml_edit writes one itself.
    let fresh = if target.format == Format::Json { "\n" } else { "" };
    let mut text = before.clone().unwrap_or_else(|| fresh.into());
    let mut edits = Vec::new();
    for Want { at, item, value, enough } in &target.wants {
        let all = edit::values(target.format, &text)?;
        let now = edit::lookup(&all, at);
        let there = if *item { now.and_then(Value::as_array).is_some_and(|list| list.iter().any(enough)) } else { now.is_some_and(enough) };
        if there {
            continue;
        }
        let put = edit::put(target.format, &text, at, *item, value)?;
        text = put.text;
        let mut was = put.was;
        let mut replaced_ours = false;
        if let Some(i) = added.values.iter().position(|a| a.at == *at && a.item == *item && (!item || a.value == *value)) {
            let old = added.values.remove(i);
            // frag's own older value makes way; undo still goes back to what was there before it.
            if now == Some(&old.value) {
                was = old.was;
                replaced_ours = true;
            }
        }
        if *item {
            push_edit_lines(&mut edits, Mark::Add, target.format, at, true, value);
        } else {
            if let Some(old) = now {
                if is_own_key(at) || replaced_ours {
                    push_edit_lines(&mut edits, Mark::Remove, target.format, at, false, old);
                } else {
                    edits.push((Mark::Remove, format!("{} (previous value)", at.join("."))));
                }
            }
            push_edit_lines(&mut edits, Mark::Add, target.format, at, false, value);
        }
        added.values.push(AddedValue { at: at.clone(), item: *item, value: value.clone(), was });
        added.holders.retain(|old| put.holders.iter().all(|new| new.at != old.at));
        added.holders.extend(put.holders);
    }
    if before.as_ref() == Some(&text) {
        return Ok(None);
    }
    let real = destination(paths, &target.path)?;
    ensure_writable(&target.path)?;
    record.files.insert(target.path.clone(), added);
    Ok(Some(Change { path: target.path.clone(), real, before, after: text, why: target.why, remove: false, edits }))
}

fn plan_undo(paths: &Paths, target: &Target, record: &mut Record, stays: &mut Vec<String>, shown: &str) -> Result<Option<Change>> {
    let Some(mut added) = record.files.remove(&target.path) else { return Ok(None) };
    let Some(before) = read(&target.path)? else { return Ok(None) };
    let mut text = before.clone();
    let mut edits = Vec::new();
    for AddedValue { at, item, value, was } in added.values.iter().rev() {
        let all = edit::values(target.format, &text)?;
        let now = edit::lookup(&all, at);
        if *item && now.and_then(Value::as_array).is_some_and(|list| list.contains(value)) || !item && now == Some(value) {
            text = edit::take(target.format, &text, at, *item, value, was.as_deref())?;
            if *item {
                push_edit_lines(&mut edits, Mark::Remove, target.format, at, true, value);
            } else {
                push_edit_lines(&mut edits, Mark::Remove, target.format, at, false, value);
                if let Some(prev) = was {
                    if is_own_key(at)
                        && let Some(old_val) = parse_restored(target.format, at, prev)
                    {
                        push_edit_lines(&mut edits, Mark::Add, target.format, at, false, &old_val);
                    } else {
                        edits.push((Mark::Add, format!("{} (previous value)", at.join("."))));
                    }
                }
            }
        } else if !item && now.is_some() {
            stays.push(format!("{shown}: {} was changed after setup and stays", at.join(".")));
        }
    }
    added.holders.sort_by_key(|holder| std::cmp::Reverse(holder.at.len()));
    for holder in &added.holders {
        text = edit::tidy(target.format, &text, holder)?;
    }
    let remove = added.created && text.trim().is_empty() && !target.path.is_symlink();
    if text == before && !remove {
        return Ok(None);
    }
    let real = destination(paths, &target.path)?;
    ensure_writable(&target.path)?;
    let after = if remove { String::new() } else { text };
    Ok(Some(Change { path: target.path.clone(), real, before: Some(before), after, why: target.why, remove, edits }))
}

fn plan_links(paths: &Paths, record: &mut Record, plan: &mut SetupPlan) -> Result<()> {
    let skills = claude_skills(paths);
    if plan.undo {
        let (here, elsewhere): (BTreeMap<_, _>, _) =
            std::mem::take(&mut record.links).into_iter().partition(|(link, _)| link.parent() == Some(&skills));
        record.links = elsewhere;
        for (link, target) in here {
            match fs::symlink_metadata(&link) {
                Ok(_) => {
                    let ours = fs::read_link(&link).is_ok_and(|to| to == target);
                    plan.links.push((link, target, if ours { LinkState::AlreadyOurs } else { LinkState::Foreign }));
                }
                Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {}
                Err(e) => return Err(e).with_context(|| format!("checking {}", home_rel(paths, &link.to_string_lossy()))),
            }
        }
        return Ok(());
    }
    if fs::symlink_metadata(&skills).is_ok() {
        ensure!(skills.is_dir(), "{} is not a directory", home_rel(paths, &skills.to_string_lossy()));
    }
    for (link, target) in skill_links(paths)? {
        let state = match fs::symlink_metadata(&link) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                plan.dirs.extend(missing_dirs(&link));
                record.links.insert(link.clone(), target.clone());
                LinkState::Create
            }
            Err(e) => return Err(e).with_context(|| format!("checking {}", home_rel(paths, &link.to_string_lossy()))),
            Ok(_) if link.canonicalize().is_ok_and(|real| target.canonicalize().is_ok_and(|shared| shared == real)) => {
                LinkState::AlreadyOurs
            }
            Ok(_) => LinkState::Foreign,
        };
        plan.links.push((link, target, state));
    }
    Ok(())
}

/// Where a file of setup really is. A link to dotfiles or to the same file of another account is followed; one that
/// leads to something else that must stay (rules, transcripts, other files of agents, frag's own, keys) is an error.
fn destination(paths: &Paths, file: &Path) -> Result<PathBuf> {
    let resolve = crate::fs_safe::resolve_ancestors;
    let real = resolve(file)?;
    let homes = AgentKind::ALL.map(|agent| (agent, crate::homes::of_accounts(paths, agent)));
    // A home that is a link itself must not lead into another protected place either.
    let inside = |root: &Path, places: Vec<PathBuf>| places.iter().filter_map(|place| resolve(place).ok()).any(|place| root.starts_with(place));
    let of_others = |agent: Option<AgentKind>| homes.iter().filter(|(other, _)| Some(*other) != agent).flat_map(|(_, homes)| homes.clone())
        .chain([paths.home.join(".agents")]).collect::<Vec<_>>();
    let mut same: Vec<PathBuf> = Vec::new();
    if file == record_file(paths) {
        let dir = resolve(&paths.state_dir).ok().filter(|dir| !inside(dir, of_others(None)));
        same.extend(dir.zip(file.file_name()).map(|(dir, name)| dir.join(name)));
    }
    for (agent, homes) in &homes {
        let transcripts = homes.iter().flat_map(|home| crate::homes::transcripts_in(home, *agent));
        let places: Vec<PathBuf> = of_others(Some(*agent)).into_iter().chain([&paths.config_dir, &paths.data_dir, &paths.state_dir].map(PathBuf::clone))
            .chain(transcripts).collect();
        let mut roots: Vec<PathBuf> = homes.iter().filter_map(|home| resolve(home).ok()).filter(|root| !inside(root, places.clone())).collect();
        if *agent == AgentKind::Claude && file == paths.claude_json() {
            roots.extend(resolve(&paths.home).ok());
            same.extend(roots.iter().map(|root| root.join(".claude.json")));
        } else if let Ok(rel) = file.strip_prefix(paths.agent_root(*agent)) {
            same.extend(roots.iter().map(|root| root.join(rel)));
        }
    }
    let mut kept = vec![paths.home.join(".agents"), paths.home.join(RULES), paths.home.join(MEMORY), paths.home.join(SKILLS)];
    kept.extend([&paths.config_dir, &paths.data_dir, &paths.state_dir].map(PathBuf::clone));
    kept.extend(Some(paths.home.join(".claude.json")).filter(|config| config != file));
    for (agent, homes) in homes {
        for home in homes {
            kept.extend(["CLAUDE.md", "AGENTS.md", "GEMINI.md", "config/AGENTS.md", "config/GEMINI.md", "copilot-instructions.md"].map(|rules| home.join(rules)));
            kept.extend(crate::homes::transcripts_in(&home, agent));
            kept.push(home);
        }
    }
    let private = real.components().filter_map(|c| c.as_os_str().to_str())
        .any(|name| [".ssh", ".aws", ".gnupg", ".git", ".env"].contains(&name));
    let elsewhere = kept.iter().filter_map(|place| resolve(place).ok()).any(|place| real.starts_with(place));
    ensure!(!private && (same.contains(&real) || !elsewhere), "{} leads to {}, which setup does not write", file.display(), real.display());
    Ok(real)
}

// ---------- apply ----------

/// Writes a plan the user said yes to. Nothing is written if a file of it changed since.
pub fn apply(paths: &Paths, plan: &SetupPlan) -> Result<()> {
    let record = record_file(paths);
    let mut door = vec![record.clone()];
    for agent in AgentKind::ALL {
        door.extend(targets(paths, agent)?.into_iter().map(|target| target.path));
    }
    let refuse = |path: &Path| format!("{} is not a file of frag setup", path.display());
    for change in &plan.changes {
        ensure!(door.contains(&change.path), refuse(&change.path));
    }
    for (link, target, _) in &plan.links {
        let name = link.file_name().context("a link without a name")?;
        ensure!(link.parent() == Some(&claude_skills(paths)) && *target == paths.home.join(SKILLS).join(name), refuse(link));
    }
    for change in &plan.changes {
        unchanged(paths, change)?;
        ensure_writable(&change.path)?;
    }

    // The record is written first and removed last, so after an error in between undo knows all of it.
    let (own, configs): (Vec<&Change>, Vec<&Change>) = plan.changes.iter().partition(|change| change.path == record);
    if !plan.undo {
        own.iter().try_for_each(|change| write(paths, change))?;
    }
    for (done, change) in configs.iter().enumerate() {
        write(paths, change).with_context(|| format!("{done} of {} configs were written", configs.len()))?;
    }
    for (link, target) in plan.links_to_do() {
        if !plan.undo {
            fs::create_dir_all(link.parent().context("a link without a folder")?)?;
            symlink(target, link).with_context(|| format!("linking {}", link.display()))?;
        } else if fs::read_link(link).is_ok_and(|to| to == target) {
            fs::remove_file(link).with_context(|| format!("removing {}", link.display()))?;
        }
    }
    if plan.undo {
        for dir in &plan.dirs {
            // One that is in use by now stays.
            let _ = fs::remove_dir(dir);
        }
        own.iter().try_for_each(|change| write(paths, change))?;
    }
    Ok(())
}

fn unchanged(paths: &Paths, change: &Change) -> Result<()> {
    ensure!(read(&change.path)? == change.before && destination(paths, &change.path)? == change.real, "{} changed meanwhile", change.path.display());
    Ok(())
}

/// The door into the agents' configs: a backup, a new file beside the old one, a last look, a rename.
fn write(paths: &Paths, change: &Change) -> Result<()> {
    // A linked config (dotfiles) is written where it really is, and the link stays.
    let Change { path, real, .. } = change;
    let dir = real.parent().context("a file without a folder")?;
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let new = dir.join(format!(".frag-setup-{}", uuid::Uuid::new_v4()));
    let result = (|| -> Result<()> {
        if !change.remove {
            let mut file = crate::adapters::create_private(&new)?;
            file.write_all(change.after.as_bytes())?;
            if let Some(old) = change.before.as_ref().map(|_| fs::metadata(real)).transpose()? {
                let mine = file.metadata()?;
                if (old.uid(), old.gid()) != (mine.uid(), mine.gid()) {
                    fchown(&file, Some(old.uid()), Some(old.gid())).context("keeping the owner")?;
                }
                file.set_permissions(fs::Permissions::from_mode(old.mode() & 0o7777))?;
            }
            file.sync_all()?;
        }
        unchanged(paths, change)?;
        ensure_writable(path)?;
        let Some(before) = &change.before else {
            return Ok(crate::fs_safe::rename_exclusive(&new, real)?);
        };
        backup_text(path, before)?;
        unchanged(paths, change)?;
        ensure_writable(path)?;
        if change.remove { fs::remove_file(real)? } else { fs::rename(&new, real)? }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&new);
    }
    result.with_context(|| format!("writing {}", path.display()))
}

// ---------- show ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    File,
    Add,
    Remove,
    Note,
}

/// The whole plan as lines, the same for the terminal and the dialog. Built from the edits
/// themselves, so neighbour lines and their secrets are never read into the output.
pub fn show(paths: &Paths, plan: &SetupPlan) -> Vec<(Mark, String)> {
    let rel = |path: &Path| home_rel(paths, &path.to_string_lossy());
    let mut out = Vec::new();
    for change in &plan.changes {
        let state = if change.remove { " (removed)" } else if change.before.is_none() { " (new)" } else { "" };
        out.push((Mark::File, rel(&change.path) + state));
        out.push((Mark::Note, change.why.into()));
        if change.path != record_file(paths) {
            out.extend(change.edits.iter().cloned());
        }
    }
    if plan.links_to_do().next().is_some() {
        out.push((Mark::File, rel(&claude_skills(paths))));
        out.push((Mark::Note, "links to the shared skills".into()));
        let mark = if plan.undo { Mark::Remove } else { Mark::Add };
        out.extend(plan.links_to_do().map(|(link, target)| (mark, format!("{} -> {}", rel(link), rel(target)))));
    }
    out.extend(left_alone(paths, plan).into_iter().map(|line| (Mark::Note, line)));
    out.into_iter().map(|(mark, line)| (mark, plain(&line).into_owned())).collect()
}

/// What the plan does not touch although it is where frag's own would be.
fn left_alone(paths: &Paths, plan: &SetupPlan) -> Vec<String> {
    let why = if plan.undo { "was changed after setup and stays" } else { "is your own; the shared skill of that name is not linked" };
    let links = plan.links.iter().filter(|(.., state)| *state == LinkState::Foreign);
    links.map(|(link, ..)| format!("{} {why}", home_rel(paths, &link.to_string_lossy()))).chain(plan.stays.iter().cloned()).collect()
}

/// What the user can do and setup does not: an agent that was never started, another frag binary,
/// or rules that are not shared.
pub fn notes(paths: &Paths, agents: &[AgentKind]) -> Vec<String> {
    let rel = |path: &Path| home_rel(paths, &path.to_string_lossy());
    let rules = paths.home.join(RULES);
    let shared = rules.canonicalize();
    let mut out = Vec::new();
    if shared.is_err() {
        out.push(format!("{} does not exist, so the agents share no rules", rel(&rules)));
    }
    for &agent in agents {
        let (name, root) = (agent.name(), paths.agent_root(agent));
        if !root.is_dir() {
            out.push(format!("{name}: {} does not exist; start {name} once, then run frag setup again", rel(root)));
            continue;
        }
        if let Some(cmd) = registered_program(paths, agent)
            && cmd != "frag"
            && let Ok(exe) = crate::launch::frag_exe()
            && Path::new(&cmd) != exe
            && fs::canonicalize(&cmd).ok() != fs::canonicalize(&exe).ok()
        {
            out.push(format!("{name}: registered frag is another binary ({}), current is {}", rel(Path::new(&cmd)), rel(&exe)));
        }
        let files: Vec<PathBuf> = match agent {
            AgentKind::Claude => &["CLAUDE.md"][..],
            AgentKind::Codex => &["AGENTS.md"],
            AgentKind::Copilot => &["copilot-instructions.md"],
            // Its global folder is `config`; earlier versions read the two names beside it.
            AgentKind::Agy => &["config/AGENTS.md", "config/GEMINI.md", "AGENTS.md", "GEMINI.md"],
        }.iter().map(|file| root.join(file)).collect();
        let Ok(shared) = &shared else { continue };
        if files.iter().any(|file| file.canonicalize().is_ok_and(|real| real == *shared)) {
            continue;
        }
        let file = rel(&files[0]);
        let link = format!("ln -s {} {file}", rel(&rules));
        out.push(if fs::symlink_metadata(&files[0]).is_ok() {
            format!("{name} reads its own {file}, not the shared rules. To share them: mv {file} {file}.old && {link}")
        } else {
            format!("{name} does not read the shared rules. To share them: {link}")
        });
    }
    out
}

/// `in Claude, Codex · not in Agy`
pub fn status(paths: &Paths, agents: &[AgentKind]) -> String {
    let (yes, no): (Vec<AgentKind>, Vec<AgentKind>) = agents.iter().partition(|&&agent| registered(paths, agent));
    let names = |agents: Vec<AgentKind>| agents.into_iter().map(AgentKind::name).collect::<Vec<_>>().join(", ");
    [("in", names(yes)), ("not in", names(no))].iter().filter(|(_, names)| !names.is_empty())
        .map(|(word, names)| format!("{word} {names}")).collect::<Vec<_>>().join(" · ")
}

/// Lines for `frag doctor`.
pub fn report(paths: &Paths, agents: &[AgentKind]) -> Vec<String> {
    let mut out = vec![format!("setup: {}", status(paths, agents))];
    match plan(paths, agents, false) {
        Ok(plan) => {
            if !plan.is_empty() {
                out.push("  run frag setup to see what is missing in the agents' configs".into());
            }
            out.extend(left_alone(paths, &plan).into_iter().map(|line| format!("  {line}")));
        }
        Err(e) => out.push(format!("  {e:#}")),
    }
    out.extend(notes(paths, agents).into_iter().map(|line| format!("  {line}")));
    out.into_iter().map(|line| plain(&line).into_owned()).collect()
}

// ---------- the command ----------

/// `frag setup [--undo]`: shows every change, asks once for all of them, writes.
pub fn cmd(undo: bool) -> Result<()> {
    let paths = Paths::from_env()?;
    let agents = if undo { AgentKind::ALL.to_vec() } else { Config::load(&paths)?.enabled_agents() };
    let plan = plan(&paths, &agents, undo)?;
    for (mark, line) in show(&paths, &plan) {
        match mark {
            Mark::File => println!("\n{line}"),
            Mark::Add => println!("  + {line}"),
            Mark::Remove => println!("  - {line}"),
            Mark::Note => println!("  {line}"),
        }
    }
    if !undo {
        for note in notes(&paths, &agents) {
            println!("\n{}", plain(&note));
        }
    }
    println!();
    if plan.is_empty() {
        println!("nothing to {}", if undo { "undo" } else { "set up" });
        return Ok(());
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        bail!("nothing was written; frag setup asks first, so run it in a terminal");
    }
    print!("Write these changes? Each file gets a backup <file>.bak.<time> beside it. [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if !matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
        println!("nothing was written");
        return Ok(());
    }
    if let Err(e) = apply(&paths, &plan) {
        bail!("{e:#}; run the same command again");
    }
    println!("{}", done(undo));
    Ok(())
}

pub fn done(undo: bool) -> &'static str {
    if undo { "frag is no longer in the agents' configs" } else { "frag is set up; running agents see it after a restart" }
}
