//! frag's own agent homes (SPEC §9.1). Launched agents get `CLAUDE_CONFIG_DIR` / `CODEX_HOME`
//! pointing here, so they never read the user's own setup. `sync` keeps the homes in line with the
//! shared layer: the agents' settings (changes made inside an agent go back to the shared file
//! first), the skills and subagents given to each agent, and Codex's instructions.

use crate::config::{Config, Paths};
use crate::model::AgentKind;
use crate::{render, settings};
use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

/// Subagent files frag wrote into Claude's home (one name per line).
const MANAGED: &str = ".frag-managed";

/// Claude's settings for frag-launched sessions (shared layer, in git).
pub fn claude_settings(paths: &Paths) -> PathBuf {
    paths.config_dir.join("claude/settings.json")
}

/// Codex's config for frag-launched sessions (shared layer, in git).
pub fn codex_config(paths: &Paths) -> PathBuf {
    paths.config_dir.join("codex/config.toml")
}

/// Codex's hooks for frag-launched sessions (shared layer, in git).
pub fn agy_settings(paths: &Paths) -> PathBuf {
    paths.config_dir.join("agy/settings.json")
}

pub fn codex_hooks(paths: &Paths) -> PathBuf {
    paths.config_dir.join("codex/hooks.json")
}

/// A Claude plugin enabled in frag's Claude home and what it brings.
#[derive(Clone, Debug, Default)]
pub struct Plugin {
    pub id: String,
    pub install_path: PathBuf,
    pub skills: Vec<PathBuf>,
    pub agents: Vec<PathBuf>,
    pub commands: usize,
    pub hooks: bool,
    pub lsp: bool,
    pub mcp: bool,
}

