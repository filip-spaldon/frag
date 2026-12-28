//! The project in git: its state before and after a job, compared without touching `.git`.

use super::store::{Hidden, Seen, State, Store, paths, same};
use super::RefMove;
use crate::fs_safe::read_regular;
use crate::git::{clear_git_env, run_git};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

type Sides = (Option<Seen>, Option<Seen>);
/// Mode and object id as git prints them.
type Entry<'a> = (u32, &'a str);

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Project {
    pub top: PathBuf,
    /// The repository's own objects, read as an alternate.
    pub objects: PathBuf,
    pub format: String,
    /// What HEAD of this worktree pointed to, one line per move.
    log: PathBuf,
}

/// The project at one moment. `dirty` holds the files that differ from HEAD: there and in the folder.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Moment {
    head: Option<String>,
    branch: Option<String>,
    refs: BTreeMap<String, String>,
    dirty: BTreeMap<PathBuf, Sides>,
    log: u64,
    at: i64,
}

impl Moment {
    /// The files whose content frag has looked at, for the next look.
    pub fn known(&self) -> State {
        self.dirty.iter().filter_map(|(path, (_, seen))| Some((path.clone(), seen.clone()?))).collect()
    }
}

impl Project {
    /// The repository around `cwd`. One that holds the whole home, like versioned dotfiles, is no project.
    pub fn find(cwd: &Path, home: &Path) -> Option<Self> {
        // One question at a time: a path can hold a line break.
        let ask = |args: &[&str]| {
            let out = git(cwd, &[&["rev-parse", "--path-format=absolute"], args].concat(), None).ok()?;
            Some(String::from_utf8(out).ok()?.strip_suffix('\n')?.to_owned())
        };
        let (top, format) = (PathBuf::from(ask(&["--show-toplevel"])?), ask(&["--show-object-format"])?);
        let (objects, log) = (ask(&["--git-path", "objects"])?.into(), ask(&["--git-path", "logs/HEAD"])?.into());
        (!home.starts_with(&top)).then_some(Self { top, objects, format, log })
    }

    pub fn top(&self) -> &Path { &self.top }

    /// Whether a path is part of the project itself: not in `.git` and not in a repository inside it. A submodule itself is.
    pub fn holds(&self, path: &Path) -> bool {
        path.strip_prefix(&self.top).is_ok_and(|inside| inside.components().all(|part| part.as_os_str() != ".git"))
            && !path.ancestors().skip(1).take_while(|folder| *folder != self.top).any(|folder| folder.join(".git").exists())
    }

    /// Whether git leaves this file of the project out by an ignore rule. Git fails when it does not. The path is a whole one, so nothing
    /// in it is read as a pattern; this command takes no literal pathspecs.
    pub fn ignores(&self, path: &Path) -> bool {
        path.to_str().is_some_and(|path| self.git(&["--no-literal-pathspecs", "check-ignore", "--quiet", "--", path], None).is_ok())
    }

