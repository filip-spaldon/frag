//! Settings (SPEC §16.1): what the shared layer holds, which agent gets what, and the MCP servers
//! of every agent. frag edits only its own files (`~/.config/frag`); the agents' own configs are
//! read, never written.

use crate::config::{Config, KeyAction, Paths};
use crate::memory::{self, MemoryTier};
use crate::model::AgentKind;
use crate::render;
use crate::store::Store;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const AGENTS: [AgentKind; 3] = AgentKind::ALL;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tab {
    Instructions,
    Skills,
    Subagents,
    Plugins,
    Memory,
    Workspaces,
    Mcp,
    Roles,
    Keys,
    Config,
}

impl Tab {
    pub const ALL: [Tab; 10] = [
        Tab::Instructions,
        Tab::Skills,
        Tab::Subagents,
        Tab::Plugins,
        Tab::Memory,
        Tab::Workspaces,
        Tab::Mcp,
        Tab::Roles,
        Tab::Keys,
        Tab::Config,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Tab::Instructions => "Instructions",
            Tab::Skills => "Skills",
            Tab::Subagents => "Subagents",
            Tab::Plugins => "Plugins",
            Tab::Memory => "Memory",
            Tab::Workspaces => "Workspaces",
            Tab::Mcp => "MCP",
            Tab::Roles => "Roles",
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
    Skill(String),
    Subagent(String),
    SharedMcp(String),
    /// The default spec of a crew role (`[crew.roles.<role>]`).
    CrewRole(crate::crew::model::Role),
    /// A user crew preset (`[crew.presets.<name>]`).
    CrewPreset(String),
    /// A server from an agent's own config: shown, copied, never edited.
    NativeMcp(AgentKind, String),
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
    /// Which agents get it (Claude, Codex); `None` when it is not scoped.
    pub scope: Option<[bool; 3]>,
    pub kind: Kind,
    /// Extra state, e.g. that an agent's own server of the same name wins.
    pub note: Option<String>,
}

impl Entry {
    fn file(name: &str, detail: &str, path: PathBuf) -> Self {
        Entry { name: name.into(), detail: detail.into(), path: Some(path), scope: None, kind: Kind::File, note: None }
    }
}

fn scope_of(f: impl Fn(AgentKind) -> bool) -> [bool; 3] {
    AGENTS.map(f)
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Description of a markdown file: its frontmatter `description`, else its first text line.
fn describe(path: &Path) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    if let (_, Some(d)) = render::parse_frontmatter(&text) {
        return one_line(&d);
    }
    let body = if text.starts_with("---") { text.splitn(3, "---").nth(2).unwrap_or("") } else { &text };
    body.lines().map(|l| l.trim().trim_start_matches('#').trim()).find(|l| !l.is_empty()).unwrap_or("").to_string()
}

/// The shared subagents: `agents/*.md` and `agents/claude/*.md` (the first wins on a name clash).
pub fn subagents(paths: &Paths) -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    for dir in [paths.config_dir.join("agents"), paths.config_dir.join("agents/claude")] {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        let mut files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.is_file() && p.extension().is_some_and(|x| x == "md")).collect();
        files.sort();
        for f in files {
            let stem = f.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            // `-` is the crew's "no subagents" marker (`NO_SUBAGENTS`), never a subagent name.
            if stem != crate::crew::config::NO_SUBAGENTS && !out.iter().any(|(n, _)| *n == stem) {
                out.push((stem, f));
            }
        }
    }
    out
}

fn role_title(role: crate::crew::model::Role) -> String {
    let name = role.to_string();
    name[..1].to_uppercase() + &name[1..]
}

/// A role's default as the Settings tab names it. `show` gives the model and effort of a spec.
pub fn role_default_detail(cfg: &Config, role: crate::crew::model::Role,
    show: impl Fn(&crate::crew::config::RoleConfig) -> (String, String)) -> String {
    let spec = cfg.crew.preset("default").ok().and_then(|roles| roles.get(&role).cloned().flatten());
    let text = |spec: &crate::crew::config::RoleConfig| {
        let (model, effort) = show(spec);
        [spec.agent.name(), &model, &effort].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" · ")
    };
    // Off stays off; the saved spec applies when the role is turned on.
    spec.map_or_else(|| cfg.crew.roles.get(&role).map_or_else(|| "off".into(), |own| format!("off (saved: {})", text(own))), |spec| text(&spec))
}

/// The name of a stored model: the agent's own default has none.
pub fn stored_model(model: &str) -> &str { if model.is_empty() { "default" } else { model } }

