//! Per-launch artifacts in `generated/` (SPEC §7, §9, §16). Only frag's own directory is written.

use crate::config::{Config, Paths};
use crate::model::AgentKind;
use anyhow::{Context, Result, bail};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub const CODEX_LIMIT: usize = 100 * 1024;

#[derive(Debug, Default)]
pub struct Rendered {
    pub files: Vec<PathBuf>,
    pub codex_bytes: usize,
}

pub struct Skill {
    pub name: String,
    pub description: String,
    pub dir: PathBuf,
}

impl Skill {
    pub fn skill_md(&self) -> PathBuf {
        self.dir.join("SKILL.md")
    }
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
        let text = fs::read_to_string(dir.join("SKILL.md")).unwrap_or_default();
        let (name, desc) = parse_frontmatter(&text);
        out.push(Skill { name: name.unwrap_or(dname), description: desc.unwrap_or_default(), dir });
    }
    out
}

fn read_opt(p: &Path) -> String {
    fs::read_to_string(p).unwrap_or_default()
}

pub fn claude_instructions(paths: &Paths) -> String {
    format!("{}\n\n{}", read_opt(&paths.config_dir.join("AGENTS.md")), read_opt(&paths.config_dir.join("overlays/claude.md")))
}

pub fn codex_instructions(paths: &Paths, cfg: &Config) -> String {
    let mut s = format!(
        "{}\n\n{}",
        read_opt(&paths.config_dir.join("AGENTS.md")),
        read_opt(&paths.config_dir.join("overlays/codex.md"))
    );
    let skills = skills_for(paths, cfg, AgentKind::Codex);
    if !skills.is_empty() {
        s.push_str("\n\n## Skills\nBefore using a skill, read its SKILL.md file.\n");
        for k in &skills {
            let desc = k.description.split_whitespace().collect::<Vec<_>>().join(" ");
            s.push_str(&format!("- {}: {} File: {}\n", k.name, desc, k.skill_md().display()));
        }
    }
    let agents = crate::settings::subagents_for(paths, cfg, AgentKind::Codex);
    if !agents.is_empty() {
        s.push_str("\n\n## Subagents\nSpecialists for delegated work. When one fits, read its file and run it as a separate `codex exec` with that file's instructions and the task, or follow the file yourself.\n");
        for (name, desc, path) in &agents {
            s.push_str(&format!("- {name}: {desc} File: {}\n", path.display()));
        }
    }
    s
}

/// Newest mtime among the sources.
fn sources_mtime(paths: &Paths) -> Option<SystemTime> {
    fn walk(p: &Path, best: &mut Option<SystemTime>, depth: usize) {
        let Ok(md) = fs::symlink_metadata(p) else { return };
        if let Ok(m) = md.modified() {
            if best.is_none_or(|b| m > b) {
                *best = Some(m);
            }
        }
        if md.is_dir() && depth < 4 {
            if let Ok(rd) = fs::read_dir(p) {
                for e in rd.flatten() {
                    walk(&e.path(), best, depth + 1);
                }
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

    let ci = claude.join("instructions.md");
    fs::write(&ci, claude_instructions(paths)).with_context(|| format!("writing {}", ci.display()))?;
    rep.files.push(ci);

    // Plugin dir is frag's own: recreate it from scratch.
    let plugin = claude.join("plugin");
    if plugin.exists() {
        fs::remove_dir_all(&plugin)?;
    }
    fs::create_dir_all(plugin.join(".claude-plugin"))?;
    fs::create_dir_all(plugin.join("skills"))?;
    fs::create_dir_all(plugin.join("agents"))?;
    let manifest = serde_json::json!({
        "name": "frag",
        "version": env!("CARGO_PKG_VERSION"),
        "description": "frag shared skills and agents",
    });
    let pj = plugin.join(".claude-plugin/plugin.json");
    fs::write(&pj, serde_json::to_string_pretty(&manifest)?)?;
    rep.files.push(pj);
    for s in skills_for(paths, cfg, AgentKind::Claude) {
        let link = plugin.join("skills").join(s.dir.file_name().unwrap());
        symlink(&s.dir, &link)?;
        rep.files.push(link);
    }
    for (_, _, f) in crate::settings::subagents_for(paths, cfg, AgentKind::Claude) {
        let link = plugin.join("agents").join(f.file_name().unwrap());
        symlink(&f, &link)?;
        rep.files.push(link);
    }

    let text = codex_instructions(paths, cfg);
    if text.len() > CODEX_LIMIT {
        bail!("codex developer_instructions is {} bytes, over the {} byte limit", text.len(), CODEX_LIMIT);
    }
    rep.codex_bytes = text.len();
    let cd = codex.join("developer_instructions.md");
    fs::write(&cd, text)?;
    rep.files.push(cd);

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
        assert_eq!(fs::read_to_string(g.join("claude/instructions.md")).unwrap(), "SHARED\n\nCL");
        let pj: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(g.join("claude/plugin/.claude-plugin/plugin.json")).unwrap()).unwrap();
        assert_eq!(pj["name"], "frag");
        let link = g.join("claude/plugin/skills/alpha");
        assert_eq!(fs::read_link(&link).unwrap(), paths.config_dir.join("skills/alpha"));
        assert!(!g.join("claude/plugin/skills/beta").exists(), "beta is codex-only");
        assert!(g.join("claude/plugin/agents/rev.md").exists());
        let cx = fs::read_to_string(g.join("codex/developer_instructions.md")).unwrap();
        assert!(cx.starts_with("SHARED\n\nCX"));
        assert!(cx.contains("## Skills\nBefore using a skill, read its SKILL.md file."));
        assert!(cx.contains(&format!("- alpha: plain desc File: {}", paths.config_dir.join("skills/alpha/SKILL.md").display())));
        assert!(cx.contains("- beta: folded text File: "));
        assert!(!is_stale(&paths));
        // Re-render replaces the plugin dir cleanly.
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
