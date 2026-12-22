

//! Shared memory engine: frontmatter parsing, secret scrubbing, local embeddings,
//! project scope resolution, and SQLite FTS5/vector derived index.

pub mod capture;
pub mod embed;
pub mod frontmatter;
pub mod index;
pub mod merge;
pub mod privacy;

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

#[allow(unused_imports)] // Phase 1 re-exports; wired to CLI/MCP in Phase 2
pub use index::{
    MemoryStats, NoteDetail, QueryHit, QueryOpts, SyncReport, WriteNoteReq, WriteNoteResult,
    apply_feedback, list_pages, promote_episode, query, read_note, reindex, retention_score,
    stats, sync, sync_local, write_note,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MemoryTier {
    Curated,
    Episode,
}

impl MemoryTier {
    pub fn as_str(self) -> &'static str {
        match self {
            MemoryTier::Curated => "curated",
            MemoryTier::Episode => "episode",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "curated" => Some(MemoryTier::Curated),
            "episode" => Some(MemoryTier::Episode),
            _ => None,
        }
    }
}

impl fmt::Display for MemoryTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MemoryKind {
    Fact,
    Decision,
    Gotcha,
    Procedure,
    Rule,
    Episode,
}

impl MemoryKind {
    pub fn as_str(self) -> &'static str {
        match self {
            MemoryKind::Fact => "fact",
            MemoryKind::Decision => "decision",
            MemoryKind::Gotcha => "gotcha",
            MemoryKind::Procedure => "procedure",
            MemoryKind::Rule => "rule",
            MemoryKind::Episode => "episode",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "fact" => Some(MemoryKind::Fact),
            "decision" => Some(MemoryKind::Decision),
            "gotcha" => Some(MemoryKind::Gotcha),
            "procedure" => Some(MemoryKind::Procedure),
            "rule" => Some(MemoryKind::Rule),
            "episode" => Some(MemoryKind::Episode),
            _ => None,
        }
    }
}

impl fmt::Display for MemoryKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MemoryStatus {
    Active,
    Superseded,
    Archived,
}

impl MemoryStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            MemoryStatus::Active => "active",
            MemoryStatus::Superseded => "superseded",
            MemoryStatus::Archived => "archived",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "active" => Some(MemoryStatus::Active),
            "superseded" => Some(MemoryStatus::Superseded),
            "archived" => Some(MemoryStatus::Archived),
            _ => None,
        }
    }
}

impl fmt::Display for MemoryStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectScope {
    pub keys: Vec<String>,
    pub slug: String,
    /// Below ~/Work: the notes of ~/Work itself belong here too. No key, so that a team bound to
    /// ~/Work gets nothing from the folders below it.
    pub under_work: bool,
}

/// Resolves the project identity for `cwd`, walking up to the nearest git root (supporting both
/// `.git/` directories and `.git` worktree files) and extracting normalized remote keys, basename
/// slugs, and home-relative path keys.
pub fn resolve_project(cwd: &Path, home: &Path) -> ProjectScope {
    let mut keys = Vec::new();
    let work = home.join("Work");
    let is_work = cwd == work;
    let under_work = !is_work && cwd.starts_with(&work);

    if let Some((repo_root, config_path)) = find_git_root(cwd) {
        let slug = basename_slug(&repo_root);
        if let Some(remote) = read_origin_remote(&config_path).and_then(|u| normalize_git_remote(&u)) {
            if let Some(repo_name) = remote.rsplit('/').next().filter(|s| !s.is_empty()) {
                push_unique(&mut keys, remote.clone());
                push_unique(&mut keys, slug.clone());
                if repo_name != slug {
                    push_unique(&mut keys, repo_name.to_string());
                }
            } else {
                push_unique(&mut keys, remote);
                push_unique(&mut keys, slug.clone());
            }
        } else {
            push_unique(&mut keys, slug.clone());
        }
        push_unique(&mut keys, path_key(&repo_root, home));
        if is_work {
            push_unique(&mut keys, "work".to_string());
            push_unique(&mut keys, "path:~/Work".to_string());
        }
        return ProjectScope { keys, slug, under_work };
    }

    let slug = basename_slug(cwd);
    push_unique(&mut keys, slug.clone());
    push_unique(&mut keys, path_key(cwd, home));
    if is_work {
        push_unique(&mut keys, "work".to_string());
        push_unique(&mut keys, "path:~/Work".to_string());
    }
    ProjectScope { keys, slug, under_work }
}

fn push_unique(keys: &mut Vec<String>, val: String) {
    if !val.is_empty() && !keys.iter().any(|k| k.eq_ignore_ascii_case(&val)) {
        keys.push(val);
    }
}