/// The crew's Settings tab: default role specs, role prompts and user presets.
fn roles_entries(paths: &Paths, cfg: &Config) -> Vec<Entry> {
    use crate::crew::model::Role;
    let mut out = Vec::new();
    for role in Role::ALL {
        let own = cfg.crew.roles.contains_key(&role);
        out.push(Entry {
            name: format!("{} default", role_title(role)),
            detail: role_default_detail(cfg, role, |spec| (stored_model(&spec.model).into(), spec.effort.clone())),
            path: None, scope: None, kind: Kind::CrewRole(role),
            note: own.then(|| "yours".into()),
        });
    }
    for role in Role::ALL {
        let file = paths.config_dir.join(format!("roles/{role}.md"));
        let detail = match crate::crew::prompts::additions(&paths.config_dir, role) {
            Ok(Some(_)) => "built-in prompt + additions".into(),
            Ok(None) => "built-in prompt, enter edits additions".into(),
            Err(error) => format!("invalid: {error:#}"),
        };
        out.push(Entry::file(&format!("{} prompt", role_title(role)), &detail, file));
    }
    for name in cfg.crew.presets.keys() {
        let detail = cfg.crew.preset(name).map_or_else(|e| format!("invalid: {e:#}"), |preset| {
            Role::ALL.iter().map(|role| preset.get(role).and_then(Option::as_ref)
                .map_or(format!("{role} off"), |spec| format!("{role} {}:{}", spec.agent.as_str(), stored_model(&spec.model)))).collect::<Vec<_>>().join(" · ")
        });
        out.push(Entry { name: name.clone(), detail, path: None, scope: None, kind: Kind::CrewPreset(name.clone()), note: None });
    }
    out
}

/// Subagents offered to `kind`, with their descriptions.
pub fn subagents_for(paths: &Paths, cfg: &Config, kind: AgentKind) -> Vec<(String, String, PathBuf)> {
    subagents(paths).into_iter().filter(|(n, _)| cfg.subagent_enabled(n, kind)).map(|(n, p)| (n, describe(&p), p)).collect()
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
            scope: None,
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
                scope: None,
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
                scope: None,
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

/// The rows of a tab. `cwd` picks the project-scoped MCP servers of Claude.
pub fn entries(paths: &Paths, cfg: &Config, tab: Tab, cwd: &Path) -> Vec<Entry> {
    let c = &paths.config_dir;
    match tab {
        Tab::Instructions => vec![
            Entry::file("AGENTS.md", "shared rules, every agent", c.join("AGENTS.md")),
            Entry::file("overlays/claude.md", "added for Claude only", c.join("overlays/claude.md")),
            Entry::file("overlays/codex.md", "added for Codex only", c.join("overlays/codex.md")),
            Entry::file("overlays/agy.md", "added for Antigravity only", c.join("overlays/agy.md")),
        ],
        Tab::Skills => {
            let mut dirs: Vec<PathBuf> = fs::read_dir(paths.skills_dir())
                .map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.join("SKILL.md").is_file()).collect())
                .unwrap_or_default();
            dirs.sort();
            dirs.into_iter()
                .map(|d| {
                    let name = d.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    let md = d.join("SKILL.md");
                    Entry {
                        detail: describe(&md),
                        path: Some(md),
                        scope: Some(scope_of(|k| cfg.skill_enabled(&name, k))),
                        kind: Kind::Skill(name.clone()),
                        name,
                        note: None,
                    }
                })
                .collect()
        }
        Tab::Subagents => subagents(paths)
            .into_iter()
            .map(|(name, p)| Entry {
                detail: describe(&p),
                path: Some(p),
                scope: Some(scope_of(|k| cfg.subagent_enabled(&name, k))),
                kind: Kind::Subagent(name.clone()),
                name,
                note: None,
            })
            .collect(),
        Tab::Plugins => {
            let mut out = Vec::new();
            for p in crate::env::claude_plugins(paths) {
                let mut has = vec![format!("{} skills", p.skills.len()), format!("{} agents", p.agents.len())];
                let mut claude_only = Vec::new();
                for (on, what) in [(p.commands > 0, format!("{} commands", p.commands)), (p.hooks, "hooks".to_string()), (p.lsp, "LSP".to_string()), (p.mcp, "MCP".to_string())] {
                    if on {
                        has.push(what.clone());
                        claude_only.push(what);
                    }
                }
                out.push(Entry {
                    name: p.id.split('@').next().unwrap_or(&p.id).to_string(),
                    detail: format!("Claude plugin · {}", has.join(", ")),
                    path: None,
                    scope: None,
                    kind: Kind::File,
                    note: (!claude_only.is_empty()).then(|| format!("Codex gets its skills and agents; {} unsupported in Codex", claude_only.join(", "))),
                });
            }
            let codex = paths.codex_root().join("plugins/cache");
            for m in fs::read_dir(&codex).into_iter().flatten().flatten() {
                let mut names: Vec<String> = fs::read_dir(m.path()).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
                names.sort();
                for n in names {
                    out.push(Entry {
                        name: n,
                        detail: format!("Codex plugin · {}", m.file_name().to_string_lossy()),
                        path: None,
                        scope: None,
                        kind: Kind::File,
                        note: Some("unsupported in Claude (Codex plugin)".into()),
                    });
                }
            }
            out
        }
        Tab::Memory => raw_memory_entries(paths),
        Tab::Workspaces => Vec::new(),
        Tab::Mcp => {
            let mut out = Vec::new();
            let natives: Vec<(AgentKind, BTreeMap<String, McpServer>)> = AGENTS.iter().map(|&a| (a, native_mcp(paths, a, cwd))).collect();
            let homes: Vec<(AgentKind, BTreeMap<String, McpServer>)> = AGENTS.iter().map(|&a| (a, frag_home_mcp(paths, a, cwd))).collect();
            let shared = match shared_mcp(paths) {
                Ok(m) => m,
                Err(e) => {
                    // A broken file shows up instead of an empty list.
                    let bad = if read_servers(&mcp_file(paths)).is_err() { mcp_file(paths) } else { local_mcp_file(paths) };
                    out.push(Entry {
                        name: bad.file_name().unwrap_or_default().to_string_lossy().into_owned(),
                        detail: format!("cannot be read: {}", one_line(&format!("{e:#}"))),
                        path: Some(bad),
                        scope: None,
                        kind: Kind::File,
                        note: Some("enter opens it to fix".into()),
                    });
                    BTreeMap::new()
                }
            };
            for (name, s) in shared {
                let wins: Vec<&str> = homes.iter().filter(|(_, m)| m.contains_key(&name)).map(|(a, _)| a.name()).collect();
                let mut notes = Vec::new();
                if !valid_name(&name) {
                    notes.push("name must be letters, digits, - or _".to_string());
                }
                if !wins.is_empty() {
                    notes.push(format!("frag's {} has its own server of this name, which wins", wins.join(" and ")));
                }
                if s.is_sse() {
                    notes.push("SSE: unsupported in Codex and Agy".to_string());
                }
                out.push(Entry {
                    detail: format!("shared · {}", s.summary()),
                    path: Some(mcp_file(paths)),
                    scope: Some(scope_of(|k| s.enabled_for(k))),
                    kind: Kind::SharedMcp(name.clone()),
                    name,
                    note: (!notes.is_empty()).then(|| notes.join("; ")),
                });
            }
            for (agent, m) in natives {
                for (name, s) in m {
                    out.push(Entry {
                        detail: format!("your {} · {}", agent.name(), s.summary()),
                        path: None,
                        scope: None,
                        kind: Kind::NativeMcp(agent, name.clone()),
                        name,
                        note: None,
                    });
                }
            }
            out
        }
        Tab::Roles => roles_entries(paths, cfg),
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
                    scope: None,
                    kind: Kind::Keybind { action, current, default },
                    note: None,
                }
            })
            .collect(),
        Tab::Config => vec![
            Entry::file("config.toml", "agents, scopes, memory, trash", c.join("config.toml")),
            Entry::file("mcp.toml", "shared MCP servers for every agent", mcp_file(paths)),
            Entry::file("mcp.local.toml", "their env and header values, this machine only (not in git)", local_mcp_file(paths)),
            Entry::file("claude/settings.json", "Claude's settings in frag (permissions, status line, plugins)", crate::env::claude_settings(paths)),
            Entry::file("codex/config.toml", "Codex's config in frag (model, features, trusted folders)", crate::env::codex_config(paths)),
            Entry::file("agy/settings.json", "Antigravity CLI settings in frag", crate::env::agy_settings(paths)),
        ],
    }
}

