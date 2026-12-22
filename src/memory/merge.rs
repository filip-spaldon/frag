//! Merge of the older memory folders into the shared `~/.agents/memory`.
//!
//! Sources are only read. The target's own notes are a version like any other and stay byte for
//! byte unless the user picks another one. `MEMORY.md` files are not merged: the target's index
//! keeps its hand-written text and gets a rebuilt list below [`INDEX_MARKER`].

use crate::memory::privacy::{self, Scrubber};
use crate::memory::{frontmatter, index, resolve_project, slugify};
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const INDEX_FILE: &str = "MEMORY.md";
const INDEX_MARKER: &str = "<!-- frag index: rebuilt below this line -->";
const MAX_DEPTH: usize = 32;
/// Lines of a difference shown per conflict.
const SHOWN_LINES: usize = 40;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source { Frag, OpenCode, ClaudeProject(String), Codex, Target }

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Source::Frag => f.write_str("frag"),
            Source::OpenCode => f.write_str("opencode"),
            Source::ClaudeProject(dir) => write!(f, "claude {dir}"),
            Source::Codex => f.write_str("codex"),
            Source::Target => f.write_str("shared memory"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry { Identical(Vec<Source>), Only(Source), Conflict(Vec<(Source, PathBuf)>) }

#[derive(Debug)]
pub struct MergeReport {
    pub written: Vec<PathBuf>,
    pub secrets: Vec<(Source, PathBuf)>,
    pub backup: Option<PathBuf>,
    pub committed: bool,
}

/// One source folder per Claude project that has auto memory.
pub fn claude_sources(projects: &Path) -> Vec<(Source, PathBuf)> {
    let mut out: Vec<(Source, PathBuf)> = fs::read_dir(projects).into_iter().flatten().flatten()
        .filter_map(|e| {
            let dir = e.path().join("memory");
            dir.is_dir().then(|| (Source::ClaudeProject(e.file_name().to_string_lossy().into_owned()), dir))
        })
        .collect();
    out.sort_by(|a, b| a.1.cmp(&b.1));
    out
}

/// Claude names a project folder by its path with every other character than ASCII letters and
/// digits replaced by `-`.
fn encode(path: &Path) -> String {
    path.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

/// Finds the existing folder below `base` whose encoded rest is `rest` (`-a-b`).
fn decode(base: &Path, rest: &str, depth: usize) -> Option<PathBuf> {
    if rest.is_empty() {
        return Some(base.to_path_buf());
    }
    let rest = rest.strip_prefix('-')?;
    if depth >= MAX_DEPTH {
        return None;
    }
    let mut dirs: Vec<PathBuf> = fs::read_dir(base).ok()?.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    dirs.sort();
    dirs.iter().find_map(|dir| {
        let name = encode(Path::new(dir.file_name()?));
        decode(dir, rest.strip_prefix(&name)?, depth + 1)
    })
}

/// The folder of the target that takes a Claude project's notes.
fn claude_folder(name: &str, home: &Path) -> PathBuf {
    let prefix = encode(home);
    let below_home = name.strip_prefix(&prefix).filter(|rest| rest.is_empty() || rest.starts_with('-'));
    let found = match below_home {
        Some(rest) => decode(home, rest, 0),
        None => decode(Path::new("/"), name, 0),
    };
    match found {
        Some(dir) if dir == home => PathBuf::from("global"),
        Some(dir) => Path::new("projects").join(slugify(&resolve_project(&dir, home).slug)),
        // The project folder is gone: keep its notes together under what is left of the name.
        None if below_home == Some("") => PathBuf::from("global"),
        None => Path::new("projects").join(slugify(below_home.unwrap_or(name))),
    }
}

/// Where the notes of `source` go, relative to the target.
fn folder(source: &Source, home: &Path) -> PathBuf {
    match source {
        Source::ClaudeProject(name) => claude_folder(name, home),
        Source::Codex => PathBuf::from("global"),
        Source::Frag | Source::OpenCode | Source::Target => PathBuf::new(),
    }
}

/// The target is `<home>/.agents/memory`.
fn home_of(target: &Path) -> &Path {
    target.parent().and_then(Path::parent).unwrap_or(target)
}

/// The notes of a folder: regular `.md` files, without hidden names, links and index files.
fn notes(root: &Path) -> Result<Vec<PathBuf>> {
    fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) -> Result<()> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err).with_context(|| format!("reading {}", dir.display())),
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            if name.as_encoded_bytes().starts_with(b".") {
                continue;
            }
            let kind = entry.file_type()?;
            if kind.is_dir() && depth < MAX_DEPTH {
                walk(&entry.path(), depth + 1, out)?;
            } else if kind.is_file() && name != INDEX_FILE && entry.path().extension().is_some_and(|e| e == "md") {
                out.push(entry.path());
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(root, 0, &mut out)?;
    out.sort();
    Ok(out)
}

fn read(path: &Path) -> Result<Vec<u8>> {
    fs::read(path).with_context(|| format!("reading {}", path.display()))
}

/// The file in `source` that belongs to `key`.
fn source_path(source: &Source, sources: &[(Source, PathBuf)], target: &Path, key: &Path) -> Result<PathBuf> {
    let rel = key.strip_prefix(target).context("note outside the shared memory")?;
    if *source == Source::Target {
        return Ok(key.to_path_buf());
    }
    let root = &sources.iter().find(|(s, _)| s == source).with_context(|| format!("unknown source {source}"))?.1;
    Ok(root.join(rel.strip_prefix(folder(source, home_of(target)))?))
}

fn entry(mut versions: Vec<(Source, PathBuf)>) -> Result<Option<Entry>> {
    let Some((_, first)) = versions.first() else { return Ok(None) };
    let first = read(first)?;
    for (_, path) in &versions[1..] {
        if read(path)? != first {
            return Ok(Some(Entry::Conflict(versions)));
        }
    }
    Ok(Some(if versions.len() == 1 {
        Entry::Only(versions.remove(0).0)
    } else {
        Entry::Identical(versions.into_iter().map(|(source, _)| source).collect())
    }))
}

/// Compares every note of the sources and of the target. Key: target path.
pub fn scan(sources: &[(Source, PathBuf)], target: &Path) -> Result<BTreeMap<PathBuf, Entry>> {
    let mut versions: BTreeMap<PathBuf, Vec<(Source, PathBuf)>> = BTreeMap::new();
    for path in notes(target)? {
        versions.entry(path.clone()).or_default().push((Source::Target, path));
    }
    let real_target = fs::canonicalize(target).ok();
    for (source, root) in sources {
        // A source folder that is a link to the target has nothing of its own.
        if real_target.is_some() && fs::canonicalize(root).ok() == real_target {
            continue;
        }
        let dir = target.join(folder(source, home_of(target)));
        for path in notes(root)? {
            versions.entry(dir.join(path.strip_prefix(root)?)).or_default().push((source.clone(), path));
        }
    }
    let mut out = BTreeMap::new();
    for (key, found) in versions {
        if let Some(entry) = entry(found)? {
            out.insert(key, entry);
        }
    }
    Ok(out)
}

/// Takes the versions that hold a secret out of the entries and returns them. The target's own
/// notes stay: they are already where they are.
pub fn screen(entries: &mut BTreeMap<PathBuf, Entry>, sources: &[(Source, PathBuf)], target: &Path, scrubber: &Scrubber) -> Result<Vec<(Source, PathBuf)>> {
    let mut found = Vec::new();
    let mut kept = BTreeMap::new();
    for (key, value) in std::mem::take(entries) {
        let mut versions = Vec::new();
        let with_path = |source: Source| source_path(&source, sources, target, &key).map(|path| (source, path));
        match value {
            Entry::Only(source) => versions.push(with_path(source)?),
            Entry::Identical(all) => {
                for source in all {
                    versions.push(with_path(source)?);
                }
            }
            Entry::Conflict(all) => versions = all,
        }
        let mut clean = Vec::new();
        for (source, path) in versions {
            if source != Source::Target && privacy::holds_secret(scrubber, &read(&path)?) {
                found.push((source, path));
            } else {
                clean.push((source, path));
            }
        }
        if let Some(value) = entry(clean)? {
            kept.insert(key, value);
        }
    }
    *entries = kept;
    Ok(found)
}

/// Writes the chosen versions into `target`, rebuilds its index and commits. Nothing is written
/// while a conflict has no pick. `state` takes the copy of the target made before the first
/// write and before every later one that replaces a file.
pub fn apply(
    entries: &BTreeMap<PathBuf, Entry>,
    picks: &BTreeMap<PathBuf, Source>,
    target: &Path,
    sources: &[(Source, PathBuf)],
    state: &Path,
) -> Result<MergeReport> {
    let mut entries = entries.clone();
    let secrets = screen(&mut entries, sources, target, &Scrubber::new(&[]))?;

    let mut chosen: Vec<(PathBuf, Source)> = Vec::new();
    let mut unpicked = Vec::new();
    for (key, value) in &entries {
        match value {
            Entry::Only(source) => chosen.push((key.clone(), source.clone())),
            Entry::Identical(all) if !all.contains(&Source::Target) => chosen.push((key.clone(), all[0].clone())),
            Entry::Identical(_) => {}
            Entry::Conflict(versions) => match picks.get(key) {
                Some(pick) if versions.iter().any(|(s, _)| s == pick) => chosen.push((key.clone(), pick.clone())),
                Some(pick) => bail!("{}: {pick} has no version to pick", key.display()),
                None => unpicked.push(key.display().to_string()),
            },
        }
    }
    ensure!(unpicked.is_empty(), "pick a version for every conflict first:\n  {}", unpicked.join("\n  "));

    let mut writes: BTreeMap<PathBuf, Vec<u8>> = BTreeMap::new();
    for (key, source) in chosen {
        let bytes = read(&source_path(&source, sources, target, &key)?)?;
        if fs::read(&key).ok().as_ref() != Some(&bytes) {
            writes.insert(key, bytes);
        }
    }
    if let Some((path, bytes)) = rebuilt_index(target, &writes)? {
        writes.insert(path, bytes);
    }
    // Refuse before the first write, not halfway.
    for path in writes.keys() {
        crate::fs_safe::memory_file_allowed(target, path)?;
    }

    let backup = if writes.is_empty() { None } else { back_up(target, state, writes.keys().any(|p| p.exists()))? };
    for (path, bytes) in &writes {
        index::write_memory(target, path, bytes, false)?;
    }
    let committed = commit(target)?;
    Ok(MergeReport { written: writes.into_keys().collect(), secrets, backup, committed })
}

/// The index with the text above the marker untouched and a fresh list of notes below it, or
/// `None` when it does not change.
fn rebuilt_index(target: &Path, writes: &BTreeMap<PathBuf, Vec<u8>>) -> Result<Option<(PathBuf, Vec<u8>)>> {
    let path = target.join(INDEX_FILE);
    let old = match fs::read(&path) {
        Ok(bytes) => Some(bytes),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
    };
    let mut all: BTreeMap<PathBuf, Vec<u8>> = BTreeMap::new();
    for note in notes(target)? {
        let bytes = read(&note)?;
        all.insert(note, bytes);
    }
    all.extend(writes.clone());
    if all.is_empty() {
        return Ok(None);
    }

    let mut head = match &old {
        Some(bytes) => {
            let marker = INDEX_MARKER.as_bytes();
            let end = bytes.windows(marker.len()).position(|w| w == marker).unwrap_or(bytes.len());
            bytes[..end].to_vec()
        }
        None => b"# Memory\n\n".to_vec(),
    };
    if !head.is_empty() && !head.ends_with(b"\n") {
        head.push(b'\n');
    }
    let scrubber = Scrubber::new(&[]);
    let mut list = format!("{INDEX_MARKER}\n\n");
    for (note, bytes) in &all {
        let rel = note.strip_prefix(target)?.to_string_lossy().into_owned();
        if rel.starts_with("auto/") || rel.starts_with("archive/") {
            continue;
        }
        let meta = frontmatter::parse(&String::from_utf8_lossy(bytes)).meta;
        if meta.status.as_deref().is_some_and(|s| !s.eq_ignore_ascii_case("active")) {
            continue;
        }
        let clean = |text: &str| scrubber.redact(text).0.split_whitespace().collect::<Vec<_>>().join(" ");
        let stem = note.file_stem().unwrap_or_default().to_string_lossy();
        let title = clean(meta.name.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or(&stem)).replace(['[', ']'], "");
        list.push_str(&format!("- [{title}]({rel})"));
        if let Some(description) = meta.description.as_deref().map(clean).filter(|d| !d.is_empty()) {
            list.push_str(&format!(" - {description}"));
        }
        list.push('\n');
    }
    head.extend_from_slice(list.as_bytes());
    Ok((old.as_ref() != Some(&head)).then_some((path, head)))
}

/// Copies the whole target aside when it has content and either was never copied or is about to
/// lose a file's current bytes.
fn back_up(target: &Path, state: &Path, replaces: bool) -> Result<Option<PathBuf>> {
    fn copy(from: &Path, to: &Path) -> Result<()> {
        fs::create_dir(to).with_context(|| format!("creating {}", to.display()))?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            let (from, to, kind) = (entry.path(), to.join(entry.file_name()), entry.file_type()?);
            if kind.is_dir() {
                copy(&from, &to)?;
            } else if kind.is_symlink() {
                std::os::unix::fs::symlink(fs::read_link(&from)?, &to)?;
            } else {
                fs::copy(&from, &to).with_context(|| format!("copying {}", from.display()))?;
            }
        }
        Ok(())
    }
    if fs::read_dir(target).map_or(true, |mut entries| entries.next().is_none()) {
        return Ok(None);
    }
    let root = state.join("memory-backups");
    let first = fs::read_dir(&root).map_or(true, |mut entries| entries.next().is_none());
    if !first && !replaces {
        return Ok(None);
    }
    fs::create_dir_all(&root).with_context(|| format!("creating {}", root.display()))?;
    let name = format!("{}-{}", chrono::Local::now().format("%Y%m%d-%H%M%S"), &uuid::Uuid::new_v4().simple().to_string()[..6]);
    let dir = root.join(name);
    copy(target, &dir)?;
    Ok(Some(dir))
}

