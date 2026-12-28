//! Settings (SPEC §16.1): shared instructions, memory, remote workspaces, keybindings and frag's
//! own config. frag edits only its own files (`~/.config/frag`) here; the row for the agents' own
//! configs opens the dialog of `frag setup`.

use crate::config::{Config, KeyAction, Paths};
use crate::crew::def::{COORDINATOR, CrewDef, RunRule};
use crate::memory::{self, MemoryTier};
use crate::model::AgentKind;
use crate::store::Store;
use anyhow::{Context, Result, bail};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tab {
    Instructions,
    Memory,
    Workspaces,
    Crew,
    Solo,
    Keys,
    Config,
}

impl Tab {
    pub const ALL: [Tab; 7] = [
        Tab::Instructions,
        Tab::Memory,
        Tab::Workspaces,
        Tab::Crew,
        Tab::Solo,
        Tab::Keys,
        Tab::Config,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Tab::Instructions => "Instructions",
            Tab::Memory => "Memory",
            Tab::Workspaces => "Workspaces",
            Tab::Crew => "Crew",
            Tab::Solo => "Solo",
            Tab::Keys => "Keys",
            Tab::Config => "Config",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum MemoryFilter {
    #[default]
    Curated,
    All,
    Team,
    Stale,
}

impl MemoryFilter {
    pub fn label(self) -> &'static str {
        match self {
            MemoryFilter::Curated => "curated",
            MemoryFilter::All => "all (+episodes)",
            MemoryFilter::Team => "team",
            MemoryFilter::Stale => "stale/archived",
        }
    }

    pub fn next(self) -> Self {
        match self {
            MemoryFilter::Curated => MemoryFilter::All,
            MemoryFilter::All => MemoryFilter::Team,
            MemoryFilter::Team => MemoryFilter::Stale,
            MemoryFilter::Stale => MemoryFilter::Curated,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    File,
    /// `frag setup`: what frag has in the agents' own configs.
    Setup,
    /// The switch that turns crews off and on.
    CrewSwitch,
    Btw,
    /// Solo's agent (`coordinator`, which nobody calls so) or its helper; `enter` opens its form.
    SoloAgent { role: String, agent: AgentKind, model: String, effort: String },
    SoloMode,
    /// A crew of `config.toml` or the built-in one, with its mode.
    Crew { crew: String },
    /// One role of a crew; `enter` opens its form.
    /// Which model an agent takes by itself is known only live, so the window names it.
    CrewRole { crew: String, role: String, agent: AgentKind, model: String, effort: String },
    /// An indexed shared memory page (curated note or episode).
    Memory {
        id: String,
        rel_path: String,
        kind: String,
        scope: String,
        workspace: String,
        pinned: bool,
        is_episode: bool,
        archived: bool,
        retention: f64,
    },
    /// A configurable TUI keybinding stored in `config.toml` under `[keys]`.
    Keybind {
        action: KeyAction,
        current: String,
        default: String,
    },
    /// A configured remote team workspace (`[[workspaces.remote]]`) and its local cache summary.
    Workspace {
        name: String,
        url: String,
        role: String,
        auto_publish: String,
        notes_count: usize,
        sessions_count: usize,
        skills_count: usize,
        has_instructions: bool,
        last_synced_at: Option<i64>,
    },
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub detail: String,
    /// The file `enter` opens; `None` for read-only rows.
    pub path: Option<PathBuf>,
    pub kind: Kind,
    /// Extra state shown alongside `detail`.
    pub note: Option<String>,
}

impl Entry {
    fn file(name: &str, detail: &str, path: PathBuf) -> Self {
        Entry { name: name.into(), detail: detail.into(), path: Some(path), kind: Kind::File, note: None }
    }
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Minimal YAML frontmatter reader: `name` and `description` (plain, quoted, `>` or `|` blocks).
fn parse_frontmatter(text: &str) -> (Option<String>, Option<String>) {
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

/// Description of a markdown file: its frontmatter `description`, else its first text line.
fn describe(path: &Path) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    if let (_, Some(d)) = parse_frontmatter(&text) {
        return one_line(&d);
    }
    let body = if text.starts_with("---") { text.splitn(3, "---").nth(2).unwrap_or("") } else { &text };
    body.lines().map(|l| l.trim().trim_start_matches('#').trim()).find(|l| !l.is_empty()).unwrap_or("").to_string()
}

fn memory_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut paths: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    paths.sort();
    for p in paths {
        if p.is_dir() {
            memory_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "md") {
            out.push(p);
        }
    }
}

fn raw_memory_entries(paths: &Paths) -> Vec<Entry> {
    let dir = paths.memory_dir();
    let mut files = Vec::new();
    memory_files(&dir, &mut files);
    // The index first.
    files.sort_by_key(|p| (p.file_name().is_none_or(|n| n != "MEMORY.md"), p.clone()));
    files
        .into_iter()
        .map(|p| {
            let rel = p.strip_prefix(&dir).unwrap_or(&p).display().to_string();
            Entry::file(&rel, &describe(&p), p)
        })
        .collect()
}

/// Lists cached remote team workspace notes from `frag.db` (`workspace != 'personal'`).
fn team_memory_entries(store: &Store) -> Vec<Entry> {
    let Ok(mut st) = store.conn.prepare(
        "SELECT path, id, title, description, kind, scope, status, pinned, workspace, author, body
         FROM memory_pages
         WHERE workspace != 'personal'
         ORDER BY pinned DESC, modified_at DESC, path ASC",
    ) else {
        return Vec::new();
    };
    let rows = st.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, String>(6)?,
            r.get::<_, i64>(7)? != 0,
            r.get::<_, String>(8)?,
            r.get::<_, String>(9)?,
            r.get::<_, String>(10)?,
        ))
    });
    let Ok(rows) = rows else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for row in rows.flatten() {
        let (path, id, title, description, kind, scope, status, pinned, workspace, author, body) = row;
        let title_clean = one_line(&title);
        let name = if title_clean.is_empty() { id.clone() } else { title_clean };
        let kind_badge = if kind.eq_ignore_ascii_case("rule") {
            "[RULE]".to_string()
        } else {
            format!("[{kind}]")
        };
        let mut meta = vec![format!("[ws:{workspace}] {kind_badge}")];
        if pinned {
            meta.push("★".to_string());
        }
        let author_trim = author.trim();
        if !author_trim.is_empty() {
            meta.push(format!("@{author_trim}"));
        }
        let desc_raw = if !description.trim().is_empty() {
            description
        } else {
            body.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").to_string()
        };
        let desc = one_line(&desc_raw);
        if !desc.is_empty() {
            meta.push(desc);
        }
        let archived = status != "active";
        out.push(Entry {
            name,
            detail: meta.join(" · "),
            path: None,
            kind: Kind::Memory {
                id,
                rel_path: path,
                kind,
                scope,
                workspace,
                pinned,
                is_episode: false,
                archived,
                retention: 1.0,
            },
            note: archived.then_some(status),
        });
    }
    out
}