/// The plugins enabled in frag's Claude home (its settings and `plugins/installed_plugins.json`).
pub fn claude_plugins(paths: &Paths) -> Vec<Plugin> {
    let home = paths.claude_root();
    let settings = read_json(&home.join("settings.json")).unwrap_or_default();
    let on: BTreeSet<&String> =
        settings.get("enabledPlugins").and_then(Value::as_object).map(|o| o.iter().filter(|(_, v)| v.as_bool() == Some(true)).map(|(k, _)| k).collect()).unwrap_or_default();
    let installed = read_json(&home.join("plugins/installed_plugins.json")).unwrap_or_default();
    let mut out = Vec::new();
    for (id, entries) in installed.get("plugins").and_then(Value::as_object).into_iter().flatten() {
        if !on.contains(id) {
            continue;
        }
        let list = entries.as_array().cloned().unwrap_or_else(|| vec![entries.clone()]);
        let Some(path) = list.iter().filter_map(|e| e.get("installPath").and_then(Value::as_str)).next_back().map(PathBuf::from) else { continue };
        let entries = |d: &str, f: &dyn Fn(&Path) -> bool| -> Vec<PathBuf> {
            let mut v: Vec<PathBuf> = fs::read_dir(path.join(d)).map(|rd| rd.flatten().map(|e| e.path()).filter(|p| f(p)).collect()).unwrap_or_default();
            v.sort();
            v
        };
        let mut manifest = read_json(&path.join(".claude-plugin/plugin.json")).unwrap_or_default();
        // A marketplace entry can declare parts too (e.g. an LSP plugin's servers).
        if let Some((name, market)) = id.split_once('@') {
            let m = read_json(&home.join("plugins/marketplaces").join(market).join(".claude-plugin/marketplace.json")).unwrap_or_default();
            let entry = m.get("plugins").and_then(Value::as_array).and_then(|l| l.iter().find(|e| e.get("name").and_then(Value::as_str) == Some(name)));
            for (k, v) in entry.and_then(Value::as_object).into_iter().flatten() {
                manifest.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }
        out.push(Plugin {
            id: id.clone(),
            install_path: path.clone(),
            skills: entries("skills", &|p: &Path| p.join("SKILL.md").is_file()),
            agents: entries("agents", &|p: &Path| p.extension().is_some_and(|x| x == "md")),
            commands: entries("commands", &|p: &Path| p.is_file()).len(),
            hooks: path.join("hooks/hooks.json").is_file() || manifest.contains_key("hooks"),
            lsp: path.join(".lsp.json").is_file() || manifest.contains_key("lspServers"),
            mcp: path.join(".mcp.json").is_file() || manifest.contains_key("mcpServers"),
        });
    }
    out
}

pub fn sync(paths: &Paths, cfg: &Config) -> Result<()> {
    paths.ensure()?;
    // A skill an agent installed itself in its frag home becomes a shared one, for every agent.
    for home in [paths.claude_root(), paths.codex_root()] {
        adopt_skills(paths, &home.join("skills"))?;
    }
    if cfg.agent_enabled(AgentKind::Claude) {
        sync_claude(paths, cfg).context("syncing frag's Claude home")?;
    }
    if cfg.agent_enabled(AgentKind::Codex) {
        sync_codex(paths, cfg).context("syncing frag's Codex home")?;
    }
    if cfg.agent_enabled(AgentKind::Agy) {
        sync_agy(paths, cfg).context("syncing frag's Antigravity home")?;
    }
    Ok(())
}

fn read_json(p: &Path) -> Result<Map<String, Value>> {
    match fs::read_to_string(p) {
        Ok(t) => match serde_json::from_str::<Value>(&t).with_context(|| format!("parsing {}", p.display()))? {
            Value::Object(m) => Ok(m),
            _ => bail!("{} is not a JSON object", p.display()),
        },
        Err(_) => Ok(Map::new()),
    }
}

fn write(p: &Path, text: &str) -> Result<()> {
    if let Some(d) = p.parent() {
        fs::create_dir_all(d)?;
    }
    // Unchanged content keeps its mtime: frag reads a newer agent config as the agent's choice.
    if fs::read_to_string(p).is_ok_and(|cur| cur == text) {
        return Ok(());
    }
    fs::write(p, text).with_context(|| format!("writing {}", p.display()))
}

fn sync_claude(paths: &Paths, cfg: &Config) -> Result<()> {
    let home = paths.claude_root();
    let (shared_p, env_p, last_p) = (claude_settings(paths), home.join("settings.json"), paths.generated.join("claude/settings.last.json"));
    let mut shared = read_json(&shared_p)?;
    // What the agent changed in its copy since frag wrote it (a plugin, the theme) goes back to the
    // shared file, key by key; frag's own keys are always frag's.
    if env_p.exists() && last_p.exists() {
        let (env, last) = (read_json(&env_p)?, read_json(&last_p)?);
        let keys: BTreeSet<&String> = env.keys().chain(last.keys()).collect();
        let mut changed = false;
        for k in keys {
            if k == "autoMemoryDirectory" || env.get(k) == last.get(k) {
                continue;
            }
            match env.get(k) {
                Some(v) => shared.insert(k.clone(), v.clone()),
                None => shared.remove(k),
            };
            changed = true;
        }
        if changed {
            write(&shared_p, &(serde_json::to_string_pretty(&Value::Object(shared.clone()))? + "\n"))?;
        }
    }
    let mut out = shared;
    out.insert("autoMemoryDirectory".into(), paths.memory_dir().to_string_lossy().into_owned().into());
    let text = serde_json::to_string_pretty(&Value::Object(out))? + "\n";
    write(&env_p, &text)?;
    write(&last_p, &text)?;
    link_skills(paths, cfg, AgentKind::Claude, &home.join("skills"))?;
    link_themes(paths, &home.join("themes"))?;
    copy_subagents(paths, cfg, AgentKind::Claude, &home.join("agents"))
}

fn sync_codex(paths: &Paths, cfg: &Config) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let managed_path = codex_managed_mcp(paths);
    let generated = &paths.generated.join("codex");
    fs::create_dir_all(generated)?;
    let lock = fs::OpenOptions::new().create(true).truncate(false).write(true).mode(0o600)
        .open(generated.join("mcp.lock"))?;
    lock.lock()?;
    let managed = read_json(&managed_path)?;
    let home = paths.codex_root();
    let (shared_p, env_p, last_p) = (codex_config(paths), home.join("config.toml"), paths.generated.join("codex/config.last.toml"));
    let mut doc: toml_edit::DocumentMut =
        fs::read_to_string(&shared_p).unwrap_or_default().parse().with_context(|| format!("parsing {}", shared_p.display()))?;
    if env_p.exists() && last_p.exists() {
        let env_text = fs::read_to_string(&env_p)?;
        let mut env_doc: toml_edit::DocumentMut = env_text.parse().with_context(|| format!("parsing {}", env_p.display()))?;
        let last_text = fs::read_to_string(&last_p)?;
        let last_doc: toml_edit::DocumentMut = last_text.parse()?;
        let last_servers = last_doc.get("mcp_servers").and_then(toml_edit::Item::as_table_like);
        if let Some(servers) = env_doc.get_mut("mcp_servers").and_then(toml_edit::Item::as_table_like_mut) {
            for name in managed.keys() {
                if let Some(native) = last_servers.and_then(|table| table.get(name)) {
                    servers.insert(name, native.clone());
                } else {
                    servers.remove(name);
                }
            }
            if servers.is_empty() { env_doc.remove("mcp_servers"); }
        }
        let env_v: toml::Table = toml::from_str(&env_doc.to_string())?;
        let last_v: toml::Table = toml::from_str(&last_text)?;
        let keys: BTreeSet<&String> = env_v.keys().chain(last_v.keys()).collect();
        let mut changed = false;
        for k in keys {
            if env_v.get(k) == last_v.get(k) {
                continue;
            }
            match env_doc.get(k) {
                Some(item) => {
                    doc[k] = item.clone();
                }
                None => {
                    doc.remove(k);
                }
            }
            changed = true;
        }
        if changed {
            write(&shared_p, &doc.to_string())?;
        }
    }
    let mut out = doc;
    // frag's shared memory instead of Codex's own (AGENTS.md says where it is).
    let features = out.entry("features").or_insert(toml_edit::table());
    match features.as_table_like_mut() {
        Some(t) => {
            t.insert("memories", toml_edit::value(false));
        }
        None => bail!("{}: `features` is not a table", shared_p.display()),
    }
    let native = out.to_string();
    let installed = add_codex_mcp(paths, &mut out)?;
    // Record ownership before writing secrets to the home. A failed sync can retry safely.
    let mut pending = managed;
    pending.extend(installed.clone());
    write_private_json(&managed_path, &Value::Object(pending))?;
    write_private(&env_p, &out.to_string())?;
    write_private(&last_p, &native)?;
    write_private_json(&managed_path, &Value::Object(installed))?;
    write(&home.join("AGENTS.md"), &render::codex_instructions(paths, cfg))?;
    if let Ok(h) = fs::read_to_string(codex_hooks(paths)) {
        write(&home.join("hooks.json"), &h)?;
    }
    link_skills(paths, cfg, AgentKind::Codex, &home.join("skills"))
}

