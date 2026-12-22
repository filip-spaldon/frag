//! `frag setup` (SPEC §16.2): registers frag once in the agents' own configs and takes it back.
//! This module holds the only code that writes there: `plan` reads, `show` prints what would change,
//! `apply` writes exactly that plan after the user's yes. `write` is private, only `plan` can build a
//! `SetupPlan`, and `apply` refuses every path that is not one of the few files setup is for. The guard
//! of all other code (`fs_safe`) knows no exception.

mod edit;
#[cfg(test)]
mod tests;

use crate::cli::{home_rel, plain};
use crate::config::{Config, Paths, backup_text};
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
    pub before: Option<String>,
    pub after: String,
    pub why: &'static str,
    /// Undo of a file that only frag's keys were in: it goes away.
    remove: bool,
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
    entry["args"] == json!(["mcp"]) && entry["enabled"] != false
}

/// Whether the agent, started by itself, gets frag's MCP server.
pub fn registered(paths: &Paths, agent: AgentKind) -> bool {
    let (file, format, at) = server_entry(paths, agent);
    let Some(all) = fs::read_to_string(file).ok().and_then(|text| edit::values(format, &text).ok()) else { return false };
    edit::lookup(&all, &keys(&at)).filter(|entry| serves(entry)).and_then(|entry| entry["command"].as_str()).is_some_and(|command| {
        let program = Path::new(command);
        command == "frag" || program.is_absolute() && program.exists() && {
            program.ends_with("frag") || crate::launch::frag_exe().is_ok_and(|exe| exe == program)
        }
    })
}

/// The shared skills Claude needs links for; Codex and Agy read the folder themselves.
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
        if !root.is_dir() {
            continue;
        }
        for target in targets(paths, agent)? {
            let shown = home_rel(paths, &target.path.to_string_lossy());
            let change = if undo {
                plan_undo(&target, &mut record, &mut plan.stays, &shown)
            } else {
                plan_add(&target, &mut record)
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
        let others = record.files.keys().map(|file| home_rel(paths, &file.to_string_lossy()));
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
        plan.changes.push(Change { path: file, before: kept, after, why: "what frag setup --undo takes back", remove: empty });
    }
    Ok(plan)
}

fn missing_dirs(path: &Path) -> impl Iterator<Item = PathBuf> {
    path.ancestors().skip(1).take_while(|dir| !dir.exists()).map(Path::to_path_buf)
}

fn plan_add(target: &Target, record: &mut Record) -> Result<Option<Change>> {
    let before = read(&target.path)?;
    let mut added = match &before {
        Some(_) => record.files.get(&target.path).cloned().unwrap_or_default(),
        None => Added { created: true, ..Added::default() },
    };
    // A new JSON file ends with a newline; toml_edit writes one itself.
    let fresh = if target.format == Format::Json { "\n" } else { "" };
    let mut text = before.clone().unwrap_or_else(|| fresh.into());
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
        if let Some(i) = added.values.iter().position(|a| a.at == *at && a.item == *item && (!item || a.value == *value)) {
            let old = added.values.remove(i);
            // frag's own older value makes way; undo still goes back to what was there before it.
            if now == Some(&old.value) {
                was = old.was;
            }
        }
        added.values.push(AddedValue { at: at.clone(), item: *item, value: value.clone(), was });
        added.holders.retain(|old| put.holders.iter().all(|new| new.at != old.at));
        added.holders.extend(put.holders);
    }
    if before.as_ref() == Some(&text) {
        return Ok(None);
    }
    record.files.insert(target.path.clone(), added);
    Ok(Some(Change { path: target.path.clone(), before, after: text, why: target.why, remove: false }))
}

