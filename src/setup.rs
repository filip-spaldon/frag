//! `frag setup` (SPEC §16.2): which agents frag runs and what it copies from the user's own agents
//! into the shared layer and frag's agent homes. It only copies: the user's `~/.claude` and
//! `~/.codex` stay as they are, and frag-launched agents never read them afterwards.

use crate::cli::Ctx;
use crate::config::Paths;
use crate::model::AgentKind;
use crate::settings::{self, AGENTS};
use crate::{adapters, env};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, IsTerminal, Write};
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Item {
    Instructions,
    Skills,
    Subagents,
    Memory,
    Mcp,
    Settings,
    Plugins,
    Sessions,
}

impl Item {
    pub const ALL: [Item; 8] = [Item::Instructions, Item::Skills, Item::Subagents, Item::Memory, Item::Mcp, Item::Settings, Item::Plugins, Item::Sessions];

    pub fn name(self) -> &'static str {
        match self {
            Item::Instructions => "instructions",
            Item::Skills => "skills",
            Item::Subagents => "subagents",
            Item::Memory => "memory",
            Item::Mcp => "mcp",
            Item::Settings => "settings",
            Item::Plugins => "plugins",
            Item::Sessions => "sessions",
        }
    }

    fn about(self) -> &'static str {
        match self {
            Item::Instructions => "instructions (CLAUDE.md / AGENTS.md)",
            Item::Skills => "skills (your own, plugins', claude.ai's)",
            Item::Subagents => "subagents",
            Item::Memory => "memory",
            Item::Mcp => "MCP servers",
            Item::Settings => "settings (permissions, status line, hooks, model, features)",
            Item::Plugins => "plugins (Claude's marketplace plugins, Codex's plugins)",
            Item::Sessions => "sessions (copies; resumable in frag)",
        }
    }

    pub fn parse(s: &str) -> Result<Item> {
        Item::ALL.into_iter().find(|i| i.name() == s).with_context(|| format!("unknown item '{s}' (use {})", Item::ALL.map(Item::name).join(", ")))
    }
}

pub struct Plan {
    pub agents: Vec<AgentKind>,
    pub items: Vec<Item>,
}

/// `frag setup` with flags (`--agents`, `--copy`), or asking in the terminal.
pub fn cmd(agents: Option<String>, copy: Option<String>, yes: bool) -> Result<()> {
    let ctx = Ctx::open()?;
    let interactive = std::io::stdin().is_terminal() && !yes;
    let ask_memory = interactive && copy.is_none();
    let agents = match agents {
        Some(a) => a.split(',').map(|x| AgentKind::parse(x.trim()).with_context(|| format!("unknown agent '{x}'"))).collect::<Result<Vec<_>>>()?,
        None if interactive => ask_agents()?,
        None if ctx.cfg.frag.configured => AGENTS.into_iter().filter(|&a| ctx.cfg.agent_enabled(a)).collect(),
        None => AGENTS.into_iter().filter(|&a| a != AgentKind::Agy || agy_available(&ctx.cfg)).collect(),
    };
    let items = match copy.as_deref() {
        Some("all") => Item::ALL.to_vec(),
        Some("none") => Vec::new(),
        Some(list) => list.split(',').map(|x| Item::parse(x.trim())).collect::<Result<Vec<_>>>()?,
        None if interactive => ask_items()?,
        None => Item::ALL.to_vec(),
    };
    run(&ctx, &Plan { agents: agents.clone(), items }, &mut |l| println!("{l}"))?;
    if ask_memory {
        setup_memory_interactive(&ctx)?;
    }
    if interactive {
        for a in agents {
            if ask(&format!("Log in to frag's {} now?", a.name()), true)? {
                login(&ctx.paths, a)?;
            }
        }
    } else {
        println!("Log in once per agent with frag login");
    }
    Ok(())
}

/// The wizard on first start of the TUI.
pub fn interactive() -> Result<()> {
    println!("frag setup");
    println!("frag runs your agents in homes of its own (~/.local/share/frag/env): your own setup is never read or changed there.");
    cmd(None, None, false)
}

fn ask(q: &str, default: bool) -> Result<bool> {
    print!("{q} [{}] ", if default { "Y/n" } else { "y/N" });
    std::io::stdout().flush()?;
    let mut s = String::new();
    std::io::stdin().lock().read_line(&mut s)?;
    Ok(match s.trim().to_lowercase().as_str() {
        "" => default,
        x => x.starts_with('y') || x.starts_with('a'),
    })
}

fn agy_available(cfg: &crate::config::Config) -> bool {
    Command::new(&cfg.agent(AgentKind::Agy).binary).arg("--version").output().is_ok_and(|o| o.status.success())
}

fn ask_agents() -> Result<Vec<AgentKind>> {
    println!("Which agents should frag run?");
    let cfg = crate::config::Config::load(&Paths::from_env()?)?;
    let mut out = Vec::new();
    for a in AGENTS {
        if ask(&format!("  {}", a.name()), a != AgentKind::Agy || cfg.agent_enabled(a) || agy_available(&cfg))? {
            out.push(a);
        }
    }
    if out.is_empty() {
        bail!("no agent chosen; nothing was changed");
    }
    Ok(out)
}

fn ask_items() -> Result<Vec<Item>> {
    println!("What should frag copy from them? (copies; your agents stay as they are; nothing copied = start empty)");
    let mut out = Vec::new();
    for i in Item::ALL {
        if ask(&format!("  {}", i.about()), true)? {
            out.push(i);
        }
    }
    Ok(out)
}

/// Whether frag's home of an agent is logged in (`None` when the agent cannot tell).
pub fn login_status(paths: &Paths, agent: AgentKind) -> Option<bool> {
    let (bin, args, var, home): (&str, &[&str], &str, PathBuf) = match agent {
        AgentKind::Claude => ("claude", &["auth", "status"], "CLAUDE_CONFIG_DIR", paths.claude_root()),
        AgentKind::Codex => ("codex", &["login", "status"], "CODEX_HOME", paths.codex_root()),
        AgentKind::Agy => return None,
    };
    let o = Command::new(bin).args(args).env(var, home).output().ok()?;
    let text = String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr);
    match agent {
        AgentKind::Claude => serde_json::from_str::<Value>(&text).ok()?.get("loggedIn").and_then(Value::as_bool),
        AgentKind::Codex => Some(o.status.success() && !text.to_lowercase().contains("not logged in")),
        AgentKind::Agy => None,
    }
}