// ---------- scopes ----------

pub(crate) fn write_scope(file: &Path, section: &str, name: &str, scope: [bool; 3]) -> Result<()> {
    let text = fs::read_to_string(file).unwrap_or_default();
    let mut doc: toml_edit::DocumentMut = text.parse().with_context(|| format!("parsing {}", file.display()))?;
    let sec = doc.entry(section).or_insert(toml_edit::table());
    if let Some(t) = sec.as_table_mut() {
        t.set_implicit(true);
    }
    // `skills = { … }` written inline takes inline entries.
    let empty = if sec.is_inline_table() { toml_edit::Item::Value(toml_edit::InlineTable::new().into()) } else { toml_edit::table() };
    let sec = sec.as_table_like_mut().with_context(|| format!("{}: `{section}` is not a table", file.display()))?;
    let t = sec.entry(name).or_insert(empty).as_table_like_mut().with_context(|| format!("{}: `{section}.{name}` is not a table", file.display()))?;
    if scope == [true; 3] {
        // Every agent: the default.
        t.remove("agents");
    } else {
        let list: toml_edit::Array = AGENTS.iter().zip(scope).filter(|(_, on)| *on).map(|(a, _)| a.as_str()).collect();
        t.insert("agents", toml_edit::value(list));
    }
    fs::write(file, doc.to_string()).with_context(|| format!("writing {}", file.display()))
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
    let file = paths.config_dir.join("config.toml");
    let text = fs::read_to_string(&file).unwrap_or_default();
    let mut doc: toml_edit::DocumentMut = text.parse().with_context(|| format!("parsing {}", file.display()))?;
    if target == action.default_key() {
        if let Some(t) = doc.get_mut("keys").and_then(|v| v.as_table_like_mut()) {
            t.remove(action.toml_key());
        }
    } else {
        let sec = doc.entry("keys").or_insert(toml_edit::table());
        let t = sec.as_table_like_mut().with_context(|| format!("{}: `keys` is not a table", file.display()))?;
        t.insert(action.toml_key(), toml_edit::value(target));
    }
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&file, doc.to_string()).with_context(|| format!("writing {}", file.display()))?;
    cfg.keys.set(action, target.to_string());
    Ok(())
}

