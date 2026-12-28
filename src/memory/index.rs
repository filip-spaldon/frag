//! Derived SQLite index, hybrid FTS5 + embedding search, retention scoring, note writing,
//! feedback, promotion, and statistics for frag's shared memory.

use crate::config::{Config, Paths};
use crate::memory::{MemoryKind, MemoryStatus, MemoryTier, ProjectScope, embed, frontmatter, privacy, resolve_project, slugify};
use crate::model::{AgentKind, now_ms};
use crate::store::Store;
use crate::workspace::{self, Binding, TeamWords};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

const EMBED_BATCH_SIZE: usize = 4;
const EMBED_MAX_CHARS: usize = 4_000;
const MIN_SEMANTIC_COSINE: f64 = 0.35;
const ONE_HOP_PARENT_LIMIT: usize = 5;
const ONE_HOP_DISCOUNT: f64 = 0.25;
const ACCESS_LOG_HIT_LIMIT: usize = 5;
const MAX_WALK_DEPTH: usize = 16;
/// Raise it when the redactor finds more: the next sync then rebuilds every page.
const REDACTION: u32 = 2;
/// How often a note is read again when somebody else writes it at the same moment.
const REWRITES: usize = 5;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub scanned: usize,
    pub indexed: usize,
    pub removed: usize,
    pub embedded: usize,
}

#[derive(Clone, Debug)]
pub struct QueryOpts {
    pub query: String,
    pub cwd: Option<PathBuf>,
    /// `auto` | `project` | `global` | `all`
    pub scope: String,
    pub agent: Option<AgentKind>,
    pub kind: Option<String>,
    pub topic: Option<String>,
    /// `auto` | `personal` | `all` | `<workspace_name>`
    pub workspace: String,
    /// Optional explicit active workspace (e.g. from MCP session / `FRAG_WORKSPACE`).
    /// When `workspace == "auto"` and this is a non-personal remote workspace `W`,
    /// queries match both `"personal"` and `W` while excluding unrelated remote workspaces.
    pub active_workspace: Option<String>,
    pub limit: usize,
    pub include_stale: bool,
    pub include_archive: bool,
    pub log_access: bool,
    /// When true, personal notes marked for another project are excluded (project-matching and
    /// global personal notes stay).
    pub exclude_other_projects: bool,
    /// Whether `query` may call a configured HTTP embedding endpoint.
    pub use_embeddings: bool,
}

impl Default for QueryOpts {
    fn default() -> Self {
        Self {
            query: String::new(),
            cwd: None,
            scope: "auto".to_string(),
            agent: None,
            kind: None,
            topic: None,
            workspace: "auto".to_string(),
            active_workspace: None,
            limit: 10,
            include_stale: false,
            include_archive: false,
            log_access: true,
            exclude_other_projects: false,
            use_embeddings: true,
        }
    }
}

#[derive(Clone, Debug)]
pub struct QueryHit {
    pub path: String,
    pub id: String,
    pub tier: MemoryTier,
    pub title: String,
    pub description: String,
    pub kind: String,
    pub scope: String,
    pub agent: String,
    pub workspace: String,
    pub author: String,
    pub confirmations: i32,
    pub pinned: bool,
    pub status: String,
    pub score: f64,
    pub retention: f64,
    pub snippet: String,
    pub linked_from: Option<String>,
    pub links: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct NoteDetail {
    pub hit: QueryHit,
    pub body: String,
    pub tags: Vec<String>,
    pub topics: Vec<String>,
    pub projects: Vec<String>,
    pub outgoing: Vec<String>,
    pub backlinks: Vec<String>,
    pub origin_session: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct WriteNoteReq {
    pub title: String,
    pub body: String,
    pub kind: String,
    pub scope: String,
    pub cwd: Option<PathBuf>,
    pub description: Option<String>,
    pub tags: Vec<String>,
    pub topics: Vec<String>,
    pub agent: Option<String>,
    pub pinned: bool,
    pub supersedes: Vec<String>,
    pub origin_session: Option<String>,
}

#[derive(Clone, Debug)]
pub struct WriteNoteResult {
    #[cfg(test)]
    pub path: PathBuf,
    pub rel_path: String,
    pub id: String,
    pub redacted: usize,
    pub superseded: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MemoryStats {
    pub curated: usize,
    pub episodes: usize,
    pub archived: usize,
    pub superseded: usize,
    pub pinned: usize,
    pub broken_links: Vec<(String, String)>,
    pub embedded: usize,
    pub uncaptured_sessions: usize,
}

struct DiscoveredFile {
    rel_path: String,
    abs_path: PathBuf,
    tier: MemoryTier,
    mtime_ms: i64,
    size: i64,
}

struct ParsedPage {
    rel_path: String,
    id: String,
    tier: MemoryTier,
    title: String,
    description: String,
    kind: String,
    scope: String,
    agent: String,
    status: String,
    pinned: bool,
    is_index: bool,
    created_at: i64,
    modified_at: i64,
    expires_at: Option<i64>,
    mtime: i64,
    size: i64,
    file_hash: String,
    content_hash: String,
    origin_session: Option<String>,
    tags: Vec<String>,
    tags_text: String,
    topics: Vec<String>,
    projects: Vec<String>,
    links: Vec<String>,
    body: String,
    folded_text: String,
    author: String,
    confirmations: i32,
    verified_at: Option<i64>,
}

#[derive(Clone)]
struct PageRow {
    path: String,
    id: String,
    tier: MemoryTier,
    title: String,
    description: String,
    kind: String,
    scope: String,
    agent: String,
    status: String,
    pinned: bool,
    is_index: bool,
    salience: f64,
    modified_at: i64,
    expires_at: Option<i64>,
    origin_session: Option<String>,
    body: String,
    workspace: String,
    author: String,
    confirmations: i32,
    verified_at: Option<i64>,
}

struct SyncMode<'a> {
    force_all: bool,
    force_paths: &'a HashSet<String>,
    with_embeddings: bool,
    rebuild_fts: bool,
}

/// Synchronizes Markdown notes from curated and episode directories into SQLite.
pub fn sync(store: &Store, paths: &Paths, cfg: &Config) -> Result<SyncReport> {
    let empty = HashSet::new();
    sync_inner(
        store,
        paths,
        cfg,
        SyncMode {
            force_all: false,
            force_paths: &empty,
            with_embeddings: true,
            rebuild_fts: false,
        },
    )
}

/// Synchronizes Markdown notes into SQLite without making HTTP embedding requests.
pub fn sync_local(store: &Store, paths: &Paths, cfg: &Config) -> Result<SyncReport> {
    let empty = HashSet::new();
    sync_inner(
        store,
        paths,
        cfg,
        SyncMode {
            force_all: false,
            force_paths: &empty,
            with_embeddings: false,
            rebuild_fts: false,
        },
    )
}

/// Rebuilds the derived memory index cleanly from Markdown files on disk while preserving
/// salience, access history, and embeddings for unchanged semantic content.
pub fn reindex(store: &Store, paths: &Paths, cfg: &Config) -> Result<SyncReport> {
    let empty = HashSet::new();
    sync_inner(
        store,
        paths,
        cfg,
        SyncMode {
            force_all: true,
            force_paths: &empty,
            with_embeddings: true,
            rebuild_fts: true,
        },
    )
}

fn sync_inner(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    mode: SyncMode<'_>,
) -> Result<SyncReport> {
    let curated_root = paths.memory_dir();
    let episodes_root = paths.effective_episodes_dir(cfg);
    let own_episodes = cfg.memory.episodes_in_config || private_episodes(paths).is_some();

    let mut discovered: Vec<DiscoveredFile> = Vec::new();
    let skip_curated_subdir = if cfg.memory.episodes_in_config {
        Some(episodes_root.clone())
    } else {
        None
    };
    walk_markdown_root(
        &curated_root,
        MemoryTier::Curated,
        "",
        skip_curated_subdir.as_deref(),
        &mut discovered,
    );
    if own_episodes {
        walk_markdown_root(&episodes_root, MemoryTier::Episode, "episodes/", None, &mut discovered);
    }

    let mut report = SyncReport {
        scanned: discovered.len(),
        indexed: 0,
        removed: 0,
        embedded: 0,
    };

    let existing = load_existing_meta(&store.conn)?;
    let mut seen_paths: HashSet<String> = HashSet::with_capacity(discovered.len());
    let mut to_upsert: Vec<ParsedPage> = Vec::new();

    // What is indexed is redacted, so other rules make other pages of the same files.
    let rules = format!("{REDACTION}\0{}\0", cfg.memory.redact_patterns.join("\0"));
    let mut scrubber = None;

    for file in discovered {
        seen_paths.insert(file.rel_path.clone());
        let Ok(raw) = fs::read_to_string(&file.abs_path) else {
            continue;
        };
        // Same-size edits can share a millisecond mtime. Include all frontmatter,
        // even fields deliberately excluded from the semantic embedding hash.
        let file_hash = fnv1a_128_hex(format!("{rules}{raw}").as_bytes());
        if !mode.force_all
            && !mode.force_paths.contains(&file.rel_path)
            && existing.get(&file.rel_path).is_some_and(|meta| {
                meta.mtime == file.mtime_ms && meta.size == file.size
                    && meta.file_hash.as_ref() == Some(&file_hash)
            })
        {
            continue;
        }
        let scrubber = scrubber.get_or_insert_with(|| privacy::Scrubber::new(&cfg.memory.redact_patterns));
        to_upsert.push(parse_page(&file, redact_doc(frontmatter::parse(&raw), scrubber), file_hash));
    }

    let to_remove: Vec<String> = existing
        .keys()
        .filter(|p| !seen_paths.contains(*p))
        .cloned()
        .collect();

    if mode.rebuild_fts || !to_upsert.is_empty() || !to_remove.is_empty() {
        let tx = store.immediate_tx()?;
        if mode.rebuild_fts {
            // Repair any pre-existing FTS5 desync before UPDATE/DELETE triggers fire.
            tx.execute("INSERT INTO memory_fts(memory_fts) VALUES ('rebuild')", [])?;
        }
        for page in &to_upsert {
            upsert_page(&tx, page)?;
        }
        for path in &to_remove {
            tx.execute("DELETE FROM memory_pages WHERE path = ?1", [path])?;
        }
        resolve_all_links(&tx)?;
        if mode.rebuild_fts {
            tx.execute("INSERT INTO memory_fts(memory_fts) VALUES ('rebuild')", [])?;
        }
        tx.commit()?;
        report.indexed = to_upsert.len();
        report.removed = to_remove.len();
    }

    if mode.with_embeddings {
        let embed_cfg = cfg.memory.embeddings.to_embed_config();
        if embed_cfg.enabled() {
            report.embedded = sync_embeddings(store, &embed_cfg)?;
        }
    }

    Ok(report)
}

/// The folder of frag's own episodes, unless a link or a setting puts it into the shared memory or the home of an
/// agent: what is in there is not frag's to index as episodes, and never to delete.
pub(crate) fn private_episodes(paths: &Paths) -> Option<PathBuf> {
    let root = paths.memory_episodes_dir().canonicalize().ok()?;
    let expected = paths.data_dir.canonicalize().ok()?.join("memory/episodes");
    // A link to a drive that is away leads nowhere now, so not to the episodes either.
    let real = |path: &Path| crate::fs_safe::resolve_ancestors(path).ok();
    let memory = real(&paths.memory_dir());
    let homes = crate::model::AgentKind::ALL.into_iter().flat_map(|agent| crate::homes::of_accounts(paths, agent));
    let foreign = memory.as_ref().is_some_and(|memory| root.starts_with(memory) || memory.starts_with(&root))
        || homes.chain([paths.home.join(".agents")]).filter_map(|home| real(&home)).any(|home| root.starts_with(home));
    (root == expected && !foreign).then_some(root)
}

struct IndexedFile {
    mtime: i64,
    size: i64,
    file_hash: Option<String>,
}

fn load_existing_meta(conn: &Connection) -> Result<HashMap<String, IndexedFile>> {
    // Older indexes have no file hash until their first sync.
    let mut st = conn.prepare(
        "SELECT p.path, p.mtime, p.size, h.file_hash FROM memory_pages p
         LEFT JOIN memory_file_hashes h ON h.page_path = p.path
         WHERE p.workspace = 'personal'",
    )?;
    let rows = st.query_map([], |r| {
        Ok((r.get(0)?, IndexedFile {
            mtime: r.get(1)?,
            size: r.get(2)?,
            file_hash: r.get(3)?,
        }))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn walk_markdown_root(
    root: &Path,
    tier: MemoryTier,
    prefix: &str,
    skip_subdir: Option<&Path>,
    out: &mut Vec<DiscoveredFile>,
) {
    let Ok(canon_root) = fs::canonicalize(root) else {
        return;
    };
    if !canon_root.is_dir() {
        return;
    }
    let skip_canon = skip_subdir.and_then(|s| fs::canonicalize(s).ok());
    let mut visited_dirs = HashSet::new();
    visited_dirs.insert(canon_root.clone());
    walk_dir_rec(
        &canon_root,
        &canon_root,
        "",
        tier,
        prefix,
        skip_canon.as_deref(),
        0,
        &mut visited_dirs,
        out,
    );
}

#[allow(clippy::too_many_arguments)]
fn walk_dir_rec(
    canon_root: &Path,
    dir: &Path,
    rel_dir: &str,
    tier: MemoryTier,
    prefix: &str,
    skip_canon: Option<&Path>,
    depth: usize,
    visited_dirs: &mut HashSet<PathBuf>,
    out: &mut Vec<DiscoveredFile>,
) {
    if depth >= MAX_WALK_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut items: Vec<(String, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            if name.starts_with('.') {
                return None;
            }
            Some((name, e.path()))
        })
        .collect();
    items.sort_by(|a, b| a.0.cmp(&b.0));

    for (name, path) in items {
        let Ok(sym_md) = fs::symlink_metadata(&path) else {
            continue;
        };
        let is_symlink = sym_md.file_type().is_symlink();
        let target_path = if is_symlink {
            let Ok(canon) = fs::canonicalize(&path) else {
                continue;
            };
            if !canon.starts_with(canon_root) {
                continue;
            }
            canon
        } else {
            path.clone()
        };

        let Ok(md) = fs::metadata(&target_path) else {
            continue;
        };

        if md.is_dir() {
            let canon_dir = if is_symlink {
                target_path.clone()
            } else {
                match fs::canonicalize(&target_path) {
                    Ok(c) => c,
                    Err(_) => continue,
                }
            };
            if skip_canon.is_some_and(|s| canon_dir == s) {
                continue;
            }
            if !visited_dirs.insert(canon_dir) {
                continue;
            }
            let next_rel = if rel_dir.is_empty() {
                name
            } else {
                format!("{rel_dir}/{name}")
            };
            walk_dir_rec(
                canon_root,
                &target_path,
                &next_rel,
                tier,
                prefix,
                skip_canon,
                depth + 1,
                visited_dirs,
                out,
            );
        } else if md.is_file() && name.to_ascii_lowercase().ends_with(".md") {
            let mtime_ms = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            let sub_rel = if rel_dir.is_empty() {
                name
            } else {
                format!("{rel_dir}/{name}")
            };
            let rel_path = format!("{prefix}{sub_rel}");
            out.push(DiscoveredFile {
                rel_path,
                abs_path: target_path,
                tier,
                mtime_ms,
                size: md.len() as i64,
            });
        }
    }
}

/// Redacts the words of a note once its header is read: in the header a `[REDACTED]` would be a list. The id, the
/// status and the times are what the index goes by and stay.
fn redact_doc(mut doc: frontmatter::ParsedDoc, scrubber: &privacy::Scrubber) -> frontmatter::ParsedDoc {
    let clean = |text: &mut String| *text = scrubber.redact(text).0;
    let meta = &mut doc.meta;
    [&mut meta.name, &mut meta.description, &mut meta.kind, &mut meta.scope, &mut meta.agent, &mut meta.author].into_iter().flatten().for_each(clean);
    [&mut meta.projects, &mut meta.tags, &mut meta.topics, &mut doc.links].into_iter().flatten().for_each(clean);
    clean(&mut doc.body);
    doc
}

fn parse_page(file: &DiscoveredFile, doc: frontmatter::ParsedDoc, file_hash: String) -> ParsedPage {
    let meta = &doc.meta;
    let rel_path = file.rel_path.clone();

    let is_index = file
        .abs_path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n == "MEMORY.md");

    let status = meta
        .status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(MemoryStatus::parse)
        .map(|s| s.as_str().to_string())
        .unwrap_or_else(|| {
            if rel_path.starts_with("archive/") {
                MemoryStatus::Archived.as_str().to_string()
            } else {
                MemoryStatus::Active.as_str().to_string()
            }
        });

    let pinned = meta.pinned.unwrap_or_else(|| {
        !(file.tier == MemoryTier::Episode || rel_path.starts_with("auto/"))
    });

    let agent = meta
        .agent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| match rel_path.as_str() {
            "tools/claude.md" => "claude".to_string(),
            "tools/codex.md" => "codex".to_string(),
            "tools/agy.md" => "agy".to_string(),
            "tools/copilot.md" => "copilot".to_string(),
            _ => "any".to_string(),
        });

    let mut projects: Vec<String> = Vec::new();
    for p in &meta.projects {
        push_ci_unique(&mut projects, p.trim());
    }
    let path_project = infer_project_from_path(&rel_path);
    if let Some(ref slug) = path_project {
        push_ci_unique(&mut projects, slug);
    }

    let scope = if let Some(s) = meta.scope.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(proj) = s.strip_prefix("project:").map(str::trim).filter(|p| !p.is_empty()) {
            push_ci_unique(&mut projects, proj);
        }
        s.to_string()
    } else if let Some(slug) = path_project {
        format!("project:{slug}")
    } else if let Some(first) = projects.first() {
        format!("project:{first}")
    } else {
        "global".to_string()
    };

    let kind = meta
        .kind
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| match file.tier {
            MemoryTier::Episode => MemoryKind::Episode.as_str().to_string(),
            MemoryTier::Curated => MemoryKind::Fact.as_str().to_string(),
        });