fn basename_slug(p: &Path) -> String {
    let raw = p
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("global");
    let slug = slugify(raw);
    if slug.is_empty() { "global".to_string() } else { slug }
}

/// Converts arbitrary text into a strict ASCII `[a-z0-9-]` slug safe for filenames and project dirs.
pub(crate) fn slugify(input: &str) -> String {
    let folded = frontmatter::fold_text(input);
    let mut out = String::with_capacity(folded.len().min(64));
    let mut prev_dash = true;
    for ch in folded.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 64 {
            break;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "note".to_string()
    } else {
        out
    }
}

fn path_key(p: &Path, home: &Path) -> String {
    if let Ok(rel) = p.strip_prefix(home) {
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if rel_str.is_empty() {
            "path:~".to_string()
        } else {
            format!("path:~/{rel_str}")
        }
    } else {
        format!("path:{}", p.to_string_lossy().replace('\\', "/"))
    }
}

/// Walks up from `cwd` looking for `.git` (directory or worktree file). Returns `(repo_root, git_config_path)`.
pub(crate) fn find_git_root(cwd: &Path) -> Option<(PathBuf, PathBuf)> {
    for dir in cwd.ancestors() {
        let dot_git = dir.join(".git");
        let Ok(md) = fs::symlink_metadata(&dot_git) else {
            continue;
        };
        if md.is_dir() {
            let config = dot_git.join("config");
            if config.is_file() || dot_git.join("HEAD").is_file() {
                return Some((dir.to_path_buf(), config));
            }
        }
        if md.is_file() {
            let config = resolve_gitfile_config(dir, &dot_git).unwrap_or_else(|| dot_git.join("config"));
            return Some((dir.to_path_buf(), config));
        }
    }
    None
}

fn resolve_gitfile_config(repo_root: &Path, dot_git_file: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(dot_git_file).ok()?;
    let line = text.lines().find(|l| l.trim_start().starts_with("gitdir:"))?;
    let raw = line.trim_start().strip_prefix("gitdir:")?.trim();
    if raw.is_empty() {
        return None;
    }
    let gitdir = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        repo_root.join(raw)
    };
    let commondir_file = gitdir.join("commondir");
    if let Ok(common_raw) = fs::read_to_string(&commondir_file) {
        let common_trimmed = common_raw.trim();
        if !common_trimmed.is_empty() {
            let common = if Path::new(common_trimmed).is_absolute() {
                PathBuf::from(common_trimmed)
            } else {
                gitdir.join(common_trimmed)
            };
            let cfg = common.join("config");
            if cfg.is_file() {
                return Some(cfg);
            }
        }
    }
    Some(gitdir.join("config"))
}

fn read_origin_remote(config_path: &Path) -> Option<String> {
    let text = fs::read_to_string(config_path).ok()?;
    let mut in_origin = false;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') {
            let header = line
                .split_once(']')
                .map(|(h, _)| h.trim_start_matches('[').trim())
                .unwrap_or("");
            in_origin = is_origin_remote_section(header);
            continue;
        }
        if in_origin
            && let Some((k, v)) = line.split_once('=')
            && k.trim().eq_ignore_ascii_case("url")
        {
            let val = v.trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

fn is_origin_remote_section(header: &str) -> bool {
    let mut parts = header.splitn(2, char::is_whitespace);
    let Some(section) = parts.next() else {
        return false;
    };
    if !section.eq_ignore_ascii_case("remote") {
        return false;
    }
    let Some(rest) = parts.next() else {
        return false;
    };
    rest.trim().trim_matches('"') == "origin"
}

/// Normalizes SSH/HTTPS/git remote URLs to `host/owner/repo` (lowercase, no credentials, no `.git`).
pub(crate) fn normalize_git_remote(raw: &str) -> Option<String> {
    let url = raw.trim();
    if url.is_empty() {
        return None;
    }

    let (host_raw, path_raw) = if let Some((_, rest)) = url.split_once("://") {
        let (authority, path) = rest.split_once('/')?;
        let host_port = authority.rsplit('@').next().unwrap_or(authority);
        let host = strip_default_port(host_port);
        (host, path)
    } else if let Some((left, path)) = url.split_once(':') {
        // SCP-style SSH: `git@github.com:owner/repo.git` (no `/` before `:`)
        if left.contains('/') {
            return None;
        }
        let host = left.rsplit('@').next().unwrap_or(left);
        (host, path)
    } else {
        return None;
    };

    let host = host_raw.trim().to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }

    let path_no_q = path_raw.split(['?', '#']).next().unwrap_or(path_raw);
    let mut path = path_no_q.trim().trim_matches('/').to_string();
    if path.len() >= 4 && path.as_bytes()[path.len() - 4..].eq_ignore_ascii_case(b".git") {
        path.truncate(path.len() - 4);
    }
    let path = path.trim_matches('/').to_ascii_lowercase();
    if path.is_empty() {
        return None;
    }

    Some(format!("{host}/{path}"))
}

