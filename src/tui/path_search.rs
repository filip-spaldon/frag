//! Bounded path completion for the crew dialog and the Message box.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{Arc, atomic::{AtomicBool, Ordering}, mpsc::{self, Receiver, TryRecvError}},
    time::{Duration, Instant},
};

const LIMIT: usize = 20;
const ENTRIES: usize = 12_000;
const DEPTH: usize = 6;
const TIME: Duration = Duration::from_millis(250);

pub enum Source {
    Folders { home: PathBuf, recent: Vec<PathBuf> },
    Track { home: PathBuf, recent: Vec<PathBuf> },
    /// Paths are relative to the crew folder, including in a Git subdirectory.
    #[cfg_attr(not(test), expect(dead_code, reason = "The Message picker will construct this source in part D"))]
    Files,
}

pub struct Match {
    pub value: String,
    pub git: String,
}

pub struct Search {
    job: Option<Job<Vec<Match>>>,
    pub matches: Vec<Match>,
}

impl Search {
    pub fn start(base: PathBuf, query: String, source: Source) -> Self {
        let job = Job::spawn(move |cancelled| find(&base, &query, source, cancelled));
        Self { job: Some(job), matches: Vec::new() }
    }

    pub fn poll(&mut self) {
        let Some(job) = &self.job else { return };
        match job.poll() {
            Ok(matches) => self.matches = matches,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {}
        }
        self.job = None;
    }

    pub fn busy(&self) -> bool { self.job.is_some() }
}

/// Each request owns its result channel. Dropping it also stops cancellable work.
pub(super) struct Job<T> {
    cancelled: Arc<AtomicBool>,
    receiver: Receiver<T>,
}

impl<T: Send + 'static> Job<T> {
    pub(super) fn spawn(work: impl FnOnce(&AtomicBool) -> T + Send + 'static) -> Self {
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = cancelled.clone();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(work(&flag));
        });
        Self { cancelled, receiver }
    }

    pub(super) fn poll(&self) -> Result<T, TryRecvError> { self.receiver.try_recv() }
}

impl<T> Drop for Job<T> {
    fn drop(&mut self) { self.cancelled.store(true, Ordering::Relaxed); }
}

struct Budget<'a> {
    cancelled: &'a AtomicBool,
    until: Instant,
    left: usize,
}

impl Budget<'_> {
    fn active(&self) -> bool {
        !self.cancelled.load(Ordering::Relaxed) && Instant::now() < self.until
    }

    fn entry(&mut self) -> bool {
        if self.left == 0 || !self.active() { return false; }
        self.left -= 1;
        true
    }
}

pub(super) fn git_command(path: &Path) -> Command {
    let mut git = Command::new("git");
    crate::crew::changes::clear_git_env(&mut git);
    git.current_dir(path).env("GIT_OPTIONAL_LOCKS", "0").args(["-c", "core.fsmonitor=false"]);
    git
}

pub(super) fn git_output(path: &Path, args: &[&str], until: Instant, cancelled: &AtomicBool) -> std::io::Result<Output> {
    crate::query_child::QueryChild::output_cancellable(git_command(path).args(args), &[], until, Some(cancelled))
}

fn skip(name: &std::ffi::OsStr, show_hidden: bool) -> bool {
    !show_hidden && name.as_encoded_bytes().starts_with(b".") || matches!(name.to_str(), Some("node_modules" | "target"))
}

/// st_dev catches other filesystems. On Linux also exclude bind mount points on the same device.
fn mount_points() -> HashSet<PathBuf> {
    let Ok(data) = fs::read("/proc/self/mountinfo") else { return HashSet::new() };
    data.split(|&b| b == b'\n').filter_map(|line| {
        let field = line.split(|&b| b == b' ').nth(4)?;
        let mut path = Vec::new();
        let mut bytes = field.iter().copied();
        while let Some(b) = bytes.next() {
            if b == b'\\' {
                let digits = [bytes.next()?, bytes.next()?, bytes.next()?];
                path.push((digits[0] - b'0') * 64 + (digits[1] - b'0') * 8 + digits[2] - b'0');
            } else {
                path.push(b);
            }
        }
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(&path)))
    }).collect()
}