/// Syncs and lists indexed memory pages for the Settings `Memory` tab.
pub fn memory_entries(store: &Store, paths: &Paths, cfg: &Config, filter: MemoryFilter) -> Vec<Entry> {
    if filter == MemoryFilter::Team {
        return team_memory_entries(store);
    }
    if memory::index::sync_local(store, paths, cfg).is_err() {
        return raw_memory_entries(paths);
    }
    let (tier, include_stale) = match filter {
        MemoryFilter::Curated => (Some(MemoryTier::Curated), false),
        MemoryFilter::All => (None, false),
        MemoryFilter::Team => unreachable!(),
        MemoryFilter::Stale => (None, true),
    };
    let Ok(mut hits) = memory::index::list_pages(store, cfg, None, tier, include_stale) else {
        return raw_memory_entries(paths);
    };
    match filter {
        MemoryFilter::Curated | MemoryFilter::All => {
            hits.sort_by_key(|h| h.path != "MEMORY.md");
        }
        MemoryFilter::Team => {}
        MemoryFilter::Stale => {
            hits.retain(|h| {
                h.status != "active"
                    || (!h.pinned
                        && !h.kind.eq_ignore_ascii_case("rule")
                        && !h.kind.eq_ignore_ascii_case("procedure")
                        && h.retention < cfg.memory.cold_threshold)
            });
        }
    }
    hits.into_iter()
        .map(|h| {
            let abs_path = match h.tier {
                MemoryTier::Curated => paths.memory_dir().join(&h.path),
                MemoryTier::Episode => {
                    let sub = h.path.strip_prefix("episodes/").unwrap_or(&h.path);
                    paths.effective_episodes_dir(cfg).join(sub)
                }
            };
            let is_episode = h.tier == MemoryTier::Episode;
            let archived = h.status != "active";
            let scope_short = h.scope.strip_prefix("project:").unwrap_or(&h.scope);
            let pin_or_ret = if h.pinned {
                "★".to_string()
            } else {
                format!("{:.0}%", (h.retention.clamp(0.0, 1.0) * 100.0).round())
            };
            let desc = if !h.description.is_empty() {
                one_line(&h.description)
            } else {
                one_line(&h.title)
            };
            let detail = if desc.is_empty() {
                format!("[{}] {scope_short} · {pin_or_ret}", h.kind)
            } else {
                format!("[{}] {scope_short} · {pin_or_ret} · {desc}", h.kind)
            };
            let note = if h.status == "archived" {
                Some("archived · press x to restore".into())
            } else if h.status == "superseded" {
                Some("superseded · press x to restore".into())
            } else if is_episode {
                Some("episode · press P to promote to git memory".into())
            } else {
                None
            };
            Entry {
                name: h.path.clone(),
                detail,
                path: Some(abs_path),
                kind: Kind::Memory {
                    id: h.id,
                    rel_path: h.path,
                    kind: h.kind,
                    scope: h.scope,
                    workspace: h.workspace,
                    pinned: h.pinned,
                    is_episode,
                    archived,
                    retention: h.retention,
                },
                note,
            }
        })
        .collect()
}