    fn git(&self, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>> { git(&self.top, args, input) }

    fn line(&self, args: &[&str]) -> Option<String> {
        String::from_utf8(self.git(args, None).ok()?).ok().map(|text| text.trim_end().to_owned())
    }

    /// The commits between two, if the second only goes on from the first.
    pub fn commits_between(&self, from: &str, to: &str) -> Option<u32> {
        let counts = self.line(&["rev-list", "--left-right", "--count", &format!("{from}...{to}"), "--"])?;
        let (left, right) = counts.split_once('\t')?;
        (left == "0").then(|| right.parse().ok()).flatten()
    }

    pub fn moment(&self, store: &Store, known: &State) -> Result<Moment> {
        let at = chrono::Utc::now().timestamp();
        let head = self.line(&["rev-parse", "--quiet", "--verify", "HEAD^{commit}"]);
        let refs = String::from_utf8_lossy(&self.git(&["for-each-ref", "--format=%(objectname) %(refname)"], None)?).lines()
            .filter_map(|line| line.split_once(' ')).map(|(oid, name)| (name.to_owned(), oid.to_owned())).collect();
        let base = self.tree(head.as_deref())?;
        let raw = self.git(&["diff-index", "--raw", "-z", "--no-renames", "--ignore-submodules=none", &base, "--"], None)?;
        let (mut dirty, mut files) = (BTreeMap::new(), BTreeSet::new());
        for (path, old, new) in self.entries(&raw) {
            let old = in_git(old);
            let seen = if new.0 == 0o160000 || new.0 == 0 && old.as_ref().is_some_and(|old| old.mode == 0o160000) {
                submodule(&path)
            } else if new.1.bytes().any(|byte| byte != b'0') {
                in_git(new)
            } else {
                files.insert(path.clone());
                None
            };
            dirty.insert(path, (old, seen));
        }
        let untracked = self.git(&["ls-files", "--others", "--exclude-standard", "-z"], None)?;
        for path in paths(&untracked).filter(|path| path.to_str().is_some_and(|path| !path.ends_with('/'))) {
            let path = self.top.join(path);
            files.insert(path.clone());
            dirty.entry(path).or_insert((None, None));
        }
        for (path, seen) in store.observe(files, known)? {
            if let Some(sides) = dirty.get_mut(&path) { sides.1 = seen; }
        }
        Ok(Moment { head, branch: self.line(&["symbolic-ref", "--quiet", "HEAD"]), refs, dirty, at,
            log: fs::metadata(&self.log).map_or(0, |meta| meta.len()) })
    }

    fn tree(&self, commit: Option<&str>) -> Result<String> {
        match commit {
            Some(commit) => Ok(commit.to_owned()),
            None => self.line(&["hash-object", "-t", "tree", "/dev/null"]).context("git has no empty tree"),
        }
    }

    /// Path, old and new side of git's raw output. A merge has several old sides; the first counts. The recorder is
    /// saved as JSON, so names that are not UTF-8 are left out.
    fn entries<'a>(&self, raw: &'a [u8]) -> Vec<(PathBuf, Entry<'a>, Entry<'a>)> {
        let mut fields = raw.split(|byte| *byte == 0);
        let mut out = Vec::new();
        while let (Some(meta), Some(path)) = (fields.next(), fields.next()) {
            let meta = std::str::from_utf8(meta).unwrap_or_default();
            let sides = meta.len() - meta.trim_start_matches(':').len();
            let parts: Vec<_> = meta[sides..].split(' ').collect();
            let side = |at: usize| Some((u32::from_str_radix(parts.get(at)?, 8).ok()?, *parts.get(sides + 1 + at)?));
            if let (Some(old), Some(new), Ok(path)) = (side(0), side(sides), std::str::from_utf8(path)) {
                out.push((self.top.join(path), old, new));
            }
        }
        out
    }

    fn sides(&self, raw: &[u8]) -> BTreeMap<PathBuf, Sides> {
        let mut out: BTreeMap<PathBuf, Sides> = BTreeMap::new();
        for (path, old, new) in self.entries(raw) {
            out.entry(path).or_insert((in_git(old), None)).1 = in_git(new);
        }
        out
    }

    /// The files the job changed. When HEAD moved, that is what differs from the new HEAD and what the job's own
    /// commits changed; other commits that came in are not its work.
    pub fn changes(&self, before: &Moment, after: &Moment) -> Result<BTreeMap<PathBuf, Sides>> {
        let since = |old: Option<&String>| -> Result<BTreeMap<PathBuf, Sides>> {
            if old == after.head.as_ref() { return Ok(BTreeMap::new()); }
            let (old, new) = (self.tree(old.map(String::as_str))?, self.tree(after.head.as_deref())?);
            Ok(self.sides(&self.git(&["diff-tree", "-r", "-z", "--raw", "--no-renames", &old, &new, "--"], None)?))
        };
        let moved = since(before.head.as_ref())?;
        let head: Vec<_> = after.head.iter().collect();
        let commits = self.commits(&head, before)?;
        let mut own = self.files_of(&commits)?;
        // An amended or rebased commit repeats files that its branch had before. A new branch or a detached HEAD
        // had none: there the commits sit on what was checked out for them.
        let visited = self.visited(before);
        let base = || commits.first().and_then(|oldest| self.line(&["rev-parse", "--quiet", "--verify", &format!("{oldest}^")]))
            .filter(|base| visited.contains(base));
        let tip = after.branch.as_ref().and_then(|branch| before.refs.get(branch)).cloned().or_else(base).or_else(|| before.head.clone());
        let tip = tip.as_ref();
        let other = if tip == before.head.as_ref() { None } else { Some(since(tip)?) };
        own.retain(|path, _| other.as_ref().unwrap_or(&moved).contains_key(path) || before.dirty.contains_key(path));
        for (path, sides) in self.files_of(&self.commits(&self.left_branches(before, after), before)?)? { own.entry(path).or_insert(sides); }
        let candidates: BTreeSet<_> = before.dirty.keys().chain(after.dirty.keys()).chain(own.keys()).collect();
        Ok(candidates.into_iter().filter_map(|path| {
            let (was, is, own, moved) = (before.dirty.get(path), after.dirty.get(path), own.get(path), moved.get(path));
            let old = was.map(|sides| &sides.1).or(own.map(|sides| &sides.0)).or(is.map(|sides| &sides.0))?;
            let new = is.or(own).or(moved).map(|sides| &sides.1).or(was.map(|sides| &sides.0))?;
            (!same(old.as_ref(), new.as_ref())).then(|| (path.clone(), (old.clone(), new.clone())))
        }).collect())
    }