fn walk(root: &Path, depth: usize, show_hidden: bool, budget: &mut Budget<'_>, mut visit: impl FnMut(PathBuf, bool)) {
    if !budget.active() || crate::crew::changes::safe_path(root).is_err() { return; }
    let Ok(meta) = fs::symlink_metadata(root) else { return };
    let mounts = mount_points();
    let mut dirs = VecDeque::from([(root.to_path_buf(), 0)]);
    while let Some((dir, level)) = dirs.pop_front() {
        if !budget.active() || budget.left == 0 { break; }
        if crate::crew::changes::safe_path(&dir).is_err() { continue; }
        let Ok(entries) = fs::read_dir(dir) else { continue };
        for entry in entries {
            if !budget.entry() { return; }
            let Ok(entry) = entry else { continue };
            if skip(&entry.file_name(), show_hidden) { continue; }
            let path = entry.path();
            if mounts.contains(&path) || show_hidden && crate::crew::changes::safe_path(&path).is_err() { continue; }
            let Ok(info) = fs::symlink_metadata(&path) else { continue; };
            if info.dev() != meta.dev() || !(info.is_dir() || info.is_file()) { continue; }
            if info.is_dir() && level + 1 < depth { dirs.push_back((path.clone(), level + 1)); }
            visit(path, info.is_dir());
        }
    }
}

/// A case-insensitive subsequence. Segment starts and runs of characters score higher.
fn score(path: &str, query: &str) -> Option<i32> {
    let mut score = 0;
    let mut wanted = query.chars().peekable();
    let mut segment = true;
    let mut consecutive = false;
    for c in path.chars() {
        let Some(&next) = wanted.peek() else { break };
        if c == next {
            score += 1 + 8 * i32::from(segment) + 5 * i32::from(consecutive);
            wanted.next();
            consecutive = true;
        } else {
            consecutive = false;
            score -= 1;
        }
        segment = c == '/';
    }
    wanted.peek().is_none().then_some(score)
}

fn absolute(base: &Path, home: &Path, value: &str) -> PathBuf {
    let value = match value.strip_prefix("~") {
        Some("") => return home.to_owned(),
        Some(tail) if tail.starts_with('/') => return home.join(tail.trim_start_matches('/')),
        _ => value,
    };
    base.join(value)
}

fn normalized(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => { result.pop(); }
            _ => result.push(component),
        }
    }
    result
}

fn ranked(mut paths: Vec<(i32, PathBuf)>) -> impl Iterator<Item = PathBuf> {
    paths.sort_unstable_by(|(a, x), (b, y)| b.cmp(a).then_with(|| x.cmp(y)));
    paths.into_iter().map(|(_, path)| path)
}