fn codex_managed_mcp(paths: &Paths) -> PathBuf {
    paths.generated.join("codex/mcp.managed.json")
}

pub(crate) fn codex_manages_mcp(paths: &Paths) -> Result<Map<String, Value>> {
    read_json(&codex_managed_mcp(paths))
}

fn add_codex_mcp(paths: &Paths, doc: &mut toml_edit::DocumentMut) -> Result<Map<String, Value>> {
    let servers = doc.entry("mcp_servers").or_insert(toml_edit::table()).as_table_like_mut()
        .context("Codex mcp_servers is not a table")?;
    let mut generated = Map::new();
    for (name, server) in settings::shared_mcp(paths)? {
        if !settings::valid_name(&name) || !server.enabled_for(AgentKind::Codex)
            || server.is_sse() || servers.contains_key(&name) {
            continue;
        }
        if let Some(value) = crate::adapters::codex::mcp_server(&server) {
            generated.insert(name, value);
        }
    }
    generated.insert("frag".into(), serde_json::json!({
        "command": crate::launch::frag_exe()?,
        "args": ["mcp"],
        "env": {
            "XDG_CONFIG_HOME": paths.config_dir.parent(),
            "XDG_DATA_HOME": paths.data_dir.parent(),
            "XDG_STATE_HOME": paths.state_dir.parent(),
        }
    }));
    let table: toml_edit::DocumentMut = toml::to_string(&generated)?.parse()?;
    for (name, value) in table.iter() { servers.insert(name, value.clone()); }
    Ok(generated.into_iter().map(|(name, _)| (name, Value::Bool(true))).collect())
}

/// Keys in `agy/settings.json` safe to share across machines and track in git.
/// Local keys (e.g. `trustedWorkspaces`, onboarding state) stay in Agy's own home.
pub const AGY_PORTABLE_KEYS: &[&str] = &["model", "effort", "theme", "pickerGrouping", "queuedMessages"];

