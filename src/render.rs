//! Per-launch artifacts in `generated/` (SPEC §7, §9, §16). Only frag's own directory is written.

use crate::config::{Config, Paths};
use crate::model::AgentKind;
use anyhow::{Context, Result, bail};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub const CODEX_LIMIT: usize = 100 * 1024;

#[derive(Debug, Default)]
pub struct Rendered {
    pub files: Vec<PathBuf>,
    pub codex_bytes: usize,
}

/// A shared skill: its folder in `skills/` (holding `SKILL.md`).
pub struct Skill {
    pub dir: PathBuf,
}

/// Minimal YAML frontmatter reader: `name` and `description` (plain, quoted, `>` or `|` blocks).
pub fn parse_frontmatter(text: &str) -> (Option<String>, Option<String>) {
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return (None, None);
    }
    let mut fm: Vec<&str> = Vec::new();
    for l in lines {
        if l.trim() == "---" {
            break;
        }
        fm.push(l);
    }
    let get = |key: &str| -> Option<String> {
        let prefix = format!("{key}:");
        let i = fm.iter().position(|l| l.starts_with(&prefix))?;
        let rest = fm[i][prefix.len()..].trim();
        if rest.starts_with('>') || rest.starts_with('|') {
            let folded = rest.starts_with('>');
            let mut parts: Vec<&str> = Vec::new();
            for l in &fm[i + 1..] {
                if l.starts_with(' ') || l.starts_with('\t') || l.trim().is_empty() {
                    parts.push(l.trim());
                } else {
                    break;
                }
            }
            let sep = if folded { " " } else { "\n" };
            Some(parts.into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join(sep))
        } else {
            let v = rest.trim_matches(|c| c == '"' || c == '\'');
            Some(v.to_string())
        }
    };
    (get("name"), get("description"))
}

/// Skills in `skills_dir` (sorted by directory name) that are enabled for `kind`.
pub fn skills_for(paths: &Paths, cfg: &Config, kind: AgentKind) -> Vec<Skill> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(paths.skills_dir()) else { return out };
    let mut dirs: Vec<PathBuf> = rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.join("SKILL.md").is_file()).collect();
    dirs.sort();
    for dir in dirs {
        let dname = dir.file_name().unwrap().to_string_lossy().into_owned();
        if !cfg.skill_enabled(&dname, kind) {
            continue;
        }
        out.push(Skill { dir });
    }
    out
}

fn read_opt(p: &Path) -> String {
    fs::read_to_string(p).unwrap_or_default()
}

/// When to reach for frag's own MCP tools. Every agent gets it after the shared rules and its
/// overlay; kept short because it rides along in every session's context.
pub const FRAG_TOOLS: &str = "## frag tools (MCP server `frag`)\n\
- The user mentions earlier work (\"we changed\", \"last time\", \"before\", another session): call \
`history_search` with `all_sessions=true` first, then `history_show` on the hits. Do this before grepping files or backups.\n\
- Known facts, gotchas, decisions: `memory_query` first. A note's `origin_session` opens with `history_show`. \
Save a verified reusable lesson with `memory_write`.\n\
- Full tool output: `history_tool_output`. Team sessions: `workspace_sessions`, `workspace_session_read`.\n";

/// The shared rules, the agent's overlay and the frag tools block.
fn base_instructions(paths: &Paths, overlay: &str) -> String {
    let mut s = format!("{}\n\n{}", read_opt(&paths.config_dir.join("AGENTS.md")), read_opt(&paths.config_dir.join(overlay)));
    if !s.ends_with('\n') {
        s.push('\n');
    }
    s.push('\n');
    s.push_str(FRAG_TOOLS);
    s
}

pub fn claude_instructions(paths: &Paths) -> String {
    base_instructions(paths, "overlays/claude.md")
}

pub fn codex_instructions(paths: &Paths, cfg: &Config) -> String {
    codex_instructions_for(paths, cfg, &|_| true)
}

/// Codex instructions with only the subagents `allow` accepts (a crew role's subagent list).
pub fn codex_instructions_for(paths: &Paths, cfg: &Config, allow: &dyn Fn(&str) -> bool) -> String {
    let mut s = base_instructions(paths, "overlays/codex.md");
    let mut agents = crate::settings::subagents_for(paths, cfg, AgentKind::Codex);
    for p in crate::env::claude_plugins(paths) {
        for a in p.agents {
            let name = a.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            if name != crate::crew::config::NO_SUBAGENTS && !agents.iter().any(|(n, _, _)| *n == name) && cfg.subagent_enabled(&name, AgentKind::Codex) {
                let (_, d) = parse_frontmatter(&fs::read_to_string(&a).unwrap_or_default());
                agents.push((name, d.unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" "), a));
            }
        }
    }
    agents.retain(|(name, _, _)| allow(name));
    s.push_str(&subagents_section(&agents, "run it as a separate `codex exec` with that file's instructions and the task, or follow the file yourself"));
    s
}