/// `frag login` without an agent: the agents frag runs, their login state, and a choice.
pub fn login_menu() -> Result<()> {
    let ctx = Ctx::open()?;
    let agents: Vec<AgentKind> = AGENTS.into_iter().filter(|a| ctx.cfg.agent_enabled(*a)).collect();
    if agents.is_empty() {
        bail!("frag runs no agent yet: frag setup");
    }
    println!("Log in to frag's agents (their own logins; yours stay as they are):");
    for (i, a) in agents.iter().enumerate() {
        let state = match login_status(&ctx.paths, *a) {
            Some(true) => "logged in",
            Some(false) => "not logged in",
            None => "unknown",
        };
        println!("  {}) {:<12} {state}", i + 1, a.name());
    }
    if !std::io::stdin().is_terminal() {
        bail!("choose in a terminal, or: frag login <agent>");
    }
    print!("Which one? [1-{}, a = all, q = quit] ", agents.len());
    std::io::stdout().flush()?;
    let mut s = String::new();
    std::io::stdin().lock().read_line(&mut s)?;
    let pick: Vec<AgentKind> = match s.trim().to_lowercase().as_str() {
        "a" | "all" => agents.clone(),
        "" | "q" => return Ok(()),
        x => match x.parse::<usize>().ok().and_then(|n| agents.get(n.wrapping_sub(1))) {
            Some(a) => vec![*a],
            None => bail!("no such choice: {x}"),
        },
    };
    for a in pick {
        println!("— {} —", a.name());
        login(&ctx.paths, a)?;
    }
    Ok(())
}

/// `frag claude` / `frag codex` / `frag agy` with arguments: the agent's own command in frag's
/// home (`frag claude plugin install x`, `frag codex login status`), its exit code passed on.
/// Without arguments there is nothing to run: frag no longer starts an agent session itself.
pub fn run_agent(agent: AgentKind, args: Vec<String>) -> Result<()> {
    if args.is_empty() {
        bail!("frag does not start {} sessions itself: run `frag` and press n to start a crew, or pass an agent command (`frag {} login status`)", agent.name(), agent.as_str());
    }
    let ctx = Ctx::open()?;
    if !ctx.cfg.agent_enabled(agent) {
        bail!("{} is not set up in frag (frag setup)", agent.name());
    }
    if !crate::render::render_if_stale(&ctx.paths, &ctx.cfg)? {
        env::sync(&ctx.paths, &ctx.cfg)?;
    }
    let bin = &ctx.cfg.agent(agent).binary;
    let mut cmd = match agent {
        AgentKind::Claude => {
            let mut cmd = Command::new(bin);
            cmd.env("CLAUDE_CONFIG_DIR", ctx.paths.claude_root());
            cmd
        }
        AgentKind::Codex => {
            let mut cmd = Command::new(bin);
            cmd.env("CODEX_HOME", ctx.paths.codex_root());
            cmd
        }
        AgentKind::Agy => adapters::agy::command(bin, &ctx.paths.agy_home()),
    };
    cmd.args(&args).env_remove("FRAG_SESSION_ID");
    if agent == AgentKind::Agy && args == ["models"] {
        use std::io::Write;
        let output = cmd.env("NO_COLOR", "1").output().with_context(|| format!("starting {bin}"))?;
        if output.status.success()
            && let Err(e) = adapters::agy::catalog::save(&ctx.paths.agy_root(), &String::from_utf8_lossy(&output.stdout))
        {
            eprintln!("frag: could not cache Agy models: {e:#}");
        }
        std::io::stdout().write_all(&output.stdout)?;
        std::io::stderr().write_all(&output.stderr)?;
        std::process::exit(output.status.code().unwrap_or(1));
    }
    let st = cmd.status().with_context(|| format!("starting {bin}"))?;
    std::process::exit(st.code().unwrap_or(1));
}

/// Logs in to frag's home of an agent (its own login: the user's stays as it is).
pub fn login(paths: &Paths, agent: AgentKind) -> Result<()> {
    paths.ensure()?;
    if agent == AgentKind::Agy {
        let cfg = crate::config::Config::load(paths)?;
        if !cfg.agent_enabled(agent) {
            bail!("Agy is not set up in frag (frag setup)");
        }
        fs::create_dir_all(paths.agy_root())?;
        let bin = &cfg.agent(agent).binary;
        let status = adapters::agy::command(bin, &paths.agy_home())
            .args(["acp", "--login"]).status().with_context(|| format!("starting {bin}"))?;
        if !status.success() {
            bail!("Agy login failed");
        }
        if let Err(e) = adapters::agy::catalog::refresh(&paths.agy_root(), cfg.agent(agent), true) {
            eprintln!("frag: could not refresh Agy models yet: {e:#}");
        }
        return Ok(());
    }
    let (bin, args, var, home): (&str, &[&str], &str, PathBuf) = match agent {
        AgentKind::Claude => ("claude", &["auth", "login"], "CLAUDE_CONFIG_DIR", paths.claude_root()),
        AgentKind::Codex => ("codex", &["login"], "CODEX_HOME", paths.codex_root()),
        AgentKind::Agy => unreachable!(),
    };
    let st = Command::new(bin).args(args).env(var, &home).status().with_context(|| format!("starting {bin}"))?;
    if !st.success() {
        bail!("{bin} login failed");
    }
    Ok(())
}

pub fn run(ctx: &Ctx, plan: &Plan, say: &mut dyn FnMut(String)) -> Result<()> {
    run_inner(ctx, plan, say)?;
    Ok(())
}

fn run_inner(ctx: &Ctx, plan: &Plan, say: &mut dyn FnMut(String)) -> Result<()> {
    let paths = &ctx.paths;
    paths.ensure()?;
    fs::create_dir_all(&paths.config_dir)?;
    write_agents(paths, &plan.agents)?;
    let has = |a: AgentKind| plan.agents.contains(&a);
    for item in &plan.items {
        let n = match item {
            Item::Instructions => copy_instructions(paths, &has)?,
            Item::Skills => copy_skills(paths, &has)?,
            Item::Subagents => copy_subagents(paths, &has)?,
            Item::Memory => copy_memory(paths, &has)?,
            Item::Mcp => copy_mcp(paths, &plan.agents)?,
            Item::Settings => copy_settings(paths, &has)?,
            Item::Plugins => copy_plugins(paths, &has)?,
            Item::Sessions => copy_sessions(ctx, &plan.agents)?,
        };
        say(format!("{}: {n}", item.name()));
    }
    ensure_memory_index_file(paths)?;
    let cfg = crate::config::Config::load(paths)?;
    crate::render::render(paths, &cfg)?;
    if plan.items.contains(&Item::Sessions) {
        crate::ingest::run(&ctx.store, paths, &cfg, false)?;
    }
    if let Err(e) = crate::memory::index::sync(&ctx.store, paths, &cfg) {
        eprintln!("frag: memory index sync warning: {e:#}");
    }
    Ok(())
}