    let stem = file
        .abs_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("note");
    let title = meta
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| first_heading(&doc.body))
        .unwrap_or_else(|| stem.to_string());

    let description = meta
        .description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, 180))
        .unwrap_or_else(|| first_prose_line(&doc.body, 180));

    let mut tags = Vec::new();
    for t in &meta.tags {
        push_ci_unique(&mut tags, t.trim());
    }
    let tags_text = tags.join(" ");

    let mut topics = Vec::new();
    for t in &meta.topics {
        push_ci_unique(&mut topics, t.trim());
    }
    let topics_text = topics.join(" ");

    let id = meta
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("m_{}", &fnv1a_128_hex(rel_path.as_bytes())[..12]));

    let modified_at = meta
        .modified
        .as_deref()
        .and_then(frontmatter::parse_timestamp_ms)
        .unwrap_or(file.mtime_ms);
    let created_at = meta
        .created
        .as_deref()
        .and_then(frontmatter::parse_timestamp_ms)
        .unwrap_or(modified_at);
    let expires_at = meta
        .expires_at
        .as_deref()
        .and_then(frontmatter::parse_timestamp_ms);
    let verified_at = meta
        .verified
        .as_deref()
        .and_then(frontmatter::parse_timestamp_ms);
    let author = meta
        .author
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let confirmations = meta.confirmations.unwrap_or(1) as i32;

    let semantic_text = format!("{title}\n{description}\n{tags_text}\n{topics_text}\n{}", doc.body);
    let content_hash = fnv1a_128_hex(semantic_text.as_bytes());
    let folded_text = frontmatter::fold_text(&semantic_text);

    ParsedPage {
        rel_path,
        id,
        tier: file.tier,
        title,
        description,
        kind,
        scope,
        agent,
        status,
        pinned,
        is_index,
        created_at,
        modified_at,
        expires_at,
        mtime: file.mtime_ms,
        size: file.size,
        file_hash,
        content_hash,
        origin_session: meta.origin_session.clone(),
        tags,
        tags_text,
        topics,
        projects,
        links: doc.links,
        body: doc.body,
        folded_text,
        author,
        confirmations,
        verified_at,
    }
}

fn infer_project_from_path(rel_path: &str) -> Option<String> {
    let rest = rel_path.strip_prefix("projects/")?;
    let slug = rest.split('/').next()?.trim();
    if slug.is_empty() || slug.ends_with(".md") {
        return None;
    }
    Some(slug.to_ascii_lowercase())
}

fn push_ci_unique(out: &mut Vec<String>, val: &str) {
    if val.is_empty() {
        return;
    }
    let lower = val.to_ascii_lowercase();
    if !out.iter().any(|x| x == &lower) {
        out.push(lower);
    }
}

fn first_heading(body: &str) -> Option<String> {
    let mut in_fence = false;
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix('#') {
            let heading = rest.trim_start_matches('#').trim();
            if !heading.is_empty() {
                return Some(heading.to_string());
            }
        }
    }
    None
}

fn first_prose_line(body: &str, max_chars: usize) -> String {
    let mut in_fence = false;
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || trimmed.is_empty() || trimmed.starts_with('#') || trimmed == "---" || trimmed == "***" {
            continue;
        }
        return truncate_chars(trimmed, max_chars);
    }
    String::new()
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in s.chars().enumerate() {
        if idx >= max_chars {
            break;
        }
        out.push(ch);
    }
    out
}

pub(crate) fn fnv1a_128_hex(bytes: &[u8]) -> String {
    const OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut h = OFFSET;
    for &b in bytes {
        h ^= b as u128;
        h = h.wrapping_mul(PRIME);
    }
    format!("{h:032x}")
}

fn upsert_page(conn: &Connection, p: &ParsedPage) -> Result<()> {
    // Update in place to preserve salience, access_count and the access log.
    conn.execute(
        "INSERT INTO memory_pages (
           path, id, tier, title, description, kind, scope, agent, status, pinned, is_index,
           created_at, modified_at, expires_at, mtime, size, content_hash, origin_session,
           tags_text, body, folded_text, workspace, author, confirmations, remote_version, verified_at
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,'personal',?22,?23,0,?24)
         ON CONFLICT(path) DO UPDATE SET
           id = excluded.id,
           tier = excluded.tier,
           title = excluded.title,
           description = excluded.description,
           kind = excluded.kind,
           scope = excluded.scope,
           agent = excluded.agent,
           status = excluded.status,
           pinned = excluded.pinned,
           is_index = excluded.is_index,
           created_at = excluded.created_at,
           modified_at = excluded.modified_at,
           expires_at = excluded.expires_at,
           mtime = excluded.mtime,
           size = excluded.size,
           content_hash = excluded.content_hash,
           origin_session = excluded.origin_session,
           tags_text = excluded.tags_text,
           body = excluded.body,
           folded_text = excluded.folded_text,
           workspace = 'personal',
           author = excluded.author,
           confirmations = excluded.confirmations,
           verified_at = excluded.verified_at,
           embedding = CASE WHEN memory_pages.content_hash = excluded.content_hash THEN memory_pages.embedding ELSE NULL END,
           embedding_model = CASE WHEN memory_pages.content_hash = excluded.content_hash THEN memory_pages.embedding_model ELSE NULL END",
        params![
            p.rel_path,
            p.id,
            p.tier.as_str(),
            p.title,
            p.description,
            p.kind,
            p.scope,
            p.agent,
            p.status,
            i64::from(p.pinned),
            i64::from(p.is_index),
            p.created_at,
            p.modified_at,
            p.expires_at,
            p.mtime,
            p.size,
            p.content_hash,
            p.origin_session,
            p.tags_text,
            p.body,
            p.folded_text,
            p.author,
            i64::from(p.confirmations),
            p.verified_at,
        ],
    )?;
    conn.execute(
        "INSERT INTO memory_file_hashes (page_path, file_hash) VALUES (?1, ?2)
         ON CONFLICT(page_path) DO UPDATE SET file_hash = excluded.file_hash",
        params![p.rel_path, p.file_hash],
    )?;

    conn.execute("DELETE FROM memory_tags WHERE page_path = ?1", [&p.rel_path])?;
    for tag in &p.tags {
        conn.execute(
            "INSERT OR IGNORE INTO memory_tags (page_path, tag) VALUES (?1, ?2)",
            params![p.rel_path, tag],
        )?;
    }

    conn.execute("DELETE FROM memory_topics WHERE page_path = ?1", [&p.rel_path])?;
    for topic in &p.topics {
        conn.execute(
            "INSERT OR IGNORE INTO memory_topics (page_path, topic) VALUES (?1, ?2)",
            params![p.rel_path, topic],
        )?;
    }

    conn.execute("DELETE FROM memory_projects WHERE page_path = ?1", [&p.rel_path])?;
    for proj in &p.projects {
        conn.execute(
            "INSERT OR IGNORE INTO memory_projects (page_path, project_key) VALUES (?1, ?2)",
            params![p.rel_path, proj],
        )?;
    }

    conn.execute("DELETE FROM memory_links WHERE from_path = ?1", [&p.rel_path])?;
    for target in &p.links {
        conn.execute(
            "INSERT OR IGNORE INTO memory_links (from_path, to_target, to_path) VALUES (?1, ?2, NULL)",
            params![p.rel_path, target],
        )?;
    }
    Ok(())
}

fn resolve_all_links(conn: &Connection) -> Result<()> {
    let mut paths = HashSet::new();
    let mut stems: HashMap<String, Vec<String>> = HashMap::new();
    {
        let mut st = conn.prepare("SELECT path FROM memory_pages")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        for row in rows {
            let p = row?;
            if let Some(stem) = Path::new(&p).file_stem().and_then(|s| s.to_str()) {
                stems.entry(stem.to_ascii_lowercase()).or_default().push(p.clone());
            }
            paths.insert(p);
        }
    }

    let links: Vec<(String, String)> = {
        let mut st = conn.prepare("SELECT from_path, to_target FROM memory_links")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    let mut upd = conn.prepare("UPDATE memory_links SET to_path = ?3 WHERE from_path = ?1 AND to_target = ?2")?;
    for (from_path, target) in links {
        let resolved = resolve_link_target(&from_path, &target, &paths, &stems);
        upd.execute(params![from_path, target, resolved])?;
    }
    Ok(())
}

fn resolve_link_target(
    from_path: &str,
    raw_target: &str,
    all_paths: &HashSet<String>,
    stems: &HashMap<String, Vec<String>>,
) -> Option<String> {
    let norm = raw_target.trim().replace('\\', "/");
    let clean = norm.strip_prefix("./").unwrap_or(&norm);
    if clean.is_empty() {
        return None;
    }

    // 1. Exact relative path from memory root.
    if all_paths.contains(clean) {
        return Some(clean.to_string());
    }
    // 2. Relative to `from_path`'s parent directory.
    if let Some(parent) = Path::new(from_path).parent().filter(|p| !p.as_os_str().is_empty())
        && let Some(joined) = normalize_rel_join(parent, clean)
    {
        if all_paths.contains(&joined) {
            return Some(joined);
        }
        let with_md = format!("{joined}.md");
        if all_paths.contains(&with_md) {
            return Some(with_md);
        }
    }
    // 3. Relative path from memory root + `.md`.
    let with_md = format!("{clean}.md");
    if all_paths.contains(&with_md) {
        return Some(with_md);
    }
    // 4. Unique stem match.
    let stripped = clean.strip_suffix(".md").unwrap_or(clean);
    if !stripped.contains('/') {
        let key = stripped.to_ascii_lowercase();
        if let Some(matches) = stems.get(&key)
            && matches.len() == 1
        {
            return Some(matches[0].clone());
        }
    }
    None
}

fn normalize_rel_join(parent: &Path, target: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for comp in parent.join(target).components() {
        match comp {
            Component::Normal(s) => parts.push(s.to_str()?.to_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if parts.is_empty() { None } else { Some(parts.join("/")) }
}

fn sync_embeddings(store: &Store, embed_cfg: &embed::EmbedConfig) -> Result<usize> {
    let model = embed_cfg.model.trim();
    let pending: Vec<(String, String)> = {
        let mut st = store.conn.prepare(
            "SELECT path, title, description, tags_text, body FROM memory_pages
             WHERE workspace = 'personal'
               AND (embedding IS NULL OR embedding_model IS NULL OR embedding_model != ?1)
             ORDER BY (status != 'active'), path",
        )?;
        let rows = st.query_map([model], |r| {
            let path: String = r.get(0)?;
            let title: String = r.get(1)?;
            let desc: String = r.get(2)?;
            let tags: String = r.get(3)?;
            let body: String = r.get(4)?;
            let text = truncate_chars(&format!("{title}\n{desc}\n{tags}\n{body}"), EMBED_MAX_CHARS);
            Ok((path, text))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    let mut embedded = 0usize;
    for chunk in pending.chunks(EMBED_BATCH_SIZE) {
        let texts: Vec<&str> = chunk.iter().map(|(_, t)| t.as_str()).collect();
        let Ok(vecs) = embed::embed_batch(embed_cfg, &texts) else {
            // Silently skip embeddings if endpoint is unreachable or errors.
            break;
        };
        let tx = store.immediate_tx()?;
        for ((path, _), vec) in chunk.iter().zip(vecs.iter()) {
            let blob = embed::encode_f32(vec);
            tx.execute(
                "UPDATE memory_pages SET embedding = ?2, embedding_model = ?3 WHERE path = ?1",
                params![path, blob, model],
            )?;
            embedded += 1;
        }
        tx.commit()?;
    }
    Ok(embedded)
}

/// Computes the memory retention multiplier in `[0.05, 2.0]` (or `[0.5, 2.0]` for exempt notes).
pub fn retention_score(
    pinned: bool,
    kind: &str,
    salience: f64,
    ref_ts_ms: i64,
    now_ms: i64,
    half_life_days: f64,
    access_ts: &[i64],
) -> f64 {
    if pinned || kind.eq_ignore_ascii_case("rule") || kind.eq_ignore_ascii_case("procedure") {
        return salience.clamp(0.5, 2.0);
    }
    let lambda = std::f64::consts::LN_2 / half_life_days.max(1.0);
    let age_days = ((now_ms - ref_ts_ms).max(0) as f64) / 86_400_000.0;
    let boost = access_ts
        .iter()
        .map(|&ts| {
            let dt_days = ((now_ms - ts).max(0) as f64) / 86_400_000.0;
            0.15 / (1.0 + dt_days / 14.0)
        })
        .sum::<f64>()
        .min(1.0);
    (salience * (-lambda * age_days).exp() + boost).clamp(0.05, 2.0)
}

/// Searches indexed memory pages using safe FTS5 BM25, optional embedding blending,
/// project-scope weighting, retention decay, 1-hop link expansion, and remote workspace RRF merge.
pub fn query(store: &Store, paths: &Paths, cfg: &Config, opts: &QueryOpts) -> Result<Vec<QueryHit>> {
    Ok(query_noted(store, paths, cfg, opts)?.0)
}

/// `query`, and a line for each team whose server was not asked or did not answer.
pub fn query_noted(store: &Store, paths: &Paths, cfg: &Config, opts: &QueryOpts) -> Result<(Vec<QueryHit>, Vec<String>)> {
    let limit = if opts.limit == 0 { 10 } else { opts.limit };
    let now = now_ms();
    let proj_scope = opts.cwd.as_deref().map(|c| resolve_project(c, &paths.home));

    let tokens = query_tokens(&opts.query);
    if tokens.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }

    let active_ws = effective_active_workspace(opts);
    let auto_remote_names =
        resolve_auto_remote_names_with(cfg, proj_scope.as_ref(), active_ws.as_deref());
    let fts_limit = (limit * 8).max(64) as i64;
    let fts_and = build_fts_query(&tokens, " AND ");
    let fts_or = build_fts_query(&tokens, " OR ");

    struct Candidate {
        page: PageRow,
        bm25_raw: f64,
        bm25_norm: f64,
        cosine_pos: f64,
        scope_mult: f64,
        retention: f64,
        snippet: String,
    }

    let load_and_filter = |fts_expr: &str| -> Result<(Vec<Candidate>, Vec<Candidate>)> {
        let rows = run_fts_candidates(&store.conn, fts_expr, fts_limit)?;
        let mut normal = Vec::new();
        let mut index_only = Vec::new();
        for (page, rank, snip) in rows {
            let Some((scope_mult, retention)) = evaluate_page_eligibility(
                &store.conn,
                &page,
                proj_scope.as_ref(),
                &auto_remote_names,
                opts,
                cfg,
                now,
            )? else {
                continue;
            };
            let cand = Candidate {
                bm25_raw: (-rank).max(1e-9),
                bm25_norm: 0.0,
                cosine_pos: 0.0,
                scope_mult,
                retention,
                snippet: clean_snippet(&snip, &page),
                page,
            };
            if cand.page.is_index {
                index_only.push(cand);
            } else {
                normal.push(cand);
            }
        }
        Ok((normal, index_only))
    };

    let (mut primary, mut index_hits) = load_and_filter(&fts_and)?;
    if primary.is_empty() && tokens.len() > 1 {
        let (or_primary, or_index) = load_and_filter(&fts_or)?;
        if !or_primary.is_empty() {
            primary = or_primary;
        }
        if index_hits.is_empty() {
            index_hits = or_index;
        }
    }

    normalize_bm25(&mut primary, |c| c.bm25_raw, |c, v| c.bm25_norm = v);
    normalize_bm25(&mut index_hits, |c| c.bm25_raw, |c, v| c.bm25_norm = v);

    // Optional hybrid semantic embedding blend.
    let mut use_hybrid = false;
    let embed_cfg = cfg.memory.embeddings.to_embed_config();
    if opts.use_embeddings
        && embed_cfg.enabled()
        && let Ok(qvec) = embed::embed_one(&embed_cfg, &privacy::Scrubber::new(&cfg.memory.redact_patterns).redact(&opts.query).0)
    {
        let model = embed_cfg.model.trim();
        let embedded_rows = load_embedded_pages(&store.conn, model)?;
        if !embedded_rows.is_empty() {
            use_hybrid = true;
            let mut by_path: HashMap<String, usize> = primary
                .iter()
                .enumerate()
                .map(|(i, c)| (c.page.path.clone(), i))
                .collect();
            let mut idx_by_path: HashMap<String, usize> = index_hits
                .iter()
                .enumerate()
                .map(|(i, c)| (c.page.path.clone(), i))
                .collect();

            for (page, vec) in embedded_rows {
                let cos = embed::cosine(&qvec, &vec) as f64;
                let cos_pos = cos.max(0.0);
                if let Some(&i) = by_path.get(&page.path) {
                    primary[i].cosine_pos = cos_pos;
                    continue;
                }
                if let Some(&i) = idx_by_path.get(&page.path) {
                    index_hits[i].cosine_pos = cos_pos;
                    continue;
                }
                if cos < MIN_SEMANTIC_COSINE {
                    continue;
                }
                let Some((scope_mult, retention)) = evaluate_page_eligibility(
                    &store.conn,
                    &page,
                    proj_scope.as_ref(),
                    &auto_remote_names,
                    opts,
                    cfg,
                    now,
                )? else {
                    continue;
                };
                let cand = Candidate {
                    bm25_raw: 0.0,
                    bm25_norm: 0.0,
                    cosine_pos: cos_pos,
                    scope_mult,
                    retention,
                    snippet: default_snippet(&page),
                    page,
                };
                if cand.page.is_index {
                    idx_by_path.insert(cand.page.path.clone(), index_hits.len());
                    index_hits.push(cand);
                } else {
                    by_path.insert(cand.page.path.clone(), primary.len());
                    primary.push(cand);
                }
            }
        }
    }

    let chosen = if !primary.is_empty() { primary } else { index_hits };

    let mut scored: Vec<(QueryHit, i64)> = chosen
        .into_iter()
        .map(|c| {
            let text_score = if use_hybrid {
                0.45 * c.cosine_pos + 0.55 * c.bm25_norm
            } else {
                c.bm25_norm
            };
            let score = text_score * c.scope_mult * c.retention;
            let mod_at = c.page.modified_at;
            (page_to_hit(c.page, score, c.retention, c.snippet, None, Vec::new()), mod_at)
        })
        .collect();

    scored.sort_by(|a, b| {
        b.0.score
            .total_cmp(&a.0.score)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.0.path.cmp(&b.0.path))
    });

    // 1-hop link expansion from top 5 primary hits (outgoing + incoming links).
    let primary_paths: HashSet<String> = scored.iter().map(|(h, _)| h.path.clone()).collect();
    let mut hop_best: HashMap<String, (QueryHit, i64)> = HashMap::new();

    for (parent, _) in scored.iter().take(ONE_HOP_PARENT_LIMIT) {
        let neighbors = load_neighbor_paths(&store.conn, &parent.path)?;
        for nb_path in neighbors {
            if primary_paths.contains(&nb_path) {
                continue;
            }
            let Some(page) = load_page_by_path(&store.conn, &nb_path)? else {
                continue;
            };
            if page.is_index {
                continue;
            }
            let Some((scope_mult, retention)) = evaluate_page_eligibility(
                &store.conn,
                &page,
                proj_scope.as_ref(),
                &auto_remote_names,
                opts,
                cfg,
                now,
            )? else {
                continue;
            };
            let hop_score = ONE_HOP_DISCOUNT * parent.score * scope_mult * retention;
            let replace = hop_best
                .get(&nb_path)
                .is_none_or(|(prev, _)| hop_score > prev.score);
            if replace {
                let mod_at = page.modified_at;
                let snippet = default_snippet(&page);
                let hit = page_to_hit(
                    page,
                    hop_score,
                    retention,
                    snippet,
                    Some(parent.title.clone()),
                    Vec::new(),
                );
                hop_best.insert(nb_path, (hit, mod_at));
            }
        }
    }

    scored.extend(hop_best.into_values());
    scored.sort_by(|a, b| {
        b.0.score
            .total_cmp(&a.0.score)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.0.path.cmp(&b.0.path))
    });

    let mut local_hits: Vec<QueryHit> = scored.into_iter().map(|(h, _)| h).collect();
    for hit in local_hits.iter_mut().take(limit) {
        hit.links = load_outgoing_links(&store.conn, &hit.path)?;
    }

    // Live remote workspace search (best-effort, silently falls back to cached SQLite rows).
    let (remote_lists, notes) = fetch_remote_query_lists(store, paths, cfg, proj_scope.as_ref(), opts, limit);
    let hits = if remote_lists.is_empty() {
        local_hits.truncate(limit);
        local_hits
    } else {
        let mut merged = rrf_merge_hits(local_hits, remote_lists, limit);
        for hit in &mut merged {
            if hit.links.is_empty() && hit.workspace == "personal" {
                hit.links = load_outgoing_links(&store.conn, &hit.path)?;
            }
        }
        merged
    };

    if opts.log_access && !hits.is_empty() {
        let signal = |hit: &QueryHit| if hit.linked_from.is_some() { "link_hop" } else { "query_hit" };
        log_use(store, hits.iter().take(ACCESS_LOG_HIT_LIMIT).map(|hit| (hit.path.as_str(), signal(hit))), now);
    }

    Ok((hits, notes))
}

/// Counts the use of notes, which slows their aging. A busy or read-only database must not fail a read.
fn log_use<'a>(store: &Store, used: impl Iterator<Item = (&'a str, &'a str)>, now: i64) {
    let _ = (|| -> Result<()> {
        let tx = store.immediate_tx()?;
        for (path, signal) in used {
            if tx.execute("UPDATE memory_pages SET access_count = access_count + 1 WHERE path = ?1", [path])? > 0 {
                tx.execute(
                    "INSERT INTO memory_access_log (page_path, ts, signal) VALUES (?1, ?2, ?3)",
                    params![path, now, signal],
                )?;
            }
        }
        Ok(tx.commit()?)
    })();
}

fn env_active_workspace() -> Option<String> {
    std::env::var("FRAG_WORKSPACE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("personal"))
}

fn effective_active_workspace(opts: &QueryOpts) -> Option<String> {
    match opts.active_workspace.as_deref().map(str::trim) {
        Some(w) if !w.is_empty() => (!w.eq_ignore_ascii_case("personal")).then(|| w.to_string()),
        _ => env_active_workspace(),
    }
}

fn resolve_auto_remote_names_with(
    cfg: &Config,
    proj_scope: Option<&ProjectScope>,
    env_ws: Option<&str>,
) -> HashSet<String> {
    if let Some(active) = env_ws
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("personal"))
    {
        return HashSet::from([active.to_ascii_lowercase()]);
    }
    let mut names = HashSet::new();
    let keys: Vec<String> = proj_scope.map(|p| p.keys.clone()).unwrap_or_default();
    for ws in cfg.workspaces_for_project(&keys) {
        names.insert(ws.name.to_ascii_lowercase());
    }
    names
}

fn select_auto_remote_targets<'a>(
    cfg: &'a Config,
    proj_scope: Option<&ProjectScope>,
    env_ws: Option<&str>,
) -> Vec<&'a crate::config::RemoteWorkspaceCfg> {
    if let Some(active) = env_ws
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("personal"))
    {
        return cfg
            .workspaces
            .remote
            .iter()
            .filter(|w| w.name.eq_ignore_ascii_case(active))
            .collect();
    }
    let keys = proj_scope.map(|p| p.keys.as_slice()).unwrap_or(&[]);
    cfg.workspaces_for_project(keys)
}