/// The "Subagents" instructions block, empty when there are none. `how` says how to run one.
pub fn subagents_section(agents: &[(String, String, PathBuf)], how: &str) -> String {
    if agents.is_empty() {
        return String::new();
    }
    let mut s = format!("\n\n## Subagents\nSpecialists for delegated work. When one fits, read its file and {how}.\n");
    for (name, desc, path) in agents {
        s.push_str(&format!("- {name}: {desc} File: {}\n", path.display()));
    }
    s
}

/// Closing note of a Codex or Agy crew role's instructions: the home instructions list every
/// shared subagent, the role may use only `allowed`. Instruction-level only, not enforced.
pub fn subagent_scope_note(allowed: &[String]) -> String {
    if allowed.is_empty() {
        return "\n\n## Subagent scope\nThis role uses no subagents. The Subagents list in your home instructions does not apply to this role: do not use any subagent.\n".into();
    }
    format!("\n\n## Subagent scope\nThis role may use only these subagents: {}. The Subagents list in your home instructions does not apply to this role: do not use any other subagent.\n", allowed.join(", "))
}

pub fn agy_instructions(paths: &Paths) -> String {
    let mut rules = base_instructions(paths, "overlays/agy.md");
    let memory = paths.memory_dir().join("MEMORY.md");
    if memory.is_file() {
        rules.push_str(&format!("\nShared memory index for browsing: {} (`memory_query` first).\n", memory.display()));
    }
    rules
}

pub fn workspace_instructions(paths: &Paths, cfg: &Config, agent: AgentKind, ws: &str) -> String {
    let mut text = match agent {
        AgentKind::Claude => claude_instructions(paths),
        AgentKind::Codex => codex_instructions(paths, cfg),
        AgentKind::Agy => agy_instructions(paths),
    };
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&format!(
        "\n---\n# Workspace: {ws}\n\
         You are working inside team workspace \"{ws}\".\n\
         Shared memory: `memory_query` and `memory_write` default to workspace \"{ws}\".\n\
         When the user establishes a reusable team rule, architecture decision, or invariant, call `memory_write` immediately (never include secrets or credentials).\n"
    ));
    let ws_inst = crate::workspace::workspace_instructions_path(paths, ws);
    if let Ok(extra) = fs::read_to_string(&ws_inst) {
        let trimmed = extra.trim();
        if !trimmed.is_empty() {
            text.push('\n');
            text.push_str(trimmed);
            text.push('\n');
        }
    }
    text
}

/// Newest mtime among the sources.
fn sources_mtime(paths: &Paths) -> Option<SystemTime> {
    fn walk(p: &Path, best: &mut Option<SystemTime>, depth: usize) {
        let Ok(md) = fs::symlink_metadata(p) else { return };
        if let Ok(m) = md.modified()
            && best.is_none_or(|b| m > b)
        {
            *best = Some(m);
        }
        if md.is_dir() && depth < 4
            && let Ok(rd) = fs::read_dir(p)
        {
            for e in rd.flatten() {
                walk(&e.path(), best, depth + 1);
            }
        }
    }
    let mut best = None;
    for rel in ["AGENTS.md", "config.toml", "overlays", "skills", "agents"] {
        walk(&paths.config_dir.join(rel), &mut best, 0);
    }
    best
}

fn stamp_path(paths: &Paths) -> PathBuf {
    paths.generated.join(".stamp")
}

pub fn is_stale(paths: &Paths) -> bool {
    let Ok(stamp) = fs::metadata(stamp_path(paths)).and_then(|m| m.modified()) else { return true };
    if !paths.generated.join("claude/instructions.md").exists() || !paths.generated.join("codex/developer_instructions.md").exists() {
        return true;
    }
    sources_mtime(paths).is_some_and(|s| s > stamp)
}

/// Regenerates when a source is newer than the stamp. Returns true when it rendered.
pub fn render_if_stale(paths: &Paths, cfg: &Config) -> Result<bool> {
    if !is_stale(paths) {
        return Ok(false);
    }
    render(paths, cfg)?;
    Ok(true)
}