fn ensure_memory_index_file(paths: &Paths) -> Result<()> {
    let mem_dir = paths.memory_dir();
    fs::create_dir_all(&mem_dir)?;
    let index_path = mem_dir.join("MEMORY.md");
    if !index_path.exists() {
        fs::write(
            &index_path,
            "# Shared memory index\n\nManaged by frag. Use memory_query / memory_write or edit notes here.\n",
        )?;
    }
    Ok(())
}

fn setup_memory_interactive(ctx: &Ctx) -> Result<()> {
    let auto_capture = ask("Enable automatic memory capture & LLM extraction from sessions?", true)?;
    let llm_extract = if auto_capture { "auto" } else { "off" };
    let servers = crate::memory::embed::probe_local_servers();
    let candidate = servers.iter().find(|s| s.suggested_model.is_some()).or_else(|| servers.first());
    let mut embeddings: Option<(&str, &str)> = None;
    match candidate {
        Some(srv) => {
            if let Some(model) = srv.suggested_model.as_deref() {
                if ask(&format!("Detected {} at {} — enable semantic memory embeddings?", srv.kind, srv.endpoint), true)? {
                    embeddings = Some((&srv.endpoint, model));
                }
            } else {
                println!(
                    "Detected {} at {} (no embedding model found; set [memory.embeddings] in config.toml if needed)",
                    srv.kind, srv.endpoint
                );
            }
        }
        None => {
            println!("Semantic embeddings: optional (run Ollama or LM Studio later and set [memory.embeddings] in config.toml)");
        }
    }
    write_memory_config(&ctx.paths, auto_capture, llm_extract, embeddings)?;
    if embeddings.is_some() {
        let cfg = crate::config::Config::load(&ctx.paths)?;
        if let Err(e) = crate::memory::index::sync(&ctx.store, &ctx.paths, &cfg) {
            eprintln!("frag: memory index sync warning: {e:#}");
        }
    }
    Ok(())
}

fn edit_config_toml(paths: &Paths, update: impl FnOnce(&mut toml_edit::DocumentMut, &Path) -> Result<()>) -> Result<()> {
    fs::create_dir_all(&paths.config_dir)?;
    let f = paths.config_dir.join("config.toml");
    let mut doc: toml_edit::DocumentMut = fs::read_to_string(&f)
        .unwrap_or_default()
        .parse()
        .with_context(|| format!("parsing {}", f.display()))?;
    update(&mut doc, &f)?;
    let text = doc.to_string();
    if fs::read_to_string(&f).is_ok_and(|current| current == text) {
        return Ok(());
    }
    if f.exists() {
        let backup = f.with_extension(format!("toml.bak.{}", chrono::Utc::now().timestamp()));
        if !backup.exists() {
            fs::copy(&f, backup)?;
        }
    }
    fs::write(&f, text)?;
    Ok(())
}

fn write_agents(paths: &Paths, agents: &[AgentKind]) -> Result<()> {
    edit_config_toml(paths, |doc, f| {
        let list: toml_edit::Array = agents.iter().map(|a| a.as_str()).collect();
        let t = doc.entry("frag").or_insert(toml_edit::table());
        let t = t.as_table_like_mut().with_context(|| format!("{}: `frag` is not a table", f.display()))?;
        t.insert("agents", toml_edit::value(list));
        Ok(())
    })
}

fn write_memory_config(
    paths: &Paths,
    auto_capture: bool,
    llm_extract: &str,
    embeddings: Option<(&str, &str)>,
) -> Result<()> {
    edit_config_toml(paths, |doc, f| {
        let mem = doc.entry("memory").or_insert(toml_edit::table());
        let mem = mem.as_table_like_mut().with_context(|| format!("{}: `memory` is not a table", f.display()))?;
        mem.insert("auto_capture", toml_edit::value(auto_capture));
        mem.insert("llm_extract", toml_edit::value(llm_extract));
        if let Some((endpoint, model)) = embeddings {
            let emb = mem.entry("embeddings").or_insert(toml_edit::table());
            let emb = emb
                .as_table_like_mut()
                .with_context(|| format!("{}: `memory.embeddings` is not a table", f.display()))?;
            emb.insert("endpoint", toml_edit::value(endpoint));
            emb.insert("model", toml_edit::value(model));
        }
        Ok(())
    })
}

fn copy_instructions(paths: &Paths, has: &dyn Fn(AgentKind) -> bool) -> Result<String> {
    let dst = paths.config_dir.join("AGENTS.md");
    if dst.exists() {
        return Ok("kept the shared AGENTS.md".into());
    }
    let from = [(AgentKind::Claude, paths.original_claude_root().join("CLAUDE.md")), (AgentKind::Codex, paths.original_codex_root().join("AGENTS.md")),
        (AgentKind::Agy, paths.original_agy_root().join("AGENTS.md")),
        (AgentKind::Agy, paths.original_agy_root().join("GEMINI.md")),
        (AgentKind::Agy, paths.original_agy_root().join("config/AGENTS.md")),
        (AgentKind::Agy, paths.original_agy_root().join("config/GEMINI.md"))]
        .into_iter()
        .find(|(a, p)| has(*a) && p.is_file());
    match from {
        Some((_, p)) => {
            fs::copy(&p, &dst)?;
            Ok(format!("AGENTS.md from {}", p.display()))
        }
        None => Ok("none found".into()),
    }
}