fn plan_undo(target: &Target, record: &mut Record, stays: &mut Vec<String>, shown: &str) -> Result<Option<Change>> {
    let Some(mut added) = record.files.remove(&target.path) else { return Ok(None) };
    let Some(before) = read(&target.path)? else { return Ok(None) };
    let mut text = before.clone();
    for AddedValue { at, item, value, was } in added.values.iter().rev() {
        let all = edit::values(target.format, &text)?;
        let now = edit::lookup(&all, at);
        if *item && now.and_then(Value::as_array).is_some_and(|list| list.contains(value)) || !item && now == Some(value) {
            text = edit::take(target.format, &text, at, *item, value, was.as_deref())?;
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
    let after = if remove { String::new() } else { text };
    Ok(Some(Change { path: target.path.clone(), before: Some(before), after, why: target.why, remove }))
}

fn plan_links(paths: &Paths, record: &mut Record, plan: &mut SetupPlan) -> Result<()> {
    if plan.undo {
        let skills = claude_skills(paths);
        let (here, elsewhere): (BTreeMap<_, _>, _) =
            std::mem::take(&mut record.links).into_iter().partition(|(link, _)| link.parent() == Some(&skills));
        record.links = elsewhere;
        for (link, target) in here {
            if fs::symlink_metadata(&link).is_ok() {
                let ours = fs::read_link(&link).is_ok_and(|to| to == target);
                plan.links.push((link, target, if ours { LinkState::AlreadyOurs } else { LinkState::Foreign }));
            }
        }
        return Ok(());
    }
    for (link, target) in skill_links(paths)? {
        let state = if fs::symlink_metadata(&link).is_err() {
            plan.dirs.extend(missing_dirs(&link));
            record.links.insert(link.clone(), target.clone());
            LinkState::Create
        } else if link.canonicalize().is_ok_and(|real| target.canonicalize().is_ok_and(|shared| shared == real)) {
            LinkState::AlreadyOurs
        } else {
            LinkState::Foreign
        };
        plan.links.push((link, target, state));
    }
    Ok(())
}

/// The text of a config, `None` if there is none.
fn read(path: &Path) -> Result<Option<String>> {
    match fs::read(path) {
        Ok(bytes) => String::from_utf8(bytes).map(Some).with_context(|| format!("{} is not UTF-8", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            ensure!(!path.is_symlink(), "{} is a link to a missing file", path.display());
            Ok(None)
        }
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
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
        unchanged(change)?;
    }

    // The record is written first and removed last, so after an error in between undo knows all of it.
    let (own, configs): (Vec<&Change>, Vec<&Change>) = plan.changes.iter().partition(|change| change.path == record);
    if !plan.undo {
        own.iter().try_for_each(|change| write(change))?;
    }
    for (done, change) in configs.iter().enumerate() {
        write(change).with_context(|| format!("{done} of {} configs were written", configs.len()))?;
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
        own.iter().try_for_each(|change| write(change))?;
    }
    Ok(())
}

fn unchanged(change: &Change) -> Result<()> {
    ensure!(read(&change.path)? == change.before, "{} changed meanwhile", change.path.display());
    Ok(())
}

/// The door into the agents' configs: a backup, a new file beside the old one, a last look, a rename.
fn write(change: &Change) -> Result<()> {
    let path = &change.path;
    // A linked config (dotfiles) is written where it really is, and the link stays.
    let real = if path.is_symlink() { path.canonicalize()? } else { path.clone() };
    let dir = real.parent().context("a file without a folder")?;
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let new = dir.join(format!(".frag-setup-{}", uuid::Uuid::new_v4()));
    let result = (|| -> Result<()> {
        if !change.remove {
            let mut file = crate::adapters::create_private(&new)?;
            file.write_all(change.after.as_bytes())?;
            if let Some(old) = change.before.as_ref().map(|_| fs::metadata(&real)).transpose()? {
                let mine = file.metadata()?;
                if (old.uid(), old.gid()) != (mine.uid(), mine.gid()) {
                    fchown(&file, Some(old.uid()), Some(old.gid())).context("keeping the owner")?;
                }
                file.set_permissions(fs::Permissions::from_mode(old.mode() & 0o7777))?;
            }
            file.sync_all()?;
        }
        unchanged(change)?;
        let Some(before) = &change.before else {
            return Ok(crate::fs_safe::rename_exclusive(&new, &real)?);
        };
        backup_text(path, before)?;
        unchanged(change)?;
        if change.remove { fs::remove_file(&real)? } else { fs::rename(&new, &real)? }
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

/// The whole plan as lines, the same for the terminal and the dialog. Lines around a change are not
/// shown, because logins of other servers stand there.
pub fn show(paths: &Paths, plan: &SetupPlan) -> Vec<(Mark, String)> {
    let rel = |path: &Path| home_rel(paths, &path.to_string_lossy());
    let mut out = Vec::new();
    for change in &plan.changes {
        let state = if change.remove { " (removed)" } else if change.before.is_none() { " (new)" } else { "" };
        out.push((Mark::File, rel(&change.path) + state));
        out.push((Mark::Note, change.why.into()));
        if change.path != record_file(paths) {
            out.extend(diff(change.before.as_deref().unwrap_or_default(), &change.after));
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

/// Changed lines with their place in the file.
fn diff(old: &str, new: &str) -> Vec<(Mark, String)> {
    // JSON needs a comma after a line that is no longer the last one; that alone is no change.
    let same = |a: &str, b: &str| a.strip_suffix(',').unwrap_or(a) == b.strip_suffix(',').unwrap_or(b);
    let (old, new): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let head = old.iter().zip(&new).take_while(|(a, b)| same(a, b)).count();
    let tail = old[head..].iter().rev().zip(new[head..].iter().rev()).take_while(|(a, b)| same(a, b)).count();
    let (a, b) = (&old[head..old.len() - tail], &new[head..new.len() - tail]);
    // The longest common part of what is left; beyond the limit all of it counts as changed.
    let width = b.len() + 1;
    let mut common = vec![0u32; (a.len() + 1) * width];
    let fits = a.len() * b.len() <= 4_000_000;
    for i in (0..a.len()).rev().filter(|_| fits) {
        for j in (0..b.len()).rev() {
            common[i * width + j] = if same(a[i], b[j]) {
                common[(i + 1) * width + j + 1] + 1
            } else {
                common[(i + 1) * width + j].max(common[i * width + j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    while i < a.len() || j < b.len() {
        if fits && i < a.len() && j < b.len() && same(a[i], b[j]) {
            (i, j) = (i + 1, j + 1);
            continue;
        }
        let (from, to) = (i, j);
        while (i < a.len() || j < b.len()) && !(fits && i < a.len() && j < b.len() && same(a[i], b[j])) {
            let down = common[((i + 1).min(a.len())) * width + j];
            let right = common[i * width + (j + 1).min(b.len())];
            if j == b.len() || i < a.len() && down >= right { i += 1 } else { j += 1 }
        }
        out.push((Mark::Note, format!("line {}", head + to + 1)));
        out.extend(hunk(&a[from..i], &b[to..j]));
    }
    out
}

fn hunk(old: &[&str], new: &[&str]) -> Vec<(Mark, String)> {
    if let ([old], [new]) = (old, new) {
        let head: usize = old.chars().zip(new.chars()).take_while(|(a, b)| a == b).map(|(c, _)| c.len_utf8()).sum();
        let (a, b) = (&old[head..], &new[head..]);
        let tail: usize = a.chars().rev().zip(b.chars().rev()).take_while(|(a, b)| a == b).map(|(c, _)| c.len_utf8()).sum();
        let (a, b) = (&a[..a.len() - tail], &b[..b.len() - tail]);
        // A file on one line: only the part that changes.
        if a.is_empty() || b.is_empty() || old.len().max(new.len()) > 160 {
            let part = |mark, text: &str| (!text.is_empty()).then(|| (mark, format!("…{text}…")));
            return part(Mark::Remove, a).into_iter().chain(part(Mark::Add, b)).collect();
        }
    }
    let lines = |mark: Mark, lines: &[&str]| lines.iter().map(|line| (mark, line.to_string())).collect::<Vec<_>>();
    [lines(Mark::Remove, old), lines(Mark::Add, new)].concat()
}

/// What the user can do and setup does not: an agent that was never started, rules that are not shared.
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
        let files: Vec<PathBuf> = match agent {
            AgentKind::Claude => &["CLAUDE.md"][..],
            AgentKind::Codex => &["AGENTS.md"],
            AgentKind::Agy => &["AGENTS.md", "GEMINI.md"],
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