    /// Commits on branches that this worktree had checked out during the job and left again.
    fn left_branches<'a>(&self, before: &Moment, after: &'a Moment) -> Vec<&'a String> {
        let visited = self.visited(before);
        after.refs.iter().filter(|(name, oid)| before.refs.get(*name) != Some(*oid) && after.head.as_ref() != Some(*oid)
            && visited.contains(*oid)).map(|(_, oid)| oid).collect()
    }

    /// What HEAD of this worktree has pointed to since `before`.
    fn visited(&self, before: &Moment) -> BTreeSet<String> {
        let log = read_regular(&self.log, u64::MAX).map_or_else(|_| Vec::new(), |(_, log)| log);
        let log = String::from_utf8_lossy(log.get(before.log as usize..).unwrap_or_default()).into_owned();
        log.lines().filter_map(|line| line.split(' ').nth(1)).map(str::to_owned).collect()
    }

    /// The commits made since `before` that lead to `tips`, oldest first.
    fn commits(&self, tips: &[&String], before: &Moment) -> Result<Vec<String>> {
        let known = before.refs.iter().filter(|(name, _)| name.starts_with("refs/heads/") || name.starts_with("refs/remotes/"))
            .map(|(_, oid)| oid).chain(&before.head);
        let input: String = tips.iter().map(|oid| format!("{oid}\n")).chain(known.map(|oid| format!("^{oid}\n"))).collect();
        if tips.is_empty() { return Ok(Vec::new()); }
        let list = self.git(&["rev-list", "--timestamp", "--reverse", "--topo-order", "--stdin"], Some(input.as_bytes()))?;
        Ok(String::from_utf8_lossy(&list).lines().filter_map(|line| line.split_once(' '))
            .filter(|(time, _)| time.parse::<i64>().is_ok_and(|time| time >= before.at)).map(|(_, oid)| oid.to_owned()).collect())
    }

    /// The files of commits: oldest old side, newest new side.
    fn files_of(&self, commits: &[String]) -> Result<BTreeMap<PathBuf, Sides>> {
        if commits.is_empty() { return Ok(BTreeMap::new()); }
        let input: String = commits.iter().map(|oid| format!("{oid}\n")).collect();
        Ok(self.sides(&self.git(&["diff-tree", "-r", "-z", "--raw", "-c", "--root", "--no-renames", "--no-commit-id", "--stdin"],
            Some(input.as_bytes()))?))
    }
}

pub(super) fn ref_moves(before: &Moment, after: &Moment) -> Vec<RefMove> {
    let place = |moment: &Moment| moment.branch.clone().or_else(|| moment.head.clone());
    let head = RefMove { name: "HEAD".into(), from: place(before), to: place(after), commits: None };
    let names: BTreeSet<_> = before.refs.keys().chain(after.refs.keys()).collect();
    std::iter::once(head).chain(names.into_iter().map(|name| RefMove { name: name.clone(), from: before.refs.get(name).cloned(),
        to: after.refs.get(name).cloned(), commits: None })).filter(|moved| moved.from != moved.to).collect()
}

fn in_git((mode, oid): Entry) -> Option<Seen> { (mode != 0).then(|| Seen::stored(mode, oid.into())) }

/// A submodule is its commit, and a mark when files inside differ from it.
fn submodule(path: &Path) -> Option<Seen> {
    if !path.join(".git").exists() { return None; }
    let head = String::from_utf8(git(path, &["rev-parse", "--verify", "HEAD"], None).ok()?).ok()?;
    let clean = git(path, &["status", "--porcelain", "--untracked-files=normal"], None).is_ok_and(|status| status.is_empty());
    let mut seen = Seen::stored(0o160000, head.trim_end().into());
    seen.hidden = (!clean).then_some(Hidden::Submodule);
    Some(seen)
}

/// The other working copies of the repository that a folder belongs to. None of a folder without git.
pub(crate) fn worktrees(project: &Path) -> Vec<PathBuf> {
    let list = git(project, &["worktree", "list", "--porcelain", "-z"], None).unwrap_or_default();
    // The first one is the repository itself.
    list.split(|byte| *byte == 0).filter_map(|line| std::str::from_utf8(line).ok()?.strip_prefix("worktree ")).skip(1).map(PathBuf::from).filter(|tree| tree != project && tree.is_dir()).collect()
}

/// Git in the user's repository, for reading only.
pub(super) fn git(cwd: &Path, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>> {
    let mut cmd = Command::new("git");
    clear_git_env(&mut cmd);
    cmd.current_dir(cwd).env("GIT_OPTIONAL_LOCKS", "0").env("GIT_NO_LAZY_FETCH", "1").env("GIT_TERMINAL_PROMPT", "0")
        .args(["--literal-pathspecs", "-c", "core.fsmonitor=false", "-c", "core.quotePath=false", "-c", "gc.auto=0"]);
    run_git(cmd, args, &[], input)
}