fn fetch_remote_query_lists(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    proj_scope: Option<&ProjectScope>,
    opts: &QueryOpts,
    limit: usize,
) -> (Vec<Vec<QueryHit>>, Vec<String>) {
    let ws_req = opts.workspace.trim();
    if ws_req.eq_ignore_ascii_case("personal") || cfg.workspaces.remote.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let own = cfg.workspaces_for_project(proj_scope.map_or(&[], |p| p.keys.as_slice()));
    let is_own = |ws: &crate::config::RemoteWorkspaceCfg| own.iter().any(|own| own.name == ws.name);

    let active_ws = effective_active_workspace(opts);
    let targets: Vec<&crate::config::RemoteWorkspaceCfg> = match ws_req.to_ascii_lowercase().as_str() {
        // The words go to another team only when it is named.
        "all" => own.clone(),
        "auto" | "" => select_auto_remote_targets(cfg, proj_scope, active_ws.as_deref()),
        specific => cfg
            .workspaces
            .remote
            .iter()
            .filter(|w| w.name.eq_ignore_ascii_case(specific))
            .collect(),
    };

    let mut notes = Vec::new();
    if ws_req.eq_ignore_ascii_case("all") {
        let others: Vec<&str> = cfg.workspaces.remote.iter().filter(|ws| !is_own(ws)).map(|ws| ws.name.as_str()).collect();
        if !others.is_empty() {
            notes.push(format!("(not asked, only their last sync: {}; a team that is not this folder's is asked when `workspace` names it)", others.join(", ")));
        }
    }
    let mut lists = Vec::new();

    for ws in targets {
        let Ok(Some(binding)) = Binding::find(paths, &ws.name) else {
            continue;
        };
        let pass = |words: &str| TeamWords::pass(store, paths, cfg, &binding, opts.cwd.as_deref().ok_or("its folder is not known")?, words, now_ms());
        let (words, topic) = match pass(&opts.query).and_then(|words| Ok((words, opts.topic.as_deref().map(pass).transpose()?))) {
            Ok(passed) => passed,
            Err(why) => {
                notes.push(workspace::from_last_sync(paths, &ws.name, &format!("was not asked, as {why}")));
                continue;
            }
        };
        // The name of a folder says something too.
        let project = proj_scope.map(|p| p.slug.as_str()).filter(|s| *s != "global" && is_own(ws));
        let Ok(raw_hits) = workspace::search_workspace(&binding, &words, topic.as_ref(), project, limit) else {
            notes.push(workspace::from_last_sync(paths, &ws.name, workspace::NO_ANSWER));
            continue;
        };

        let mut converted = Vec::new();
        for rh in raw_hits {
            if let Some(req_kind) = opts.kind.as_deref().map(str::trim).filter(|k| !k.is_empty())
                && !rh.kind.eq_ignore_ascii_case(req_kind)
            {
                continue;
            }
            let snippet = if rh.snippet.trim().is_empty() {
                rh.description.clone()
            } else {
                rh.snippet.clone()
            };
            converted.push(QueryHit {
                path: format!("remote/{}/{}", rh.workspace_id, rh.id),
                id: rh.id,
                tier: MemoryTier::Curated,
                title: rh.title,
                description: rh.description,
                kind: rh.kind.clone(),
                scope: format!("ws:{}", rh.workspace_id),
                agent: "any".to_string(),
                workspace: rh.workspace_id,
                author: rh.author,
                confirmations: rh.confirmations,
                pinned: rh.verified_at.is_some() || rh.kind.eq_ignore_ascii_case("rule"),
                status: "active".to_string(),
                score: rh.score,
                retention: 1.0,
                snippet,
                linked_from: None,
                links: Vec::new(),
            });
        }
        if !converted.is_empty() {
            lists.push(converted);
        }
    }

    (lists, notes)
}

fn rrf_merge_hits(
    local_hits: Vec<QueryHit>,
    remote_lists: Vec<Vec<QueryHit>>,
    limit: usize,
) -> Vec<QueryHit> {
    const RRF_K: f64 = 60.0;
    const RRF_SCALE: f64 = 61.0;

    let mut by_key: HashMap<(String, String), (QueryHit, f64)> = HashMap::new();
    let hit_key = |h: &QueryHit| -> (String, String) {
        if h.workspace == "personal" {
            ("personal".to_string(), h.path.clone())
        } else {
            (h.workspace.to_ascii_lowercase(), h.id.clone())
        }
    };

    for (rank, hit) in local_hits.into_iter().enumerate() {
        let contrib = RRF_SCALE / (RRF_K + (rank as f64) + 1.0);
        let key = hit_key(&hit);
        by_key
            .entry(key)
            .and_modify(|(_, sc)| *sc += contrib)
            .or_insert((hit, contrib));
    }

    for list in remote_lists {
        for (rank, hit) in list.into_iter().enumerate() {
            let contrib = RRF_SCALE / (RRF_K + (rank as f64) + 1.0);
            let key = hit_key(&hit);
            match by_key.get_mut(&key) {
                Some((existing, sc)) => {
                    *sc += contrib;
                    // Prefer fresh remote snippet/author/confirmations while keeping local links.
                    let saved_links = std::mem::take(&mut existing.links);
                    let saved_hop = existing.linked_from.take();
                    *existing = hit;
                    existing.links = saved_links;
                    existing.linked_from = saved_hop;
                }
                None => {
                    by_key.insert(key, (hit, contrib));
                }
            }
        }
    }

    let mut out: Vec<QueryHit> = by_key
        .into_values()
        .map(|(mut hit, score)| {
            hit.score = score;
            hit
        })
        .collect();

    out.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| {
                b.kind
                    .eq_ignore_ascii_case("rule")
                    .cmp(&a.kind.eq_ignore_ascii_case("rule"))
            })
            .then_with(|| b.confirmations.cmp(&a.confirmations))
            .then_with(|| a.path.cmp(&b.path))
    });
    out.truncate(limit);
    out
}