/// Renders a read-only preview of an indexed memory page without logging an access.
pub fn memory_preview(store: &Store, paths: &Paths, cfg: &Config, rel_path: &str) -> Option<String> {
    let d = memory::index::read_note(store, paths, cfg, rel_path, false).ok()?;
    let h = &d.hit;
    let state = if h.pinned {
        "pinned: ★".to_string()
    } else if h.workspace != "personal" {
        "pinned: no".to_string()
    } else {
        format!("retention: {:.0}%", (h.retention.clamp(0.0, 1.0) * 100.0).round())
    };
    let head = if h.workspace != "personal" {
        let author = if h.author.trim().is_empty() {
            String::new()
        } else {
            format!(" · author: @{}", h.author.trim())
        };
        format!(
            "workspace: {} · kind: {}{} · status: {} · {}",
            h.workspace, h.kind, author, h.status, state
        )
    } else {
        format!(
            "kind: {} · scope: {} · agent: {} · status: {} · {}",
            h.kind, h.scope, h.agent, h.status, state
        )
    };
    let mut out = vec![head];
    if !d.topics.is_empty() {
        out.push(format!("topics: {}", d.topics.join(", ")));
    }
    if !d.tags.is_empty() {
        out.push(format!("tags: {}", d.tags.join(", ")));
    }
    if !d.outgoing.is_empty() || !d.backlinks.is_empty() {
        let mut parts = Vec::new();
        if !d.outgoing.is_empty() {
            parts.push(format!("links: {}", d.outgoing.join(", ")));
        }
        if !d.backlinks.is_empty() {
            parts.push(format!("backlinks: {}", d.backlinks.join(", ")));
        }
        out.push(parts.join(" · "));
    }
    out.push(String::new());
    out.push(if d.body.trim().is_empty() { h.snippet.clone() } else { d.body });
    Some(out.join("\n"))
}

/// Lists configured remote workspaces with cached counts and synced asset metadata.
pub fn workspace_entries(store: &Store, paths: &Paths, cfg: &Config) -> Vec<Entry> {
    cfg.workspaces
        .remote
        .iter()
        .map(|ws| {
            let notes_count = store
                .conn
                .query_row("SELECT COUNT(*) FROM memory_pages WHERE workspace = ?1", [&ws.name], |r| r.get::<_, i64>(0))
                .unwrap_or(0)
                .max(0) as usize;
            let sessions_count = store.list_shared_sessions_cache(Some(&ws.name)).map(|v| v.len()).unwrap_or(0);
            let assets = crate::workspace::load_workspace_assets_meta(paths, &ws.name);
            let runtime = crate::workspace::load_workspace_state(paths, &ws.name);
            let has_instructions =
                assets.has_instructions || crate::workspace::workspace_instructions_path(paths, &ws.name).is_file();
            let last_synced_at = runtime.last_synced_at.or_else(|| (assets.synced_at > 0).then_some(assets.synced_at));
            let skills_count = assets.skills.len();
            let auto_publish = ws.auto_publish.as_str().to_string();
            let detail = format!(
                "[{}] {} · {} · {}n · {}s · {}sk",
                ws.role, auto_publish, ws.url, notes_count, sessions_count, skills_count
            );
            Entry {
                name: ws.name.clone(),
                detail,
                path: None,
                kind: Kind::Workspace {
                    name: ws.name.clone(),
                    url: ws.url.clone(),
                    role: ws.role.clone(),
                    auto_publish,
                    notes_count,
                    sessions_count,
                    skills_count,
                    has_instructions,
                    last_synced_at,
                },
                note: None,
            }
        })
        .collect()
}