/// Enabled Claude plugins: their install folders.
fn claude_plugins(paths: &Paths) -> Vec<PathBuf> {
    let root = paths.original_claude_root();
    let json = |p: PathBuf| fs::read_to_string(p).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).unwrap_or(Value::Null);
    let settings = json(root.join("settings.json"));
    let on: BTreeSet<String> = settings
        .get("enabledPlugins")
        .and_then(Value::as_object)
        .map(|o| o.iter().filter(|(_, v)| v.as_bool() == Some(true)).map(|(k, _)| k.clone()).collect())
        .unwrap_or_default();
    let installed = json(root.join("plugins/installed_plugins.json"));
    let mut out = Vec::new();
    for (name, entries) in installed.get("plugins").and_then(Value::as_object).into_iter().flatten() {
        if !on.contains(name) {
            continue;
        }
        let list = entries.as_array().cloned().unwrap_or_else(|| vec![entries.clone()]);
        if let Some(p) = list.iter().filter_map(|e| e.get("installPath").and_then(Value::as_str)).next_back() {
            out.push(PathBuf::from(p));
        }
    }
    out
}

/// Skill folders (holding SKILL.md) directly under `dir`.
fn skill_dirs(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(dir)
        .map(|rd| rd.flatten().map(|e| e.path()).filter(|p| !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.')) && p.join("SKILL.md").is_file()).collect())
        .unwrap_or_default();
    v.sort();
    v
}

/// Copies a folder, following links (`cp -RL`).
fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    let st = Command::new("cp").arg("-RL").arg(src).arg(dst).status().context("running cp")?;
    if !st.success() {
        bail!("copying {} failed", src.display());
    }
    Ok(())
}

fn copy_skills(paths: &Paths, has: &dyn Fn(AgentKind) -> bool) -> Result<String> {
    let mut sources: Vec<PathBuf> = Vec::new();
    if has(AgentKind::Claude) {
        let root = paths.original_claude_root().join("skills");
        sources.extend(skill_dirs(&root));
        // Skills synced from claude.ai live one level down.
        for bucket in fs::read_dir(root.join("synced")).into_iter().flatten().flatten() {
            sources.extend(skill_dirs(&bucket.path()));
        }
        for p in claude_plugins(paths) {
            sources.extend(skill_dirs(&p.join("skills")));
        }
    }
    if has(AgentKind::Codex) {
        sources.extend(skill_dirs(&paths.original_codex_root().join("skills")));
        sources.extend(skill_dirs(&paths.home.join(".agents/skills")));
    }
    if has(AgentKind::Agy) {
        for dir in ["antigravity-cli/skills", "skills", "config/skills"] {
            sources.extend(skill_dirs(&paths.original_agy_root().join(dir)));
        }
    }
    let dst_root = paths.skills_dir();
    fs::create_dir_all(&dst_root)?;
    let (mut copied, mut kept) = (0, 0);
    for src in sources {
        let Some(name) = src.file_name() else { continue };
        let dst = dst_root.join(name);
        if fs::symlink_metadata(&dst).is_ok() {
            kept += 1;
            continue;
        }
        // A link to a system skill stays a link, so updates of the system reach it.
        match fs::read_link(&src) {
            Ok(t) if t.is_absolute() && !t.starts_with(paths.original_claude_root()) && !t.starts_with(paths.original_codex_root()) && !t.starts_with(paths.original_agy_root()) => symlink(&t, &dst)?,
            _ => copy_tree(&src, &dst)?,
        }
        copied += 1;
    }
    Ok(format!("{copied} copied, {kept} already shared"))
}

fn copy_subagents(paths: &Paths, has: &dyn Fn(AgentKind) -> bool) -> Result<String> {
    let mut files: Vec<PathBuf> = Vec::new();
    let md = |d: PathBuf| -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = fs::read_dir(d).map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "md") && p.is_file()).collect()).unwrap_or_default();
        v.sort();
        v
    };
    if has(AgentKind::Claude) {
        files.extend(md(paths.original_claude_root().join("agents")));
        for p in claude_plugins(paths) {
            files.extend(md(p.join("agents")));
        }
    }
    if has(AgentKind::Agy) {
        files.extend(md(paths.original_agy_root().join("config/agents")));
    }
    let have: BTreeSet<String> = settings::subagents(paths).into_iter().map(|(n, _)| n).collect();
    let dst = paths.config_dir.join("agents");
    fs::create_dir_all(&dst)?;
    let (mut copied, mut kept) = (0, 0);
    for f in files {
        let stem = f.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        if have.contains(&stem) || dst.join(format!("{stem}.md")).exists() {
            kept += 1;
            continue;
        }
        fs::copy(&f, dst.join(format!("{stem}.md")))?;
        copied += 1;
    }
    Ok(format!("{copied} copied, {kept} already shared"))
}

fn copy_memory(paths: &Paths, has: &dyn Fn(AgentKind) -> bool) -> Result<String> {
    let mem = paths.memory_dir();
    if mem.join("MEMORY.md").exists() {
        return Ok("kept the shared memory".into());
    }
    fs::create_dir_all(&mem)?;
    let mut index = String::from("# Memory\n\n");
    let mut n = 0;
    if has(AgentKind::Claude) {
        for p in fs::read_dir(paths.original_claude_root().join("projects")).into_iter().flatten().flatten() {
            let src = p.path().join("memory");
            if src.is_dir() {
                let name = p.file_name().to_string_lossy().trim_start_matches('-').to_string();
                let dst = mem.join("projects").join(&name);
                fs::create_dir_all(dst.parent().unwrap())?;
                copy_tree(&src, &dst)?;
                index.push_str(&format!("- [{name}](projects/{name}/MEMORY.md) — Claude memory of {name}\n"));
                n += 1;
            }
        }
    }
    let codex = paths.original_codex_root().join("memories");
    if has(AgentKind::Codex) && codex.is_dir() {
        copy_tree(&codex, &mem.join("codex"))?;
        index.push_str("- [codex](codex/) — Codex memories\n");
        n += 1;
    }
    fs::write(mem.join("MEMORY.md"), index)?;
    Ok(format!("{n} folder(s) copied"))
}

fn copy_mcp(paths: &Paths, agents: &[AgentKind]) -> Result<String> {
    let home = paths.home.clone();
    let mut shared = settings::shared_mcp(paths)?;
    let (mut copied, mut kept) = (0, 0);
    for &a in agents {
        for name in settings::native_mcp(paths, a, &home).into_keys() {
            if shared.contains_key(&name) || !settings::valid_name(&name) {
                kept += 1;
                continue;
            }
            settings::copy_native(paths, a, &name, &home)?;
            // Only the agents that had it get it.
            let scope = AGENTS.map(|x| agents.contains(&x) && settings::native_mcp(paths, x, &home).contains_key(&name));
            settings::write_scope(&settings::mcp_file(paths), "servers", &name, scope)?;
            shared = settings::shared_mcp(paths)?;
            copied += 1;
        }
    }
    Ok(format!("{copied} copied, {kept} already shared or skipped"))
}