/// Gives or takes an entry from `agent`; writes `config.toml` or `mcp.toml`.
pub fn toggle(paths: &Paths, e: &Entry, agent: AgentKind) -> Result<()> {
    let Some(mut scope) = e.scope else { bail!("{} is not chosen per agent", e.name) };
    let i = agent.index();
    scope[i] = !scope[i];
    let cfg = paths.config_dir.join("config.toml");
    match &e.kind {
        Kind::Skill(n) => write_scope(&cfg, "skills", n, scope),
        Kind::Subagent(n) => write_scope(&cfg, "subagents", n, scope),
        Kind::SharedMcp(n) => write_scope(&mcp_file(paths), "servers", n, scope),
        _ => bail!("{} is not chosen per agent", e.name),
    }
}

// ---------- MCP ----------

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServer {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// `sse` for a server-sent-events endpoint; missing = streamable HTTP (or stdio).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Headers whose value is read from an environment variable: header -> variable.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env_headers: BTreeMap<String, String>,
    /// Agents it is given to; missing = all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agents: Option<Vec<String>>,
    /// Turned off in the agent's own config (rows of an agent's own servers).
    #[serde(skip)]
    pub disabled: bool,
}

impl McpServer {
    pub fn enabled_for(&self, k: AgentKind) -> bool {
        self.agents.as_ref().is_none_or(|l| l.iter().any(|a| a == k.as_str()))
    }

    pub fn is_sse(&self) -> bool {
        self.transport.as_deref() == Some("sse")
    }

    pub fn summary(&self) -> String {
        let what = match (&self.url, &self.command) {
            (Some(u), _) if self.is_sse() => format!("sse {u}"),
            (Some(u), _) => u.clone(),
            (None, Some(c)) => {
                one_line(&format!("{} {}", Path::new(c).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default(), self.args.join(" ")))
            }
            _ => "no command or url".into(),
        };
        if self.disabled { format!("{what} (off)") } else { what }
    }

    /// Keys whose values may be secrets (env and header values).
    pub fn secret_keys(&self) -> Vec<String> {
        self.env.keys().chain(self.headers.keys()).cloned().collect()
    }

    /// The fields `o` sets win; maps are merged.
    fn merge(&mut self, o: McpServer) {
        if o.command.is_some() {
            self.command = o.command;
        }
        if !o.args.is_empty() {
            self.args = o.args;
        }
        if o.url.is_some() {
            self.url = o.url;
        }
        if o.transport.is_some() {
            self.transport = o.transport;
        }
        if o.agents.is_some() {
            self.agents = o.agents;
        }
        self.env.extend(o.env);
        self.headers.extend(o.headers);
        self.env_headers.extend(o.env_headers);
    }
}

#[derive(Default, Deserialize, Serialize)]
struct McpFile {
    #[serde(default)]
    servers: BTreeMap<String, McpServer>,
}

pub fn mcp_file(paths: &Paths) -> PathBuf {
    paths.config_dir.join("mcp.toml")
}

/// Values of the shared servers for this machine only: kept out of git, mode 0600.
pub fn local_mcp_file(paths: &Paths) -> PathBuf {
    paths.config_dir.join("mcp.local.toml")
}

/// A name that works as a TOML bare key and an MCP server name; `frag` is taken.
pub fn valid_name(n: &str) -> bool {
    !n.is_empty() && n != "frag" && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn read_servers(f: &Path) -> Result<BTreeMap<String, McpServer>> {
    if !f.exists() {
        return Ok(BTreeMap::new());
    }
    let text = fs::read_to_string(f).with_context(|| format!("reading {}", f.display()))?;
    let file: McpFile = toml::from_str(&text).with_context(|| format!("parsing {}", f.display()))?;
    Ok(file.servers)
}

/// The shared servers: `mcp.toml` with the values of `mcp.local.toml` merged in by name (a
/// server only in the local file is this machine's own).
pub fn shared_mcp(paths: &Paths) -> Result<BTreeMap<String, McpServer>> {
    let mut out = read_servers(&mcp_file(paths))?;
    for (name, s) in read_servers(&local_mcp_file(paths))? {
        out.entry(name).or_default().merge(s);
    }
    Ok(out)
}

fn str_map(v: Option<&Value>) -> BTreeMap<String, String> {
    v.and_then(Value::as_object).map(|o| o.iter().filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string()))).collect()).unwrap_or_default()
}

fn str_list(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

fn claude_server(v: &Value) -> McpServer {
    let ty = v.get("type").and_then(Value::as_str).unwrap_or("stdio");
    if ty == "http" || ty == "sse" || v.get("url").is_some() {
        McpServer {
            url: v.get("url").and_then(Value::as_str).map(str::to_string),
            transport: (ty == "sse").then(|| "sse".to_string()),
            headers: str_map(v.get("headers")),
            ..Default::default()
        }
    } else {
        McpServer {
            command: v.get("command").and_then(Value::as_str).map(str::to_string),
            args: str_list(v.get("args")),
            env: str_map(v.get("env")),
            ..Default::default()
        }
    }
}

fn toml_map(v: Option<&toml::Value>) -> BTreeMap<String, String> {
    v.and_then(toml::Value::as_table).map(|t| t.iter().filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string()))).collect()).unwrap_or_default()
}