pub fn render(paths: &Paths, cfg: &Config) -> Result<Rendered> {
    let mut rep = Rendered::default();
    let gen_dir = &paths.generated;
    let claude = gen_dir.join("claude");
    let codex = gen_dir.join("codex");
    fs::create_dir_all(&claude)?;
    fs::create_dir_all(&codex)?;
    crate::launch::sweep_stale_mcp_configs(&claude);

    let ci = claude.join("instructions.md");
    fs::write(&ci, claude_instructions(paths)).with_context(|| format!("writing {}", ci.display()))?;
    rep.files.push(ci);

    let text = codex_instructions(paths, cfg);
    if text.len() > CODEX_LIMIT {
        bail!("codex developer_instructions is {} bytes, over the {} byte limit", text.len(), CODEX_LIMIT);
    }
    rep.codex_bytes = text.len();
    let cd = codex.join("developer_instructions.md");
    fs::write(&cd, text)?;
    rep.files.push(cd);

    crate::env::sync(paths, cfg)?;
    fs::write(stamp_path(paths), b"")?;
    Ok(rep)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, Paths, Config) {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        paths.ensure().unwrap();
        let c = &paths.config_dir;
        fs::create_dir_all(c.join("overlays")).unwrap();
        fs::create_dir_all(c.join("agents/claude")).unwrap();
        fs::write(c.join("AGENTS.md"), "SHARED").unwrap();
        fs::write(c.join("overlays/claude.md"), "CL").unwrap();
        fs::write(c.join("overlays/codex.md"), "CX").unwrap();
        fs::write(c.join("agents/claude/rev.md"), "agent").unwrap();
        for (n, d) in [("alpha", "plain desc"), ("beta", ">\n  folded\n  text")] {
            fs::create_dir_all(c.join("skills").join(n)).unwrap();
            let desc = if d.starts_with('>') { d.to_string() } else { format!(" {d}") };
            fs::write(c.join("skills").join(n).join("SKILL.md"), format!("---\nname: {n}\ndescription:{desc}\n---\nbody")).unwrap();
        }
        fs::write(c.join("config.toml"), "[skills.beta]\nagents = [\"codex\"]\n").unwrap();
        let cfg = Config::load(&paths).unwrap();
        (d, paths, cfg)
    }

    #[test]
    fn renders_everything() {
        let (_d, paths, cfg) = setup();
        assert!(is_stale(&paths));
        let r = render(&paths, &cfg).unwrap();
        assert!(r.codex_bytes > 0);
        let g = &paths.generated;
        assert_eq!(fs::read_to_string(g.join("claude/instructions.md")).unwrap(), format!("SHARED\n\nCL\n\n{FRAG_TOOLS}"));
        // Every agent learns when to use frag's MCP tools.
        for text in [claude_instructions(&paths), codex_instructions(&paths, &cfg), agy_instructions(&paths)] {
            assert_eq!(text.matches(FRAG_TOOLS).count(), 1, "{text}");
        }
        // Skills and subagents land in frag's agent homes (no plugin, no catalog).
        let link = paths.claude_root().join("skills/alpha");
        assert_eq!(fs::read_link(&link).unwrap(), paths.config_dir.join("skills/alpha"));
        assert!(!paths.claude_root().join("skills/beta").exists(), "beta is codex-only");
        assert!(paths.codex_root().join("skills/beta").exists());
        assert!(paths.claude_root().join("agents/rev.md").exists());
        let cx = fs::read_to_string(g.join("codex/developer_instructions.md")).unwrap();
        assert!(cx.starts_with("SHARED\n\nCX") && !cx.contains("## Skills"));
        assert_eq!(fs::read_to_string(paths.codex_root().join("AGENTS.md")).unwrap(), cx);
        assert!(!is_stale(&paths));
        render(&paths, &cfg).unwrap();
    }

    #[test]
    fn stale_after_source_change() {
        let (_d, paths, cfg) = setup();
        render(&paths, &cfg).unwrap();
        assert!(!render_if_stale(&paths, &cfg).unwrap());
        std::thread::sleep(std::time::Duration::from_millis(30));
        fs::write(paths.config_dir.join("AGENTS.md"), "NEW").unwrap();
        assert!(render_if_stale(&paths, &cfg).unwrap());
        assert!(fs::read_to_string(paths.generated.join("claude/instructions.md")).unwrap().starts_with("NEW"));
    }

    #[test]
    fn frontmatter_variants() {
        let (n, d) = parse_frontmatter("---\nname: x\ndescription: \"quoted: yes\"\n---\n");
        assert_eq!((n.as_deref(), d.as_deref()), (Some("x"), Some("quoted: yes")));
    }
}