fn find(base: &Path, raw: &str, source: Source, flag: &AtomicBool) -> Vec<Match> {
    let mut budget = Budget { cancelled: flag, until: Instant::now() + TIME, left: ENTRIES };
    let (home, recent, dirs_only) = match source {
        Source::Folders { home, recent } => (home, recent, true),
        Source::Track { home, recent } => (home, recent, false),
        Source::Files => return files(base, raw, &mut budget),
    };
    let raw = raw.trim();
    let typed = normalized(&absolute(base, &home, raw));
    let relative_home = typed.strip_prefix(&home).ok();
    let query = if raw.starts_with('/') {
        relative_home.and_then(Path::to_str).unwrap_or(raw).to_lowercase()
    } else {
        raw.strip_prefix("~/").or_else(|| raw.strip_prefix("./")).unwrap_or(raw).to_lowercase()
    };
    let value = |path: &Path| -> Option<String> {
        if !raw.starts_with(['/', '~']) && let Ok(tail) = path.strip_prefix(base) && !tail.as_os_str().is_empty() {
            let tail = tail.to_str()?;
            return Some(if raw.starts_with("./") { format!("./{tail}") } else { tail.into() });
        }
        if !raw.starts_with('/') && let Ok(tail) = path.strip_prefix(&home) {
            return Some(if tail.as_os_str().is_empty() { "~".into() } else { format!("~/{}", tail.to_str()?) });
        }
        Some(path.to_str()?.into())
    };
    let mut paths = Vec::new();
    let mut seen = HashSet::new();
    // Session folders already arrive in recency order.
    for path in recent {
        if !budget.entry() { break; }
        if path != typed && value(&path).is_some_and(|s| score(&s.to_lowercase(), &query).is_some())
            && crate::crew::changes::safe_path(&path).is_ok() && path.is_dir() && seen.insert(path.clone())
        {
            paths.push(path);
        }
    }
    let mut children = Vec::new();
    if paths.len() < LIMIT {
        let directory = if budget.active() && crate::crew::changes::safe_path(&typed).is_ok() && typed.is_dir() {
            typed.as_path()
        } else { typed.parent().unwrap_or(&typed) };
        let leaf = typed.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
        let show_hidden = directory != typed && leaf.starts_with('.');
        walk(directory, 1, show_hidden, &mut budget, |path, dir| {
            if dirs_only && !dir || seen.contains(&path) { return; }
            if directory == typed {
                children.push((0, path));
            } else if let Some(best) = path.file_name().and_then(|name| score(&name.to_string_lossy().to_lowercase(), &leaf)) {
                children.push((best, path));
            }
        });
        paths.extend(ranked(children).take(LIMIT - paths.len()).inspect(|path| { seen.insert(path.clone()); }));
    }
    let mut fuzzy = Vec::new();
    if paths.len() < LIMIT && !query.is_empty() && (!raw.starts_with('/') || relative_home.is_some()) {
        // Leave time after the walk to identify the branches shown on the shortlist.
        let until = budget.until;
        budget.until = until - Duration::from_millis(90);
        walk(&home, DEPTH, false, &mut budget, |path, dir| {
            if path != typed && !seen.contains(&path) && (dir || !dirs_only)
                && let Some(s) = score(&path.strip_prefix(&home).unwrap_or(&path).to_string_lossy().to_lowercase(), &query)
            {
                fuzzy.push((s, path));
            }
        });
        budget.until = until;
        paths.extend(ranked(fuzzy).take(LIMIT - paths.len()));
    }

    let mut branches = HashMap::new();
    paths.into_iter().filter_map(|path| {
        if flag.load(Ordering::Relaxed) || crate::crew::changes::safe_path(&path).is_err() { return None; }
        let value = value(&path)?;
        if value.trim() != value || value.chars().any(char::is_control) || !dirs_only && value.contains(',') { return None; }
        let inside_home = path.starts_with(&home);
        let root = path.ancestors().take_while(|dir| budget.active() && (!inside_home || dir.starts_with(&home)))
            .find(|dir| fs::symlink_metadata(dir.join(".git")).is_ok_and(|meta| !meta.is_symlink()));
        let git = root.map_or_else(|| "no git repo".into(), |root| branches.entry(root.to_owned()).or_insert_with(|| {
            match git_output(root, &["symbolic-ref", "--short", "HEAD"], budget.until, flag) {
                Ok(out) if out.status.success() => format!("git repo · {}", String::from_utf8_lossy(&out.stdout).trim_end()),
                Ok(out) if out.status.code() == Some(1) => "git repo · detached".into(),
                _ => "git repo · branch unavailable".into(),
            }
        }).clone());
        Some(Match { value, git })
    }).take(LIMIT).collect()
}