/// MCP servers of an agent home, also the ones turned off (`disabled`). Claude: user servers and
/// the folder's (`.claude.json` for the folder, `<cwd>/.mcp.json`), the later winning as in
/// Claude; Codex: `mcp_servers` in its `config.toml`. Read only.
fn home_mcp(claude_json: &Path, codex_root: &Path, agy_root: &Path, agent: AgentKind, cwd: &Path) -> BTreeMap<String, McpServer> {
    let mut out = BTreeMap::new();
    match agent {
        AgentKind::Claude => {
            let json = |p: &Path| fs::read_to_string(p).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
            let cfg = json(claude_json).unwrap_or(Value::Null);
            // The folder as given or resolved, whichever Claude keyed it by.
            let project = [Some(cwd.to_path_buf()), cwd.canonicalize().ok()]
                .into_iter()
                .flatten()
                .find_map(|p| cfg.pointer("/projects").and_then(|x| x.get(p.to_string_lossy().as_ref())).cloned())
                .unwrap_or(Value::Null);
            let off = str_list(project.get("disabledMcpServers"));
            let mut off_json = str_list(project.get("disabledMcpjsonServers"));
            off_json.extend(off.iter().cloned());
            let dot_mcp = json(&cwd.join(".mcp.json")).unwrap_or(Value::Null);
            for (m, off) in [(cfg.get("mcpServers"), &off), (dot_mcp.get("mcpServers"), &off_json), (project.get("mcpServers"), &off)] {
                for (k, v) in m.and_then(Value::as_object).into_iter().flatten() {
                    let mut srv = claude_server(v);
                    srv.disabled = off.contains(k);
                    out.insert(k.clone(), srv);
                }
            }
        }
        AgentKind::Codex => {
            let Ok(text) = fs::read_to_string(codex_root.join("config.toml")) else { return out };
            let Ok(v) = toml::from_str::<toml::Value>(&text) else { return out };
            let Some(t) = v.get("mcp_servers").and_then(toml::Value::as_table) else { return out };
            for (k, s) in t {
                let s_list = |key: &str| {
                    s.get(key).and_then(toml::Value::as_array).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()
                };
                out.insert(
                    k.clone(),
                    McpServer {
                        command: s.get("command").and_then(toml::Value::as_str).map(str::to_string),
                        args: s_list("args"),
                        env: toml_map(s.get("env")),
                        url: s.get("url").and_then(toml::Value::as_str).map(str::to_string),
                        headers: toml_map(s.get("http_headers")),
                        env_headers: toml_map(s.get("env_http_headers")),
                        disabled: s.get("enabled").and_then(toml::Value::as_bool) == Some(false),
                        ..Default::default()
                    },
                );
            }
        }
        AgentKind::Agy => {
            let mut files = vec![agy_root.join("config/mcp_config.json")];
            for parent in cwd.ancestors() {
                files.push(parent.join(".agents/mcp_config.json"));
                if parent.join(".git").exists() {
                    break;
                }
            }
            // Workspace definitions take precedence, with the closest directory last.
            files[1..].reverse();
            for file in files {
                let Some(json) = fs::read_to_string(file).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) else { continue };
                for (name, value) in json["mcpServers"].as_object().into_iter().flatten() {
                    let mut server = claude_server(value);
                    if let Some(url) = value["serverUrl"].as_str() {
                        server.url = Some(url.into());
                        server.headers = str_map(value.get("headers"));
                    }
                    server.disabled = value["disabled"].as_bool() == Some(true);
                    out.insert(name.clone(), server);
                }
            }
        }
    }
    out
}

/// The MCP servers of the user's own agent (`~/.claude.json`, `~/.codex`): shown for copying.
pub fn native_mcp(paths: &Paths, agent: AgentKind, cwd: &Path) -> BTreeMap<String, McpServer> {
    home_mcp(&paths.home.join(".claude.json"), &paths.original_codex_root(), &paths.original_agy_root(), agent, cwd)
}

/// The MCP servers frag's own agent home defines itself (added inside a frag-launched agent).
pub fn frag_home_mcp(paths: &Paths, agent: AgentKind, cwd: &Path) -> BTreeMap<String, McpServer> {
    let mut servers = home_mcp(&paths.claude_root().join(".claude.json"), &paths.codex_root(), &paths.generated.join("agy/native"), agent, cwd);
    if agent == AgentKind::Codex && let Ok(managed) = crate::env::codex_manages_mcp(paths) {
        servers.retain(|name, _| !managed.contains_key(name));
    }
    servers
}