fn copy_settings(paths: &Paths, has: &dyn Fn(AgentKind) -> bool) -> Result<String> {
    let mut done = Vec::new();
    let cs = env::claude_settings(paths);
    let src = paths.original_claude_root().join("settings.json");
    if has(AgentKind::Claude) && !cs.exists() && src.is_file() {
        let mut v: Value = serde_json::from_str(&fs::read_to_string(&src)?)?;
        // Plugins are not copied (their skills and subagents are); frag's Claude installs its own.
        if let Some(o) = v.as_object_mut() {
            o.remove("enabledPlugins");
            o.remove("extraKnownMarketplaces");
        }
        // Scripts the settings run from ~/.claude (status line, hooks) are copied too, so frag's
        // Claude does not depend on the original home.
        relocate_scripts(paths, &mut v)?;
        fs::create_dir_all(cs.parent().unwrap())?;
        fs::write(&cs, serde_json::to_string_pretty(&v)? + "\n")?;
        done.push("claude/settings.json");
    }
    // Claude's custom themes (e.g. Omarchy's, rewritten on every theme change): linked, so the
    // theme follows the system.
    let themes = paths.original_claude_root().join("themes");
    let shared_themes = paths.config_dir.join("claude/themes");
    if has(AgentKind::Claude) && themes.is_dir() && !shared_themes.exists() {
        fs::create_dir_all(&shared_themes)?;
        for e in fs::read_dir(&themes)?.flatten() {
            symlink(e.path(), shared_themes.join(e.file_name()))?;
        }
        done.push("claude/themes");
    }
    // A few onboarding and model-list values, so frag's Claude does not start from zero.
    let cj = paths.claude_root().join(".claude.json");
    if has(AgentKind::Claude)
        && !cj.exists()
        && let Some(o) = fs::read_to_string(paths.home.join(".claude.json")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok())
    {
        let mut seed = serde_json::Map::new();
        for k in ["hasCompletedOnboarding", "additionalModelOptionsCache", "theme"] {
            if let Some(v) = o.get(k) {
                seed.insert(k.into(), v.clone());
            }
        }
        fs::write(&cj, serde_json::to_string_pretty(&Value::Object(seed))?)?;
    }
    // Codex's hooks, with the scripts they run from ~/.codex.
    let hooks = paths.original_codex_root().join("hooks.json");
    let hx = env::codex_hooks(paths);
    if has(AgentKind::Codex) && !hx.exists() && hooks.is_file() {
        let mut v: Value = serde_json::from_str(&fs::read_to_string(&hooks)?)?;
        relocate_scripts_from(paths, &mut v, &paths.original_codex_root(), &paths.config_dir.join("codex/scripts"))?;
        fs::create_dir_all(hx.parent().unwrap())?;
        fs::write(&hx, serde_json::to_string_pretty(&v)? + "\n")?;
        done.push("codex/hooks.json");
    }
    let cx = env::codex_config(paths);
    let src = paths.original_codex_root().join("config.toml");
    if has(AgentKind::Codex) && !cx.exists() && src.is_file() {
        let mut doc: toml_edit::DocumentMut = fs::read_to_string(&src)?.parse()?;
        // MCP servers are frag's (mcp.toml).
        doc.remove("mcp_servers");
        fs::create_dir_all(cx.parent().unwrap())?;
        fs::write(&cx, doc.to_string())?;
        done.push("codex/config.toml");
    }
    let mc = paths.codex_root().join("models_cache.json");
    let src = paths.original_codex_root().join("models_cache.json");
    if has(AgentKind::Codex) && !mc.exists() && src.is_file() {
        fs::copy(&src, &mc)?;
    }
    let agy = env::agy_settings(paths);
    let src = paths.original_agy_root().join("antigravity-cli/settings.json");
    if has(AgentKind::Agy) && !agy.exists() && src.is_file() {
        let mut settings: serde_json::Map<String, Value> = serde_json::from_slice(&fs::read(src)?)?;
        // Portable preferences only. Workspace trust, credentials and provider state stay local.
        settings.retain(|key, _| env::AGY_PORTABLE_KEYS.contains(&key.as_str()));
        fs::create_dir_all(agy.parent().unwrap())?;
        fs::write(&agy, serde_json::to_string_pretty(&settings)? + "\n")?;
        done.push("agy/settings.json");
    }
    Ok(if done.is_empty() { "kept the shared settings".into() } else { done.join(", ") })
}

/// Copies the scripts that the status line and hooks run from `~/.claude` into
/// `claude/scripts/` of the shared layer and points the commands there.
fn relocate_scripts(paths: &Paths, v: &mut Value) -> Result<()> {
    relocate_scripts_from(paths, v, &paths.original_claude_root(), &paths.config_dir.join("claude/scripts"))
}

/// Copies scripts under `orig` that the commands of `v` run into `dst_dir` and points them there.
fn relocate_scripts_from(paths: &Paths, v: &mut Value, orig: &Path, dst_dir: &Path) -> Result<()> {
    let home = paths.home.to_string_lossy().into_owned();
    let fix = |cmd: &mut String| -> Result<()> {
        let mut out = String::new();
        for (i, word) in cmd.split(' ').enumerate() {
            if i > 0 {
                out.push(' ');
            }
            let bare = word.trim_matches(|c| c == '\'' || c == '"');
            let full = bare.strip_prefix("~/").map(|r| format!("{home}/{r}")).unwrap_or_else(|| bare.to_string());
            let p = PathBuf::from(&full);
            if p.starts_with(orig) && p.is_file() {
                fs::create_dir_all(dst_dir)?;
                let dst = dst_dir.join(p.file_name().unwrap_or_default());
                fs::copy(&p, &dst)?;
                out.push_str(&word.replace(bare, &dst.to_string_lossy()));
            } else {
                out.push_str(word);
            }
        }
        *cmd = out;
        Ok(())
    };
    let mut cmds: Vec<&mut Value> = Vec::new();
    if let Some(c) = v.pointer_mut("/statusLine/command") {
        cmds.push(c);
    }
    for c in cmds {
        if let Some(s) = c.as_str() {
            let mut s = s.to_string();
            fix(&mut s)?;
            *c = s.into();
        }
    }
    if let Some(hooks) = v.get_mut("hooks").and_then(Value::as_object_mut) {
        for list in hooks.values_mut().filter_map(Value::as_array_mut) {
            for m in list {
                for h in m.get_mut("hooks").and_then(Value::as_array_mut).into_iter().flatten() {
                    if let Some(s) = h.get("command").and_then(Value::as_str) {
                        let mut s = s.to_string();
                        fix(&mut s)?;
                        h["command"] = s.into();
                    }
                }
            }
        }
    }
    Ok(())
}