fn files(base: &Path, query: &str, budget: &mut Budget<'_>) -> Vec<Match> {
    if !budget.active() || crate::crew::changes::safe_path(base).is_err() { return Vec::new(); }
    let query = query.to_lowercase();
    let mut paths = Vec::new();
    let mut record = |path: PathBuf| {
        let Ok(tail) = path.strip_prefix(base) else { return };
        if let Some(value) = tail.to_str()
            && !value.chars().any(char::is_control)
            && let Some(score) = score(&value.to_lowercase(), &query)
            && crate::crew::changes::safe_path(&path).is_ok()
            && fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file())
        {
            paths.push((score, tail.to_owned()));
        }
    };
    // Reserve time to filter and rank the Git results within the same overall budget.
    let git_until = budget.until - Duration::from_millis(85);
    let list = match git_output(base, &["ls-files", "--cached", "--others", "--exclude-standard", "-z", "--", "."],
        git_until, budget.cancelled)
    {
        Ok(out) if out.status.success() => Some(out.stdout),
        Ok(_) => None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return Vec::new(),
    };
    if let Some(bytes) = list {
        for path in bytes.split(|&b| b == 0).filter(|path| !path.is_empty()) {
            if !budget.entry() { break; }
            record(base.join(std::ffi::OsStr::from_bytes(path)));
        }
    } else {
        walk(base, DEPTH, true, budget, |path, dir| { if !dir { record(path); } });
    }
    let mut seen = HashSet::new();
    ranked(paths).filter(|path| seen.insert(path.clone())).take(LIMIT)
        .map(|path| Match { value: path.to_string_lossy().into_owned(), git: String::new() }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_rank_recent_then_children_then_home_and_skip_links() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        for path in ["base/project-child", "else/project-home", "project-recent", "target/project-target", ".dot/project-hidden"] {
            fs::create_dir_all(root.join(path))?;
        }
        std::os::unix::fs::symlink(root.join("else"), root.join("base/project-link"))?;
        let source = Source::Folders { home: root.into(), recent: vec![root.join("project-recent")] };
        let found = find(&root.join("base"), "project", source, &AtomicBool::new(false));
        assert_eq!(found.iter().map(|m| m.value.as_str()).collect::<Vec<_>>(),
            ["~/project-recent", "project-child", "~/else/project-home"]);
        assert!(score("work/project", "pr") > score("work/super-long", "pr"));
        assert!(find(root, "project", Source::Folders { home: root.into(), recent: vec![] }, &AtomicBool::new(true)).is_empty());
        Ok(())
    }

    #[test]
    fn directory_walk_stops_at_depth_and_entry_limits() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::create_dir_all(root.join("one/two/three"))?;
        let cancelled = AtomicBool::new(false);
        let mut budget = Budget { cancelled: &cancelled, until: Instant::now() + TIME, left: ENTRIES };
        let mut paths = Vec::new();
        walk(root, 2, false, &mut budget, |path, _| paths.push(path));
        assert_eq!(paths, [root.join("one"), root.join("one/two")]);
        paths.clear();
        budget.left = 1;
        walk(root, DEPTH, false, &mut budget, |path, _| paths.push(path));
        assert_eq!(paths, [root.join("one")]);
        assert_eq!(budget.left, 0);
        Ok(())
    }

    #[test]
    fn files_find_git_index_and_untracked_and_filter_protected_paths() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::create_dir(root.join("sub"))?;
        assert!(git_command(root).args(["init", "-q"]).status()?.success());
        for path in ["sub/tracked value", "sub/untracked", "sub/ignored", "sub/.env", ".gitignore"] {
            fs::write(root.join(path), if path == ".gitignore" { "ignored\n" } else { "" })?;
        }
        assert!(git_command(root).args(["add", "--", "sub/tracked value", "sub/.env"]).status()?.success());
        std::os::unix::fs::symlink(root.join("sub/.env"), root.join("sub/link"))?;
        let found = find(&root.join("sub"), "", Source::Files, &AtomicBool::new(false));
        assert_eq!(found.iter().map(|m| m.value.as_str()).collect::<Vec<_>>(), ["tracked value", "untracked"]);
        let plain = tempfile::tempdir()?;
        fs::write(plain.path().join("visible"), "")?;
        fs::write(plain.path().join(".env"), "")?;
        let found = find(plain.path(), "", Source::Files, &AtomicBool::new(false));
        assert_eq!(found.iter().map(|m| m.value.as_str()).collect::<Vec<_>>(), ["visible"]);
        Ok(())
    }
}