/// The shared servers `agent` gets at launch: given to it, with a valid name, one it can speak
/// (Codex has no SSE), and not in its own config, even turned off: that one wins.
pub fn launch_mcp(paths: &Paths, agent: AgentKind, cwd: &Path) -> Result<Vec<(String, McpServer)>> {
    let native = frag_home_mcp(paths, agent, cwd);
    let shared = shared_mcp(paths).context("reading the shared MCP servers (fix them in frag: , then Config)")?;
    Ok(shared
        .into_iter()
        .filter(|(n, s)| {
            if s.enabled_for(agent) && !valid_name(n) {
                eprintln!("frag: warning: skipping MCP server {n:?} (name must be ASCII letters, digits, '-' or '_')");
                return false;
            }
            s.enabled_for(agent)
                && !native.contains_key(n)
                && (s.command.is_some() || s.url.is_some())
                && !(matches!(agent, AgentKind::Codex | AgentKind::Agy) && s.is_sse())
        })
        .collect())
}

/// Writes `text`; a private file gets mode 0600, also when it existed.
fn write_file(path: &Path, text: &str, private: bool) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut o = fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    if private {
        o.mode(0o600);
    }
    let mut f = o.open(path).with_context(|| format!("writing {}", path.display()))?;
    if private {
        f.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    f.write_all(text.as_bytes()).with_context(|| format!("writing {}", path.display()))
}

/// `mcp.local.toml` stays out of the shared layer's git.
fn keep_out_of_git(paths: &Paths) -> Result<()> {
    let gi = paths.config_dir.join(".gitignore");
    let text = fs::read_to_string(&gi).unwrap_or_default();
    if text.lines().any(|l| l.trim() == "mcp.local.toml") {
        return Ok(());
    }
    let mut text = text;
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str("# frag: values of the shared MCP servers, this machine only\nmcp.local.toml\n");
    write_file(&gi, &text, false)
}

/// Creates a missing settings file to edit: the MCP files from their templates (the local one
/// private and out of git), anything else empty.
pub fn ensure_file(paths: &Paths, path: &Path) -> Result<()> {
    let roles = paths.config_dir.join("roles");
    if path.parent() == Some(roles.as_path()) && path.extension().is_some_and(|ext| ext == "md")
        && let Some(role) = path.file_stem().and_then(|stem| stem.to_str()).and_then(|stem| stem.parse().ok())
    {
        use std::io::{ErrorKind, Write};
        fs::create_dir_all(&roles)?;
        anyhow::ensure!(fs::symlink_metadata(&roles)?.is_dir(), "role prompts directory must be a directory");
        return match crate::adapters::create_private(path) {
            Ok(mut file) => Ok(file.write_all(crate::crew::prompts::additions_template(role).as_bytes())?),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                anyhow::ensure!(fs::symlink_metadata(path)?.is_file(), "role prompt must be a regular file");
                Ok(())
            }
            Err(error) => Err(error.into()),
        };
    }
    if path.exists() {
        return Ok(());
    }
    if let Some(d) = path.parent() {
        fs::create_dir_all(d)?;
    }
    if path == local_mcp_file(paths) {
        keep_out_of_git(paths)?;
        write_file(path, LOCAL_TEMPLATE, true)
    } else if path == mcp_file(paths) {
        write_file(path, MCP_TEMPLATE, false)
    } else {
        write_file(path, "", false)
    }
}

/// `text` (or the template) plus `block`, checked to parse.
fn appended(path: &Path, template: &str, block: &str) -> Result<String> {
    let mut text = fs::read_to_string(path).unwrap_or_else(|_| template.to_string());
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(block);
    toml::from_str::<McpFile>(&text).with_context(|| format!("{} would no longer parse", path.display()))?;
    Ok(text)
}

/// Copies an agent's own server for every agent: what it is goes into `mcp.toml` (git), its env
/// and header values into `mcp.local.toml` (this machine, not in git). The agent's own config is
/// not touched; there its own server keeps winning.
pub fn copy_native(paths: &Paths, agent: AgentKind, name: &str, cwd: &Path) -> Result<()> {
    if !valid_name(name) {
        bail!("'{name}' cannot be a shared server name (letters, digits, - or _)");
    }
    let s = native_mcp(paths, agent, cwd).remove(name).with_context(|| format!("{} has no server '{name}'", agent.name()))?;
    if shared_mcp(paths)?.contains_key(name) {
        bail!("'{name}' is already shared");
    }
    let public = McpServer { env: BTreeMap::new(), headers: BTreeMap::new(), disabled: false, ..s.clone() };
    let values = McpServer { env: s.env, headers: s.headers, ..Default::default() };
    // Appended as text, so the files keep their comments and order; both are checked first.
    let shared = appended(&mcp_file(paths), MCP_TEMPLATE, &server_toml(name, &public))?;
    let local = if values.env.is_empty() && values.headers.is_empty() {
        None
    } else {
        Some(appended(&local_mcp_file(paths), LOCAL_TEMPLATE, &server_toml(name, &values))?)
    };
    if let Some(local) = local {
        // The values first: a shared server never goes out without them.
        keep_out_of_git(paths)?;
        write_file(&local_mcp_file(paths), &local, true)?;
    }
    write_file(&mcp_file(paths), &shared, false)
}

