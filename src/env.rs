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

pub fn sync(paths: &Paths, cfg: &Config) -> Result<()> {
    paths.ensure()?;
    if cfg.agent_enabled(AgentKind::Claude) {
        sync_claude(paths, cfg).context("syncing frag's Claude home")?;
    }
    if cfg.agent_enabled(AgentKind::Codex) {
        sync_codex(paths, cfg).context("syncing frag's Codex home")?;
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
    copy_subagents(paths, cfg, &home.join("agents"))
}

fn sync_codex(paths: &Paths, cfg: &Config) -> Result<()> {
    let home = paths.codex_root();
    let (shared_p, env_p, last_p) = (codex_config(paths), home.join("config.toml"), paths.generated.join("codex/config.last.toml"));
    let mut doc: toml_edit::DocumentMut =
        fs::read_to_string(&shared_p).unwrap_or_default().parse().with_context(|| format!("parsing {}", shared_p.display()))?;
    if env_p.exists() && last_p.exists() {
        let env_text = fs::read_to_string(&env_p)?;
        let env_doc: toml_edit::DocumentMut = env_text.parse().with_context(|| format!("parsing {}", env_p.display()))?;
        let env_v: toml::Table = toml::from_str(&env_text)?;
        let last_v: toml::Table = toml::from_str(&fs::read_to_string(&last_p)?)?;
        let keys: BTreeSet<&String> = env_v.keys().chain(last_v.keys()).collect();
        let mut changed = false;
        for k in keys {
            if env_v.get(k) == last_v.get(k) {
                continue;
            }
            match env_doc.get(k) {
                Some(item) => {
                    doc.insert(k, item.clone());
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
    let text = out.to_string();
    write(&env_p, &text)?;
    write(&last_p, &text)?;
    write(&home.join("AGENTS.md"), &render::codex_instructions(paths, cfg))?;
    link_skills(paths, cfg, AgentKind::Codex, &home.join("skills"))
}

/// Links the skills given to `kind` into its home. Only links into the shared skills folder are
/// frag's; a skill the agent installed itself in frag's home keeps its place.
fn link_skills(paths: &Paths, cfg: &Config, kind: AgentKind, dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    let src = paths.skills_dir();
    let want: BTreeMap<String, PathBuf> = render::skills_for(paths, cfg, kind)
        .into_iter()
        .filter_map(|s| Some((s.dir.file_name()?.to_string_lossy().into_owned(), s.dir)))
        .collect();
    for e in fs::read_dir(dir)?.flatten() {
        let p = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        if fs::read_link(&p).is_ok_and(|t| t.starts_with(&src)) && !want.contains_key(&name) {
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
fn copy_subagents(paths: &Paths, cfg: &Config, dir: &Path) -> Result<()> {
    fs::create_dir_all(dir)?;
    let manifest = dir.join(MANAGED);
    let before: BTreeSet<String> = fs::read_to_string(&manifest).unwrap_or_default().lines().map(str::to_string).collect();
    let want = settings::subagents_for(paths, cfg, AgentKind::Claude);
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
}