fn strip_default_port(host_port: &str) -> &str {
    if let Some((h, p)) = host_port.rsplit_once(':')
        && matches!(p, "22" | "80" | "443")
        && !h.is_empty()
    {
        return h;
    }
    host_port
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_ssh_and_https_remotes_stripping_creds_and_git_suffix() {
        assert_eq!(
            normalize_git_remote("git@github.com:filip-spaldon/frag.git").as_deref(),
            Some("github.com/filip-spaldon/frag")
        );
        assert_eq!(
            normalize_git_remote("https://alice:ghp_secret123@github.com/Filip-Spaldon/frag.git").as_deref(),
            Some("github.com/filip-spaldon/frag")
        );
        assert_eq!(
            normalize_git_remote("ssh://git@github.com:22/owner/repo.git/").as_deref(),
            Some("github.com/owner/repo")
        );
        assert_eq!(
            normalize_git_remote("https://gitlab.com/group/sub/my-app").as_deref(),
            Some("gitlab.com/group/sub/my-app")
        );
        assert_eq!(normalize_git_remote("/local/bare/repo.git"), None);
    }

    #[test]
    fn normalizes_non_ascii_remote_paths_without_panicking() {
        assert_eq!(
            normalize_git_remote("https://github.com/user/pamäť").as_deref(),
            Some("github.com/user/pamäť")
        );
        // Byte offset `len - 4` falls inside multi-byte UTF-8 char `'ä'`.
        assert_eq!(
            normalize_git_remote("https://github.com/user/pamäť1").as_deref(),
            Some("github.com/user/pamäť1")
        );
        assert_eq!(
            normalize_git_remote("https://github.com/user/pamäť.GIT").as_deref(),
            Some("github.com/user/pamäť")
        );
    }

    #[test]
    fn resolve_project_git_dir_and_worktree_and_non_git_work() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();

        // Standard git repo with nested cwd
        let repo = home.join("Projects/streamer-launcher");
        let sub = repo.join("src/ui");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&sub).unwrap();
        fs::write(
            repo.join(".git/config"),
            "[core]\n\trepositoryformatversion = 0\n[remote \"origin\"]\n\turl = git@github.com:filip/streamer-launcher.git\n",
        )
        .unwrap();

        let ps = resolve_project(&sub, home);
        assert_eq!(ps.slug, "streamer-launcher");
        assert!(ps.keys.contains(&"github.com/filip/streamer-launcher".to_string()));
        assert!(ps.keys.contains(&"streamer-launcher".to_string()));
        assert!(ps.keys.contains(&"path:~/Projects/streamer-launcher".to_string()));

        // Git worktree with `.git` file + `commondir`
        let wt_git = repo.join(".git/worktrees/wt1");
        fs::create_dir_all(&wt_git).unwrap();
        fs::write(wt_git.join("commondir"), "../..\n").unwrap();
        let wt_dir = home.join("Projects/sl-wt1");
        fs::create_dir_all(&wt_dir).unwrap();
        fs::write(wt_dir.join(".git"), format!("gitdir: {}\n", wt_git.display())).unwrap();

        let wt_ps = resolve_project(&wt_dir, home);
        assert_eq!(wt_ps.slug, "sl-wt1");
        assert!(wt_ps.keys.contains(&"github.com/filip/streamer-launcher".to_string()));
        assert!(wt_ps.keys.contains(&"streamer-launcher".to_string()));
        assert!(wt_ps.keys.contains(&"sl-wt1".to_string()));

        // Non-git ~/Work and ~/Work/sub
        let work = home.join("Work");
        let work_sub = work.join("flea-task");
        fs::create_dir_all(&work_sub).unwrap();
        fs::create_dir(home.join(".git")).unwrap();

        let w1 = resolve_project(&work, home);
        assert_eq!(w1.slug, "work");
        assert!(w1.keys.contains(&"work".to_string()));
        assert!(w1.keys.contains(&"path:~/Work".to_string()));

        let w2 = resolve_project(&work_sub, home);
        assert_eq!(w2.slug, "flea-task");
        assert!(w2.keys.contains(&"flea-task".to_string()));
        assert!(w2.keys.contains(&"path:~/Work/flea-task".to_string()));
        assert!(!w2.keys.contains(&"work".to_string()));
        assert!(!w2.keys.contains(&"path:~/Work".to_string()));
        assert!(w2.under_work && !w1.under_work);
    }
}
