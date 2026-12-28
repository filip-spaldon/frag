//! `frag doctor`: versions, index stats, generated artifacts, protected-path checksums (SPEC §4 N6).

use crate::adapters;
use crate::cli::Ctx;
use crate::config::Paths;
use crate::model::AgentKind;
use anyhow::Result;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

pub type Snapshot = BTreeMap<String, String>;

fn fnv(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in data {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn snap_path(p: &Path, out: &mut Snapshot, depth: usize) {
    let key = p.to_string_lossy().into_owned();
    let Ok(md) = fs::symlink_metadata(p) else {
        out.insert(key, "absent".into());
        return;
    };
    if md.file_type().is_symlink() {
        let t = fs::read_link(p).map(|t| t.to_string_lossy().into_owned()).unwrap_or_default();
        out.insert(key, format!("symlink:{t}"));
    } else if md.is_dir() {
        out.insert(key, "dir".into());
        if depth >= 6 {
            return;
        }
        // Entry names, sizes and mtimes via read_dir; never `.` or `..`.
        if let Ok(rd) = fs::read_dir(p) {
            for e in rd.flatten() {
                snap_path(&e.path(), out, depth + 1);
            }
        }
    } else if depth == 0 || md.len() < 8 * 1024 * 1024 && is_config_like(p) {
        // Top-level protected files: content hash.
        let h = fs::read(p).map(|d| format!("{:016x}", fnv(&d))).unwrap_or_else(|_| "unreadable".into());
        out.insert(key, format!("file:{h}"));
    } else {
        out.insert(key, format!("size:{}:mtime:{}", md.len(), md.mtime()));
    }
}

fn is_config_like(p: &Path) -> bool {
    p.extension().is_some_and(|e| e == "md" || e == "toml" || e == "json")
}

pub fn protected_roots(paths: &Paths) -> Vec<PathBuf> {
    let claude = paths.agent_root(AgentKind::Claude);
    let codex = paths.agent_root(AgentKind::Codex);
    let agy = paths.agent_root(AgentKind::Agy);
    let copilot = paths.agent_root(AgentKind::Copilot);
    let mut v = vec![
        claude.join("settings.json"),
        claude.join("CLAUDE.md"),
        claude.join("skills"),
        claude.join("agents"),
        codex.join("config.toml"),
        codex.join("hooks.json"),
        codex.join("AGENTS.md"),
        codex.join("skills"),
        paths.home.join(".agents/skills"),
        agy.join("AGENTS.md"),
        agy.join("GEMINI.md"),
        agy.join("config"),
        agy.join("antigravity-cli/settings.json"),
        copilot.join("settings.json"),
        copilot.join("mcp-config.json"),
        copilot.join("copilot-instructions.md"),
        copilot.join("skills"),
    ];
    if let Ok(rd) = fs::read_dir(claude.join("projects")) {
        let mut mem: Vec<PathBuf> = rd.flatten().map(|e| e.path().join("memory")).filter(|p| p.exists()).collect();
        mem.sort();
        v.extend(mem);
    }
    v
}

pub fn snapshot(paths: &Paths) -> Snapshot {
    let mut s = Snapshot::new();
    for r in protected_roots(paths) {
        snap_path(&r, &mut s, 0);
    }
    s
}

pub fn diff(old: &Snapshot, new: &Snapshot) -> Vec<String> {
    let mut d = Vec::new();
    for (k, v) in new {
        match old.get(k) {
            None => d.push(format!("added    {k}")),
            Some(o) if o != v => d.push(format!("changed  {k}")),
            _ => {}
        }
    }
    for k in old.keys() {
        if !new.contains_key(k) {
            d.push(format!("removed  {k}"));
        }
    }
    d
}

fn protected(ctx: &Ctx) -> Result<()> {
    let snap_file = ctx.paths.state_dir.join("protected.json");
    let new = snapshot(&ctx.paths);
    match fs::read_to_string(&snap_file).ok().and_then(|t| serde_json::from_str::<Snapshot>(&t).ok()) {
        Some(old) => {
            let d = diff(&old, &new);
            if d.is_empty() {
                println!("protected paths: unchanged ({} entries)", new.len());
            } else {
                println!("protected paths: {} difference(s) since the last snapshot", d.len());
                for l in d.iter().take(50) {
                    println!("  {l}");
                }
            }
        }
        None => println!("protected paths: first snapshot saved ({} entries)", new.len()),
    }
    crate::config::write_private_file(&snap_file, &serde_json::to_string(&new)?)
}

/// The user's allow rules that an agent applies before it asks frag, per agent. True: a rule among them
/// publishes or deletes.
pub fn own_rules(paths: &Paths) -> Vec<(AgentKind, bool, String)> {
    AgentKind::ALL.into_iter().flat_map(|agent| {
        let (risky, other): (Vec<_>, Vec<_>) = adapters::own_allow_rules(agent, paths).iter()
            .map(|rule| crate::cli::plain(rule).to_string()).partition(|rule| crate::crew::policy::rule_allows_sensitive(rule));
        [(agent, true, risky), (agent, false, other)]
    }).filter(|(.., rules)| !rules.is_empty()).map(|(agent, risky, rules)| (agent, risky, rules.join(", "))).collect()
}

fn version(bin: &str) -> String {
    match crate::query_child::QueryChild::output(Command::new(bin).arg("--version"), &[], Instant::now() + Duration::from_secs(10)) {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().lines().next().unwrap_or_default().trim_end_matches('.').to_string(),
        Ok(o) => format!("error (exit {})", o.status),
        Err(e) => format!("not found ({e})"),
    }
}

fn obsolete_transfer_warning(paths: &Paths) -> Option<String> {
    let text = fs::read_to_string(paths.config_dir.join("config.toml")).ok()?;
    let table = toml::from_str::<toml::Table>(&text).ok()?;
    let transfer = table.get("transfer")?;
    let moves: Vec<_> = crate::config::LEGACY_MEMORY_COMMAND_KEYS.into_iter()
        .filter(|&(old, _)| transfer.get(old).is_some())
        .map(|(old, new)| format!("[transfer] {old} to [memory] {new}"))
        .collect();
    if moves.is_empty() {
        return Some("[transfer] in config.toml is obsolete and can be removed".into());
    }
    Some(format!(
        "[transfer] in config.toml is obsolete. Move {} (including empty arrays) where the [memory] key is unset, then remove [transfer].",
        moves.join(", ")
    ))
}

/// A config key of the removed interactive launch; it is ignored, the warning names it once.
fn obsolete_launch_keys(paths: &Paths) -> Option<String> {
    let text = fs::read_to_string(paths.config_dir.join("config.toml")).ok()?;
    let table = toml::from_str::<toml::Table>(&text).ok()?;
    let mut found = Vec::new();
    for agent in ["claude", "codex", "agy", "copilot"] {
        if table.get("agents").and_then(|a| a.get(agent)).and_then(|a| a.get("allow_bypass_permissions")).is_some() {
            found.push(format!("[agents.{agent}] allow_bypass_permissions"));
        }
    }
    (!found.is_empty()).then(|| format!("{} in config.toml no longer do anything (the agent's own settings hold when frag opens it) and can be removed", found.join(", ")))
}

pub fn run(protected_only: bool) -> Result<()> {
    let ctx = Ctx::open()?;
    if protected_only {
        protected(&ctx)?;
    }
    println!("versions:");
    for k in AgentKind::ALL {
        let text = version(&ctx.cfg.agent(k).binary);
        println!("  {k}: {text}");
    }
    println!("  frag: {}", env!("CARGO_PKG_VERSION"));
    for k in AgentKind::ALL {
        for line in crate::homes::ignored_from_env(k) {
            println!("warning: {}", crate::cli::plain(&line));
        }
    }

    let count = |sql: &str| -> i64 { ctx.store.conn.query_row(sql, [], |r| r.get(0)).unwrap_or(-1) };
    let size = fs::metadata(&ctx.paths.db).map(|m| m.len()).unwrap_or(0);
    println!(
        "database: {} ({:.1} MiB) sessions {} segments {} items {}",
        ctx.paths.db.display(),
        size as f64 / 1048576.0,
        count("SELECT COUNT(*) FROM sessions"),
        count("SELECT COUNT(*) FROM segments"),
        count("SELECT COUNT(*) FROM items"),
    );

    // Read-only parse pass: how many records have a type frag does not know.
    let mut unknown = 0u64;
    let mut files = 0usize;
    for k in AgentKind::ALL {
        let ad = adapters::adapter(k, &ctx.paths);
        for f in ad.discover().unwrap_or_default() {
            files += 1;
            if let Ok(p) = ad.parse(&f, 0) {
                unknown += p.unknown_records;
                if p.paginated_unreadable {
                    let id = ad.native_id_from_path(&f).or(p.meta.native_id).unwrap_or_else(|| f.display().to_string());
                    println!("  {k} {}: not readable yet (paginated history)", crate::cli::plain(&id));
                }
            }
        }
    }
    println!("ingest: {files} transcripts, {unknown} unknown records");
    if let Some(warning) = crate::ingest::future_start(&ctx.store)? {
        println!("  warning: {warning}");
    }

    println!("shared layer ({}):", ctx.paths.config_dir.display());
    let ok = ctx.paths.config_dir.join("config.toml").exists();
    println!("  config.toml: {}", if ok { "ok" } else { "MISSING" });
    if let Some(line) = unused_rules(&ctx.paths) {
        println!("  {line}");
    }
    for line in memory_folder(&ctx.paths) {
        println!("  {line}");
    }

    if let Some(warning) = obsolete_transfer_warning(&ctx.paths) {
        println!("  warning: {warning}");
    }
    if let Some(warning) = obsolete_launch_keys(&ctx.paths) {
        println!("  warning: {warning}");
    }
    let agents = AgentKind::ALL.map(|agent| format!("{} {}", agent.product(), if ctx.cfg.agent_enabled(agent) { "is on" } else { ctx.cfg.why_off(agent) }));
    println!("agents: {}", agents.join(" · "));
    for line in crate::setup::report(&ctx.paths, &ctx.cfg.enabled_agents()) {
        println!("{line}");
    }

    let rules = own_rules(&ctx.paths);
    if !rules.is_empty() { println!("own allow rules (a crew role runs these without asking frag):"); }
    for (agent, risky, rules) in rules {
        println!("  {}{agent}: {rules}", if risky { "warning: publishes or deletes unasked, " } else { "" });
    }

    println!("memory:");
    if let Err(e) = crate::memory::index::sync(&ctx.store, &ctx.paths, &ctx.cfg) {
        println!("  sync warning: {e:#}");
    }
    match crate::memory::index::stats(&ctx.store, &ctx.cfg) {
        Ok(st) => {
            println!(
                "  curated {}  episodes {}  archived {}  superseded {}  pinned {}",
                st.curated, st.episodes, st.archived, st.superseded, st.pinned
            );
            if ctx.cfg.memory.embeddings.to_embed_config().enabled() {
                println!("  embedded: {} / {}", st.embedded, st.curated + st.episodes);
            }
            println!("  uncaptured sessions: {}", st.uncaptured_sessions);
            if st.broken_links.is_empty() {
                println!("  broken wikilinks: 0");
            } else {
                println!("  broken wikilinks: {} (showing up to 5)", st.broken_links.len());
                for (from, target) in st.broken_links.iter().take(5) {
                    println!("    {} -> {}", crate::cli::plain(from), crate::cli::plain(target));
                }
            }
        }
        Err(e) => println!("  stats error: {e:#}"),
    }
    Ok(())
}

/// The rules file of earlier versions, while it has text no agent gets.
fn unused_rules(paths: &Paths) -> Option<String> {
    let old = paths.config_dir.join("AGENTS.md");
    if fs::read_to_string(&old).ok()?.trim().is_empty() {
        return None;
    }
    let shared = paths.home.join(".agents/AGENTS.md");
    if fs::canonicalize(&old).ok() == fs::canonicalize(&shared).ok() {
        return None;
    }
    Some(format!("{}: not used any more (shared rules are in {})", old.display(), shared.display()))
}

/// The shared memory folder, and the old one while it is still there.
fn memory_folder(paths: &Paths) -> Vec<String> {
    let dir = paths.memory_dir();
    let state = match (dir.is_dir(), dir.join(".git").exists()) {
        (false, _) => "MISSING",
        (true, false) => "ok",
        (true, true) => "ok (git)",
    };
    let mut lines = vec![format!("{}: {state}", dir.display())];
    let old = paths.config_dir.join("memory");
    if old.is_dir() {
        lines.push(format!("older notes in {}: see `frag memory merge`", old.display()));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn obsolete_transfer_config_loads_and_warns() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        fs::create_dir_all(&paths.config_dir).unwrap();
        let file = paths.config_dir.join("config.toml");
        fs::write(&file, "[memory]\nmin_turns = 5\n").unwrap();
        assert_eq!(obsolete_transfer_warning(&paths), None);

        fs::write(&file, "[transfer]\nmode = 42\n[keys]\ntransfer = \"n\"\n").unwrap();
        let cfg = crate::config::Config::load(&paths).unwrap();
        assert_eq!(cfg.memory.llm_command, ["claude", "-p", "--model", "haiku"]);
        assert_eq!(obsolete_transfer_warning(&paths).as_deref(), Some("[transfer] in config.toml is obsolete and can be removed"));

        fs::write(&file, "[transfer]\nsummary_command = []\nfallback_summary_command = []\n").unwrap();
        let warning = obsolete_transfer_warning(&paths).unwrap();
        assert!(warning.contains("[transfer] summary_command to [memory] llm_command"), "{warning}");
        assert!(warning.contains("[transfer] fallback_summary_command to [memory] llm_fallback_command"), "{warning}");
        assert!(warning.contains("including empty arrays"), "{warning}");
    }

    #[test]
    fn an_old_rules_file_with_content_is_reported_as_unused() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        fs::create_dir_all(&paths.config_dir).unwrap();
        let old = paths.config_dir.join("AGENTS.md");
        assert_eq!(unused_rules(&paths), None);
        fs::write(&old, " \n").unwrap();
        assert_eq!(unused_rules(&paths), None);
        fs::write(&old, "be brief\n").unwrap();
        let line = unused_rules(&paths).unwrap();
        assert!(line.contains(old.to_str().unwrap()) && line.contains("not used any more"), "{line}");
        assert_eq!(fs::read_to_string(&old).unwrap(), "be brief\n");
        // The shared file links to it: the text is in use.
        fs::create_dir_all(d.path().join(".agents")).unwrap();
        std::os::unix::fs::symlink(&old, d.path().join(".agents/AGENTS.md")).unwrap();
        assert_eq!(unused_rules(&paths), None);
    }

    #[test]
    fn reports_the_shared_memory_and_unmerged_notes() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        let lines = memory_folder(&paths);
        assert!(lines[0].ends_with(".agents/memory: MISSING") && lines.len() == 1, "{lines:?}");
        fs::create_dir_all(paths.memory_dir().join(".git")).unwrap();
        fs::create_dir_all(paths.config_dir.join("memory")).unwrap();
        let lines = memory_folder(&paths);
        assert!(lines[0].ends_with(".agents/memory: ok (git)"), "{lines:?}");
        assert!(lines[1].contains("frag memory merge"), "{lines:?}");
    }

    #[test]
    fn own_allow_rules_are_reported_with_a_warning() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        assert!(own_rules(&paths).is_empty());
        fs::create_dir_all(d.path().join(".codex/rules")).unwrap();
        fs::write(d.path().join(".codex/rules/default.rules"), "prefix_rule(pattern=[\"git\", [\"tag\", \"push\"]])").unwrap();
        assert_eq!(own_rules(&paths), [(AgentKind::Codex, true, "command(git push)".into()), (AgentKind::Codex, false, "command(git tag)".into())]);
        let entries = crate::settings::entries(&paths, &crate::config::Config::default(), crate::settings::Tab::Crew);
        let [.., risky, other] = &entries[..] else { panic!("no rows") };
        assert_eq!((risky.name.as_str(), risky.detail.as_str()), ("Codex rules", "publish or delete unasked: command(git push)"));
        assert!(risky.note.is_some() && other.note.is_none());
        assert_eq!(other.detail, "run unasked: command(git tag)");
    }

    #[test]
    fn removed_launch_keys_load_and_warn_once() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        fs::create_dir_all(&paths.config_dir).unwrap();
        let file = paths.config_dir.join("config.toml");
        fs::write(&file, "[keys]\nquit = \"q\"\n").unwrap();
        assert_eq!(obsolete_launch_keys(&paths), None);
        fs::write(&file, "[agents.claude]\nallow_bypass_permissions = true\n[keys]\ndetach = \"ctrl+g\"\n").unwrap();
        assert_eq!(crate::config::Config::load(&paths).unwrap().keys.detach, "ctrl+g");
        let warning = obsolete_launch_keys(&paths).unwrap();
        assert!(warning.contains("[agents.claude] allow_bypass_permissions") && !warning.contains("detach"), "{warning}");
    }

    #[test]
    fn snapshot_detects_changes() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        fs::create_dir_all(d.path().join(".claude")).unwrap();
        fs::create_dir_all(d.path().join(".codex/skills/x")).unwrap();
        fs::write(d.path().join(".claude/settings.json"), "{}").unwrap();
        fs::write(d.path().join(".codex/skills/x/SKILL.md"), "a").unwrap();
        let a = snapshot(&paths);
        assert!(diff(&a, &snapshot(&paths)).is_empty());
        fs::write(d.path().join(".claude/settings.json"), "{ }").unwrap();
        fs::write(d.path().join(".codex/skills/x/new.md"), "n").unwrap();
        let dd = diff(&a, &snapshot(&paths));
        assert_eq!(dd.len(), 2, "{dd:?}");
        // Unrelated writes in ~/.claude do not show up.
        fs::write(d.path().join(".claude/history.jsonl"), "x").unwrap();
        assert_eq!(diff(&a, &snapshot(&paths)).len(), 2);
    }
}
