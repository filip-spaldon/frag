//! `frag doctor`: versions, index stats, generated artifacts, protected-path checksums (SPEC §4 N6).

use crate::adapters;
use crate::cli::Ctx;
use crate::config::Paths;
use crate::model::AgentKind;
use crate::render::CODEX_LIMIT;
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
    let h = &paths.home;
    let mut v = vec![
        h.join(".claude/settings.json"),
        h.join(".claude/CLAUDE.md"),
        h.join(".claude/skills"),
        h.join(".claude/agents"),
        h.join(".codex/config.toml"),
        h.join(".codex/hooks.json"),
        h.join(".codex/AGENTS.md"),
        h.join(".codex/skills"),
        h.join(".agents/skills"),
        h.join(".gemini/AGENTS.md"),
        h.join(".gemini/GEMINI.md"),
        h.join(".gemini/config"),
        h.join(".gemini/antigravity-cli/settings.json"),
    ];
    if let Ok(rd) = fs::read_dir(h.join(".claude/projects")) {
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
    fs::create_dir_all(&ctx.paths.state_dir)?;
    fs::write(&snap_file, serde_json::to_string(&new)?)?;
    Ok(())
}

fn version(bin: &str) -> String {
    match crate::query_child::QueryChild::output(Command::new(bin).arg("--version"), &[], Instant::now() + Duration::from_secs(10)) {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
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

/// Config keys of the removed interactive launch; they are ignored, the warning names them once.
fn obsolete_launch_keys(paths: &Paths) -> Option<String> {
    let text = fs::read_to_string(paths.config_dir.join("config.toml")).ok()?;
    let table = toml::from_str::<toml::Table>(&text).ok()?;
    let mut found = Vec::new();
    for agent in ["claude", "codex", "agy"] {
        if table.get("agents").and_then(|a| a.get(agent)).and_then(|a| a.get("allow_bypass_permissions")).is_some() {
            found.push(format!("[agents.{agent}] allow_bypass_permissions"));
        }
    }
    if table.get("keys").and_then(|k| k.get("detach")).is_some() {
        found.push("[keys] detach".to_string());
    }
    (!found.is_empty()).then(|| format!("{} in config.toml no longer do anything (frag has no interactive agent launch) and can be removed", found.join(", ")))
}

/// Versions the headless crew protocol was verified against (SPEC 8.4) and what a different
/// version may break.
fn crew_protocol(kind: AgentKind) -> ([u64; 3], &'static str) {
    match kind {
        AgentKind::Claude => ([2, 1, 345], "stream-json control requests (interrupt, permission mode), the SDK MCP channel, the pre-tool edit hook"),
        AgentKind::Codex => ([0, 177, 1], "app-server v2 (outputSchema turns, thread resume, steer, interrupt, approvals)"),
        AgentKind::Agy => ([1, 5, 28], "ACP protocol version 1 sessions and streaming, the print-mode stream-json fallback"),
    }
}

/// The first `x.y.z` in a `--version` output.
fn parse_version(text: &str) -> Option<[u64; 3]> {
    text.split(|c: char| !(c.is_ascii_digit() || c == '.')).find_map(|word| {
        let parts: Vec<u64> = word.split('.').map(|p| p.parse().ok()).collect::<Option<_>>()?;
        (parts.len() >= 3).then(|| [parts[0], parts[1], parts[2]])
    })
}

/// One `crew capabilities` line for an agent's `--version` output.
fn crew_capability(kind: AgentKind, output: &str) -> String {
    let (verified, risk) = crew_protocol(kind);
    let tested = format!("{}.{}.{}", verified[0], verified[1], verified[2]);
    match parse_version(output) {
        None => format!("unknown version ({output}); verified with {tested}"),
        Some(v) if v == verified => format!("ok ({tested})"),
        Some(v) if v > verified => format!("untested-newer ({}.{}.{}, verified {tested}); may break: {risk}", v[0], v[1], v[2]),
        Some(v) => format!("too-old ({}.{}.{}, needs {tested}); may break: {risk}", v[0], v[1], v[2]),
    }
}

/// Sizes of the crew snapshot stores (`<data>/snapshots/*.git`), largest first.
fn snapshot_stores(paths: &Paths) -> Vec<(String, u64)> {
    fn size(p: &Path) -> u64 {
        match fs::symlink_metadata(p) {
            Ok(m) if m.is_dir() => fs::read_dir(p).map(|d| d.flatten().map(|e| size(&e.path())).sum()).unwrap_or(0),
            Ok(m) => m.len(),
            Err(_) => 0,
        }
    }
    let mut stores: Vec<(String, u64)> = fs::read_dir(paths.data_dir.join("snapshots")).map(|d| d.flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".git"))
        .map(|e| (e.file_name().to_string_lossy().into_owned(), size(&e.path())))
        .collect()).unwrap_or_default();
    stores.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    stores
}

fn crew_report(ctx: &Ctx, versions: &BTreeMap<AgentKind, String>) {
    println!("crew:");
    for k in AgentKind::ALL {
        if ctx.cfg.agent_enabled(k) {
            println!("  {k} capabilities: {}", crew_capability(k, &versions[&k]));
        }
    }
    let stores = snapshot_stores(&ctx.paths);
    let total: u64 = stores.iter().map(|s| s.1).sum();
    println!("  snapshot stores: {} ({:.1} MiB) in {}", stores.len(), total as f64 / 1048576.0, ctx.paths.data_dir.join("snapshots").display());
    for (name, bytes) in stores.iter().take(3) {
        println!("    {name}: {:.1} MiB", *bytes as f64 / 1048576.0);
    }
}