/// Records the notes in the folder's own git repository, which has no remote. Notes that hold a
/// secret stay out of its history.
fn commit(target: &Path) -> Result<bool> {
    if !target.is_dir() {
        return Ok(false);
    }
    let git = || {
        let mut command = Command::new("git");
        command.current_dir(target).args(["-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false",
            "-c", "user.name=frag", "-c", "user.email=frag@localhost"]);
        crate::git::clear_git_env(&mut command);
        command
    };
    if !target.join(".git").exists() {
        crate::git::run_git(git(), &["init", "-q"], &[], None)?;
    }
    let scrubber = Scrubber::new(&[]);
    let mut paths = notes(target)?;
    paths.push(target.join(INDEX_FILE));
    let mut clean = Vec::new();
    for path in &paths {
        if path.is_file() && !privacy::holds_secret(&scrubber, &read(path)?) {
            clean.push(path.strip_prefix(target)?.as_os_str());
        }
    }
    if clean.is_empty() {
        return Ok(false);
    }
    crate::git::run_git(git(), &["add", "-f", "--"], &clean, None)?;
    let staged = crate::git::git_output(&mut git(), &["diff", "--cached", "--quiet"], &[] as &[&OsStr], None)?;
    if staged.status.success() {
        return Ok(false);
    }
    crate::git::run_git(git(), &["commit", "-q", "-m", "frag memory merge"], &[], None)?;
    Ok(true)
}