/// `[servers.<name>]` with one line per field; maps as inline tables.
fn server_toml(name: &str, s: &McpServer) -> String {
    let q = |v: &str| toml::Value::String(v.to_string()).to_string();
    let map = |m: &BTreeMap<String, String>| format!("{{ {} }}", m.iter().map(|(k, v)| format!("{} = {}", q(k), q(v))).collect::<Vec<_>>().join(", "));
    let mut out = format!("\n[servers.{name}]\n");
    if let Some(c) = &s.command {
        out.push_str(&format!("command = {}\n", q(c)));
    }
    if !s.args.is_empty() {
        out.push_str(&format!("args = [{}]\n", s.args.iter().map(|a| q(a)).collect::<Vec<_>>().join(", ")));
    }
    if !s.env.is_empty() {
        out.push_str(&format!("env = {}\n", map(&s.env)));
    }
    if let Some(u) = &s.url {
        out.push_str(&format!("url = {}\n", q(u)));
    }
    if let Some(t) = &s.transport {
        out.push_str(&format!("transport = {}\n", q(t)));
    }
    if !s.headers.is_empty() {
        out.push_str(&format!("headers = {}\n", map(&s.headers)));
    }
    if !s.env_headers.is_empty() {
        out.push_str(&format!("env_headers = {}\n", map(&s.env_headers)));
    }
    out
}

pub const MCP_TEMPLATE: &str = "# Shared MCP servers: frag adds them to every launch of the agents listed (default: all).
# An agent's own server of the same name wins. This file is in git: secret values go in
# mcp.local.toml (same [servers.<name>] tables, merged in by name, not in git) or in env_headers
# (header -> environment variable).
#
# [servers.example]
# command = \"npx\"
# args = [\"-y\", \"some-mcp-server\"]
# agents = [\"claude\", \"codex\"]
#
# [servers.web]
# url = \"https://example.com/mcp\"
# env_headers = { Authorization = \"EXAMPLE_TOKEN\" }
";

pub const LOCAL_TEMPLATE: &str = "# Values of the shared MCP servers for this machine only (env, headers): merged into
# mcp.toml by server name. Not in git (.gitignore), mode 0600.
#
# [servers.example]
# env = { API_KEY = \"...\" }
";

#[cfg(test)]
mod tests {
    use super::*;

    fn fx() -> (tempfile::TempDir, Paths) {
        let d = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(d.path());
        fs::create_dir_all(paths.config_dir.join("skills/s1")).unwrap();
        fs::write(paths.config_dir.join("skills/s1/SKILL.md"), "---\nname: s1\ndescription: Does one thing.\n---\nbody").unwrap();
        fs::create_dir_all(paths.config_dir.join("agents/claude")).unwrap();
        fs::write(paths.config_dir.join("agents/claude/rev.md"), "---\nname: rev\ndescription: Reviews.\n---\n").unwrap();
        fs::write(paths.config_dir.join("config.toml"), "# my comment\n[trash]\npurge_after_days = 30\n").unwrap();
        (d, paths)
    }