/// Installs the user's Claude plugins in frag's Claude home (the plugin store copied, its paths
/// pointed at the copy, the plugins enabled in frag's Claude settings) and copies Codex's plugins.
fn copy_plugins(paths: &Paths, has: &dyn Fn(AgentKind) -> bool) -> Result<String> {
    let mut done = Vec::new();
    let (src, dst) = (paths.original_claude_root().join("plugins"), paths.claude_root().join("plugins"));
    if has(AgentKind::Claude) && src.is_dir() && fs::symlink_metadata(&dst).is_err() {
        // frag's Claude home must not be the user's own one (e.g. symlinked to it).
        if let (Ok(a), Ok(b)) = (paths.claude_root().canonicalize(), paths.original_claude_root().canonicalize())
            && (a.starts_with(&b) || b.starts_with(&a))
        {
            bail!("{} overlaps {}", paths.claude_root().display(), paths.original_claude_root().display());
        }
        // Copy real directory contents into a fresh directory so a symlinked `~/.claude/plugins`
        // never makes `dst` a symlink back into the user's own directory.
        copy_dir_contents(&src, &dst)?;
        if !fs::symlink_metadata(&dst)?.file_type().is_dir() {
            bail!("{} is not a real directory", dst.display());
        }
        let root_canon = paths.claude_root().canonicalize()?;
        let dst_canon = dst.canonicalize()?;
        if !dst_canon.starts_with(&root_canon) {
            bail!("{} escapes {}", dst.display(), paths.claude_root().display());
        }
        let (from, to) = (src.to_string_lossy().into_owned(), dst.to_string_lossy().into_owned());
        for e in fs::read_dir(&dst)?.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "json") {
                let t = fs::read_to_string(&p)?;
                if t.contains(&from) {
                    // Never write through a symlink back into the user's own ~/.claude/plugins.
                    if fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()) {
                        fs::remove_file(&p)?;
                    }
                    fs::write(&p, t.replace(&from, &to))?;
                }
            }
        }
        // Enabled as in the user's Claude.
        let orig = fs::read_to_string(paths.original_claude_root().join("settings.json")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).unwrap_or(Value::Null);
        let cs = env::claude_settings(paths);
        let mut shared: Value = fs::read_to_string(&cs).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| Value::Object(Default::default()));
        if let Some(o) = shared.as_object_mut() {
            for k in ["enabledPlugins", "extraKnownMarketplaces"] {
                if let (false, Some(v)) = (o.contains_key(k), orig.get(k)) {
                    o.insert(k.into(), v.clone());
                }
            }
        }
        fs::create_dir_all(cs.parent().unwrap())?;
        fs::write(&cs, serde_json::to_string_pretty(&shared)? + "\n")?;
        done.push("Claude plugins");
    }
    let (src, dst) = (paths.original_codex_root().join("plugins"), paths.codex_root().join("plugins"));
    if has(AgentKind::Codex) && src.is_dir() && fs::symlink_metadata(&dst).is_err() {
        copy_dir_contents(&src, &dst)?;
        done.push("Codex plugins");
    }
    Ok(if done.is_empty() { "none (or already there)".into() } else { done.join(", ") })
}

/// Copies the transcripts of the user's agents into frag's homes (copy-on-write where the file
/// system can) and points the index at the copies.
fn copy_sessions(ctx: &Ctx, agents: &[AgentKind]) -> Result<String> {
    let paths = &ctx.paths;
    let (mut copied, mut moved) = (0, 0);
    for &a in agents {
        let (from, to) = match a {
            AgentKind::Claude => (paths.original_claude_root(), paths.claude_root()),
            AgentKind::Codex => (paths.original_codex_root(), paths.codex_root()),
            AgentKind::Agy => (paths.original_agy_root(), paths.agy_root()),
        };
        let ad: Box<dyn adapters::Adapter> = match a {
            AgentKind::Claude => Box::new(adapters::claude::ClaudeAdapter::new(from.clone())),
            AgentKind::Codex => Box::new(adapters::codex::CodexAdapter::new(from.clone())),
            AgentKind::Agy => Box::new(adapters::agy::AgyAdapter::new(from.clone())),
        };
        let found = match ad.discover() {
            Ok(found) => found,
            Err(e) => {
                eprintln!("frag: skipped {} sessions: {e:#}", a.as_str());
                continue;
            }
        };
        for src in found {
            let Ok(rel) = src.strip_prefix(&from) else { continue };
            let dst = to.join(rel);
            // A copy the original has grown past (still used in the user's own agent, and not
            // continued in frag) is brought up to date atomically so a failed copy never leaves
            // the previous copy missing; a copy frag continued stays as it is.
            let refresh_copy = a != AgentKind::Agy && dst.exists() && grew_from(&dst, &src);
            if refresh_copy || !dst.exists() {
                fs::create_dir_all(dst.parent().unwrap())?;
                if a == AgentKind::Agy {
                    let source = adapters::agy::AgyAdapter::new(from.clone());
                    let id = src.file_stem().and_then(|v| v.to_str()).context("invalid Antigravity conversation filename")?;
                    let summary = source.summary(id);
                    if summary.as_ref().is_some_and(|s| s["Internal"].as_bool() == Some(true)) {
                        continue;
                    }
                    // The user's own Agy may hold this conversation open (a non-empty WAL):
                    // skip it and copy the rest; a later run picks it up.
                    if let Err(e) = adapters::agy::copy_conversation(&src, &dst) {
                        eprintln!("frag: skipped Antigravity conversation {id}: {e:#}");
                        continue;
                    }
                    if let Some(summary) = &summary {
                        adapters::agy::AgyAdapter::save_import_metadata(&to, id, summary)?;
                    }
                } else {
                    let tmp = dst.with_extension(format!("frag-tmp-{}", uuid::Uuid::new_v4()));
                    if let Err(e) = cp_reflink(&src, &tmp) {
                        let _ = fs::remove_file(&tmp);
                        return Err(e);
                    }
                    if let Err(e) = fs::rename(&tmp, &dst) {
                        let _ = fs::remove_file(&tmp);
                        return Err(e).with_context(|| format!("replacing {}", dst.display()));
                    }
                }
                // Claude keeps a session's side files (subagents, tool results) next to it.
                let side = src.with_extension("");
                if a == AgentKind::Claude && side.is_dir() && !dst.with_extension("").exists() {
                    cp_reflink(&side, &dst.with_extension(""))?;
                }
                copied += 1;
            }
            let md = fs::metadata(&dst)?;
            let mtime = md.mtime() * 1000 + md.mtime_nsec() / 1_000_000;
            moved += ctx.store.relocate_transcript(&src.to_string_lossy(), &dst.to_string_lossy(), md.ino() as i64, mtime)?;
        }
    }
    Ok(format!("{copied} copied, {moved} indexed sessions now point to frag's copies"))
}