fn sync_agy(paths: &Paths, cfg: &Config) -> Result<()> {
    let root = paths.agy_root();
    let config = root.join("config");
    let cli = root.join("antigravity-cli");
    fs::create_dir_all(crate::adapters::agy::conversations(&root))?;
    let skills = config.join("skills");
    for dir in [&skills, &root.join("skills"), &cli.join("skills")] {
        adopt_skills(paths, dir)?;
    }
    link_skills(paths, cfg, AgentKind::Agy, &skills)?;
    let shared = agy_settings(paths);
    let agent_settings = cli.join("settings.json");
    let last_p = paths.generated.join("agy/settings.last.json");
    // Only portable keys sync between the shared settings file and Agy's own home; local keys
    // (such as `trustedWorkspaces`) stay in Agy's home and never write back into git-tracked config.
    if shared.is_file() {
        let mut doc: Map<String, Value> = serde_json::from_str(&fs::read_to_string(&shared)?).context("parsing agy/settings.json")?;
        let env_existing = if agent_settings.exists() { read_json(&agent_settings)? } else { Map::new() };
        let last = if last_p.exists() { read_json(&last_p)? } else { Map::new() };
        if agent_settings.exists() && last_p.exists() {
            let mut changed = false;
            for &k in AGY_PORTABLE_KEYS {
                if env_existing.get(k) == last.get(k) {
                    continue;
                }
                match env_existing.get(k) {
                    Some(v) => doc.insert(k.to_string(), v.clone()),
                    None => doc.remove(k),
                };
                changed = true;
            }
            if changed {
                write(&shared, &(serde_json::to_string_pretty(&Value::Object(doc.clone()))? + "\n"))?;
            }
        }
        let mut target = env_existing.clone();
        let mut portable = Map::new();
        for &k in AGY_PORTABLE_KEYS {
            if let Some(v) = doc.get(k) {
                target.insert(k.to_string(), v.clone());
                portable.insert(k.to_string(), v.clone());
            } else if last.contains_key(k) {
                target.remove(k);
            }
        }
        // A rewrite of identical settings keeps Agy's own change time (see Config::apply_last_used).
        if !agent_settings.exists() || target != env_existing {
            let text = serde_json::to_string_pretty(&Value::Object(target))? + "\n";
            write(&agent_settings, &text)?;
        }
        let last_text = serde_json::to_string_pretty(&Value::Object(portable))? + "\n";
        write(&last_p, &last_text)?;
    }
    let rules = render::agy_instructions(paths);
    write(&root.join("AGENTS.md"), &rules)?;
    sync_agy_mcp(paths, &config.join("mcp_config.json"))?;
    copy_subagents(paths, cfg, AgentKind::Agy, &config.join("agents"))
}

fn sync_agy_mcp(paths: &Paths, target: &Path) -> Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let base = paths.generated.join("agy");
    fs::create_dir_all(&base)?;
    let lock = fs::OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(base.join("mcp.lock"))?;
    // Separate Frag processes can render at the same time.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error()).context("locking Antigravity MCP config");
    }
    let state = base.join("mcp.last.json");
    let pending = base.join("mcp.pending.json");
    let mut doc = read_json(target)?;
    let last = read_json(&state)?;
    let previous_pending = read_json(&pending)?;
    let servers = doc.entry("mcpServers").or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut().context("Antigravity mcpServers is not an object")?;
    // A previous render might have stopped after replacing the config and before publishing
    // ownership. Recognize generated values from either version.
    servers.retain(|name, value| last.get(name) != Some(value) && previous_pending.get(name) != Some(value));
    let native = base.join("native/config/mcp_config.json");
    let native_doc = serde_json::json!({"mcpServers": servers});
    let mut generated = Map::new();
    for (name, server) in settings::shared_mcp(paths)? {
        if name == "frag" || !settings::valid_name(&name) || !server.enabled_for(AgentKind::Agy) ||
            server.is_sse() || servers.contains_key(&name) {
            continue;
        }
        let value = if let Some(url) = server.url {
            let mut headers = server.headers;
            for (key, var) in server.env_headers {
                if let Ok(value) = std::env::var(var) {
                    headers.insert(key, value);
                }
            }
            serde_json::json!({"serverUrl": url, "headers": headers})
        } else if let Some(command) = server.command {
            serde_json::json!({"command": command, "args": server.args, "env": server.env})
        } else {
            continue;
        };
        generated.insert(name, value);
    }
    generated.insert("frag".into(), serde_json::json!({
        "command": crate::launch::frag_exe()?,
        "args": ["mcp"],
        "env": {
            "FRAG_AGY_MCP": "1",
            "XDG_CONFIG_HOME": paths.config_dir.parent(),
            "XDG_DATA_HOME": paths.data_dir.parent(),
            "XDG_STATE_HOME": paths.state_dir.parent(),
        }
    }));
    servers.extend(generated.clone());
    write_private_json(&pending, &Value::Object(generated))?;
    write_private_json(target, &Value::Object(doc))?;
    fs::rename(&pending, &state)?;
    write_private_json(&native, &native_doc)
}

fn write_private_json(file: &Path, value: &Value) -> Result<()> {
    write_private(file, &serde_json::to_string_pretty(value)?)
}