fn shown(scrubber: &Scrubber, bytes: &[u8]) -> Vec<String> {
    let text = scrubber.redact(&String::from_utf8_lossy(bytes)).0;
    crate::cli::plain(&text).lines().map(|l| l.replace('\t', "    ")).collect()
}

/// The differing part of the versions in columns: the common first and last lines are left out.
pub fn side_by_side(versions: &[(Source, PathBuf)], scrubber: &Scrubber) -> String {
    let texts: Vec<Vec<String>> = versions.iter().map(|(_, path)| shown(scrubber, &fs::read(path).unwrap_or_default())).collect();
    let shortest = texts.iter().map(Vec::len).min().unwrap_or(0);
    let same = |a: fn(&[String], usize) -> &String, i: usize| texts.iter().all(|t| a(t, i) == a(&texts[0], i));
    let start = (0..shortest).take_while(|&i| same(|t, i| &t[i], i)).count();
    let end = (0..shortest - start).take_while(|&i| same(|t, i| &t[t.len() - 1 - i], i)).count();
    let width = (120 / versions.len().max(1)).max(24) - 3;
    let row = |cells: Vec<&str>| {
        let cells: Vec<String> = cells.iter().map(|c| format!("{:<width$}", c.chars().take(width).collect::<String>())).collect();
        format!("    {}\n", cells.join(" | ").trim_end())
    };
    let mut out = String::new();
    for (i, (source, path)) in versions.iter().enumerate() {
        out.push_str(&format!("  [{}] {source}: {}\n", i + 1, crate::cli::plain(&path.display().to_string())));
    }
    let numbers: Vec<String> = (1..=versions.len()).map(|i| format!("[{i}]")).collect();
    out.push_str(&row(numbers.iter().map(String::as_str).collect()));
    let longest = texts.iter().map(|t| t.len() - start - end).max().unwrap_or(0);
    for line in 0..longest.min(SHOWN_LINES) {
        out.push_str(&row(texts.iter()
            .map(|t| if start + line < t.len() - end { t[start + line].as_str() } else { "" }).collect()));
    }
    if longest > SHOWN_LINES {
        out.push_str(&format!("    ... {} more differing lines, see the files\n", longest - SHOWN_LINES));
    }
    if longest == 0 {
        out.push_str("    (the lines are equal; line ends or bytes differ)\n");
    }
    out
}