/// True when `src` is longer than `copy` and starts with all of it (only appended to).
fn grew_from(copy: &Path, src: &Path) -> bool {
    use std::io::Read;
    let (Ok(a), Ok(b)) = (fs::metadata(copy), fs::metadata(src)) else { return false };
    if b.len() <= a.len() {
        return false;
    }
    let (Ok(mut fa), Ok(fb)) = (fs::File::open(copy), fs::File::open(src)) else { return false };
    let (mut x, mut y) = (Vec::new(), Vec::new());
    fa.read_to_end(&mut x).is_ok() && fb.take(a.len()).read_to_end(&mut y).is_ok() && x == y
}

fn cp_reflink(src: &Path, dst: &Path) -> Result<()> {
    #[cfg(target_os = "linux")]
    let st = Command::new("cp").args(["-a", "--reflink=auto"]).arg(src).arg(dst).status().context("running cp")?;
    #[cfg(target_os = "macos")]
    let st = {
        // APFS copy-on-write clone (`-c`); fall back to plain `cp -a` across filesystems.
        let clone = Command::new("cp")
            .args(["-ac"])
            .arg(src)
            .arg(dst)
            .stderr(std::process::Stdio::null())
            .status()
            .context("running cp")?;
        if clone.success() {
            clone
        } else {
            Command::new("cp").arg("-a").arg(src).arg(dst).status().context("running cp")?
        }
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let st = Command::new("cp").arg("-a").arg(src).arg(dst).status().context("running cp")?;
    if !st.success() {
        bail!("copying {} failed", src.display());
    }
    Ok(())
}

/// Copies the contents of `src` (following `src` itself if it is a symlink to a directory)
/// into a freshly created real directory `dst`.
fn copy_dir_contents(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    cp_reflink(&src.join("."), dst)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::store::Store;

    #[test]
    fn copies_from_the_users_agents_into_frag() {
        let d = tempfile::tempdir().unwrap();
        let h = d.path();
        let paths = Paths::with_home(h);
        let ctx = Ctx { paths: paths.clone(), cfg: Config::default(), store: Store::open_in_memory().unwrap() };
        // The user's own Claude Code and Codex.
        fs::create_dir_all(h.join(".claude/skills/mine")).unwrap();
        fs::write(h.join(".claude/skills/mine/SKILL.md"), "---\nname: mine\ndescription: Mine.\n---\n").unwrap();
        fs::create_dir_all(h.join(".claude/agents")).unwrap();
        fs::write(h.join(".claude/agents/rev.md"), "---\nname: rev\ndescription: Reviews.\n---\n").unwrap();
        fs::write(h.join(".claude/CLAUDE.md"), "MY RULES").unwrap();
        fs::write(h.join(".claude/settings.json"), r#"{"theme":"dark","enabledPlugins":{"x@y":true},"statusLine":{"command":"bash ~/.claude/status.sh"}}"#).unwrap();
        fs::write(h.join(".claude/status.sh"), "echo hi").unwrap();
        fs::write(h.join(".claude.json"), r#"{"hasCompletedOnboarding":true,"oauthAccount":{"secret":1},"mcpServers":{"web":{"type":"http","url":"http://x"}}}"#).unwrap();
        let sid = "00000000-0000-4000-8000-000000000001";
        fs::create_dir_all(h.join(".claude/projects/-w")).unwrap();
        fs::write(h.join(format!(".claude/projects/-w/{sid}.jsonl")), "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"hi\"},\"uuid\":\"u1\",\"timestamp\":\"2026-10-02T14:57:31.694Z\",\"cwd\":\"/w\"}\n").unwrap();
        fs::create_dir_all(h.join(".codex/skills/cx")).unwrap();
        fs::write(h.join(".codex/skills/cx/SKILL.md"), "---\nname: cx\ndescription: C.\n---\n").unwrap();
        fs::write(h.join(".codex/config.toml"), "model = \"m\"\n[mcp_servers.tool]\ncommand = \"t\"\n").unwrap();
        fs::create_dir_all(h.join(".claude/plugins/cache/m/p")).unwrap();
        fs::write(h.join(".claude/plugins/installed_plugins.json"), format!(r#"{{"plugins":{{"p@m":[{{"installPath":"{}"}}]}}}}"#, h.join(".claude/plugins/cache/m/p").display())).unwrap();
        fs::write(h.join(".codex/hooks.json"), format!(r#"{{"hooks":{{"SessionStart":[{{"hooks":[{{"command":"bash '{}' x"}}]}}]}}}}"#, h.join(".codex/hook.sh").display())).unwrap();
        fs::write(h.join(".codex/hook.sh"), "true").unwrap();
        // The index knows the original file.
        crate::ingest::ingest_file(&ctx.store, &adapters::claude::ClaudeAdapter::new(h.join(".claude")), &h.join(format!(".claude/projects/-w/{sid}.jsonl"))).unwrap();
        let before = fs::read_to_string(h.join(".claude/settings.json")).unwrap();
        run(&ctx, &Plan { agents: AGENTS.to_vec(), items: Item::ALL.to_vec() }, &mut |_| {}).unwrap();
        let c = &paths.config_dir;
        assert_eq!(fs::read_to_string(c.join("AGENTS.md")).unwrap(), "MY RULES");
        assert!(c.join("skills/mine/SKILL.md").is_file() && c.join("skills/cx/SKILL.md").is_file());
        assert!(c.join("agents/rev.md").is_file());
        let s: Value = serde_json::from_str(&fs::read_to_string(env::claude_settings(&paths)).unwrap()).unwrap();
        assert_eq!(s["theme"], "dark");
        let script = c.join("claude/scripts/status.sh");
        assert_eq!(s["statusLine"]["command"], format!("bash {}", script.display()));
        assert!(script.is_file());
        let cx = fs::read_to_string(env::codex_config(&paths)).unwrap();
        assert!(cx.contains("model = \"m\"") && !cx.contains("mcp_servers"));
        let shared = settings::shared_mcp(&paths).unwrap();
        assert!(shared["web"].enabled_for(AgentKind::Claude) && !shared["web"].enabled_for(AgentKind::Codex));
        assert!(shared["tool"].enabled_for(AgentKind::Codex) && !shared["tool"].enabled_for(AgentKind::Claude));
        let seed = fs::read_to_string(paths.claude_root().join(".claude.json")).unwrap();
        assert!(seed.contains("hasCompletedOnboarding") && !seed.contains("oauthAccount"));
        // Plugins point at frag's copy and are enabled as in the user's Claude.
        let ip = fs::read_to_string(paths.claude_root().join("plugins/installed_plugins.json")).unwrap();
        assert!(ip.contains(&paths.claude_root().join("plugins/cache/m/p").to_string_lossy().into_owned()), "{ip}");
        let s: Value = serde_json::from_str(&fs::read_to_string(env::claude_settings(&paths)).unwrap()).unwrap();
        assert_eq!(s["enabledPlugins"]["x@y"], true);
        let hooks = fs::read_to_string(env::codex_hooks(&paths)).unwrap();
        assert!(hooks.contains(&c.join("codex/scripts/hook.sh").to_string_lossy().into_owned()), "{hooks}");
        assert!(paths.codex_root().join("hooks.json").is_file());
        // The session is copied, and the index points at the copy.
        let copy = paths.claude_root().join(format!("projects/-w/{sid}.jsonl"));
        assert!(copy.is_file());
        let seg = ctx.store.segment(&format!("claude:{sid}")).unwrap().unwrap();
        assert_eq!(seg.transcript_path, copy.to_string_lossy());
        // frag's homes are set up; the user's own files did not change.
        assert!(paths.claude_root().join("skills/mine").exists() && paths.codex_root().join("skills/cx").exists());
        assert_eq!(fs::read_to_string(h.join(".claude/settings.json")).unwrap(), before);
        assert!(Config::load(&paths).unwrap().frag.configured);
    }

    #[test]
    fn copy_plugins_is_safe_when_source_plugins_dir_is_a_symlink() {
        use std::os::unix::fs::symlink;
        let d = tempfile::tempdir().unwrap();
        let h = d.path();
        let paths = Paths::with_home(h);
        paths.ensure().unwrap();
        let real_plugins = h.join("external-plugins");
        fs::create_dir_all(real_plugins.join("cache/m/p")).unwrap();
        fs::create_dir_all(h.join(".claude")).unwrap();
        let claude_plugins = h.join(".claude/plugins");
        symlink(&real_plugins, &claude_plugins).unwrap();
        let orig_json = format!(
            r#"{{"plugins":{{"p@m":[{{"installPath":"{}"}}]}}}}"#,
            claude_plugins.join("cache/m/p").display()
        );
        fs::write(real_plugins.join("installed_plugins.json"), &orig_json).unwrap();

        copy_plugins(&paths, &|a| a == AgentKind::Claude).unwrap();

        let dst = paths.claude_root().join("plugins");
        assert!(fs::symlink_metadata(&dst).unwrap().file_type().is_dir());
        assert!(!fs::symlink_metadata(&dst).unwrap().file_type().is_symlink());
        assert!(dst.canonicalize().unwrap().starts_with(paths.claude_root().canonicalize().unwrap()));
        let copied = fs::read_to_string(dst.join("installed_plugins.json")).unwrap();
        assert!(copied.contains(&dst.join("cache/m/p").to_string_lossy().into_owned()), "{copied}");
        // Original user directory must remain untouched.
        assert_eq!(fs::read_to_string(real_plugins.join("installed_plugins.json")).unwrap(), orig_json);
    }

    #[test]
    fn write_memory_config_preserves_comments_and_existing_keys() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        fs::create_dir_all(&paths.config_dir).unwrap();
        let cfg_path = paths.config_dir.join("config.toml");
        fs::write(
            &cfg_path,
            "# Top comment\n[frag]\nagents = [\"claude\"]\n\n# Memory section comment\n[memory]\nmin_turns = 5\n",
        )
        .unwrap();

        write_memory_config(
            &paths,
            true,
            "auto",
            Some(("http://127.0.0.1:11434/v1/embeddings", "bge-m3")),
        )
        .unwrap();

        let written = fs::read_to_string(&cfg_path).unwrap();
        assert!(written.contains("# Top comment"), "{written}");
        assert!(written.contains("# Memory section comment"), "{written}");
        assert!(written.contains("min_turns = 5"), "{written}");
        assert!(written.contains("auto_capture = true"), "{written}");
        assert!(written.contains("llm_extract = \"auto\""), "{written}");
        assert!(written.contains("endpoint = \"http://127.0.0.1:11434/v1/embeddings\""), "{written}");
        assert!(written.contains("model = \"bge-m3\""), "{written}");

        let loaded = Config::load(&paths).unwrap();
        assert!(loaded.memory.auto_capture);
        assert_eq!(loaded.memory.llm_extract, "auto");
        assert_eq!(loaded.memory.min_turns, 5);
        assert_eq!(loaded.memory.embeddings.endpoint, "http://127.0.0.1:11434/v1/embeddings");
        assert_eq!(loaded.memory.embeddings.model, "bge-m3");
    }

    #[test]
    fn setup_run_creates_minimal_memory_index_when_copy_none() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        let ctx = Ctx { paths: paths.clone(), cfg: Config::default(), store: Store::open_in_memory().unwrap() };

        run(&ctx, &Plan { agents: vec![AgentKind::Claude], items: Vec::new() }, &mut |_| {}).unwrap();

        let mem_idx = paths.memory_dir().join("MEMORY.md");
        assert!(mem_idx.is_file());
        let text = fs::read_to_string(&mem_idx).unwrap();
        assert!(text.contains("# Shared memory index"), "{text}");
    }
}