fn write_private(file: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    if fs::read_to_string(file).is_ok_and(|current| current == text)
        && fs::symlink_metadata(file).is_ok_and(|md| md.is_file() && md.permissions().mode() & 0o777 == 0o600) {
        return Ok(());
    }
    if let Some(dir) = file.parent() { fs::create_dir_all(dir)? }
    let tmp = file.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let mut out = crate::adapters::create_private(&tmp)?;
    let result = out.write_all(text.as_bytes()).and_then(|_| fs::rename(&tmp, file));
    if result.is_err() { let _ = fs::remove_file(tmp); }
    Ok(result?)
}

/// Links the shared Claude themes (`claude/themes/`) into frag's Claude home.
fn link_themes(paths: &Paths, dir: &Path) -> Result<()> {
    let src = paths.config_dir.join("claude/themes");
    let Ok(rd) = fs::read_dir(&src) else { return Ok(()) };
    fs::create_dir_all(dir)?;
    for e in rd.flatten() {
        let link = dir.join(e.file_name());
        if fs::symlink_metadata(&link).is_err() {
            symlink(e.path(), &link)?;
        }
    }
    Ok(())
}

/// Moves skills an agent installed into its frag home (real folders, not frag's links) into the
/// shared layer and links them back.
fn adopt_skills(paths: &Paths, dir: &Path) -> Result<()> {
    let shared = paths.skills_dir();
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        let name = e.file_name();
        let is_link = fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink());
        if is_link || name.to_string_lossy().starts_with('.') || !p.join("SKILL.md").is_file() || fs::symlink_metadata(shared.join(&name)).is_ok() {
            continue;
        }
        fs::create_dir_all(&shared)?;
        let dst = shared.join(&name);
        if fs::rename(&p, &dst).is_err() {
            let st = std::process::Command::new("cp").arg("-a").arg(&p).arg(&dst).status()?;
            if !st.success() {
                bail!("copying {} failed", p.display());
            }
            fs::remove_dir_all(&p)?;
        }
        symlink(&dst, &p)?;
    }
    Ok(())
}

/// Links the skills given to `kind` into its home. Only links into the shared skills folder are
/// frag's; a skill the agent installed itself in frag's home keeps its place.
fn link_skills(paths: &Paths, cfg: &Config, kind: AgentKind, dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    let src = paths.skills_dir();
    let mut want: BTreeMap<String, PathBuf> = render::skills_for(paths, cfg, kind)
        .into_iter()
        .filter_map(|s| Some((s.dir.file_name()?.to_string_lossy().into_owned(), s.dir)))
        .collect();
    let plugin_skills: Vec<PathBuf> = if cfg.agent_enabled(AgentKind::Claude) { claude_plugins(paths).into_iter().flat_map(|p| p.skills).collect() } else { Vec::new() };
    let plugins_root = paths.claude_root().join("plugins");
    for s in plugin_skills {
        let Some(name) = s.file_name().map(|n| n.to_string_lossy().into_owned()) else { continue };
        match kind {
            // Claude has a plugin's skills from the plugin: no second copy.
            AgentKind::Claude => {
                want.remove(&name);
            }
            // Codex gets them live from the plugin, unless the skill is turned off for it.
            AgentKind::Codex | AgentKind::Agy if cfg.skill_enabled(&name, kind) => {
                want.insert(name, s);
            }
            AgentKind::Codex | AgentKind::Agy => {}
        }
    }
    for e in fs::read_dir(dir)?.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        if fs::read_link(&p).is_ok_and(|t| t.starts_with(&src) || t.starts_with(&plugins_root)) && !want.contains_key(&name) {
            fs::remove_file(&p)?;
        }
    }
    for (name, target) in want {
        let link = dir.join(&name);
        match fs::symlink_metadata(&link) {
            Ok(m) if m.file_type().is_symlink() => {
                if fs::read_link(&link)? != target {
                    fs::remove_file(&link)?;
                    symlink(&target, &link)?;
                }
            }
            Ok(_) => {}
            Err(_) => symlink(&target, &link)?,
        }
    }
    Ok(())
}