/// What a merge would do: counts, notes found in one place only and the conflicts.
pub fn report(entries: &BTreeMap<PathBuf, Entry>, target: &Path, scrubber: &Scrubber) -> String {
    let rel = |key: &Path| crate::cli::plain(&key.strip_prefix(target).unwrap_or(key).display().to_string()).into_owned();
    let (mut identical, mut only, mut conflicts) = (0, String::new(), String::new());
    let (mut only_count, mut conflict_count) = (0, 0);
    for (key, entry) in entries {
        match entry {
            Entry::Identical(_) => identical += 1,
            Entry::Only(source) => {
                only_count += 1;
                only.push_str(&format!("  {source}: {}\n", rel(key)));
            }
            Entry::Conflict(versions) => {
                conflict_count += 1;
                conflicts.push_str(&format!("\nconflict: {}\n{}", rel(key), side_by_side(versions, scrubber)));
            }
        }
    }
    let mut out = format!("target {}\nidentical {identical}, only in one place {only_count}, conflicts {conflict_count}\n", target.display());
    if !only.is_empty() {
        out.push_str("\nonly in one place:\n");
        out.push_str(&only);
    }
    out.push_str(&conflicts);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    struct Env {
        _dir: tempfile::TempDir,
        home: PathBuf,
        target: PathBuf,
        state: PathBuf,
        sources: Vec<(Source, PathBuf)>,
    }

    fn env() -> Env {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let sources = vec![(Source::Frag, home.join("frag")), (Source::OpenCode, home.join("opencode"))];
        Env { target: home.join(".agents/memory"), state: home.join("state"), home, sources, _dir: dir }
    }

    fn put(path: PathBuf, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// Every file under `root` with its bytes.
    fn tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut out = BTreeMap::new();
        let mut dirs = vec![root.to_path_buf()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                if entry.file_type().unwrap().is_dir() {
                    dirs.push(entry.path());
                } else {
                    out.insert(entry.path(), fs::read(entry.path()).unwrap());
                }
            }
        }
        out
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let mut command = std::process::Command::new("git");
        command.current_dir(dir);
        crate::git::clear_git_env(&mut command);
        String::from_utf8(crate::git::run_git(command, args, &[], None).unwrap()).unwrap()
    }

    fn fixture() -> Env {
        let env = env();
        for root in ["frag", "opencode"] {
            for name in ["a.md", "b.md", "notes/c.md"] {
                put(env.home.join(root).join(name), name);
            }
        }
        put(env.home.join("frag/only-frag.md"), "frag only");
        put(env.home.join("opencode/only-opencode.md"), "opencode only");
        put(env.home.join("frag/clash.md"), "one");
        put(env.home.join("opencode/clash.md"), "two");
        put(env.home.join("frag/MEMORY.md"), "# old index");
        env
    }

    fn run(env: &Env, picks: &[(&str, Source)]) -> Result<MergeReport> {
        let picks = picks.iter().map(|(rel, source)| (env.target.join(rel), source.clone())).collect();
        apply(&scan(&env.sources, &env.target)?, &picks, &env.target, &env.sources, &env.state)
    }

    #[test]
    fn merge_counts() {
        let env = fixture();
        let entries = scan(&env.sources, &env.target).unwrap();
        let both = Entry::Identical(vec![Source::Frag, Source::OpenCode]);
        let expected = BTreeMap::from([
            (env.target.join("a.md"), both.clone()),
            (env.target.join("b.md"), both.clone()),
            (env.target.join("notes/c.md"), both),
            (env.target.join("only-frag.md"), Entry::Only(Source::Frag)),
            (env.target.join("only-opencode.md"), Entry::Only(Source::OpenCode)),
            (env.target.join("clash.md"), Entry::Conflict(vec![
                (Source::Frag, env.home.join("frag/clash.md")),
                (Source::OpenCode, env.home.join("opencode/clash.md")),
            ])),
        ]);
        assert_eq!(entries, expected);
        assert!(!env.target.exists(), "scan only reads");
    }

    #[test]
    fn apply_refuses_unpicked_conflicts() {
        let env = fixture();
        let err = run(&env, &[]).unwrap_err().to_string();
        assert!(err.contains("clash.md"), "{err}");
        assert!(!env.target.exists() && !env.state.exists());
        assert!(run(&env, &[("clash.md", Source::Codex)]).is_err());
        assert!(!env.target.exists());
    }

    #[test]
    fn sources_are_unchanged() {
        let env = fixture();
        let before = (tree(&env.home.join("frag")), tree(&env.home.join("opencode")));
        run(&env, &[("clash.md", Source::OpenCode)]).unwrap();
        assert_eq!((tree(&env.home.join("frag")), tree(&env.home.join("opencode"))), before);
        assert_eq!(fs::read(env.target.join("clash.md")).unwrap(), b"two");
        assert_eq!(fs::read(env.target.join("notes/c.md")).unwrap(), b"notes/c.md");
    }

    #[test]
    fn merge_twice_changes_nothing() {
        let env = fixture();
        let first = run(&env, &[("clash.md", Source::Frag)]).unwrap();
        assert!(first.committed && first.backup.is_none(), "an absent target needs no copy");
        // Git may refresh its own index file on a status check.
        let notes = || { let mut all = tree(&env.target); all.retain(|p, _| !p.starts_with(env.target.join(".git"))); (all, tree(&env.state)) };
        let before = notes();
        let second = run(&env, &[("clash.md", Source::Frag)]).unwrap();
        assert!(second.written.is_empty() && !second.committed && second.backup.is_none());
        assert_eq!(notes(), before);
        assert_eq!(git(&env.target, &["rev-list", "--count", "HEAD"]).trim(), "1");
        assert_eq!(git(&env.target, &["remote"]), "");
    }

    #[test]
    fn notes_with_secrets_are_reported_not_merged() {
        let env = env();
        put(env.home.join("frag/key.md"), "token ghp_1234567890abcdefghij1234");
        put(env.home.join("frag/clash.md"), "clean");
        put(env.home.join("opencode/clash.md"), "key=sk-1234567890abcdef1234");
        put(env.target.join("mine.md"), "DB_PASSWORD=hunter2hunter2");
        let report = run(&env, &[]).unwrap();
        assert_eq!(report.secrets, [
            (Source::OpenCode, env.home.join("opencode/clash.md")),
            (Source::Frag, env.home.join("frag/key.md")),
        ]);
        assert!(!env.target.join("key.md").exists());
        assert_eq!(fs::read(env.target.join("clash.md")).unwrap(), b"clean");
        // The user's own note stays on disk, but it does not go into git history or the index.
        assert_eq!(fs::read(env.target.join("mine.md")).unwrap(), b"DB_PASSWORD=hunter2hunter2");
        assert!(!git(&env.target, &["ls-files"]).contains("mine.md"));
        assert!(!fs::read_to_string(env.target.join("MEMORY.md")).unwrap().contains("hunter2"));
    }

    #[test]
    fn custom_patterns_screen_entries() {
        let env = env();
        put(env.home.join("frag/a.md"), "CUSTOM_AB12CD34");
        let mut entries = scan(&env.sources, &env.target).unwrap();
        let scrubber = Scrubber::new(&[r"CUSTOM_[A-Z0-9]{8}".to_string()]);
        let found = screen(&mut entries, &env.sources, &env.target, &scrubber).unwrap();
        assert_eq!(found, [(Source::Frag, env.home.join("frag/a.md"))]);
        assert!(entries.is_empty());
    }

    #[test]
    fn existing_target_survives_and_is_copied_aside_first() {
        let env = env();
        put(env.target.join("MEMORY.md"), "# Mine\n\n- [mine](mine.md)\n");
        put(env.target.join("mine.md"), "mine");
        put(env.target.join("both.md"), "target version");
        put(env.home.join("frag/both.md"), "frag version");
        put(env.home.join("frag/new.md"), "---\nname: New note\ndescription: why\n---\nbody\n");
        let before = tree(&env.target);
        assert!(run(&env, &[]).is_err(), "the existing note is a version of its own");

        let report = run(&env, &[("both.md", Source::Target)]).unwrap();
        assert_eq!(fs::read(env.target.join("mine.md")).unwrap(), b"mine");
        assert_eq!(fs::read(env.target.join("both.md")).unwrap(), b"target version");
        let index = fs::read_to_string(env.target.join("MEMORY.md")).unwrap();
        assert!(index.starts_with("# Mine\n\n- [mine](mine.md)\n"), "{index}");
        assert!(index.contains("- [New note](new.md) - why"), "{index}");
        let backup = report.backup.unwrap();
        assert!(backup.starts_with(&env.state));
        let copied: BTreeMap<_, _> = tree(&backup).into_iter()
            .map(|(path, bytes)| (env.target.join(path.strip_prefix(&backup).unwrap()), bytes)).collect();
        assert_eq!(copied, before);

        // A later pick that replaces a note copies the folder aside again.
        let report = run(&env, &[("both.md", Source::Frag)]).unwrap();
        assert_eq!(fs::read(report.backup.unwrap().join("both.md")).unwrap(), b"target version");
        assert_eq!(fs::read(env.target.join("both.md")).unwrap(), b"frag version");
    }

    #[test]
    fn claude_and_codex_notes_map_by_folder() {
        let env = env();
        let project = env.home.join("Projects/my.app");
        fs::create_dir_all(project.join(".git")).unwrap();
        put(project.join(".git/HEAD"), "ref: refs/heads/main");
        fs::create_dir_all(project.join("sub-dir")).unwrap();
        let claude = env.home.join(".claude/projects");
        for dir in [encode(&project), encode(&project.join("sub-dir")), encode(&env.home), encode(&env.home.join("Gone/x"))] {
            put(claude.join(&dir).join("memory").join(format!("n{}.md", dir.len())), &dir);
            put(claude.join(&dir).join("memory/MEMORY.md"), "index");
        }
        put(env.home.join(".codex/memories/c.md"), "codex");
        let mut sources = claude_sources(&claude);
        sources.push((Source::Codex, env.home.join(".codex/memories")));
        let report = apply(&scan(&sources, &env.target).unwrap(), &BTreeMap::new(), &env.target, &sources, &env.state).unwrap();
        let rel: Vec<String> = report.written.iter()
            .map(|p| p.strip_prefix(&env.target).unwrap().parent().unwrap().display().to_string()).collect();
        for expected in ["global", "projects/my-app", "projects/gone-x"] {
            assert!(rel.iter().any(|r| r == expected), "{expected}: {rel:?}");
        }
        assert_eq!(rel.iter().filter(|r| *r == "projects/my-app").count(), 2, "{rel:?}");
        assert_eq!(fs::read(env.target.join("global/c.md")).unwrap(), b"codex");
    }

    #[test]
    fn links_are_not_followed_or_written_through() {
        let env = env();
        put(env.home.join("secret/s.md"), "outside");
        fs::create_dir_all(env.home.join("frag")).unwrap();
        symlink(env.home.join("secret"), env.home.join("frag/link")).unwrap();
        assert!(scan(&env.sources, &env.target).unwrap().is_empty());
        put(env.home.join("frag/d/n.md"), "note");
        fs::create_dir_all(&env.target).unwrap();
        symlink(env.home.join("secret"), env.target.join("d")).unwrap();
        assert!(run(&env, &[]).is_err());
        assert!(!env.home.join("secret/n.md").exists());
    }

    #[test]
    fn a_target_that_is_also_a_source_is_read_once() {
        let env = env();
        put(env.target.join("a.md"), "a");
        symlink(&env.target, env.home.join("opencode")).unwrap();
        let entries = scan(&env.sources, &env.target).unwrap();
        assert_eq!(entries, BTreeMap::from([(env.target.join("a.md"), Entry::Only(Source::Target))]));
    }

    #[test]
    fn report_shows_conflicts_side_by_side_without_secrets() {
        let env = env();
        put(env.home.join("frag/clash.md"), "same\nleft\u{1b}\n");
        put(env.home.join("opencode/clash.md"), "same\nright ghp_1234567890abcdefghij1234\n");
        put(env.home.join("frag/only.md"), "x");
        let entries = scan(&env.sources, &env.target).unwrap();
        let text = report(&entries, &env.target, &Scrubber::new(&[]));
        assert!(text.contains("identical 0, only in one place 1, conflicts 1"), "{text}");
        assert!(text.lines().any(|l| l.contains("left") && l.contains("right")), "{text}");
        assert!(!text.contains("ghp_") && !text.contains('\u{1b}'), "{text}");
    }
}