/// Each crew with its mode, then its roles, the Coordinator first. A crew that does not load
/// shows why and opens `config.toml`. Below stand the agents' own allow rules, which no mode changes.
fn crew_entries(paths: &Paths, cfg: &Config) -> Vec<Entry> {
    let mut out = vec![Entry {
        name: "Crew".into(),
        detail: if cfg.frag.crew { "on" } else { "off" }.into(),
        path: None,
        kind: Kind::CrewSwitch,
        note: None,
    }];
    for name in CrewDef::names(cfg) {
        let row = |detail: String, path: Option<PathBuf>| Entry {
            name: name.clone(),
            detail,
            path,
            kind: Kind::Crew { crew: name.clone() },
            note: None,
        };
        let crew = match CrewDef::load(cfg, &name) {
            Ok(crew) => crew,
            Err(error) => {
                out.push(row(one_line(&format!("{:#}", error.root_cause())), Some(paths.config_dir.join("config.toml"))));
                continue;
            }
        };
        out.push(row(format!("mode {} · {} roles", crew.mode.as_str(), crew.roles.len()), None));
        let mut roles: Vec<_> = crew.roles.iter().collect();
        roles.sort_by_key(|(role, _)| *role != COORDINATOR);
        for (role, def) in roles {
            let mut parts = vec![def.access.as_str()];
            if def.run == RunRule::AfterChanges {
                parts.push("after changes");
            }
            if !def.subagents {
                parts.push("no subagents");
            }
            out.push(Entry {
                name: format!("  {role}"),
                detail: parts.join(" · "),
                path: None,
                kind: Kind::CrewRole { crew: name.clone(), role: role.clone(), agent: def.agent, model: def.model.clone(), effort: def.effort.clone() },
                note: (!cfg.agent_enabled(def.agent)).then(|| format!("{} {}, so another one does this", def.agent.name(), cfg.why_off(def.agent))),
            });
        }
    }
    let detail = cfg.btw.as_ref().map_or_else(|| "same as the Coordinator".into(), |choice| {
        [choice.agent.name(), &choice.model, &choice.effort].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ")
    });
    out.push(Entry { name: "btw".into(), detail, path: None, kind: Kind::Btw, note: None });
    out.extend(crate::doctor::own_rules(paths).into_iter().map(|(agent, risky, rules)| Entry {
        name: format!("{} rules", agent.name()),
        detail: format!("{} unasked: {rules}", if risky { "publish or delete" } else { "run" }),
        path: None,
        kind: Kind::File,
        note: risky.then(|| "frag cannot stop them".into()),
    }));
    out
}

/// Solo's agent, those that help it, and the mode. A `[solo]` that does not load shows why and opens `config.toml`.
fn solo_entries(paths: &Paths, cfg: &Config) -> Vec<Entry> {
    let row = |name: &str, detail: String, kind: Kind| Entry { name: name.into(), detail, path: None, kind, note: None };
    let def = match CrewDef::solo(cfg) {
        Ok(def) => def,
        Err(error) => return vec![Entry { path: Some(paths.config_dir.join("config.toml")), ..row("Solo", one_line(&format!("{:#}", error.root_cause())), Kind::File) }],
    };
    let lead = def.roles.iter().filter(|(name, _)| *name == COORDINATOR);
    let mut out: Vec<Entry> = lead.chain(def.helpers()).map(|(role, spec)| {
        let name = if role == COORDINATOR { "Agent".into() } else { format!("Helper {}", spec.agent.name()) };
        row(&name, String::new(), Kind::SoloAgent { role: role.clone(), agent: spec.agent, model: spec.model.clone(), effort: spec.effort.clone() })
    }).collect();
    out.push(row("Mode", def.mode.as_str().into(), Kind::SoloMode));
    out
}