/// Copies the subagents given to Claude into its home (Claude ignores symlinked agent files).
fn copy_subagents(paths: &Paths, cfg: &Config, kind: AgentKind, dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    let manifest = dir.join(MANAGED);
    let before: BTreeSet<String> = fs::read_to_string(&manifest).unwrap_or_default().lines().map(str::to_string).collect();
    // Agents a plugin brings come from the plugin.
    let from_plugins: BTreeSet<String> =
        claude_plugins(paths).iter().filter(|_| kind == AgentKind::Claude).flat_map(|p| p.agents.iter().filter_map(|a| a.file_stem().map(|s| s.to_string_lossy().into_owned()))).collect();
    let want: Vec<_> = settings::subagents_for(paths, cfg, kind).into_iter().filter(|(n, _, _)| !from_plugins.contains(n)).collect();
    let names: BTreeSet<String> = want.iter().map(|(n, _, _)| n.clone()).collect();
    for old in before.difference(&names) {
        let _ = fs::remove_file(dir.join(format!("{old}.md")));
    }
    let mut written = Vec::new();
    for (name, _, src) in want {
        let dst = dir.join(format!("{name}.md"));
        // An agent file of that name that frag did not write is the agent's own.
        if dst.exists() && !before.contains(&name) {
            continue;
        }
        fs::copy(&src, &dst).with_context(|| format!("copying {}", src.display()))?;
        written.push(name);
    }
    write(&manifest, &(written.join("\n") + "\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fx() -> (tempfile::TempDir, Paths) {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        paths.ensure().unwrap();
        let c = &paths.config_dir;
        for (name, scope) in [("alpha", ""), ("beta", "")] {
            fs::create_dir_all(c.join("skills").join(name)).unwrap();
            fs::write(c.join("skills").join(name).join("SKILL.md"), format!("---\nname: {name}\ndescription: d{scope}\n---\n")).unwrap();
        }
        fs::create_dir_all(c.join("agents")).unwrap();
        fs::write(c.join("agents/rev.md"), "---\nname: rev\ndescription: Reviews.\n---\n").unwrap();
        fs::write(c.join("AGENTS.md"), "SHARED").unwrap();
        fs::write(c.join("config.toml"), "[frag]\nagents = [\"claude\", \"codex\"]\n[skills.beta]\nagents = [\"codex\"]\n").unwrap();
        (d, paths)
    }

    #[test]
    fn homes_get_settings_skills_and_subagents() {
        let (_d, paths) = fx();
        write(&claude_settings(&paths), r#"{"theme": "dark", "permissions": {"allow": ["Bash(ls)"]}}"#).unwrap();
        write(&codex_config(&paths), "# mine\nmodel = \"m1\"\n").unwrap();
        let cfg = Config::load(&paths).unwrap();
        sync(&paths, &cfg).unwrap();
        let (cl, cx) = (paths.claude_root(), paths.codex_root());
        let s: Value = serde_json::from_str(&fs::read_to_string(cl.join("settings.json")).unwrap()).unwrap();
        assert_eq!(s["theme"], "dark");
        assert_eq!(s["autoMemoryDirectory"], paths.memory_dir().to_string_lossy().as_ref());
        assert_eq!(fs::read_link(cl.join("skills/alpha")).unwrap(), paths.config_dir.join("skills/alpha"));
        assert!(!cl.join("skills/beta").exists(), "beta is Codex's only");
        assert!(cx.join("skills/beta").exists() && cx.join("skills/alpha").exists());
        // Claude reads agent files, not links.
        assert!(!fs::symlink_metadata(cl.join("agents/rev.md")).unwrap().file_type().is_symlink());
        let toml = fs::read_to_string(cx.join("config.toml")).unwrap();
        assert!(toml.contains("model = \"m1\"") && toml.contains("memories = false"), "{toml}");
        assert!(fs::read_to_string(cx.join("AGENTS.md")).unwrap().starts_with("SHARED"));
    }

    #[test]
    fn sync_preserves_interactive_settings_and_assets_for_direct_launches() -> Result<()> {
        let (_d, paths) = fx();
        write(&paths.config_dir.join("config.toml"), r#"[frag]
agents = ["claude", "codex", "agy"]"#)?;
        let cfg = Config::load(&paths)?;
        let full = serde_json::json!({"theme":"custom", "statusLine":{"type":"command","command":"status"},
            "hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"start"}]}]}, "enabledPlugins":{"tools@test":true}});
        write(&claude_settings(&paths), &full.to_string())?;
        write(&paths.config_dir.join("claude/themes/custom.json"), "{}")?;
        write(&codex_config(&paths), "[tui]\ntheme = 'custom'\n[features]\nhooks = true\nplugins = true\n")?;
        write(&codex_hooks(&paths), r#"{"hooks":{"SessionStart":[]}}"#)?;
        write(&agy_settings(&paths), r#"{"theme":"custom"}"#)?;
        sync(&paths, &cfg)?;
        sync(&paths, &cfg)?;

        let (cl, cx, agy) = (paths.claude_root(), paths.codex_root(), paths.agy_root());
        let synced = read_json(&cl.join("settings.json"))?;
        for (key, value) in full.as_object().unwrap() { assert_eq!(synced[key], *value); }
        assert!(cl.join("themes/custom.json").is_file() && cl.join("agents/rev.md").is_file());
        let doc: toml::Table = toml::from_str(&fs::read_to_string(cx.join("config.toml"))?)?;
        assert_eq!(doc["tui"]["theme"].as_str(), Some("custom"));
        for feature in ["hooks", "plugins"] { assert_eq!(doc["features"][feature].as_bool(), Some(true)); }
        assert!(doc["mcp_servers"]["frag"].is_table());
        assert_eq!(fs::read(cx.join("hooks.json"))?, fs::read(codex_hooks(&paths))?);
        assert!(fs::read_to_string(cx.join("AGENTS.md"))?.contains("- rev:"));
        assert_eq!(read_json(&agy.join("antigravity-cli/settings.json"))?["theme"], "custom");
        assert!(read_json(&agy.join("config/mcp_config.json"))?["mcpServers"]["frag"].is_object());
        assert!(agy.join("config/agents/rev.md").is_file());
        for root in [cl, cx, agy.join("config")] { assert!(root.join("skills/alpha/SKILL.md").is_file()); }
        Ok(())
    }

    #[test]
    fn agy_model_change_survives_the_next_launch_and_becomes_the_default() {
        let (_d, paths) = fx();
        write(&agy_settings(&paths), "{\n  \"model\": \"Gemini X (Low)\"\n}\n").unwrap();
        let cfg = Config::load(&paths).unwrap();
        sync_agy(&paths, &cfg).unwrap();
        let root = paths.agy_root();
        let env = root.join("antigravity-cli/settings.json");
        fs::write(&env, "{\n  \"model\": \"Gemini X (High)\"\n}\n").unwrap();
        sync_agy(&paths, &cfg).unwrap();
        assert!(fs::read_to_string(agy_settings(&paths)).unwrap().contains("Gemini X (High)"));
        assert!(fs::read_to_string(&env).unwrap().contains("Gemini X (High)"));
        let store = crate::store::Store::open_in_memory().unwrap();
        let mut cfg = Config::default();
        cfg.apply_last_used(&store, &paths);
        // The label is shown until the live models are known.
        assert_eq!(cfg.agents.agy.default_model, "Gemini X (High)");
        cfg.resolve_agy_label(&crate::adapters::agy::catalog::parse("gemini-x-low\tGemini X (Low)\ngemini-x-high\tGemini X (High)\n"));
        assert_eq!((cfg.agents.agy.default_model.as_str(), cfg.agents.agy.default_effort.as_str()), ("gemini-x", "high"));
    }

    #[test]
    fn changes_made_inside_an_agent_go_back_to_the_shared_files() {
        let (_d, paths) = fx();
        write(&claude_settings(&paths), r#"{"theme": "dark"}"#).unwrap();
        write(&codex_config(&paths), "# mine\nmodel = \"m1\"\n").unwrap();
        let cfg = Config::load(&paths).unwrap();
        sync(&paths, &cfg).unwrap();
        // Claude installs a plugin; Codex trusts a folder.
        let cl = paths.claude_root().join("settings.json");
        let mut s: Value = serde_json::from_str(&fs::read_to_string(&cl).unwrap()).unwrap();
        s["enabledPlugins"] = serde_json::json!({"lsp@x": true});
        fs::write(&cl, s.to_string()).unwrap();
        let cx = paths.codex_root().join("config.toml");
        let t = fs::read_to_string(&cx).unwrap() + "\n[projects.\"/w\"]\ntrust_level = \"trusted\"\n";
        fs::write(&cx, t).unwrap();
        sync(&paths, &cfg).unwrap();
        let shared: Value = serde_json::from_str(&fs::read_to_string(claude_settings(&paths)).unwrap()).unwrap();
        assert_eq!(shared["enabledPlugins"]["lsp@x"], true);
        assert!(shared.get("autoMemoryDirectory").is_none(), "frag's key stays out of the shared file");
        let shared_toml = fs::read_to_string(codex_config(&paths)).unwrap();
        assert!(shared_toml.starts_with("# mine") && shared_toml.contains("trust_level = \"trusted\""), "{shared_toml}");
        assert!(fs::read_to_string(&cl).unwrap().contains("lsp@x"));
        // A skill taken away loses its link; the agent's own skill stays.
        fs::create_dir_all(paths.claude_root().join("skills/own")).unwrap();
        fs::write(paths.config_dir.join("config.toml"), "[frag]\nagents = [\"claude\", \"codex\"]\n[skills.alpha]\nagents = []\n").unwrap();
        sync(&paths, &Config::load(&paths).unwrap()).unwrap();
        assert!(!paths.claude_root().join("skills/alpha").exists());
        assert!(paths.claude_root().join("skills/own").exists());
    }
    #[test]
    fn plugin_skills_reach_codex_and_agent_installs_become_shared() {
        let (_d, paths) = fx();
        // frag's Claude has a plugin that brings skill `alpha` (also a shared copy) and `gamma`.
        let plug = paths.claude_root().join("plugins/cache/m/p/1.0");
        for n in ["alpha", "gamma"] {
            fs::create_dir_all(plug.join("skills").join(n)).unwrap();
            fs::write(plug.join("skills").join(n).join("SKILL.md"), format!("---\nname: {n}\ndescription: p\n---\n")).unwrap();
        }
        fs::create_dir_all(plug.join("agents")).unwrap();
        fs::write(plug.join("agents/helper.md"), "---\nname: helper\ndescription: Helps.\n---\n").unwrap();
        fs::write(
            paths.claude_root().join("plugins/installed_plugins.json"),
            format!(r#"{{"version":2,"plugins":{{"p@m":[{{"installPath":"{}"}}]}}}}"#, plug.display()),
        )
        .unwrap();
        write(&claude_settings(&paths), r#"{"enabledPlugins":{"p@m":true}}"#).unwrap();
        write(&paths.config_dir.join("config.toml"), r#"[frag]
agents = ["claude", "codex", "agy"]"#).unwrap();
        let cfg = Config::load(&paths).unwrap();
        sync(&paths, &cfg).unwrap();
        let (cl, cx) = (paths.claude_root(), paths.codex_root());
        assert!(fs::symlink_metadata(cl.join("skills/alpha")).is_err(), "Claude has alpha from its plugin");
        assert_eq!(fs::read_link(cx.join("skills/gamma")).unwrap(), plug.join("skills/gamma"));
        assert_eq!(fs::read_link(paths.agy_root().join("config/skills/gamma")).unwrap(), plug.join("skills/gamma"));
        assert_eq!(fs::read_link(cx.join("skills/alpha")).unwrap(), plug.join("skills/alpha"), "Codex gets the live plugin skill");
        assert!(fs::read_to_string(cx.join("AGENTS.md")).unwrap().contains("- helper: Helps."));
        // A skill installed by Codex in its frag home becomes shared, so Claude gets it too.
        fs::create_dir_all(cx.join("skills/delta")).unwrap();
        fs::write(cx.join("skills/delta/SKILL.md"), "---\nname: delta\ndescription: D.\n---\n").unwrap();
        sync(&paths, &cfg).unwrap();
        assert!(paths.config_dir.join("skills/delta/SKILL.md").is_file());
        assert!(fs::symlink_metadata(cx.join("skills/delta")).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_link(cl.join("skills/delta")).unwrap(), paths.config_dir.join("skills/delta"));
    }

    #[test]
    fn agy_settings_sync_only_portable_keys() {
        let (_d, paths) = fx();
        fs::write(paths.config_dir.join("config.toml"), "[frag]\nagents = [\"agy\"]\n").unwrap();
        let cfg = Config::load(&paths).unwrap();
        let shared = agy_settings(&paths);
        write(&shared, "{\"model\": \"Gemini 4 Hydrogen (Low)\"}\n").unwrap();
        let env_p = paths.agy_root().join("antigravity-cli/settings.json");
        write(&env_p, "{\"trustedWorkspaces\": [\"/secret\"], \"model\": \"Old\"}\n").unwrap();
        sync(&paths, &cfg).unwrap();
        // Local key survives in env/agy, portable key updated from shared.
        let env_doc = read_json(&env_p).unwrap();
        assert_eq!(env_doc["trustedWorkspaces"], serde_json::json!(["/secret"]));
        assert_eq!(env_doc["model"], "Gemini 4 Hydrogen (Low)");
        // Agy changes both a portable key and a local key: only the portable key writes back.
        write(&env_p, "{\"trustedWorkspaces\": [\"/secret\", \"/more\"], \"model\": \"Gemini 4 Neon (Medium)\", \"localOnly\": true}\n").unwrap();
        sync(&paths, &cfg).unwrap();
        let shared_doc = read_json(&shared).unwrap();
        assert_eq!(shared_doc["model"], "Gemini 4 Neon (Medium)");
        assert!(!shared_doc.contains_key("trustedWorkspaces"));
        assert!(!shared_doc.contains_key("localOnly"));
    }}