pub fn run(protected_only: bool) -> Result<()> {
    let ctx = Ctx::open()?;
    if protected_only {
        protected(&ctx)?;
    }
    println!("versions:");
    let mut versions = BTreeMap::new();
    for k in AgentKind::ALL {
        let text = version(&ctx.cfg.agent(k).binary);
        println!("  {k}: {text}");
        versions.insert(k, text);
    }
    println!("  frag: {}", env!("CARGO_PKG_VERSION"));

    let count = |sql: &str| -> i64 { ctx.store.conn.query_row(sql, [], |r| r.get(0)).unwrap_or(-1) };
    let size = fs::metadata(&ctx.paths.db).map(|m| m.len()).unwrap_or(0);
    println!(
        "database: {} ({:.1} MiB) sessions {} segments {} items {} launches {}",
        ctx.paths.db.display(),
        size as f64 / 1048576.0,
        count("SELECT COUNT(*) FROM sessions"),
        count("SELECT COUNT(*) FROM segments"),
        count("SELECT COUNT(*) FROM items"),
        count("SELECT COUNT(*) FROM launches"),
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
            }
        }
    }
    println!("ingest: {files} transcripts, {unknown} unknown records");

    println!("generated ({}):", ctx.paths.generated.display());
    for rel in ["claude/instructions.md", "codex/developer_instructions.md"] {
        match fs::metadata(ctx.paths.generated.join(rel)) {
            Ok(m) => println!("  {rel}: {} bytes", m.len()),
            Err(_) => println!("  {rel}: missing (run `frag render`)"),
        }
    }
    if let Ok(m) = fs::metadata(ctx.paths.generated.join("codex/developer_instructions.md")) {
        let pct = m.len() as f64 * 100.0 / CODEX_LIMIT as f64;
        let warn = if m.len() as usize > CODEX_LIMIT { "  WARNING: over limit" } else if pct > 80.0 { "  warning: close to limit" } else { "" };
        println!("  codex instructions: {} of {} bytes ({pct:.0}%){warn}", m.len(), CODEX_LIMIT);
    }

    if ctx.cfg.agent_enabled(AgentKind::Agy) {
        let root = ctx.paths.agy_root();
        let count = |p: PathBuf| fs::read_dir(p).map(|d| d.count()).unwrap_or(0);
        let mcp = fs::read_to_string(root.join("config/mcp_config.json")).ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|v| v.get("mcpServers").and_then(|m| m.as_object()).map(|m| m.len()))
            .unwrap_or(0);
        match fs::metadata(root.join("AGENTS.md")) {
            Ok(m) => println!("  agy home: rules {} bytes, skills {}, subagents {}, MCP servers {mcp}",
                m.len(), count(root.join("config/skills")), count(root.join("config/agents"))),
            Err(_) => println!("  agy home: not rendered (run `frag render`)"),
        }
    }

    println!("shared layer ({}):", ctx.paths.config_dir.display());
    for rel in ["config.toml", "AGENTS.md", "overlays/claude.md", "overlays/codex.md", "skills", "agents/claude", "memory"] {
        let ok = ctx.paths.config_dir.join(rel).exists();
        println!("  {rel}: {}", if ok { "ok" } else { "MISSING" });
    }

    if let Some(warning) = obsolete_transfer_warning(&ctx.paths) {
        println!("  warning: {warning}");
    }
    if let Some(warning) = obsolete_launch_keys(&ctx.paths) {
        println!("  warning: {warning}");
    }

    crew_report(&ctx, &versions);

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
    fn removed_launch_keys_load_and_warn_once() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        fs::create_dir_all(&paths.config_dir).unwrap();
        let file = paths.config_dir.join("config.toml");
        fs::write(&file, "[keys]\nquit = \"q\"\n").unwrap();
        assert_eq!(obsolete_launch_keys(&paths), None);
        fs::write(&file, "[agents.claude]\nallow_bypass_permissions = true\n[keys]\ndetach = \"ctrl+]\"\n").unwrap();
        crate::config::Config::load(&paths).unwrap();
        let warning = obsolete_launch_keys(&paths).unwrap();
        assert!(warning.contains("[agents.claude] allow_bypass_permissions, [keys] detach"), "{warning}");
    }

    #[test]
    fn crew_capability_compares_with_the_probed_version() {
        assert_eq!(parse_version("2.1.345 (Claude Code)"), Some([2, 1, 345]));
        assert_eq!(parse_version("codex-cli 0.177.1"), Some([0, 177, 1]));
        assert_eq!(parse_version("not found"), None);
        assert_eq!(crew_capability(AgentKind::Claude, "2.1.345 (Claude Code)"), "ok (2.1.345)");
        let newer = crew_capability(AgentKind::Codex, "codex-cli 0.180.0");
        assert!(newer.starts_with("untested-newer (0.180.0, verified 0.177.1); may break: app-server"), "{newer}");
        let old = crew_capability(AgentKind::Agy, "antigravity 1.4.9");
        assert!(old.starts_with("too-old (1.4.9, needs 1.5.28)"), "{old}");
        assert!(crew_capability(AgentKind::Agy, "not found (x)").starts_with("unknown version"));
    }

    #[test]
    fn snapshot_stores_are_sized_largest_first() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        assert!(snapshot_stores(&paths).is_empty());
        let root = paths.data_dir.join("snapshots");
        fs::create_dir_all(root.join("a.git/objects")).unwrap();
        fs::create_dir_all(root.join("b.git")).unwrap();
        fs::create_dir_all(root.join("other")).unwrap();
        fs::write(root.join("a.git/objects/x"), vec![0u8; 10]).unwrap();
        fs::write(root.join("b.git/y"), vec![0u8; 30]).unwrap();
        fs::write(root.join("other/z"), vec![0u8; 99]).unwrap();
        assert_eq!(snapshot_stores(&paths), vec![("b.git".into(), 30), ("a.git".into(), 10)]);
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