/// The rows of a tab.
pub fn entries(paths: &Paths, cfg: &Config, tab: Tab) -> Vec<Entry> {
    let c = &paths.config_dir;
    match tab {
        Tab::Instructions => vec![
            Entry::file("AGENTS.md", "shared rules, every agent", paths.home.join(".agents/AGENTS.md")),
        ],
        Tab::Memory => raw_memory_entries(paths),
        Tab::Workspaces => Vec::new(),
        Tab::Crew => crew_entries(paths, cfg),
        Tab::Solo => solo_entries(paths, cfg),
        Tab::Keys => KeyAction::ALL
            .into_iter()
            .map(|action| {
                let current = cfg.keys.get(action).to_string();
                let default = action.default_key().to_string();
                let detail = if current == default {
                    format!("[{current}]")
                } else {
                    format!("[{current}]  (default: {default})")
                };
                Entry {
                    name: action.title().into(),
                    detail,
                    path: None,
                    kind: Kind::Keybind { action, current, default },
                    note: None,
                }
            })
            .collect(),
        Tab::Config => vec![
            Entry::file("config.toml", "agents, memory, keys, trash", c.join("config.toml")),
            Entry {
                name: "Set up agents".into(),
                detail: crate::setup::status(paths, &cfg.enabled_agents()),
                path: None,
                kind: Kind::Setup,
                note: None,
            },
        ],
    }
}

/// Writes one `[keys]` override in `config.toml` (or removes it when `spec` matches the default
/// or is `None`) and updates `cfg.keys` in memory.
pub fn set_keybind(paths: &Paths, cfg: &mut Config, action: KeyAction, spec: Option<&str>) -> Result<()> {
    let target = spec.unwrap_or_else(|| action.default_key()).trim();
    if crate::config::parse_key_spec(target).is_none() {
        bail!("unsupported key '{target}'");
    }
    if let Some(other) = cfg.keys.conflict(action, target) {
        bail!("key '{target}' is already bound to {}", other.title());
    }
    crate::config::edit_config(paths, |doc| {
        if target == action.default_key() {
            if let Some(t) = doc.get_mut("keys").and_then(|v| v.as_table_like_mut()) {
                t.remove(action.toml_key());
            }
        } else {
            let sec = doc.entry("keys").or_insert(toml_edit::table());
            sec.as_table_like_mut().context("`keys` is not a table")?.insert(action.toml_key(), toml_edit::value(target));
        }
        Ok(())
    })?;
    cfg.keys.set(action, target.to_string());
    Ok(())
}

/// Creates a missing settings file to edit, but nothing under `~/.agents`: that is the user's.
pub fn ensure_file(paths: &Paths, path: &Path) -> Result<()> {
    if path.exists() || path.starts_with(paths.home.join(".agents")) {
        return Ok(());
    }
    if let Some(d) = path.parent() {
        fs::create_dir_all(d)?;
    }
    // Never over a file that is there after all.
    match fs::OpenOptions::new().write(true).create_new(true).open(path) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => Err(e).with_context(|| format!("writing {}", path.display())),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_variants() {
        let (n, d) = parse_frontmatter("---\nname: x\ndescription: \"quoted: yes\"\n---\n");
        assert_eq!((n.as_deref(), d.as_deref()), (Some("x"), Some("quoted: yes")));
        let (n, d) = parse_frontmatter("---\nname: y\ndescription: >\n  folded\n  text\n---\nbody");
        assert_eq!((n.as_deref(), d.as_deref()), (Some("y"), Some("folded text")));
    }

    #[test]
    fn entries_cover_remaining_tabs() {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        let cfg = Config::default();
        let inst = entries(&paths, &cfg, Tab::Instructions);
        assert_eq!(inst.len(), 1);
        assert_eq!(inst[0].name, "AGENTS.md");
        assert_eq!(inst[0].path.as_deref(), Some(d.path().join(".agents/AGENTS.md").as_path()));
        ensure_file(&paths, inst[0].path.as_deref().unwrap()).unwrap();
        assert!(!d.path().join(".agents").exists(), "frag creates nothing there");
        let cfg_entries = entries(&paths, &cfg, Tab::Config);
        assert_eq!(cfg_entries.len(), 2);
        assert_eq!(cfg_entries[0].name, "config.toml");
        assert_eq!((&cfg_entries[1].kind, cfg_entries[1].detail.as_str()), (&Kind::Setup, "not in Claude, Codex"));
        let keys = entries(&paths, &cfg, Tab::Keys);
        assert!(!keys.is_empty());
    }
}