fn query_tokens(raw: &str) -> Vec<String> {
    let folded = frontmatter::fold_text(raw);
    folded
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn build_fts_query(tokens: &[String], joiner: &str) -> String {
    tokens
        .iter()
        .map(|tok| {
            let escaped = tok.replace('"', "\"\"");
            if tok.chars().count() >= 3 {
                format!("\"{escaped}\"*")
            } else {
                format!("\"{escaped}\"")
            }
        })
        .collect::<Vec<_>>()
        .join(joiner)
}

fn normalize_bm25<T>(items: &mut [T], get_raw: impl Fn(&T) -> f64, set_norm: impl Fn(&mut T, f64)) {
    let max_raw = items.iter().map(&get_raw).fold(0.0_f64, f64::max);
    for item in items {
        let raw = get_raw(item);
        let norm = if max_raw > 0.0 {
            (raw / max_raw).clamp(0.01, 1.0)
        } else {
            1.0
        };
        set_norm(item, norm);
    }
}

fn run_fts_candidates(conn: &Connection, fts_expr: &str, limit: i64) -> Result<Vec<(PageRow, f64, String)>> {
    let mut st = conn.prepare(
        "SELECT p.path, p.id, p.tier, p.title, p.description, p.kind, p.scope, p.agent,
                p.status, p.pinned, p.is_index, p.salience, p.modified_at, p.expires_at,
                p.origin_session, p.body, p.workspace, p.author, p.confirmations, p.verified_at,
                bm25(memory_fts, 4.0, 2.0, 2.5, 1.0) AS rank,
                snippet(memory_fts, 3, '[', ']', '...', 24) AS snip
         FROM memory_fts
         JOIN memory_pages p ON p.rowid = memory_fts.rowid
         WHERE memory_fts MATCH ?1
         ORDER BY rank ASC
         LIMIT ?2",
    )?;
    let rows = st.query_map(params![fts_expr, limit], |r| {
        let page = page_from_row(r)?;
        let rank: f64 = r.get(20)?;
        let snip: String = r.get::<_, Option<String>>(21)?.unwrap_or_default();
        Ok((page, rank, snip))
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn load_embedded_pages(conn: &Connection, model: &str) -> Result<Vec<(PageRow, Vec<f32>)>> {
    let mut st = conn.prepare(
        "SELECT path, id, tier, title, description, kind, scope, agent,
                status, pinned, is_index, salience, modified_at, expires_at,
                origin_session, body, workspace, author, confirmations, verified_at, embedding
         FROM memory_pages
         WHERE embedding IS NOT NULL AND embedding_model = ?1",
    )?;
    let rows = st.query_map([model], |r| {
        let page = page_from_row(r)?;
        let blob: Vec<u8> = r.get(20)?;
        Ok((page, blob))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (page, blob) = row?;
        if let Some(vec) = embed::decode_f32(&blob) {
            out.push((page, vec));
        }
    }
    Ok(out)
}

fn page_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<PageRow> {
    Ok(PageRow {
        path: r.get(0)?,
        id: r.get(1)?,
        tier: MemoryTier::parse(&r.get::<_, String>(2)?).unwrap_or(MemoryTier::Curated),
        title: r.get(3)?,
        description: r.get(4)?,
        kind: r.get(5)?,
        scope: r.get(6)?,
        agent: r.get(7)?,
        status: r.get(8)?,
        pinned: r.get::<_, i64>(9)? != 0,
        is_index: r.get::<_, i64>(10)? != 0,
        salience: r.get(11)?,
        modified_at: r.get(12)?,
        expires_at: r.get(13)?,
        origin_session: r.get(14)?,
        body: r.get(15)?,
        workspace: r.get(16)?,
        author: r.get(17)?,
        confirmations: r.get::<_, i64>(18)? as i32,
        verified_at: r.get(19)?,
    })
}

fn workspace_matches_filter(
    req_ws: &str,
    page_ws: &str,
    auto_remote_names: &HashSet<String>,
) -> bool {
    let trimmed = req_ws.trim();
    if trimmed.eq_ignore_ascii_case("personal") || trimmed.is_empty() {
        return page_ws == "personal";
    }
    if trimmed.eq_ignore_ascii_case("all") {
        return true;
    }
    if trimmed.eq_ignore_ascii_case("auto") {
        return page_ws == "personal" || auto_remote_names.contains(&page_ws.to_ascii_lowercase());
    }
    page_ws.eq_ignore_ascii_case(trimmed)
}

fn evaluate_page_eligibility(
    conn: &Connection,
    page: &PageRow,
    proj_scope: Option<&ProjectScope>,
    auto_remote_names: &HashSet<String>,
    opts: &QueryOpts,
    cfg: &Config,
    now: i64,
) -> Result<Option<(f64, f64)>> {
    // Workspace filter
    if !workspace_matches_filter(&opts.workspace, &page.workspace, auto_remote_names) {
        return Ok(None);
    }

    // Status filter
    match page.status.as_str() {
        "superseded" | "pending_review" if !opts.include_stale && !opts.include_archive => {
            return Ok(None);
        }
        "archived" if !opts.include_archive => return Ok(None),
        _ => {}
    }

    // Expiry filter
    if !opts.include_stale && page.expires_at.is_some_and(|exp| exp <= now) {
        return Ok(None);
    }

    // Agent filter
    if let Some(req_agent) = opts.agent
        && page.agent != "any"
        && !page.agent.eq_ignore_ascii_case(req_agent.as_str())
    {
        return Ok(None);
    }

    // Kind filter
    if let Some(req_kind) = opts.kind.as_deref().map(str::trim).filter(|k| !k.is_empty())
        && !page.kind.eq_ignore_ascii_case(req_kind)
    {
        return Ok(None);
    }

    // Topic filter
    if let Some(req_topic) = opts.topic.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
        let topics = load_page_topics(conn, &page.path)?;
        if !topics.iter().any(|t| t.eq_ignore_ascii_case(req_topic)) {
            return Ok(None);
        }
    }

    // Scope filter & multiplier
    let page_projects = load_page_projects(conn, &page.path)?;
    let scope_mult = if page.workspace == "personal" {
        let Some(mult) = compute_scope_mult(&opts.scope, page, &page_projects, proj_scope, opts.exclude_other_projects) else {
            return Ok(None);
        };
        mult
    } else {
        if opts.scope.trim().eq_ignore_ascii_case("global")
            && opts.workspace.trim().eq_ignore_ascii_case("auto")
            && !page_projects.is_empty()
        {
            return Ok(None);
        }
        if proj_scope.is_some_and(|ps| page_matches_project(page, &page_projects, ps)) {
            1.4
        } else {
            1.15
        }
    };

    // Retention & cold threshold
    let retention = if page.workspace == "personal" {
        let ret = compute_page_retention(conn, page, cfg, now)?;
        let exempt = page.pinned
            || page.kind.eq_ignore_ascii_case("rule")
            || page.kind.eq_ignore_ascii_case("procedure");
        if !opts.include_stale && !exempt && ret < cfg.memory.cold_threshold {
            return Ok(None);
        }
        ret
    } else {
        let base = compute_page_retention(conn, page, cfg, now)?;
        let conf_boost = (1.0 + 0.05 * f64::from((page.confirmations - 1).max(0))).min(1.5);
        let exempt = page.pinned
            || page.verified_at.is_some()
            || page.kind.eq_ignore_ascii_case("rule")
            || page.kind.eq_ignore_ascii_case("procedure");
        if exempt {
            base.max(1.0) * conf_boost
        } else {
            if !opts.include_stale && base < cfg.memory.cold_threshold {
                return Ok(None);
            }
            base * conf_boost
        }
    };

    Ok(Some((scope_mult, retention)))
}

fn load_page_topics(conn: &Connection, path: &str) -> Result<Vec<String>> {
    let mut st = conn.prepare_cached(
        "SELECT topic FROM memory_topics WHERE page_path = ?1 ORDER BY topic",
    )?;
    let rows = st.query_map([path], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn compute_scope_mult(
    req_scope: &str,
    page: &PageRow,
    page_projects: &[String],
    proj_scope: Option<&ProjectScope>,
    exclude_other_projects: bool,
) -> Option<f64> {
    let is_global = page.scope == "global" && page_projects.is_empty();
    let matches_project = proj_scope.is_some_and(|ps| {
        page_matches_project(page, page_projects, ps)
            || ps.under_work && !exclude_other_projects && page.scope.eq_ignore_ascii_case("project:work")
    });

    match req_scope.trim().to_ascii_lowercase().as_str() {
        "global" => is_global.then_some(1.0),
        "project" => {
            if proj_scope.is_some() {
                matches_project.then_some(1.6)
            } else {
                (!is_global).then_some(1.0)
            }
        }
        "all" => {
            if matches_project {
                Some(1.2)
            } else {
                Some(1.0)
            }
        }
        _ => {
            // "auto" (default)
            if proj_scope.is_none() {
                Some(1.0)
            } else if matches_project {
                Some(1.6)
            } else if is_global {
                Some(1.0)
            } else if exclude_other_projects {
                None
            } else {
                Some(0.35)
            }
        }
    }
}

fn page_matches_project(page: &PageRow, page_projects: &[String], ps: &ProjectScope) -> bool {
    if let Some(scope_proj) = page.scope.strip_prefix("project:")
        && ps.keys.iter().any(|k| k.eq_ignore_ascii_case(scope_proj))
    {
        return true;
    }
    page_projects
        .iter()
        .any(|pp| ps.keys.iter().any(|k| k.eq_ignore_ascii_case(pp)))
}

fn compute_page_retention(conn: &Connection, page: &PageRow, cfg: &Config, now: i64) -> Result<f64> {
    let access_ts = load_recent_access_ts(conn, &page.path)?;
    let eff_half_life = match page.tier {
        MemoryTier::Curated => cfg.memory.half_life_days * 2.0,
        MemoryTier::Episode => cfg.memory.half_life_days,
    };
    Ok(retention_score(
        page.pinned,
        &page.kind,
        page.salience,
        page.modified_at,
        now,
        eff_half_life,
        &access_ts,
    ))
}

fn load_recent_access_ts(conn: &Connection, path: &str) -> Result<Vec<i64>> {
    let mut st = conn.prepare_cached(
        "SELECT ts FROM memory_access_log WHERE page_path = ?1 ORDER BY ts DESC LIMIT 32",
    )?;
    let rows = st.query_map([path], |r| r.get::<_, i64>(0))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn load_page_projects(conn: &Connection, path: &str) -> Result<Vec<String>> {
    let mut st = conn.prepare_cached(
        "SELECT project_key FROM memory_projects WHERE page_path = ?1 ORDER BY project_key",
    )?;
    let rows = st.query_map([path], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn load_page_tags(conn: &Connection, path: &str) -> Result<Vec<String>> {
    let mut st = conn.prepare_cached(
        "SELECT tag FROM memory_tags WHERE page_path = ?1 ORDER BY tag",
    )?;
    let rows = st.query_map([path], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn load_outgoing_links(conn: &Connection, path: &str) -> Result<Vec<String>> {
    let mut st = conn.prepare_cached(
        "SELECT COALESCE(to_path, to_target) FROM memory_links WHERE from_path = ?1 ORDER BY to_target",
    )?;
    let rows = st.query_map([path], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn load_backlinks(conn: &Connection, path: &str) -> Result<Vec<String>> {
    let mut st = conn.prepare_cached(
        "SELECT from_path FROM memory_links WHERE to_path = ?1 ORDER BY from_path",
    )?;
    let rows = st.query_map([path], |r| r.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn load_neighbor_paths(conn: &Connection, path: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    {
        let mut st = conn.prepare_cached(
            "SELECT to_path FROM memory_links WHERE from_path = ?1 AND to_path IS NOT NULL",
        )?;
        for row in st.query_map([path], |r| r.get::<_, String>(0))? {
            let p = row?;
            if p != path && seen.insert(p.clone()) {
                out.push(p);
            }
        }
    }
    {
        let mut st = conn.prepare_cached(
            "SELECT from_path FROM memory_links WHERE to_path = ?1",
        )?;
        for row in st.query_map([path], |r| r.get::<_, String>(0))? {
            let p = row?;
            if p != path && seen.insert(p.clone()) {
                out.push(p);
            }
        }
    }
    Ok(out)
}

fn load_page_by_path(conn: &Connection, path: &str) -> Result<Option<PageRow>> {
    Ok(conn
        .query_row(
            "SELECT path, id, tier, title, description, kind, scope, agent,
                    status, pinned, is_index, salience, modified_at, expires_at,
                    origin_session, body, workspace, author, confirmations, verified_at
             FROM memory_pages WHERE path = ?1",
            [path],
            page_from_row,
        )
        .optional()?)
}

fn clean_snippet(snip: &str, page: &PageRow) -> String {
    let collapsed = snip.split_whitespace().collect::<Vec<_>>().join(" ");
    if !collapsed.is_empty() {
        collapsed
    } else {
        default_snippet(page)
    }
}

fn default_snippet(page: &PageRow) -> String {
    if !page.description.is_empty() {
        page.description.clone()
    } else {
        first_prose_line(&page.body, 180)
    }
}

fn page_to_hit(
    page: PageRow,
    score: f64,
    retention: f64,
    snippet: String,
    linked_from: Option<String>,
    links: Vec<String>,
) -> QueryHit {
    QueryHit {
        path: page.path,
        id: page.id,
        tier: page.tier,
        title: page.title,
        description: page.description,
        kind: page.kind,
        scope: page.scope,
        agent: page.agent,
        workspace: page.workspace,
        author: page.author,
        confirmations: page.confirmations,
        pinned: page.pinned,
        status: page.status,
        score,
        retention,
        snippet,
        linked_from,
        links,
    }
}

fn resolve_abs_path(paths: &Paths, cfg: &Config, tier: MemoryTier, rel_path: &str) -> PathBuf {
    match tier {
        MemoryTier::Curated => paths.memory_dir().join(rel_path),
        MemoryTier::Episode => {
            let sub = rel_path.strip_prefix("episodes/").unwrap_or(rel_path);
            paths.effective_episodes_dir(cfg).join(sub)
        }
    }
}

fn resolve_page_row(store: &Store, paths: &Paths, cfg: &Config, id_or_path: &str) -> Result<PageRow> {
    // The path of an indexed note is that note; everything below is for what people type.
    if let Some(p) = load_page_by_path(&store.conn, id_or_path)? {
        return Ok(p);
    }
    let raw = id_or_path.trim();
    if raw.is_empty() {
        bail!("memory note identifier is empty");
    }

    // Check absolute path inside curated or episode dirs first.
    let candidate_path = Path::new(raw);
    if candidate_path.is_absolute() {
        if let Ok(rel) = candidate_path.strip_prefix(paths.memory_dir()) {
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            if let Some(p) = load_page_by_path(&store.conn, &rel_str)? {
                return Ok(p);
            }
        }
        if let Ok(rel) = candidate_path.strip_prefix(paths.effective_episodes_dir(cfg)) {
            let rel_str = format!("episodes/{}", rel.to_string_lossy().replace('\\', "/"));
            if let Some(p) = load_page_by_path(&store.conn, &rel_str)? {
                return Ok(p);
            }
        }
    }

    let norm = raw.replace('\\', "/");
    let no_dot = norm.strip_prefix("./").unwrap_or(&norm);
    let clean = no_dot.strip_prefix("memory/").unwrap_or(no_dot);

    // 1. Exact path match.
    for path in [no_dot, clean] {
        if let Some(p) = load_page_by_path(&store.conn, path)? {
            return Ok(p);
        }
    }

    // 2. Exact id match.
    let by_id: Option<PageRow> = store
        .conn
        .query_row(
            "SELECT path, id, tier, title, description, kind, scope, agent,
                    status, pinned, is_index, salience, modified_at, expires_at,
                    origin_session, body, workspace, author, confirmations, verified_at
             FROM memory_pages WHERE id = ?1 LIMIT 1",
            [clean],
            page_from_row,
        )
        .optional()?;
    if let Some(p) = by_id {
        return Ok(p);
    }

    // 3. Relative path + `.md`.
    if !clean.ends_with(".md")
        && let Some(p) = load_page_by_path(&store.conn, &format!("{clean}.md"))?
    {
        return Ok(p);
    }

    // 4. Unique file stem match.
    let target_stem = clean.strip_suffix(".md").unwrap_or(clean).to_ascii_lowercase();
    let mut st = store.conn.prepare("SELECT path FROM memory_pages")?;
    let mut matches: Vec<String> = Vec::new();
    for row in st.query_map([], |r| r.get::<_, String>(0))? {
        let p = row?;
        if Path::new(&p)
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case(&target_stem))
        {
            matches.push(p);
        }
    }
    match matches.len() {
        1 => load_page_by_path(&store.conn, &matches[0])?
            .with_context(|| format!("memory note not found: {id_or_path}")),
        0 => bail!("memory note not found: {id_or_path}"),
        _ => {
            matches.sort();
            bail!(
                "ambiguous memory note '{id_or_path}', matches: {}",
                matches.join(", ")
            )
        }
    }
}

/// Reads full note details by path, id, relative path, or unique stem.
pub fn read_note(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    id_or_path: &str,
    log_access: bool,
) -> Result<NoteDetail> {
    let page = resolve_page_row(store, paths, cfg, id_or_path)?;
    let now = now_ms();
    if log_access {
        log_use(store, std::iter::once((page.path.as_str(), "read")), now);
    }

    let retention = compute_page_retention(&store.conn, &page, cfg, now)?;
    let tags = load_page_tags(&store.conn, &page.path)?;
    let topics = load_page_topics(&store.conn, &page.path)?;
    let projects = load_page_projects(&store.conn, &page.path)?;
    let outgoing = load_outgoing_links(&store.conn, &page.path)?;
    let backlinks = load_backlinks(&store.conn, &page.path)?;
    let body = page.body.clone();
    let origin_session = page.origin_session.clone();
    let snippet = default_snippet(&page);
    let hit = page_to_hit(page, retention, retention, snippet, None, outgoing.clone());

    Ok(NoteDetail {
        hit,
        body,
        tags,
        topics,
        projects,
        outgoing,
        backlinks,
        origin_session,
    })
}

/// [`read_note`] with the words of the note's file in place of the redacted ones of the index: for publishing,
/// which looks for secrets itself and asks the user about them.
pub fn read_original(store: &Store, paths: &Paths, cfg: &Config, id_or_path: &str) -> Result<NoteDetail> {
    let mut note = read_note(store, paths, cfg, id_or_path, false)?;
    if note.hit.workspace != "personal" {
        return Ok(note);
    }
    let abs_path = resolve_abs_path(paths, cfg, note.hit.tier, &note.hit.path);
    let raw = fs::read_to_string(&abs_path).with_context(|| format!("reading {}", abs_path.display()))?;
    let file = DiscoveredFile { rel_path: note.hit.path.clone(), abs_path, tier: note.hit.tier, mtime_ms: 0, size: 0 };
    let page = parse_page(&file, frontmatter::parse(&raw), String::new());
    (note.hit.title, note.hit.description, note.body) = (page.title, page.description, page.body);
    (note.tags, note.topics) = (page.tags, page.topics);
    Ok(note)
}

/// Scrubs secrets, writes a new curated memory note atomically, handles safe superseding of
/// non-pinned targets, and re-syncs affected pages into SQLite.
pub fn write_note(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    req: &WriteNoteReq,
) -> Result<WriteNoteResult> {
    if req.title.trim().is_empty() {
        bail!("memory note title cannot be empty");
    }
    let kind_str = if req.kind.trim().is_empty() {
        "fact".to_string()
    } else {
        MemoryKind::parse(&req.kind)
            .with_context(|| format!("invalid memory kind '{}'", req.kind))?
            .as_str()
            .to_string()
    };

    let scrubber = privacy::Scrubber::new(&cfg.memory.redact_patterns);
    let (title, r1) = scrubber.redact(req.title.trim());
    let (body_scrubbed, r2) = scrubber.redact(&req.body);
    let (description, r3) = match req.description.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
        Some(d) => {
            let (clean, n) = scrubber.redact(d);
            (Some(clean), n)
        }
        None => (None, 0),
    };
    let redacted = r1 + r2 + r3;

    let (scope, projects, target_dir) = resolve_write_target(paths, &scrubber.redact(&req.scope).0, req.cwd.as_deref())?;
    let base_slug = slugify(&title);
    let memory_root = paths.memory_dir();
    // Only notes that are there are named in the new one, by their own ids.
    let replaced: Vec<PageRow> = req.supersedes.iter()
        .filter_map(|target| resolve_page_row(store, paths, cfg, target).ok())
        .filter(|page| page.workspace == "personal")
        .collect();
    let id = format!("mem_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    let now_iso = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);

    let mut clean_tags = Vec::new();
    for t in &req.tags {
        push_ci_unique(&mut clean_tags, &scrubber.redact(t.trim()).0);
    }
    let mut clean_topics = Vec::new();
    for t in &req.topics {
        push_ci_unique(&mut clean_topics, &scrubber.redact(t.trim()).0);
    }
    let agent = req
        .agent
        .as_deref()
        .map(str::trim)
        .filter(|a| !a.is_empty() && !a.eq_ignore_ascii_case("any"))
        .map(|a| scrubber.redact(a).0.to_ascii_lowercase());

    let meta = frontmatter::Meta {
        id: Some(id.clone()),
        name: Some(title),
        description,
        kind: Some(kind_str),
        scope: Some(scope),
        projects,
        tags: clean_tags,
        topics: clean_topics,
        agent,
        pinned: Some(req.pinned),
        status: Some(MemoryStatus::Active.as_str().to_string()),
        supersedes: replaced.iter().map(|page| page.id.clone()).collect(),
        origin_session: req.origin_session.clone(),
        created: Some(now_iso.clone()),
        modified: Some(now_iso.clone()),
        expires_at: None,
        ..Default::default()
    };

    let body_final = if body_scrubbed.is_empty() || body_scrubbed.ends_with('\n') {
        body_scrubbed
    } else {
        format!("{body_scrubbed}\n")
    };
    let rendered = frontmatter::render(&meta, &body_final);
    let rel_path = write_new_note(&memory_root, &crate::fs_safe::private_places(paths), &target_dir, &base_slug, rendered.as_bytes())?;

    let mut force_paths = HashSet::new();
    force_paths.insert(rel_path.clone());

    let mut superseded = Vec::new();
    for old_page in replaced {
        // Never silently supersede a pinned note.
        if old_page.pinned {
            continue;
        }
        if !resolve_abs_path(paths, cfg, old_page.tier, &old_page.path).is_file() {
            continue;
        }
        rewrite_note(paths, cfg, &old_page, &[("status", Some("superseded")), ("modified", Some(&now_iso))])?;
        force_paths.insert(old_page.path.clone());
        superseded.push(old_page.path);
    }

    sync_inner(
        store,
        paths,
        cfg,
        SyncMode {
            force_all: false,
            force_paths: &force_paths,
            with_embeddings: true,
            rebuild_fts: false,
        },
    )?;

    Ok(WriteNoteResult {
        #[cfg(test)]
        path: memory_root.join(&rel_path),
        rel_path,
        id,
        redacted,
        superseded,
    })
}

fn resolve_write_target(
    paths: &Paths,
    raw_scope: &str,
    cwd: Option<&Path>,
) -> Result<(String, Vec<String>, String)> {
    let scope_trim = raw_scope.trim();
    if scope_trim.is_empty() || scope_trim.eq_ignore_ascii_case("global") {
        return Ok(("global".to_string(), Vec::new(), "notes".to_string()));
    }
    if scope_trim.eq_ignore_ascii_case("auto") || scope_trim.eq_ignore_ascii_case("project") {
        if let Some(dir) = cwd {
            let ps = resolve_project(dir, &paths.home);
            let proj_slug = slugify(&ps.slug);
            let mut projects = Vec::new();
            push_ci_unique(&mut projects, &proj_slug);
            for k in &ps.keys {
                push_ci_unique(&mut projects, k);
            }
            return Ok((
                format!("project:{proj_slug}"),
                projects,
                format!("projects/{proj_slug}"),
            ));
        }
        if scope_trim.eq_ignore_ascii_case("project") {
            bail!("project scope requires cwd or explicit 'project:<slug>'");
        }
        return Ok(("global".to_string(), Vec::new(), "notes".to_string()));
    }
    if let Some(raw_proj) = scope_trim.strip_prefix("project:") {
        let raw_proj = raw_proj.trim();
        if raw_proj.is_empty() {
            bail!("project scope slug cannot be empty");
        }
        let proj_slug = slugify(raw_proj);
        let mut projects = vec![proj_slug.clone()];
        if let Some(dir) = cwd {
            let ps = resolve_project(dir, &paths.home);
            if ps.slug.eq_ignore_ascii_case(&proj_slug)
                || ps.keys.iter().any(|k| k.eq_ignore_ascii_case(&proj_slug))
            {
                for k in &ps.keys {
                    push_ci_unique(&mut projects, k);
                }
            }
        }
        return Ok((
            format!("project:{proj_slug}"),
            projects,
            format!("projects/{proj_slug}"),
        ));
    }
    bail!("invalid memory scope '{raw_scope}' (expected global, auto, project, or project:<slug>)");
}

/// Writes a note under the first free name, which another writer may take at the same moment.
fn write_new_note(memory_root: &Path, places: &[PathBuf], target_dir: &str, base_slug: &str, content: &[u8]) -> Result<String> {
    for idx in 0..10_000usize {
        let filename = if idx == 0 {
            format!("{base_slug}.md")
        } else {
            format!("{base_slug}-{}.md", idx + 1)
        };
        let rel = format!("{target_dir}/{filename}");
        let abs = memory_root.join(&rel);
        if abs.components().any(|c| matches!(c, Component::ParentDir)) {
            bail!("refusing unsafe note path '{rel}'");
        }
        if fs::symlink_metadata(&abs).is_ok() {
            continue;
        }
        match write_memory(memory_root, places, None, &abs, content, Put::New, false) {
            Err(err) if err.root_cause().downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::AlreadyExists) => {}
            written => return written.map(|()| rel),
        }
    }
    bail!("could not allocate unique note path for '{base_slug}'")
}

/// Applies salience/pin/archive feedback to a memory note and updates SQLite + Markdown frontmatter.
pub fn apply_feedback(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    id_or_path: &str,
    signal: &str,
) -> Result<String> {
    let page = resolve_page_row(store, paths, cfg, id_or_path)?;
    let sig = signal.trim().to_ascii_lowercase();
    let now = now_ms();

    match sig.as_str() {
        "helpful" | "not_helpful" => {
            let delta = if sig == "helpful" { 0.25 } else { -0.35 };
            let next = (page.salience + delta).clamp(0.1, 2.0);
            let tx = store.immediate_tx()?;
            tx.execute(
                "UPDATE memory_pages SET salience = ?2 WHERE path = ?1",
                params![page.path, next],
            )?;
            tx.execute(
                "INSERT INTO memory_access_log (page_path, ts, signal) VALUES (?1, ?2, ?3)",
                params![page.path, now, sig],
            )?;

            tx.commit()?;
            Ok(format!("{}: {} (salience {:.2})", page.path, sig, next))
        }
        "pin" | "unpin" => {
            if page.workspace != "personal" {
                bail!("cannot modify remote workspace note '{}' locally", page.id);
            }
            let val = if sig == "pin" { "true" } else { "false" };
            update_note_frontmatter(store, paths, cfg, &page, &[("pinned", Some(val))])?;
            Ok(format!("{}: pinned={val}", page.path))
        }
        "archive" | "restore" => {
            if page.workspace != "personal" {
                bail!("cannot modify remote workspace note '{}' locally", page.id);
            }
            let val = if sig == "archive" { "archived" } else { "active" };
            let now_iso = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            update_note_frontmatter(
                store,
                paths,
                cfg,
                &page,
                &[("status", Some(val)), ("modified", Some(&now_iso))],

            )?;
            Ok(format!("{}: status={val}", page.path))
        }
        _ => bail!(
            "unknown feedback signal '{signal}' (expected helpful, not_helpful, pin, unpin, archive, restore)"
        ),
    }
}

fn update_note_frontmatter(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    page: &PageRow,
    updates: &[(&str, Option<&str>)],

) -> Result<()> {
    rewrite_note(paths, cfg, page, updates)?;
    let mut force = HashSet::new();
    force.insert(page.path.clone());
    sync_inner(
        store,
        paths,
        cfg,
        SyncMode {
            force_all: false,
            force_paths: &force,
            with_embeddings: false,
            rebuild_fts: false,
        },
    )?;
    Ok(())
}

/// Changes frontmatter fields in the file of a note, and nothing that somebody else has just written into it.
fn rewrite_note(paths: &Paths, cfg: &Config, page: &PageRow, updates: &[(&str, Option<&str>)]) -> Result<()> {
    let abs = resolve_abs_path(paths, cfg, page.tier, &page.path);
    let is_private = page.tier == MemoryTier::Episode && !cfg.memory.episodes_in_config;
    let ep_root = (!cfg.memory.episodes_in_config).then(|| paths.effective_episodes_dir(cfg));
    let places = crate::fs_safe::private_places(paths);
    let mut tries = 0;
    loop {
        let raw = fs::read_to_string(&abs).with_context(|| format!("reading {}", abs.display()))?;
        let updated = frontmatter::update_fields(&raw, updates);
        tries += 1;
        match write_memory(&paths.memory_dir(), &places, ep_root.as_deref(), &abs, updated.as_bytes(), Put::Over(raw.as_bytes()), is_private) {
            Err(err) if err.is::<Overtaken>() && tries < REWRITES => {}
            done => return done,
        }
    }
}

/// Promotes an episode note into a pinned curated note and marks the source episode archived.
pub fn promote_episode(
    store: &Store,
    paths: &Paths,
    cfg: &Config,
    id_or_path: &str,
) -> Result<WriteNoteResult> {
    let detail = read_note(store, paths, cfg, id_or_path, false)?;
    if detail.hit.tier != MemoryTier::Episode {
        bail!("note '{}' is already curated", detail.hit.path);
    }

    let lower_combined = format!("{} {}", detail.hit.title, detail.body).to_ascii_lowercase();
    let kind = if ["gotcha", "pitfall", "caveat", "workaround", "trap"]
        .iter()
        .any(|kw| lower_combined.contains(kw))
    {
        "gotcha".to_string()
    } else {
        "fact".to_string()
    };

    let req = WriteNoteReq {
        title: detail.hit.title.clone(),
        body: detail.body.clone(),
        kind,
        scope: detail.hit.scope.clone(),
        cwd: None,
        description: (!detail.hit.description.is_empty()).then_some(detail.hit.description.clone()),
        tags: detail.tags.clone(),
        topics: detail.topics.clone(),
        agent: (detail.hit.agent != "any").then_some(detail.hit.agent.clone()),
        pinned: true,
        supersedes: Vec::new(),
        origin_session: detail.origin_session.clone(),
    };

    let created = write_note(store, paths, cfg, &req)?;

    // Mark the source episode archived losslessly with a fresh modified timestamp.
    let ep_page = resolve_page_row(store, paths, cfg, &detail.hit.path)?;
    let now_iso = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    update_note_frontmatter(
        store,
        paths,
        cfg,
        &ep_page,
        &[("status", Some("archived")), ("modified", Some(&now_iso))],
    )?;

    Ok(created)
}

/// Returns aggregate counts, broken links, embedding coverage, and uncaptured session count.
pub fn stats(store: &Store, cfg: &Config) -> Result<MemoryStats> {
    let count_sql = |sql: &str| -> Result<usize> {
        Ok(store.conn.query_row(sql, [], |r| r.get::<_, i64>(0))? as usize)
    };
    let curated = count_sql("SELECT COUNT(*) FROM memory_pages WHERE workspace = 'personal' AND tier = 'curated'")?;
    let episodes = count_sql("SELECT COUNT(*) FROM memory_pages WHERE workspace = 'personal' AND tier = 'episode'")?;
    let archived = count_sql("SELECT COUNT(*) FROM memory_pages WHERE workspace = 'personal' AND status = 'archived'")?;
    let superseded = count_sql("SELECT COUNT(*) FROM memory_pages WHERE workspace = 'personal' AND status = 'superseded'")?;
    let pinned = count_sql("SELECT COUNT(*) FROM memory_pages WHERE workspace = 'personal' AND pinned = 1")?;

    let broken_links = {
        let mut st = store.conn.prepare(
            "SELECT from_path, to_target FROM memory_links WHERE to_path IS NULL ORDER BY from_path, to_target",
        )?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    let embed_cfg = cfg.memory.embeddings.to_embed_config();
    let embedded = if embed_cfg.enabled() {
        store.conn.query_row(
            "SELECT COUNT(*) FROM memory_pages WHERE workspace = 'personal' AND embedding IS NOT NULL AND embedding_model = ?1",
            [embed_cfg.model.trim()],
            |r| r.get::<_, i64>(0),
        )? as usize
    } else {
        count_sql("SELECT COUNT(*) FROM memory_pages WHERE workspace = 'personal' AND embedding IS NOT NULL")?
    };

    let uncaptured_sessions = store.conn.query_row(
        "SELECT COUNT(*) FROM sessions s
         LEFT JOIN memory_capture mc ON mc.session_id = s.id
         WHERE s.status = 'active' AND s.hidden IS NULL
           AND COALESCE((SELECT SUM(g.turns) FROM segments g WHERE g.session_id = s.id), 0) >= ?1
           AND (mc.session_id IS NULL
                OR mc.last_turns < COALESCE((SELECT SUM(g.turns) FROM segments g WHERE g.session_id = s.id), 0))",
        [cfg.memory.min_turns as i64],
        |r| r.get::<_, i64>(0),
    )? as usize;

    Ok(MemoryStats {
        curated,
        episodes,
        archived,
        superseded,
        pinned,
        broken_links,
        embedded,
        uncaptured_sessions,
    })
}

/// Lists memory pages filtered by optional scope, tier, and staleness.
pub fn list_pages(
    store: &Store,
    cfg: &Config,
    scope_filter: Option<&str>,
    tier_filter: Option<MemoryTier>,
    include_stale: bool,
) -> Result<Vec<QueryHit>> {
    let filter = scope_filter.map(str::trim).filter(|s| !s.is_empty());
    list_pages_where(store, cfg, tier_filter, include_stale, |page, projects| {
        filter.is_none_or(|sf| matches_scope_filter(sf, page, projects))
    })
}

/// Lists personal memory pages matching any key of `project` (for worktrees and git remotes).
pub fn list_pages_for_project(
    store: &Store,
    cfg: &Config,
    project: &ProjectScope,
    tier_filter: Option<MemoryTier>,
    include_stale: bool,
) -> Result<Vec<QueryHit>> {
    list_pages_where(store, cfg, tier_filter, include_stale, |page, projects| {
        page_matches_project(page, projects, project)
    })
}

fn list_pages_where(
    store: &Store,
    cfg: &Config,
    tier_filter: Option<MemoryTier>,
    include_stale: bool,
    mut keep: impl FnMut(&PageRow, &[String]) -> bool,
) -> Result<Vec<QueryHit>> {
    let now = now_ms();
    let mut st = store.conn.prepare(
        "SELECT path, id, tier, title, description, kind, scope, agent,
                status, pinned, is_index, salience, modified_at, expires_at,
                origin_session, body, workspace, author, confirmations, verified_at
         FROM memory_pages
         WHERE workspace = 'personal'
         ORDER BY pinned DESC, modified_at DESC, path ASC",
    )?;
    let pages: Vec<PageRow> = st
        .query_map([], page_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let mut out = Vec::new();
    for page in pages {
        if let Some(tf) = tier_filter
            && page.tier != tf
        {
            continue;
        }
        let projects = load_page_projects(&store.conn, &page.path)?;
        if !keep(&page, &projects) {
            continue;
        }
        let retention = compute_page_retention(&store.conn, &page, cfg, now)?;
        if !include_stale {
            if page.status != "active" {
                continue;
            }
            if page.expires_at.is_some_and(|exp| exp <= now) {
                continue;
            }
            let exempt = page.pinned
                || page.kind.eq_ignore_ascii_case("rule")
                || page.kind.eq_ignore_ascii_case("procedure");
            if !exempt && retention < cfg.memory.cold_threshold {
                continue;
            }
        }
        let links = load_outgoing_links(&store.conn, &page.path)?;
        let snippet = default_snippet(&page);
        out.push(page_to_hit(page, retention, retention, snippet, None, links));
    }
    Ok(out)
}

fn matches_scope_filter(filter: &str, page: &PageRow, projects: &[String]) -> bool {
    if filter.eq_ignore_ascii_case("global") {
        return page.scope == "global";
    }
    let key = filter.strip_prefix("project:").unwrap_or(filter);
    page.scope.eq_ignore_ascii_case(filter)
        || page.scope.eq_ignore_ascii_case(&format!("project:{key}"))
        || projects.iter().any(|p| p.eq_ignore_ascii_case(key))
}

/// Ensures the episodes directory exists and enforces `0o700` on `<data_dir>/memory` when
/// episodes are stored under `data_dir`.
pub fn ensure_episodes_dir(paths: &Paths, cfg: &Config) -> Result<PathBuf> {
    let dir = paths.effective_episodes_dir(cfg);
    let memory = paths.memory_dir();
    if dir.starts_with(&memory) {
        crate::fs_safe::memory_file_allowed(&memory, &crate::fs_safe::private_places(paths), &dir.join("episode.md"))?;
    }
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    #[cfg(unix)]
    if !cfg.memory.episodes_in_config {
        use std::os::unix::fs::PermissionsExt;
        let data_mem = paths.data_dir.join("memory");
        fs::set_permissions(&data_mem, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("setting 0700 on {}", data_mem.display()))?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("setting 0700 on {}", dir.display()))?;
    }
    Ok(dir)
}

/// What a write expects at its place.
#[derive(Clone, Copy)]
pub(crate) enum Put<'a> {
    New,
    /// These bytes, else it is [`Overtaken`].
    Over(&'a [u8]),
    Any,
}

/// Somebody wrote the note between the reading and the writing of it.
#[derive(Debug)]
pub(crate) struct Overtaken(PathBuf);

impl std::fmt::Display for Overtaken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} was changed meanwhile by somebody else; it stays as it is", self.0.display())
    }
}

impl std::error::Error for Overtaken {}

/// Writes a note or an episode. Inside `memory_root` it goes through the shared memory guard, with `places` from
/// `private_places`; outside it, only an explicit `episodes_root` outside `.agents` is allowed (via `safe_location`).
/// One writer of frag at a time compares and replaces in a folder.
pub(crate) fn write_memory(
    memory_root: &Path,
    places: &[PathBuf],
    episodes_root: Option<&Path>,
    target: &Path,
    content: &[u8],
    put: Put<'_>,
    private: bool,
) -> Result<()> {
    let parent = target
        .parent()
        .with_context(|| format!("path has no parent: {}", target.display()))?;
    if target.starts_with(memory_root) {
        crate::fs_safe::memory_file(memory_root, places, target)?;
    } else if let Some(ep_root) = episodes_root
        && target.starts_with(ep_root)
        && !ep_root.components().any(|c| c.as_os_str() == ".agents")
    {
        crate::fs_safe::safe_location(target)?;
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    } else {
        bail!("outside the shared memory: {}", target.display());
    }
    let nonce = &uuid::Uuid::new_v4().simple().to_string()[..12];
    let tmp = parent.join(format!(".frag-mem-{nonce}.tmp"));

    let write_res = (|| -> Result<()> {
        let mut f = if private {
            crate::adapters::create_private(&tmp)
                .with_context(|| format!("creating private temp file {}", tmp.display()))?
        } else {
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .with_context(|| format!("creating temp file {}", tmp.display()))?
        };
        f.write_all(content)?;
        if !private && let Ok(old) = fs::symlink_metadata(target) {
            f.set_permissions(old.permissions())?;
        }
        f.sync_all()?;
        Ok(())
    })();

    let publish = write_res.and_then(|()| {
        let folder = fs::File::open(parent)?;
        // A volume without locks still has the checks below.
        let _ = folder.lock();
        let renaming = || format!("renaming temp file to {}", target.display());
        match put {
            Put::New => return crate::fs_safe::publish_new(&tmp, target).with_context(renaming),
            Put::Over(old) => {
                let now = crate::fs_safe::read_regular(target, old.len() as u64);
                if now.ok().is_none_or(|(_, bytes)| bytes != old) {
                    return Err(Overtaken(target.into()).into());
                }
            }
            Put::Any => {}
        }
        fs::rename(&tmp, target).with_context(renaming)
    });
    if let Err(err) = publish {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ItemKind, ParsedItem, SegmentMeta};
    use crate::store::SegmentUpsert;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::thread;

    fn test_env() -> (tempfile::TempDir, Paths, Config, Store) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();
        fs::create_dir_all(paths.memory_dir()).unwrap();
        let cfg = Config::default();
        let store = Store::open(&paths.db).unwrap();
        (dir, paths, cfg, store)
    }

    #[test]
    fn notes_of_work_reach_the_folders_below_it_but_no_team_brief() {
        let text = String::new;
        let page = PageRow {
            scope: "project:work".into(), tier: MemoryTier::Curated, path: text(), id: text(), title: text(), description: text(),
            kind: text(), agent: text(), status: text(), pinned: false, is_index: false, salience: 0.0, modified_at: 0,
            expires_at: None, origin_session: None, body: text(), workspace: text(), author: text(), confirmations: 0, verified_at: None,
        };
        let scope = |dir: &str| crate::memory::resolve_project(Path::new(dir), Path::new("/home/u"));
        let (task, other) = (scope("/home/u/Work/flea"), scope("/home/u/Projects/flea"));
        assert_eq!(compute_scope_mult("auto", &page, &[], Some(&task), false), Some(1.6));
        assert_eq!(compute_scope_mult("auto", &page, &[], Some(&other), false), Some(0.35));
        assert_eq!(compute_scope_mult("auto", &page, &[], Some(&task), true), None);
    }

    #[test]
    fn writes_stay_inside_the_shared_memory() {
        let (_dir, paths, cfg, store) = test_env();
        assert_eq!(paths.memory_dir(), paths.home.join(".agents/memory"));
        let req = |title: &str, scope: &str| WriteNoteReq {
            title: title.into(), body: "body".into(), scope: scope.into(), kind: "fact".into(),
            tags: vec!["ghp_1234567890abcdefghij1234".into()], ..Default::default()
        };
        let note = write_note(&store, &paths, &cfg, &req("ok", "global")).unwrap();
        assert!(note.path.starts_with(paths.memory_dir()));
        assert!(!fs::read_to_string(&note.path).unwrap().contains("ghp_"), "tags are scrubbed too");

        let outside = paths.home.join(".agents/skills");
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, paths.memory_dir().join("projects")).unwrap();
        assert!(write_note(&store, &paths, &cfg, &req("no", "project:x")).is_err());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    }

    #[test]
    fn secrets_stay_in_the_note_and_out_of_the_index() {
        let (_dir, paths, mut cfg, store) = test_env();
        let path = paths.memory_dir().join("secret.md");
        let text = format!("---\ndescription: {} DB_PASSWORD=hunter2hunter2\ntags: [ghp_1234567890abcdefghij1234]\n---\n# Database\n\nDB_PASSWORD=hunter2hunter2\n\nticket ACME-1234\n", "x".repeat(160));
        fs::write(&path, &text).unwrap();
        let row = || -> String { store.conn.query_row(
            "SELECT title || description || tags_text || body || folded_text || (SELECT group_concat(tag) FROM memory_tags) FROM memory_pages WHERE path='secret.md'",
            [], |r| r.get(0)).unwrap() };
        sync(&store, &paths, &cfg).unwrap();
        assert!(!row().contains("hunter2") && !row().contains("ghp_") && row().contains("ACME-1234"), "{}", row());
        assert!(!read_note(&store, &paths, &cfg, "secret.md", false).unwrap().body.contains("hunter2"));
        // Publishing has to see the secret to refuse it.
        assert!(read_original(&store, &paths, &cfg, "secret.md").unwrap().body.contains("hunter2"));
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        // A page of an older frag: the hash of the bytes alone, the raw words and their vector.
        store.conn.execute("UPDATE memory_file_hashes SET file_hash=?1", [fnv1a_128_hex(text.as_bytes())]).unwrap();
        store.conn.execute("UPDATE memory_pages SET body='DB_PASSWORD=hunter2hunter2', content_hash='raw', embedding=x'00', embedding_model='m'", []).unwrap();
        assert_eq!(sync(&store, &paths, &cfg).unwrap().indexed, 1);
        let vector: Option<Vec<u8>> = store.conn.query_row("SELECT embedding FROM memory_pages", [], |r| r.get(0)).unwrap();
        assert!(!row().contains("hunter2") && vector.is_none());
        assert_eq!(sync(&store, &paths, &cfg).unwrap().indexed, 0);
        // Another pattern of the user counts at once.
        cfg.memory.redact_patterns.push("ACME-[0-9]+".into());
        sync(&store, &paths, &cfg).unwrap();
        assert!(!row().contains("ACME-1234"));
    }

    #[test]
    fn a_secret_in_the_header_takes_nothing_else_along() {
        let (_dir, paths, cfg, store) = test_env();
        let token = "ghp_1234567890abcdefghij1234";
        fs::write(paths.memory_dir().join("n.md"), format!(
            "---\nid: my-id\nname: {token} of the build\ndescription: {token}\ntags: [a, {token}, b]\ntopics: [{token}, c]\nauthor: {token}\npinned: false\nstatus: archived\n---\nSee [[{token}]] and [[other]].\n")).unwrap();
        sync(&store, &paths, &cfg).unwrap();
        let note = read_note(&store, &paths, &cfg, "my-id", false).unwrap();
        assert_eq!((note.hit.title.as_str(), note.hit.description.as_str()), ("[REDACTED] of the build", "[REDACTED]"));
        assert_eq!((note.tags.join(","), note.topics.join(",")), ("[redacted],a,b".into(), "[redacted],c".into()));
        assert_eq!((note.hit.pinned, note.hit.status.as_str()), (false, "archived"));
        assert!(note.outgoing.contains(&"other".to_string()) && !format!("{note:?}").contains(token), "{note:?}");
    }

    #[test]
    fn an_indexed_path_is_that_note() {
        let (_dir, paths, cfg, store) = test_env();
        let mem = paths.memory_dir();
        fs::create_dir_all(mem.join("memory")).unwrap();
        for (rel, text) in [("x.md", "# Root\n"), ("memory/x.md", "# Deep\n"), ("y.md", "# Y\n")] { fs::write(mem.join(rel), text).unwrap(); }
        sync(&store, &paths, &cfg).unwrap();
        apply_feedback(&store, &paths, &cfg, "memory/x.md", "archive").unwrap();
        let archived = |rel: &str| fs::read_to_string(mem.join(rel)).unwrap().contains("archived");
        assert!(archived("memory/x.md") && !archived("x.md"));
        assert_eq!(read_original(&store, &paths, &cfg, "memory/x.md").unwrap().hit.title, "Deep");
        // As people type it.
        for typed in ["memory/y.md", "./y.md", "y", " y.md "] { assert_eq!(read_note(&store, &paths, &cfg, typed, false).unwrap().hit.path, "y.md"); }
        assert_eq!(read_note(&store, &paths, &cfg, "./memory/x.md", false).unwrap().hit.path, "memory/x.md");
    }

    #[test]
    fn two_writers_of_one_name_both_keep_their_note() {
        let (_dir, paths, _, _) = test_env();
        let root = paths.memory_dir();
        let start = std::sync::Barrier::new(8);
        let mut names: Vec<String> = thread::scope(|scope| (0..8).map(|n| {
            let (root, start) = (&root, &start);
            scope.spawn(move || { start.wait(); write_new_note(root, &[], "notes", "same", format!("writer {n}").as_bytes()).unwrap() })
        }).collect::<Vec<_>>().into_iter().map(|t| t.join().unwrap()).collect());
        names.sort();
        names.dedup();
        let texts: HashSet<String> = names.iter().map(|name| fs::read_to_string(root.join(name)).unwrap()).collect();
        assert_eq!((names.len(), texts.len(), fs::read_dir(root.join("notes")).unwrap().count()), (8, 8, 8));
    }

    #[test]
    fn a_note_somebody_edited_meanwhile_is_not_replaced() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, paths, _, _) = test_env();
        let (root, path) = (paths.memory_dir(), paths.memory_dir().join("n.md"));
        fs::write(&path, "theirs, newer").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let put = |put: Put<'_>| write_memory(&root, &[], None, &path, b"mine", put, false);
        assert!(put(Put::Over(b"theirs")).unwrap_err().is::<Overtaken>() && put(Put::New).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "theirs, newer");
        put(Put::Over(b"theirs, newer")).unwrap();
        assert_eq!((fs::read_to_string(&path).unwrap().as_str(), fs::metadata(&path).unwrap().permissions().mode() & 0o777), ("mine", 0o640));
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    }

    #[test]
    fn memory_in_the_account_of_an_agent_is_not_written() {
        let (dir, paths, cfg, store) = test_env();
        let account = dir.path().join("accounts/work");
        fs::create_dir_all(account.join("notes")).unwrap();
        let paths = paths.with_agent_root(crate::model::AgentKind::Codex, account.clone());
        fs::remove_dir_all(paths.memory_dir()).unwrap();
        std::os::unix::fs::symlink(&account, paths.memory_dir()).unwrap();
        let req = WriteNoteReq { title: "n".into(), body: "b".into(), scope: "global".into(), kind: "fact".into(), ..Default::default() };
        assert!(write_note(&store, &paths, &cfg, &req).unwrap_err().to_string().contains("outside the shared memory"));
        assert_eq!(fs::read_dir(account.join("notes")).unwrap().count(), 0);
    }

    #[test]
    fn sync_detects_edits_with_identical_mtime_and_preserves_salience() {
        let (_dir, paths, cfg, store) = test_env();
        let path = paths.memory_dir().join("fixed.md");
        let mtime = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let write = |text: &str| {
            fs::write(&path, text).unwrap();
            fs::File::options().write(true).open(&path).unwrap().set_modified(mtime).unwrap();
            assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), mtime);
        };
        write("alpha");
        assert_eq!(sync(&store, &paths, &cfg).unwrap().indexed, 1);
        apply_feedback(&store, &paths, &cfg, "fixed.md", "helpful").unwrap();

        // First replace five bytes with five bytes, then change the size too.
        for body in ["bravo", "longer note"] {
            write(body);
            assert_eq!(sync(&store, &paths, &cfg).unwrap().indexed, 1);
            let (indexed, salience): (String, f64) = store.conn.query_row(
                "SELECT body, salience FROM memory_pages WHERE path = 'fixed.md'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            ).unwrap();
            assert_eq!(indexed, body);
            assert!((salience - 1.25).abs() < 1e-6);
            assert_eq!(sync(&store, &paths, &cfg).unwrap().indexed, 0);
        }
    }

    #[test]
    fn sync_backward_compat_inference_and_preserves_salience_on_edit() {
        let (_dir, paths, cfg, store) = test_env();
        let mem = paths.memory_dir();
        fs::create_dir_all(mem.join("projects/frag")).unwrap();
        fs::create_dir_all(mem.join("tools")).unwrap();
        fs::create_dir_all(mem.join("archive")).unwrap();
        let ep_dir = ensure_episodes_dir(&paths, &cfg).unwrap();

        fs::write(mem.join("MEMORY.md"), "# Memory Index\nSee [frag note](projects/frag/sqlite-tip.md)\n").unwrap();
        fs::write(
            mem.join("projects/frag/sqlite-tip.md"),
            "# SQLite WAL tip\n\nAlways use IMMEDIATE transactions for writers. See [[claude]].\n",
        )
        .unwrap();
        fs::write(mem.join("tools/claude.md"), "# Claude quirks\n\nAvoid stale flags.\n").unwrap();
        fs::write(mem.join("archive/old.md"), "# Old note\n\nRetired info.\n").unwrap();
        fs::write(ep_dir.join("2026-12-04-sess.md"), "# Episode log\n\nDebugged FTS5.\n").unwrap();

        // Symlink escaping memory root must be ignored.
        let outside = paths.home.join("secret.md");
        fs::write(&outside, "# Secret\nDo not index me\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, mem.join("escape.md")).unwrap();

        let r1 = sync(&store, &paths, &cfg).unwrap();
        assert_eq!(r1.scanned, 5);
        assert_eq!(r1.indexed, 5);
        assert_eq!(r1.removed, 0);

        // Second sync with unchanged files re-parses nothing.
        let r2 = sync(&store, &paths, &cfg).unwrap();
        assert_eq!(r2.scanned, 5);
        assert_eq!(r2.indexed, 0);

        let tip = read_note(&store, &paths, &cfg, "projects/frag/sqlite-tip.md", true).unwrap();
        assert_eq!(tip.hit.scope, "project:frag");
        assert!(tip.projects.contains(&"frag".to_string()));
        assert!(tip.hit.pinned);
        assert_eq!(tip.hit.agent, "any");
        assert_eq!(tip.outgoing, vec!["tools/claude.md"]);

        let claude = read_note(&store, &paths, &cfg, "tools/claude.md", false).unwrap();
        assert_eq!(claude.hit.agent, "claude");
        assert_eq!(claude.backlinks, vec!["projects/frag/sqlite-tip.md"]);

        let old = read_note(&store, &paths, &cfg, "archive/old.md", false).unwrap();
        assert_eq!(old.hit.status, "archived");

        let ep = read_note(&store, &paths, &cfg, "episodes/2026-12-04-sess.md", false).unwrap();
        assert_eq!(ep.hit.tier, MemoryTier::Episode);
        assert_eq!(ep.hit.kind, "episode");
        assert!(!ep.hit.pinned);

        // Apply helpful feedback, then edit the file and re-sync: salience + access_count must survive!
        apply_feedback(&store, &paths, &cfg, "projects/frag/sqlite-tip.md", "helpful").unwrap();
        fs::write(
            mem.join("projects/frag/sqlite-tip.md"),
            "# SQLite WAL tip\n\nAlways use IMMEDIATE transactions for writers. Updated detail.\n",
        )
        .unwrap();
        let r3 = sync(&store, &paths, &cfg).unwrap();
        assert_eq!(r3.indexed, 1);

        let (salience, access_count): (f64, i64) = store
            .conn
            .query_row(
                "SELECT salience, access_count FROM memory_pages WHERE path = 'projects/frag/sqlite-tip.md'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!((salience - 1.25).abs() < 1e-6);
        assert_eq!(access_count, 1);

        // Delete a file -> removed on sync.
        fs::remove_file(mem.join("archive/old.md")).unwrap();
        let r4 = sync(&store, &paths, &cfg).unwrap();
        assert_eq!(r4.removed, 1);
        assert!(read_note(&store, &paths, &cfg, "archive/old.md", false).is_err());
    }

    #[test]
    fn retention_score_exempt_decay_and_access_boost() {
        let now = 1_700_000_000_000_i64;
        let day_ms = 86_400_000_i64;

        // Exempt pinned, rule, procedure never decay.
        assert!((retention_score(true, "fact", 1.0, now - 365 * day_ms, now, 45.0, &[]) - 1.0).abs() < 1e-6);
        assert!((retention_score(false, "rule", 1.2, now - 365 * day_ms, now, 45.0, &[]) - 1.2).abs() < 1e-6);
        assert!((retention_score(false, "procedure", 0.2, now - 365 * day_ms, now, 45.0, &[]) - 0.5).abs() < 1e-6);

        // Half-life decay.
        let half = retention_score(false, "episode", 1.0, now - 45 * day_ms, now, 45.0, &[]);
        assert!((half - 0.5).abs() < 1e-6, "got {half}");

        let quarter = retention_score(false, "episode", 1.0, now - 90 * day_ms, now, 45.0, &[]);
        assert!((quarter - 0.25).abs() < 1e-6, "got {quarter}");

        // Access boost lifts retention.
        let boosted = retention_score(false, "episode", 1.0, now - 90 * day_ms, now, 45.0, &[now, now - 14 * day_ms]);
        assert!(boosted > quarter + 0.20, "expected boost: {boosted} vs {quarter}");

        // Floor clamp at 0.05.
        let ancient = retention_score(false, "episode", 1.0, now - 1000 * day_ms, now, 45.0, &[]);
        assert!((ancient - 0.05).abs() < 1e-6);
    }

    #[test]
    fn query_diacritics_scope_agent_and_one_hop_links() {
        let (_dir, paths, cfg, store) = test_env();
        let mem = paths.memory_dir();
        fs::create_dir_all(mem.join("projects/frag")).unwrap();
        fs::create_dir_all(mem.join("projects/other")).unwrap();
        fs::create_dir_all(mem.join("notes")).unwrap();

        let frag_repo = paths.home.join("Projects/frag");
        fs::create_dir_all(frag_repo.join(".git")).unwrap();

        fs::write(
            mem.join("projects/frag/cucoriedka.md"),
            "---\nname: Čučoriedka cache\ntags: [cache, sqlite]\n---\n\nPoužívaj WAL režim a pozri [[related-tip]].\n",
        )
        .unwrap();
        fs::write(
            mem.join("projects/frag/related-tip.md"),
            "---\nname: Related Tip\n---\n\nExtra context linked via wikilink without matching query words.\n",
        )
        .unwrap();
        fs::write(
            mem.join("projects/other/cucoriedka.md"),
            "---\nname: Other project čučoriedka\n---\n\nSame word in another project.\n",
        )
        .unwrap();
        fs::write(
            mem.join("notes/claude-only.md"),
            "---\nname: Claude only čučoriedka\nagent: claude\n---\n\nSpecific to claude.\n",
        )
        .unwrap();

        sync(&store, &paths, &cfg).unwrap();

        // Diacritic-insensitive query with project scope boost + agent filter + 1-hop link expansion.
        let hits = query(
            &store,
            &paths,
            &cfg,
            &QueryOpts {
                query: "cucoriedka".into(),
                cwd: Some(frag_repo.clone()),
                scope: "auto".into(),
                agent: Some(AgentKind::Codex),
                kind: None,
                limit: 10,
                include_stale: false,
                include_archive: false,
                log_access: true,
                ..Default::default()
            },
        )
        .unwrap();

        assert!(hits.len() >= 3, "expected primary + other + 1-hop: {hits:?}");
        assert_eq!(hits[0].path, "projects/frag/cucoriedka.md", "current project should rank first");
        assert!(!hits.iter().any(|h| h.path == "notes/claude-only.md"), "claude-only filtered out for codex");
        let hop = hits.iter().find(|h| h.path == "projects/frag/related-tip.md").expect("1-hop link included");
        assert_eq!(hop.linked_from.as_deref(), Some("Čučoriedka cache"));

        // Safe FTS5 handling of punctuation / syntax characters / OR fallback.
        let weird = query(
            &store,
            &paths,
            &cfg,
            &QueryOpts {
                query: "cucoriedka: \"unclosed (not-present-token)".into(),
                cwd: Some(frag_repo),
                scope: "project".into(),
                agent: None,
                kind: None,
                limit: 5,
                include_stale: false,
                include_archive: false,
                log_access: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!weird.is_empty(), "OR fallback should still find cucoriedka in project scope");
        assert!(weird.iter().all(|h| h.scope == "project:frag"));
    }

    #[test]
    fn write_note_scrubs_secrets_and_respects_pinned_supersedes_and_promote() {
        let (_dir, paths, cfg, store) = test_env();
        let frag_repo = paths.home.join("Projects/frag");
        fs::create_dir_all(frag_repo.join(".git")).unwrap();

        // Write a pinned note and an unpinned note.
        let pinned_res = write_note(
            &store,
            &paths,
            &cfg,
            &WriteNoteReq {
                title: "Pinned Rule".into(),
                body: "Keep this rule active.".into(),
                kind: "rule".into(),
                scope: "project".into(),
                cwd: Some(frag_repo.clone()),
                description: None,
                tags: vec!["policy".into()],
                agent: None,
                pinned: true,
                supersedes: vec![],
                origin_session: None,
                ..Default::default()
            },
        )
        .unwrap();

        let unpinned_res = write_note(
            &store,
            &paths,
            &cfg,
            &WriteNoteReq {
                title: "Draft Fact".into(),
                body: "Temporary fact.".into(),
                kind: "fact".into(),
                scope: "project".into(),
                cwd: Some(frag_repo.clone()),
                description: None,
                tags: vec![],
                agent: None,
                pinned: false,
                supersedes: vec![],
                origin_session: None,
                ..Default::default()
            },
        )
        .unwrap();

        // New note with a secret and superseding both: only unpinned gets marked superseded!
        let new_res = write_note(
            &store,
            &paths,
            &cfg,
            &WriteNoteReq {
                title: "Updated Fact".into(),
                body: "Token was ghp_1234567890abcdefghij1234 in old config.".into(),
                kind: "fact".into(),
                scope: "project".into(),
                cwd: Some(frag_repo),
                description: Some("Auth: Bearer sk-1234567890abcdef1234".into()),
                tags: vec!["auth".into()],
                agent: None,
                pinned: true,
                supersedes: vec![pinned_res.id.clone(), unpinned_res.id.clone()],
                origin_session: Some("sess-1".into()),
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(new_res.redacted, 2);
        assert_eq!(new_res.superseded, vec![unpinned_res.rel_path.clone()]);
        let disk = fs::read_to_string(&new_res.path).unwrap();
        assert!(!disk.contains("ghp_1234567890"));
        assert!(!disk.contains("sk-1234567890"));
        assert!(disk.contains("[REDACTED]"));

        // Pinned note stayed active; unpinned note became superseded.
        assert_eq!(read_note(&store, &paths, &cfg, &pinned_res.id, false).unwrap().hit.status, "active");
        assert_eq!(read_note(&store, &paths, &cfg, &unpinned_res.id, false).unwrap().hit.status, "superseded");

        // Promote an episode -> creates curated pinned note and archives source episode.
        let ep_dir = ensure_episodes_dir(&paths, &cfg).unwrap();
        fs::write(
            ep_dir.join("ep1.md"),
            "---\nname: FTS5 Gotcha\nscope: project:frag\ntags: [sqlite]\norigin_session: sess-9\nmodified: 2020-01-01T00:00:00Z\n---\n\nAlways quote FTS5 terms (workaround).\n",
        )
        .unwrap();
        sync(&store, &paths, &cfg).unwrap();

        let promoted = promote_episode(&store, &paths, &cfg, "episodes/ep1.md").unwrap();
        let prom_detail = read_note(&store, &paths, &cfg, &promoted.rel_path, false).unwrap();
        assert_eq!(prom_detail.hit.tier, MemoryTier::Curated);
        assert!(prom_detail.hit.pinned);
        assert_eq!(prom_detail.hit.kind, "gotcha");
        assert_eq!(prom_detail.hit.scope, "project:frag");
        assert_eq!(prom_detail.origin_session.as_deref(), Some("sess-9"));

        let ep_after = read_note(&store, &paths, &cfg, "episodes/ep1.md", false).unwrap();
        assert_eq!(ep_after.hit.status, "archived");
        let ep_mod: i64 = store
            .conn
            .query_row(
                "SELECT modified_at FROM memory_pages WHERE path = 'episodes/ep1.md'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(ep_mod > now_ms() - 60_000, "promote_episode must update archived episode modified_at");
        let ep_meta = frontmatter::parse(&fs::read_to_string(ep_dir.join("ep1.md")).unwrap()).meta;
        assert!(
            ep_meta.modified.as_deref().is_some_and(|m| !m.starts_with("2020-")),
            "promote_episode must update modified in source episode frontmatter"
        );
    }

    #[test]
    fn stats_list_pages_and_reindex_work() {
        let (_dir, paths, cfg, store) = test_env();
        let mem = paths.memory_dir();
        fs::create_dir_all(mem.join("notes")).unwrap();
        fs::write(mem.join("notes/a.md"), "# Note A\nLinks to [[missing-target]].\n").unwrap();

        // Add an uncaptured session with 2 turns.
        let meta = SegmentMeta { title: Some("s1".into()), ..Default::default() };
        let seg = store
            .upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "n1", transcript_path: "/t1", cwd: "/w", meta: &meta })
            .unwrap();
        store
            .insert_items(
                &seg,
                &[
                    ParsedItem { source_ref: "1".into(), kind: ItemKind::User, text: Some("u1".into()), tool: None, ts: Some(1), starts_turn: true },
                    ParsedItem { source_ref: "2".into(), kind: ItemKind::User, text: Some("u2".into()), tool: None, ts: Some(2), starts_turn: true },
                ],
            )
            .unwrap();
        store.refresh_segment_stats(&seg).unwrap();
        store.ensure_session_for_segment(&seg).unwrap();

        sync(&store, &paths, &cfg).unwrap();
        let st = stats(&store, &cfg).unwrap();
        assert_eq!(st.curated, 1);
        assert_eq!(st.pinned, 1);
        assert_eq!(st.broken_links, vec![("notes/a.md".into(), "missing-target".into())]);
        assert_eq!(st.uncaptured_sessions, 1);

        let listed = list_pages(&store, &cfg, Some("global"), Some(MemoryTier::Curated), false).unwrap();
        assert_eq!(listed.len(), 1);

        // Feedback archive hides from default list_pages, visible with include_stale.
        apply_feedback(&store, &paths, &cfg, "notes/a.md", "archive").unwrap();
        assert!(list_pages(&store, &cfg, None, None, false).unwrap().is_empty());
        assert_eq!(list_pages(&store, &cfg, None, None, true).unwrap().len(), 1);

        // Reindex rebuilds cleanly.
        let rr = reindex(&store, &paths, &cfg).unwrap();
        assert_eq!(rr.indexed, 1);
        assert_eq!(read_note(&store, &paths, &cfg, "notes/a.md", false).unwrap().hit.status, "archived");
    }

    #[test]
    fn hybrid_embedding_sync_and_semantic_query() {
        let (_dir, paths, mut cfg, store) = test_env();
        let mem = paths.memory_dir();
        fs::create_dir_all(mem.join("notes")).unwrap();
        fs::write(mem.join("notes/vec.md"), "# Canine Guide\n\nAll about hounds and barking.\n").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    let n = reader.read_line(&mut line).unwrap();
                    if n == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; content_len];
                if content_len > 0 {
                    std::io::Read::read_exact(&mut reader, &mut body).unwrap();
                }
                let json = r#"{"data":[{"embedding":[1.0,0.0,0.0],"index":0}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    json.len(),
                    json
                );
                stream.write_all(resp.as_bytes()).unwrap();
                let _ = stream.flush();
            }
        });

        cfg.memory.embeddings.endpoint = format!("http://{addr}/v1/embeddings");
        cfg.memory.embeddings.model = "mock-embed".into();

        let rep = sync(&store, &paths, &cfg).unwrap();
        assert_eq!(rep.embedded, 1);

        // Query uses a word NOT present in the note ("puppy"), matched purely via cosine=1.0!
        let hits = query(
            &store,
            &paths,
            &cfg,
            &QueryOpts {
                query: "puppy".into(),
                log_access: false,
                ..Default::default()
            },
        )
        .unwrap();
        handle.join().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "notes/vec.md");
    }

    #[test]
    fn edge_cases_episodes_in_config_stale_index_fallback_and_offline_embed() {
        let (_dir, paths, mut cfg, store) = test_env();
        cfg.memory.episodes_in_config = true;
        let mem = paths.memory_dir();
        let ep_dir = ensure_episodes_dir(&paths, &cfg).unwrap();
        assert_eq!(ep_dir, mem.join("auto/episodes"));

        fs::write(mem.join("MEMORY.md"), "# Index\nOnly index mentions unikornis.\n").unwrap();
        fs::write(
            ep_dir.join("old-ep.md"),
            "---\nname: Ancient Episode\nmodified: 2020-01-01\n---\n\nStale episode mentions dinosaur.\n",
        )
        .unwrap();
        fs::write(
            mem.join("expiring.md"),
            "---\nname: Expired Note\nexpires_at: 2020-01-02\n---\n\nExpired note mentions trilobite.\n",
        )
        .unwrap();

        // Point embeddings to an unbound local port so sync & query must silently fall back.
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_addr = closed.local_addr().unwrap();
        drop(closed);
        cfg.memory.embeddings.endpoint = format!("http://{dead_addr}/v1/embeddings");
        cfg.memory.embeddings.model = "mock".into();
        cfg.memory.embeddings.timeout_ms = 200;

        let rep = sync(&store, &paths, &cfg).unwrap();
        assert_eq!(rep.scanned, 3, "episodes_in_config must not double-index auto/episodes");
        assert_eq!(rep.indexed, 3);
        assert_eq!(rep.embedded, 0);

        // Index page fallback when nothing else matches.
        let idx_hits = query(
            &store,
            &paths,
            &cfg,
            &QueryOpts { query: "unikornis".into(), log_access: false, ..Default::default() },
        )
        .unwrap();
        assert_eq!(idx_hits.len(), 1);
        assert_eq!(idx_hits[0].path, "MEMORY.md");

        // Cold episode and expired note are hidden by default, visible with include_stale.
        let cold_hidden = query(
            &store,
            &paths,
            &cfg,
            &QueryOpts { query: "dinosaur".into(), log_access: false, ..Default::default() },
        )
        .unwrap();
        assert!(cold_hidden.is_empty());
        let cold_shown = query(
            &store,
            &paths,
            &cfg,
            &QueryOpts { query: "dinosaur".into(), include_stale: true, log_access: false, ..Default::default() },
        )
        .unwrap();
        assert_eq!(cold_shown.len(), 1);
        assert_eq!(cold_shown[0].tier, MemoryTier::Episode);

        let exp_hidden = query(
            &store,
            &paths,
            &cfg,
            &QueryOpts { query: "trilobite".into(), log_access: false, ..Default::default() },
        )
        .unwrap();
        assert!(exp_hidden.is_empty());
        let exp_shown = query(
            &store,
            &paths,
            &cfg,
            &QueryOpts { query: "trilobite".into(), include_stale: true, log_access: false, ..Default::default() },
        )
        .unwrap();
        assert_eq!(exp_shown.len(), 1);

        // Path traversal title produces a safe filename inside memory_dir and avoids clobbering.
        let w1 = write_note(
            &store,
            &paths,
            &cfg,
            &WriteNoteReq {
                title: "../../etc/passwd".into(),
                body: "safe body".into(),
                kind: "fact".into(),
                scope: "global".into(),
                cwd: None,
                description: None,
                tags: vec![],
                agent: None,
                pinned: true,
                supersedes: vec![],
                origin_session: None,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(w1.path.starts_with(paths.memory_dir()));
        assert_eq!(w1.rel_path, "notes/etc-passwd.md");

        let w2 = write_note(
            &store,
            &paths,
            &cfg,
            &WriteNoteReq {
                title: "../../etc/passwd".into(),
                body: "second safe body".into(),
                kind: "fact".into(),
                scope: "global".into(),
                cwd: None,
                description: None,
                tags: vec![],
                agent: None,
                pinned: true,
                supersedes: vec![],
                origin_session: None,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(w2.rel_path, "notes/etc-passwd-2.md");
    }

    #[test]
    fn reindex_preserves_salience_access_log_and_embeddings_while_rebuilding_fts() {
        let (_dir, paths, cfg, store) = test_env();
        let mem = paths.memory_dir();
        fs::create_dir_all(mem.join("notes")).unwrap();
        fs::write(
            mem.join("notes/keep.md"),
            "---\nname: Keep Salience\n---\n\nUnique xylophone token inside note.\n",
        )
        .unwrap();

        sync(&store, &paths, &cfg).unwrap();
        read_note(&store, &paths, &cfg, "notes/keep.md", true).unwrap();
        apply_feedback(&store, &paths, &cfg, "notes/keep.md", "helpful").unwrap();

        let fake_emb = embed::encode_f32(&[0.5, 0.5, 0.5]);
        store
            .conn
            .execute(
                "UPDATE memory_pages SET embedding = ?2, embedding_model = 'test-model' WHERE path = ?1",
                params!["notes/keep.md", fake_emb],
            )
            .unwrap();

        // Wipe the FTS5 index to simulate desync / corruption.
        store
            .conn
            .execute("INSERT INTO memory_fts(memory_fts) VALUES ('delete-all')", [])
            .unwrap();
        let empty_hits = query(
            &store,
            &paths,
            &cfg,
            &QueryOpts { query: "xylophone".into(), log_access: false, ..Default::default() },
        )
        .unwrap();
        assert!(empty_hits.is_empty(), "FTS5 should be empty before reindex");

        let rep = reindex(&store, &paths, &cfg).unwrap();
        assert_eq!(rep.indexed, 1);

        let (salience, access_count, emb, model): (f64, i64, Option<Vec<u8>>, Option<String>) = store
            .conn
            .query_row(
                "SELECT salience, access_count, embedding, embedding_model FROM memory_pages WHERE path = 'notes/keep.md'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert!((salience - 1.25).abs() < 1e-6);
        assert_eq!(access_count, 1);
        assert_eq!(emb.as_deref(), Some(fake_emb.as_slice()));
        assert_eq!(model.as_deref(), Some("test-model"));

        let log_count: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM memory_access_log WHERE page_path = 'notes/keep.md'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(log_count, 2, "read + helpful log entries must survive reindex");

        let hits = query(
            &store,
            &paths,
            &cfg,
            &QueryOpts { query: "xylophone".into(), log_access: false, ..Default::default() },
        )
        .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "notes/keep.md");
    }

    #[test]
    fn sync_local_skips_embeddings_and_lifecycle_edits_keep_content_hash() {
        let (_dir, paths, mut cfg, store) = test_env();
        let mem = paths.memory_dir();
        fs::create_dir_all(mem.join("notes")).unwrap();
        fs::write(
            mem.join("notes/item.md"),
            "---\nname: Stable Note\npinned: false\nstatus: active\nmodified: 2020-01-01T00:00:00Z\n---\n\nSemantic body text.\n",
        )
        .unwrap();

        // Point embeddings to a listener that must NEVER be contacted by sync_local.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        cfg.memory.embeddings.endpoint = format!("http://{addr}/v1/embeddings");
        cfg.memory.embeddings.model = "mock-embed".into();

        let rep = sync_local(&store, &paths, &cfg).unwrap();
        assert_eq!(rep.indexed, 1);
        assert_eq!(rep.embedded, 0);
        assert!(
            matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
            "sync_local must not connect to embedding endpoint"
        );

        let fake_emb = embed::encode_f32(&[1.0, 0.0]);
        store
            .conn
            .execute(
                "UPDATE memory_pages SET embedding = ?2, embedding_model = 'mock-embed' WHERE path = ?1",
                params!["notes/item.md", fake_emb],
            )
            .unwrap();

        // Pin + archive + restore must preserve semantic content_hash and stored embedding!
        apply_feedback(&store, &paths, &cfg, "notes/item.md", "pin").unwrap();
        apply_feedback(&store, &paths, &cfg, "notes/item.md", "archive").unwrap();
        let (arch_mod, arch_emb): (i64, Option<Vec<u8>>) = store
            .conn
            .query_row(
                "SELECT modified_at, embedding FROM memory_pages WHERE path = 'notes/item.md'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(arch_mod > now_ms() - 60_000, "archive must update modified_at in SQLite");
        assert_eq!(arch_emb.as_deref(), Some(fake_emb.as_slice()), "archive must keep embedding");

        // Reset modified to 2020 and test restore updates modified_at so unpinned note is not cold.
        apply_feedback(&store, &paths, &cfg, "notes/item.md", "unpin").unwrap();
        let disk = fs::read_to_string(mem.join("notes/item.md")).unwrap();
        let old = frontmatter::update_fields(&disk, &[("modified", Some("2020-01-01T00:00:00Z"))]);
        fs::write(mem.join("notes/item.md"), old).unwrap();
        sync_local(&store, &paths, &cfg).unwrap();

        apply_feedback(&store, &paths, &cfg, "notes/item.md", "restore").unwrap();
        let rest_mod: i64 = store
            .conn
            .query_row(
                "SELECT modified_at FROM memory_pages WHERE path = 'notes/item.md'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(rest_mod > now_ms() - 60_000, "restore must update modified_at in SQLite");
        let active_list = list_pages(&store, &cfg, None, None, false).unwrap();
        assert_eq!(active_list.len(), 1, "restored note must not be immediately cold");
        let restored_raw = fs::read_to_string(mem.join("notes/item.md")).unwrap();
        let restored_meta = frontmatter::parse(&restored_raw).meta;
        assert!(
            restored_meta.modified.as_deref().is_some_and(|m| !m.starts_with("2020-")),
            "restore must update modified in frontmatter"
        );

        // Private atomic_write creates 0600 file.
        let data_mem = paths.data_dir.join("memory");
        let priv_path = data_mem.join("priv-test.md");
        write_memory(&paths.memory_dir(), &[], Some(&data_mem), &priv_path, b"secret\n", Put::Any, true).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&priv_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // Finding 2: sibling path outside memory_root under ~/.agents must be refused.
        let evil = paths.home.join(".agents/skills/evil.md");
        assert!(write_memory(&paths.memory_dir(), &[], None, &evil, b"bad\n", Put::Any, false).is_err());
        assert!(write_memory(&paths.memory_dir(), &[], Some(&paths.home.join(".agents")), &evil, b"bad\n", Put::Any, false).is_err());
        assert!(!evil.exists());
        // Finding 6: 245-byte filename must not fail with ENAMETOOLONG on temp file.
        let long_name = format!("{}.md", "a".repeat(242));
        let long_path = paths.memory_dir().join(&long_name);
        write_memory(&paths.memory_dir(), &[], None, &long_path, b"ok\n", Put::Any, false).unwrap();
        assert_eq!(fs::read(&long_path).unwrap(), b"ok\n");
    }

    #[test]
    fn remote_workspace_topic_provenance_and_sync_preservation() {
        let (_dir, paths, mut cfg, store) = test_env();
        let repo = _dir.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();

        // Bind a remote workspace "team" to project "repo".
        cfg.workspaces.remote.push(crate::config::RemoteWorkspaceCfg {
            name: "team".into(),
            url: "https://frag.example.com".into(),
            topics: vec!["deploy".into()],
            projects: vec!["repo".into()],
            auto_sync_mins: 5,
            role: "rw".into(),
            auto_publish: crate::config::AutoPublishMode::Live,
            ca_cert: None,
            allow_insecure_http: false,
        });

        // Write a local personal note with a topic.
        let local_note = write_note(
            &store,
            &paths,
            &cfg,
            &WriteNoteReq {
                title: "Personal Deploy Note".into(),
                body: "Deploy runs via systemd unit.".into(),
                kind: "fact".into(),
                scope: "project".into(),
                cwd: Some(repo.clone()),
                topics: vec!["deploy".into()],
                ..Default::default()
            },
        )
        .unwrap();

        let now_rfc = chrono::Utc::now().to_rfc3339();
        // Cache a remote team rule & a second non-matching workspace note directly via store cache.
        crate::workspace::cache_remote_note(
            &store,
            "team",
            &crate::workspace::RemoteNoteRecord {
                id: "remote-rule-1".into(),
                workspace_id: "ws-team".into(),
                title: "Car Wheels Rule".into(),
                description: "Mandatory safety invariant".into(),
                body: "Car always has 4 wheels during deploy checks.".into(),
                kind: "rule".into(),
                topics: vec!["deploy".into(), "architecture".into()],
                tags: vec!["invariant".into()],
                projects: vec!["repo".into()],
                status: "active".into(),
                author: "alice".into(),
                confirmations: 5,
                version: 1,
                supersedes: vec![],
                verified_at: Some(now_rfc.clone()),
                created_at: now_rfc.clone(),
                updated_at: now_rfc.clone(),
            },
        )
        .unwrap();
        crate::workspace::cache_remote_note(
            &store,
            "other",
            &crate::workspace::RemoteNoteRecord {
                id: "other-note-1".into(),
                workspace_id: "ws-other".into(),
                title: "Other Team Wheels".into(),
                description: "".into(),
                body: "Deploy notes for another project.".into(),
                kind: "fact".into(),
                topics: vec!["billing".into()],
                tags: vec![],
                projects: vec![],
                status: "active".into(),
                author: "bob".into(),
                confirmations: 1,
                version: 1,
                supersedes: vec![],
                verified_at: None,
                created_at: now_rfc.clone(),
                updated_at: now_rfc,
            },
        )
        .unwrap();

        // Running local sync must NOT purge cached remote notes (`workspace != 'personal'`).
        fs::remove_file(&local_note.path).unwrap();
        sync(&store, &paths, &cfg).unwrap();
        let cached_count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM memory_pages WHERE workspace != 'personal'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cached_count, 2);

        // `workspace = "personal"` excludes remote notes.
        let p_hits = query(
            &store,
            &paths,
            &cfg,
            &QueryOpts {
                query: "wheels deploy".into(),
                cwd: Some(repo.clone()),
                workspace: "personal".into(),
                limit: 10,
                log_access: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(p_hits.is_empty());

        // `workspace = "auto"` matches bound `team` workspace for `repo`, excludes unbound `other`.
        let auto_hits = query(
            &store,
            &paths,
            &cfg,
            &QueryOpts {
                query: "deploy".into(),
                cwd: Some(repo.clone()),
                workspace: "auto".into(),
                limit: 10,
                log_access: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(auto_hits.len(), 1);
        assert_eq!(auto_hits[0].workspace, "team");
        assert_eq!(auto_hits[0].author, "alice");
        assert_eq!(auto_hits[0].kind, "rule");
        assert_eq!(auto_hits[0].confirmations, 5);

        // `topic` filter matches `deploy`, misses `billing` on `team`.
        let miss_topic = query(
            &store,
            &paths,
            &cfg,
            &QueryOpts {
                query: "deploy".into(),
                cwd: Some(repo.clone()),
                workspace: "team".into(),
                topic: Some("billing".into()),
                limit: 10,
                log_access: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(miss_topic.is_empty());

        // `workspace = "all"` sees both cached workspaces when topic matches or is None.
        let all_hits = query(
            &store,
            &paths,
            &cfg,
            &QueryOpts {
                query: "deploy".into(),
                cwd: Some(repo),
                workspace: "all".into(),
                limit: 10,
                log_access: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(all_hits.len(), 2);
    }

    #[test]
    fn rrf_merge_dedups_and_preserves_links() {
        let local = vec![QueryHit {
            path: "_remote/team/n1.md".into(),
            id: "n1".into(),
            tier: MemoryTier::Curated,
            title: "Cached".into(),
            description: "".into(),
            kind: "fact".into(),
            scope: "global".into(),
            agent: "any".into(),
            workspace: "team".into(),
            author: "old".into(),
            confirmations: 1,
            pinned: false,
            status: "active".into(),
            score: 0.4,
            retention: 1.0,
            snippet: "old snippet".into(),
            linked_from: Some("hub".into()),
            links: vec!["notes/a.md".into()],
        }];
        let remote = vec![vec![
            QueryHit {
                path: "_remote/team/n1.md".into(),
                id: "n1".into(),
                tier: MemoryTier::Curated,
                title: "Fresh".into(),
                description: "desc".into(),
                kind: "rule".into(),
                scope: "global".into(),
                agent: "any".into(),
                workspace: "team".into(),
                author: "alice".into(),
                confirmations: 4,
                pinned: false,
                status: "active".into(),
                score: 0.9,
                retention: 1.0,
                snippet: "fresh snippet".into(),
                linked_from: None,
                links: vec![],
            },
            QueryHit {
                path: "_remote/team/n2.md".into(),
                id: "n2".into(),
                tier: MemoryTier::Curated,
                title: "Second".into(),
                description: "".into(),
                kind: "fact".into(),
                scope: "global".into(),
                agent: "any".into(),
                workspace: "team".into(),
                author: "bob".into(),
                confirmations: 1,
                pinned: false,
                status: "active".into(),
                score: 0.7,
                retention: 1.0,
                snippet: "second".into(),
                linked_from: None,
                links: vec![],
            },
        ]];

        let merged = rrf_merge_hits(local, remote, 10);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].id, "n1");
        assert_eq!(merged[0].author, "alice");
        assert_eq!(merged[0].confirmations, 4);
        assert_eq!(merged[0].links, vec!["notes/a.md"]);
        assert_eq!(merged[0].linked_from.as_deref(), Some("hub"));
        assert!(merged[0].score > merged[1].score);
    }

    #[test]
    fn auto_workspace_uses_only_the_frag_workspace_variable() {
        let mut cfg = Config::default();
        cfg.workspaces.remote.push(crate::config::RemoteWorkspaceCfg {
            name: "other-ws".into(),
            url: "https://a.example.test".into(),
            projects: vec!["other-repo".into()],
            ..Default::default()
        });
        cfg.workspaces.remote.push(crate::config::RemoteWorkspaceCfg {
            name: "env-ws".into(),
            url: "https://b.example.test".into(),
            projects: vec!["another-repo".into()],
            ..Default::default()
        });

        let proj = ProjectScope {
            slug: "this-repo".into(),
            keys: vec!["this-repo".into()],
            ..Default::default()
        };

        assert!(resolve_auto_remote_names_with(&cfg, Some(&proj), None).is_empty());
        assert!(select_auto_remote_targets(&cfg, Some(&proj), None).is_empty());

        // "personal" / "" env overrides do not add a remote workspace.
        assert!(resolve_auto_remote_names_with(&cfg, Some(&proj), Some("personal")).is_empty());
        assert!(resolve_auto_remote_names_with(&cfg, Some(&proj), Some("  ")).is_empty());

        // Process-local FRAG_WORKSPACE selects env-ws cleanly.
        let names = resolve_auto_remote_names_with(&cfg, Some(&proj), Some("env-ws"));
        assert_eq!(names, HashSet::from(["env-ws".to_string()]));
        let targets: Vec<&str> = select_auto_remote_targets(&cfg, Some(&proj), Some("env-ws"))
            .into_iter()
            .map(|w| w.name.as_str())
            .collect();
        assert_eq!(targets, vec!["env-ws"]);
    }
}