    #[test]
    fn toggles_keep_comments_and_scope_agents() {
        let (_d, paths) = fx();
        let cfg = Config::load(&paths).unwrap();
        let s = entries(&paths, &cfg, Tab::Skills, Path::new("/"));
        assert_eq!((s[0].name.as_str(), s[0].detail.as_str(), s[0].scope), ("s1", "Does one thing.", Some([true; 3])));
        toggle(&paths, &s[0], AgentKind::Claude).unwrap();
        let text = fs::read_to_string(paths.config_dir.join("config.toml")).unwrap();
        assert!(text.contains("# my comment") && text.contains("[skills.s1]") && text.contains(r#"agents = ["codex", "agy"]"#), "{text}");
        let cfg = Config::load(&paths).unwrap();
        assert!(!cfg.skill_enabled("s1", AgentKind::Claude) && cfg.skill_enabled("s1", AgentKind::Codex));
        // Toggling Codex preserves Agy's scope.
        let s = entries(&paths, &cfg, Tab::Skills, Path::new("/"));
        toggle(&paths, &s[0], AgentKind::Codex).unwrap();
        let cfg = Config::load(&paths).unwrap();
        assert!(!cfg.skill_enabled("s1", AgentKind::Codex));
        let a = entries(&paths, &cfg, Tab::Subagents, Path::new("/"));
        assert_eq!((a[0].name.as_str(), a[0].scope), ("rev", Some([true; 3])));
        toggle(&paths, &a[0], AgentKind::Codex).unwrap();
        assert!(!Config::load(&paths).unwrap().subagent_enabled("rev", AgentKind::Codex));
    }

    #[test]
    fn mcp_from_both_agents_copied_and_launched() {
        let (d, paths) = fx();
        fs::create_dir_all(d.path().join("w")).unwrap();
        let w = d.path().join("w");
        let claude = format!(
            r#"{{"mcpServers":{{"web":{{"type":"http","url":"http://x/mcp","headers":{{"Authorization":"Bearer s3cret"}}}},"events":{{"type":"sse","url":"http://x/sse"}}}},"projects":{{"{}":{{"mcpServers":{{"loc":{{"command":"loc-mcp","args":["--x"]}}}}}}}}}}"#,
            w.display()
        );
        fs::write(d.path().join(".claude.json"), claude).unwrap();
        fs::write(w.join(".mcp.json"), r#"{"mcpServers":{"proj":{"command":"proj-mcp"}}}"#).unwrap();
        fs::create_dir_all(d.path().join(".codex")).unwrap();
        fs::write(
            d.path().join(".codex/config.toml"),
            "[mcp_servers.tool]\ncommand = \"tool-mcp\"\nenv = { K = \"v4lue\" }\n[mcp_servers.off]\ncommand = \"x\"\nenabled = false\n",
        )
        .unwrap();
        let names = |m: BTreeMap<String, McpServer>| m.into_keys().collect::<Vec<_>>();
        assert_eq!(names(native_mcp(&paths, AgentKind::Claude, &w)), vec!["events", "loc", "proj", "web"]);
        let codex = native_mcp(&paths, AgentKind::Codex, &w);
        assert!(codex["off"].disabled && !codex["tool"].disabled);
        copy_native(&paths, AgentKind::Codex, "tool", &w).unwrap();
        assert!(copy_native(&paths, AgentKind::Codex, "tool", &w).is_err(), "already shared");
        copy_native(&paths, AgentKind::Claude, "web", &w).unwrap();
        copy_native(&paths, AgentKind::Claude, "events", &w).unwrap();
        // Secret values stay out of the file in git, in a private local one.
        let public = fs::read_to_string(mcp_file(&paths)).unwrap();
        assert!(public.starts_with("# Shared MCP servers") && !public.contains("s3cret") && !public.contains("v4lue"), "{public}");
        let local = local_mcp_file(&paths);
        assert!(fs::read_to_string(&local).unwrap().contains("s3cret"));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&local).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(fs::read_to_string(paths.config_dir.join(".gitignore")).unwrap().contains("mcp.local.toml"));
        let shared = shared_mcp(&paths).unwrap();
        assert_eq!(shared["tool"].env["K"], "v4lue");
        assert_eq!(shared["web"].headers["Authorization"], "Bearer s3cret");
        assert!(shared["events"].is_sse());
        // Both agents get the shared servers; Codex gets no SSE.
        let launched = |a| launch_mcp(&paths, a, &w).unwrap().into_iter().map(|(n, _)| n).collect::<Vec<_>>();
        assert_eq!(launched(AgentKind::Claude), vec!["events", "tool", "web"]);
        assert_eq!(launched(AgentKind::Codex), vec!["tool", "web"]);
        // A server that frag's own agent home defines wins there, even turned off.
        fs::create_dir_all(paths.codex_root()).unwrap();
        fs::write(paths.codex_root().join("config.toml"), "[mcp_servers.tool]\ncommand = \"mine\"\nenabled = false\n").unwrap();
        assert_eq!(launched(AgentKind::Codex), vec!["web"]);
        assert!(launched(AgentKind::Claude).contains(&"tool".to_string()));
        let cfg = Config::load(&paths).unwrap();
        let m = entries(&paths, &cfg, Tab::Mcp, &w);
        let tool = m.iter().find(|e| e.kind == Kind::SharedMcp("tool".into())).unwrap();
        assert!(tool.note.as_deref().unwrap_or("").contains("frag's Codex"), "{:?}", tool.note);
        let ev = m.iter().find(|e| e.kind == Kind::SharedMcp("events".into())).unwrap();
        assert!(ev.note.as_deref().unwrap_or("").contains("SSE"), "{:?}", ev.note);
        toggle(&paths, tool, AgentKind::Claude).unwrap();
        assert!(!launched(AgentKind::Claude).contains(&"tool".to_string()));
        // A broken file is a row and an error, not an empty list.
        fs::write(mcp_file(&paths), "[servers.bad\n").unwrap();
        assert!(launch_mcp(&paths, AgentKind::Claude, &w).is_err());
        let m = entries(&paths, &cfg, Tab::Mcp, &w);
        assert!(m[0].detail.starts_with("cannot be read") && m[0].path == Some(mcp_file(&paths)));
    }

    #[test]
    fn scope_writes_never_panic_on_odd_files() {
        let (_d, paths) = fx();
        let f = paths.config_dir.join("config.toml");
        let e = |n: &str| Entry { name: n.into(), detail: String::new(), path: None, scope: Some([true; 3]), kind: Kind::Skill(n.into()), note: None };
        fs::write(&f, "skills = 3\n").unwrap();
        assert!(toggle(&paths, &e("s1"), AgentKind::Claude).is_err());
        fs::write(&f, "[skills]\ns1 = 3\n").unwrap();
        assert!(toggle(&paths, &e("s1"), AgentKind::Claude).is_err());
        // Inline styles work.
        fs::write(&f, "skills = { s1 = { agents = [\"codex\"] } }\n").unwrap();
        toggle(&paths, &e("s2"), AgentKind::Codex).unwrap();
        fs::write(&f, "[skills]\ns1 = { agents = [\"codex\"] }\n").unwrap();
        toggle(&paths, &e("s1"), AgentKind::Codex).unwrap();
        let cfg = Config::load(&paths).unwrap();
        assert!(!cfg.skill_enabled("s1", AgentKind::Codex) && cfg.skill_enabled("s1", AgentKind::Claude));
    }
}
