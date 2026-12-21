//! Pure permission policy for crew roles across all agents (design §6.4).
//!
//! No I/O except resolving symlinks when comparing paths against the project root.

use crate::crew::def::{Access, Mode};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

const MAX_SYMLINK_HOPS: usize = 40;
const MAX_PARSE_DEPTH: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OwnedKind {
    Read(PathBuf),
    Edit(Vec<PathBuf>),
    Command(String),
    Tool { server: String, name: String },
    Network(String),
    Delegate,
    Unknown,
}

impl OwnedKind {
    pub fn as_kind(&self) -> Kind<'_> {
        match self {
            Self::Read(path) => Kind::Read(path.as_path()),
            Self::Edit(paths) => Kind::Edit(paths.as_slice()),
            Self::Command(cmd) => Kind::Command(cmd.as_str()),
            Self::Tool { server, name } => Kind::Tool { server: server.as_str(), name: name.as_str() },
            Self::Network(target) => Kind::Network(target.as_str()),
            Self::Delegate => Kind::Delegate,
            Self::Unknown => Kind::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnedRequest {
    pub kind: OwnedKind,
    pub cwd: PathBuf,
    pub agent_note: Option<String>,
}

impl OwnedRequest {
    pub fn as_request<'a>(&'a self, project: &'a Path) -> Request<'a> {
        Request { kind: self.kind.as_kind(), cwd: self.cwd.as_path(), project }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind<'a> {
    Read(&'a Path),
    Edit(&'a [PathBuf]),
    Command(&'a str),
    Tool { server: &'a str, name: &'a str },
    Network(&'a str),
    Delegate,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Request<'a> {
    pub kind: Kind<'a>,
    pub cwd: &'a Path,
    pub project: &'a Path,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    Read,
    OwnTool,
    Delegate,
    EditInside,
    CommandInside,
    Unclear,
    Outside,
    Sensitive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Refuse(&'static str),
    Card,
    Agent,
}

/// Classify a permission request without side effects (except symlink resolution).
pub fn classify(request: &Request) -> Class {
    match request.kind {
        Kind::Read(path) => {
            if is_inside_project(path, request.cwd, request.project) {
                Class::Read
            } else {
                Class::Outside
            }
        }
        Kind::Edit(paths) => {
            if paths.is_empty() {
                return Class::Unclear;
            }
            for path in paths {
                if !is_inside_project(path, request.cwd, request.project)
                    || touches_git_dir(path, request.cwd, request.project)
                {
                    return Class::Outside;
                }
            }
            Class::EditInside
        }
        Kind::Command(cmd) => classify_command(cmd, Some(request.cwd), request.project, 0),
        Kind::Tool { server, name } => classify_tool(server, name),
        Kind::Network(_) => Class::Outside,
        Kind::Delegate => Class::Delegate,
        Kind::Unknown => Class::Unclear,
    }
}

/// Decide a classified request against mode and access (design §6.4).
pub fn decide(mode: Mode, access: Access, class: Class) -> Verdict {
    if matches!(class, Class::Read | Class::OwnTool | Class::Delegate) {
        return Verdict::Allow;
    }
    if access == Access::Read {
        return Verdict::Refuse("role has read-only access");
    }
    match mode {
        Mode::Plan => Verdict::Refuse("crew is in plan mode"),
        Mode::Bypass => Verdict::Allow,
        Mode::Ask => Verdict::Card,
        Mode::Edits => match class {
            Class::EditInside => Verdict::Allow,
            _ => Verdict::Card,
        },
        Mode::Auto => match class {
            Class::EditInside | Class::CommandInside => Verdict::Allow,
            Class::Unclear => match access {
                Access::Write => Verdict::Agent,
                Access::Tests => Verdict::Card,
                Access::Read => Verdict::Refuse("role has read-only access"),
            },
            Class::Outside | Class::Sensitive => Verdict::Card,
            Class::Read | Class::OwnTool | Class::Delegate => Verdict::Allow,
        },
    }
}

/// Decide a class for a role, enforcing the role's `subagents` switch on `Class::Delegate`.
pub fn decide_for_role(mode: Mode, access: Access, subagents: bool, class: Class) -> Verdict {
    if class == Class::Delegate && !subagents {
        return Verdict::Refuse("subagents are disabled for this role");
    }
    decide(mode, access, class)
}

/// Classify and decide a full request for a role, enforcing `subagents`, `Access::Tests` file
/// scoping, and keeping `Kind::Unknown` as a `Card` in `Auto` (Review focus 2).
pub fn decide_request(mode: Mode, access: Access, subagents: bool, request: &Request) -> Verdict {
    let class = classify(request);
    let mut verdict = decide_for_role(mode, access, subagents, class);
    if matches!(request.kind, Kind::Unknown) && verdict == Verdict::Agent {
        verdict = Verdict::Card;
    }
    if access == Access::Tests && verdict == Verdict::Allow {
        match request.kind {
            Kind::Edit(paths) => {
                let all_tests = !paths.is_empty()
                    && paths.iter().all(|p| is_project_test_file(p, request.cwd, request.project));
                if !all_tests {
                    verdict = Verdict::Card;
                }
            }
            Kind::Command(_) if class == Class::EditInside => {
                verdict = Verdict::Card;
            }
            _ => {}
        }
    }
    verdict
}

/// Whether `path` looks like a test file for `Access::Tests`.
///
/// Matches `tests/`, `test/`, `__tests__/`, `spec/`, `*_test.*`, `*.test.*`, `*.spec.*`,
/// `test_*.*`, `*_tests.rs`. Rejects `.git` and `..` traversal.
pub fn test_file(path: &Path) -> bool {
    let mut components = Vec::new();
    for c in path.components() {
        match c {
            Component::ParentDir => return false,
            Component::Normal(part) => {
                let Some(s) = part.to_str() else { return false };
                if s == ".git" {
                    return false;
                }
                components.push(s);
            }
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    let Some((&file_name, dirs)) = components.split_last() else {
        return false;
    };
    if dirs.iter().any(|d| matches!(*d, "tests" | "test" | "__tests__" | "spec")) {
        return true;
    }
    is_test_filename(file_name)
}

fn is_test_filename(name: &str) -> bool {
    if name.ends_with("_tests.rs") && name.len() > "_tests.rs".len() {
        return true;
    }
    if let Some(rest) = name.strip_prefix("test_")
        && let Some((stem, ext)) = rest.rsplit_once('.')
        && !stem.is_empty()
        && !ext.is_empty()
    {
        return true;
    }
    if let Some((stem, ext)) = name.rsplit_once('.')
        && !ext.is_empty()
        && stem.ends_with("_test")
        && stem.len() > "_test".len()
    {
        return true;
    }
    for marker in [".test.", ".spec."] {
        if let Some((before, after)) = name.split_once(marker)
            && !before.is_empty()
            && !after.is_empty()
        {
            return true;
        }
    }
    false
}

fn is_project_test_file(path: &Path, cwd: &Path, project: &Path) -> bool {
    let Some(proj) = resolve_path(project) else { return false };
    let Some(target) = resolve_under(path, cwd) else { return false };
    let Ok(rel) = target.strip_prefix(&proj) else { return false };
    test_file(rel)
}

fn classify_tool(server: &str, name: &str) -> Class {
    if server.is_empty() {
        return match name {
            "Agent" | "Task" | "invoke_subagent" | "spawn_agent" => Class::Delegate,
            _ => Class::Unclear,
        };
    }
    if name.is_empty() {
        return Class::Unclear;
    }
    if server == "frag-crew" {
        return if name.starts_with("crew_") { Class::OwnTool } else { Class::Unclear };
    }
    if server == "frag" || is_legacy_frag_server(server) {
        if name == "memory_write" {
            return Class::Outside;
        }
        if name.starts_with("crew_")
            || name.starts_with("history_")
            || name.starts_with("session_")
            || name.starts_with("project_")
            || name.starts_with("skill_")
            || matches!(name, "memory_query" | "memory_read" | "memory_topic" | "memory_feedback")
        {
            return Class::OwnTool;
        }
        return Class::Unclear;
    }
    Class::Outside
}

fn is_legacy_frag_server(server: &str) -> bool {
    server
        .strip_prefix("frag_")
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_hexdigit()))
}

// ---------------------------------------------------------------------------
// Path resolution (symlinks + dots, works for existing and non-existing paths)
// ---------------------------------------------------------------------------

fn resolve_path(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut hops = 0usize;
    let mut resolved = PathBuf::new();
    apply_components(&mut resolved, path, &mut hops)?;
    Some(resolved)
}

fn apply_components(resolved: &mut PathBuf, path: &Path, hops: &mut usize) -> Option<()> {
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => resolved.push(p.as_os_str()),
            Component::RootDir => {
                resolved.clear();
                resolved.push(Component::RootDir);
            }
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(part) => {
                resolved.push(part);
                match fs::symlink_metadata(&*resolved) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        *hops += 1;
                        if *hops > MAX_SYMLINK_HOPS {
                            return None;
                        }
                        let target = fs::read_link(&*resolved).ok()?;
                        if target.is_absolute() {
                            resolved.clear();
                        } else {
                            resolved.pop();
                        }
                        apply_components(resolved, &target, hops)?;
                    }
                    Ok(_) => {}
                    Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
                    Err(_) => return None,
                }
            }
        }
    }
    Some(())
}

fn has_tilde_prefix(path: &Path) -> bool {
    path.to_str().is_some_and(|s| s.starts_with('~'))
}

fn has_glob_with_parent(path: &Path) -> bool {
    let Some(s) = path.to_str() else { return false };
    let has_glob = s.contains('*') || s.contains('?') || s.contains('[');
    has_glob && path.components().any(|c| matches!(c, Component::ParentDir))
}

fn resolve_under(path: &Path, cwd: &Path) -> Option<PathBuf> {
    if has_tilde_prefix(path) || has_glob_with_parent(path) {
        return None;
    }
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        if !cwd.is_absolute() {
            return None;
        }
        cwd.join(path)
    };
    resolve_path(&joined)
}

fn is_inside_project(path: &Path, cwd: &Path, project: &Path) -> bool {
    let Some(proj) = resolve_path(project) else { return false };
    let Some(target) = resolve_under(path, cwd) else { return false };
    target.starts_with(&proj)
}

fn is_cwd_inside_project(cwd: Option<&Path>, project: &Path) -> bool {
    let Some(cwd) = cwd else { return false };
    let Some(proj) = resolve_path(project) else { return false };
    let Some(res_cwd) = resolve_path(cwd) else { return false };
    res_cwd.starts_with(&proj)
}

fn touches_git_dir(path: &Path, cwd: &Path, project: &Path) -> bool {
    let Some(proj) = resolve_path(project) else { return true };
    let Some(target) = resolve_under(path, cwd) else { return true };
    match target.strip_prefix(&proj) {
        Ok(rel) => rel.components().any(|c| c.as_os_str() == ".git"),
        Err(_) => true,
    }
}

// ---------------------------------------------------------------------------
// Shell lexer and command classifier
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Embedded {
    /// `$(...)`, `(...)`, or `<(...)`: classified recursively with current cwd.
    Command(String),
    /// `` `...` `` or `>(...)`: never `Read` (floor `Unclear`), inner still classified for `Outside`/`Sensitive`.
    Unsafe(String),
}

#[derive(Debug, Clone)]
struct Word {
    text: String,
    dynamic: bool,
    quoted: bool,
    is_proc_sub_in: bool,
    embedded: Vec<Embedded>,
    floor: Class,
}

impl Word {
    fn new() -> Self {
        Self {
            text: String::new(),
            dynamic: false,
            quoted: false,
            is_proc_sub_in: false,
            embedded: Vec::new(),
            floor: Class::Read,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RedirectKind {
    Read,
    Write,
    FdDup,
    HereDoc,
    HereString,
}

#[derive(Debug, Clone)]
struct Redirect {
    kind: RedirectKind,
    target: Option<Word>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sep {
    Seq,
    Pipe,
    Bg,
}

#[derive(Debug, Clone)]
struct SimpleCmd {
    words: Vec<Word>,
    redirects: Vec<Redirect>,
    subshells: Vec<String>,
    sep_after: Option<Sep>,
}

impl SimpleCmd {
    fn new() -> Self {
        Self {
            words: Vec::new(),
            redirects: Vec::new(),
            subshells: Vec::new(),
            sep_after: None,
        }
    }

    fn is_empty(&self) -> bool {
        self.words.is_empty() && self.redirects.is_empty() && self.subshells.is_empty()
    }
}

fn classify_command(cmd: &str, initial_cwd: Option<&Path>, project: &Path, depth: usize) -> Class {
    if depth > MAX_PARSE_DEPTH || cmd.trim().is_empty() {
        return Class::Unclear;
    }
    let (cmds, parse_floor) = parse_shell(cmd);
    if cmds.is_empty() {
        return parse_floor.max(Class::Unclear);
    }

    let mut strictest = parse_floor;
    let mut cur_cwd: Option<PathBuf> = initial_cwd.map(Path::to_path_buf);

    for sc in &cmds {
        for sub in &sc.subshells {
            strictest = strictest.max(classify_command(sub, cur_cwd.as_deref(), project, depth + 1));
        }
        for w in &sc.words {
            strictest = strictest.max(classify_word_embedded(w, cur_cwd.as_deref(), project, depth));
        }
        for r in &sc.redirects {
            if let Some(t) = &r.target {
                strictest = strictest.max(classify_word_embedded(t, cur_cwd.as_deref(), project, depth));
            }
            strictest = strictest.max(classify_redirect(r, cur_cwd.as_deref(), project));
        }

        let (cmd_class, next_cwd) = classify_simple_cmd(sc, cur_cwd.as_deref(), project, depth);
        strictest = strictest.max(cmd_class);

        if sc.sep_after == Some(Sep::Seq)
            && let Some(new_cwd) = next_cwd
        {
            cur_cwd = new_cwd;
        }
    }

    strictest
}

fn classify_word_embedded(w: &Word, cwd: Option<&Path>, project: &Path, depth: usize) -> Class {
    let mut c = w.floor;
    for emb in &w.embedded {
        match emb {
            Embedded::Command(inner) => {
                c = c.max(classify_command(inner, cwd, project, depth + 1));
            }
            Embedded::Unsafe(inner) => {
                c = c.max(Class::Unclear).max(classify_command(inner, cwd, project, depth + 1));
            }
        }
    }
    c
}

fn classify_redirect(r: &Redirect, cwd: Option<&Path>, project: &Path) -> Class {
    match r.kind {
        RedirectKind::FdDup => Class::Read,
        RedirectKind::HereDoc => Class::Unclear,
        RedirectKind::HereString => {
            if r.target.is_some() { Class::Read } else { Class::Unclear }
        }
        RedirectKind::Read => {
            let Some(w) = &r.target else { return Class::Unclear };
            if w.text == "/dev/null" && !w.dynamic {
                return Class::Read;
            }
            if w.dynamic {
                return Class::Unclear;
            }
            let Some(cwd) = cwd else { return Class::Outside };
            if is_inside_project(Path::new(&w.text), cwd, project) {
                Class::Read
            } else {
                Class::Outside
            }
        }
        RedirectKind::Write => {
            let Some(w) = &r.target else { return Class::Unclear };
            if w.text == "/dev/null" && !w.dynamic {
                return Class::Read;
            }
            classify_write_target_word(w, cwd, project)
        }
    }
}

fn classify_write_target_word(w: &Word, cwd: Option<&Path>, project: &Path) -> Class {
    if w.dynamic || w.text.is_empty() {
        return Class::Unclear;
    }
    let Some(cwd) = cwd else { return Class::Outside };
    let path = Path::new(&w.text);
    if is_inside_project(path, cwd, project) && !touches_git_dir(path, cwd, project) {
        Class::EditInside
    } else {
        Class::Outside
    }
}

fn parse_shell(input: &str) -> (Vec<SimpleCmd>, Class) {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut cmds = Vec::new();
    let mut cur = SimpleCmd::new();
    let mut floor = Class::Read;

    while i < len {
        while i < len && matches!(bytes[i], b' ' | b'\t' | b'\r') {
            i += 1;
        }
        if i >= len {
            break;
        }

        if bytes[i] == b'\\' && i + 1 < len && bytes[i + 1] == b'\n' {
            i += 2;
            continue;
        }

        if bytes[i] == b'#' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        if bytes[i] == b'\n' {
            i += 1;
            finish_cmd(&mut cmds, &mut cur, Some(Sep::Seq));
            continue;
        }
        if bytes[i] == b';' {
            if i + 1 < len && matches!(bytes[i + 1], b';' | b'&') {
                floor = floor.max(Class::Unclear);
                i += 2;
            } else {
                i += 1;
            }
            finish_cmd(&mut cmds, &mut cur, Some(Sep::Seq));
            continue;
        }
        if bytes[i] == b'&' {
            if i + 1 < len && bytes[i + 1] == b'&' {
                i += 2;
                finish_cmd(&mut cmds, &mut cur, Some(Sep::Seq));
                continue;
            }
            if i + 1 < len && bytes[i + 1] == b'>' {
                i += 2;
                if i < len && bytes[i] == b'>' {
                    i += 1;
                }
                let target = read_redirect_target(input, &mut i, &mut floor);
                cur.redirects.push(Redirect { kind: RedirectKind::Write, target });
                continue;
            }
            i += 1;
            finish_cmd(&mut cmds, &mut cur, Some(Sep::Bg));
            continue;
        }
        if bytes[i] == b'|' {
            if i + 1 < len && bytes[i + 1] == b'|' {
                i += 2;
                finish_cmd(&mut cmds, &mut cur, Some(Sep::Seq));
                continue;
            }
            if i + 1 < len && bytes[i + 1] == b'&' {
                i += 2;
                finish_cmd(&mut cmds, &mut cur, Some(Sep::Pipe));
                continue;
            }
            i += 1;
            finish_cmd(&mut cmds, &mut cur, Some(Sep::Pipe));
            continue;
        }

        if bytes[i] == b'(' {
            i += 1;
            if let Some(inner) = read_balanced_paren(input, &mut i) {
                cur.subshells.push(inner.to_string());
            } else {
                floor = floor.max(Class::Unclear);
                break;
            }
            continue;
        }
        if bytes[i] == b')' {
            floor = floor.max(Class::Unclear);
            i += 1;
            continue;
        }

        if bytes[i] == b'<' && i + 1 < len && bytes[i + 1] == b'(' {
            i += 2;
            if let Some(inner) = read_balanced_paren(input, &mut i) {
                let mut w = Word::new();
                w.is_proc_sub_in = true;
                w.embedded.push(Embedded::Command(inner.to_string()));
                cur.words.push(w);
            } else {
                floor = floor.max(Class::Unclear);
                break;
            }
            continue;
        }
        if bytes[i] == b'>' && i + 1 < len && bytes[i + 1] == b'(' {
            i += 2;
            if let Some(inner) = read_balanced_paren(input, &mut i) {
                let mut w = Word::new();
                w.dynamic = true;
                w.embedded.push(Embedded::Unsafe(inner.to_string()));
                cur.words.push(w);
            } else {
                floor = floor.max(Class::Unclear);
                break;
            }
            continue;
        }

        if bytes[i] == b'>' || bytes[i] == b'<' {
            let redir = parse_redirect(input, &mut i, &mut floor);
            cur.redirects.push(redir);
            continue;
        }

        if let Some(fd_end) = fd_prefix_before_redirect(bytes, i) {
            i = fd_end;
            let redir = parse_redirect(input, &mut i, &mut floor);
            cur.redirects.push(redir);
            continue;
        }

        match read_word(input, &mut i, &mut floor) {
            Some(word) => cur.words.push(word),
            None => {
                floor = floor.max(Class::Unclear);
                break;
            }
        }
    }

    finish_cmd(&mut cmds, &mut cur, None);
    (cmds, floor)
}

fn finish_cmd(cmds: &mut Vec<SimpleCmd>, cur: &mut SimpleCmd, sep: Option<Sep>) {
    if !cur.is_empty() {
        cur.sep_after = sep;
        cmds.push(std::mem::replace(cur, SimpleCmd::new()));
    }
}

fn fd_prefix_before_redirect(bytes: &[u8], start: usize) -> Option<usize> {
    let mut j = start;
    while j < bytes.len() && bytes[j].is_ascii_digit() {
        j += 1;
    }
    if j > start && j < bytes.len() && matches!(bytes[j], b'>' | b'<') {
        if j + 1 < bytes.len() && bytes[j + 1] == b'(' {
            return None;
        }
        Some(j)
    } else {
        None
    }
}

fn parse_redirect(input: &str, i: &mut usize, floor: &mut Class) -> Redirect {
    let bytes = input.as_bytes();
    let len = bytes.len();
    if bytes[*i] == b'>' {
        *i += 1;
        if *i < len && bytes[*i] == b'&' {
            *i += 1;
            let target = read_redirect_target(input, i, floor);
            let is_fd = target.as_ref().is_some_and(|w| {
                !w.dynamic && !w.quoted && (w.text == "-" || (!w.text.is_empty() && w.text.bytes().all(|b| b.is_ascii_digit())))
            });
            return Redirect {
                kind: if is_fd { RedirectKind::FdDup } else { RedirectKind::Write },
                target,
            };
        }
        if *i < len && matches!(bytes[*i], b'>' | b'|') {
            *i += 1;
        }
        let target = read_redirect_target(input, i, floor);
        return Redirect { kind: RedirectKind::Write, target };
    }
    *i += 1;
    if *i < len && bytes[*i] == b'<' {
        *i += 1;
        if *i < len && bytes[*i] == b'<' {
            *i += 1;
            let target = read_redirect_target(input, i, floor);
            return Redirect { kind: RedirectKind::HereString, target };
        }
        if *i < len && bytes[*i] == b'-' {
            *i += 1;
        }
        let target = read_redirect_target(input, i, floor);
        return Redirect { kind: RedirectKind::HereDoc, target };
    }
    if *i < len && bytes[*i] == b'&' {
        *i += 1;
        let target = read_redirect_target(input, i, floor);
        let is_fd = target.as_ref().is_some_and(|w| {
            !w.dynamic && !w.quoted && (w.text == "-" || (!w.text.is_empty() && w.text.bytes().all(|b| b.is_ascii_digit())))
        });
        return Redirect {
            kind: if is_fd { RedirectKind::FdDup } else { RedirectKind::Read },
            target,
        };
    }
    if *i < len && bytes[*i] == b'>' {
        *i += 1;
        let target = read_redirect_target(input, i, floor);
        return Redirect { kind: RedirectKind::Write, target };
    }
    let target = read_redirect_target(input, i, floor);
    Redirect { kind: RedirectKind::Read, target }
}

fn read_redirect_target(input: &str, i: &mut usize, floor: &mut Class) -> Option<Word> {
    let bytes = input.as_bytes();
    while *i < bytes.len() && matches!(bytes[*i], b' ' | b'\t') {
        *i += 1;
    }
    if *i >= bytes.len() || is_meta_char(bytes[*i]) {
        *floor = (*floor).max(Class::Unclear);
        return None;
    }
    read_word(input, i, floor)
}

fn is_meta_char(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'|' | b'<' | b'>' | b'(' | b')')
}

fn read_word(input: &str, i: &mut usize, floor: &mut Class) -> Option<Word> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut word = Word::new();

    while *i < len && !is_meta_char(bytes[*i]) {
        match bytes[*i] {
            b'\'' => {
                word.quoted = true;
                *i += 1;
                let start = *i;
                while *i < len && bytes[*i] != b'\'' {
                    *i += 1;
                }
                if *i >= len {
                    *floor = (*floor).max(Class::Unclear);
                    return None;
                }
                word.text.push_str(&input[start..*i]);
                *i += 1;
            }
            b'"' => {
                word.quoted = true;
                *i += 1;
                if !read_double_quoted(input, i, &mut word, floor) {
                    return None;
                }
            }
            b'\\' => {
                *i += 1;
                if *i >= len {
                    *floor = (*floor).max(Class::Unclear);
                    return None;
                }
                if bytes[*i] == b'\n' {
                    *i += 1;
                    continue;
                }
                let ch = input[*i..].chars().next()?;
                word.text.push(ch);
                *i += ch.len_utf8();
            }
            b'`' => {
                *i += 1;
                let Some(inner) = read_backticks(input, i) else {
                    *floor = (*floor).max(Class::Unclear);
                    return None;
                };
                word.dynamic = true;
                word.embedded.push(Embedded::Unsafe(inner));
            }
            b'$' => {
                if !read_dollar(input, i, &mut word, floor, false) {
                    return None;
                }
            }
            _ => {
                let ch = input[*i..].chars().next()?;
                word.text.push(ch);
                *i += ch.len_utf8();
            }
        }
    }

    Some(word)
}

fn read_double_quoted(input: &str, i: &mut usize, word: &mut Word, floor: &mut Class) -> bool {
    let bytes = input.as_bytes();
    let len = bytes.len();
    while *i < len && bytes[*i] != b'"' {
        match bytes[*i] {
            b'\\' => {
                *i += 1;
                if *i >= len {
                    *floor = (*floor).max(Class::Unclear);
                    return false;
                }
                match bytes[*i] {
                    b'"' | b'\\' | b'$' | b'`' => {
                        word.text.push(bytes[*i] as char);
                        *i += 1;
                    }
                    b'\n' => {
                        *i += 1;
                    }
                    _ => {
                        word.text.push('\\');
                        let Some(ch) = input[*i..].chars().next() else { return false };
                        word.text.push(ch);
                        *i += ch.len_utf8();
                    }
                }
            }
            b'`' => {
                *i += 1;
                let Some(inner) = read_backticks(input, i) else {
                    *floor = (*floor).max(Class::Unclear);
                    return false;
                };
                word.dynamic = true;
                word.embedded.push(Embedded::Unsafe(inner));
            }
            b'$' => {
                if !read_dollar(input, i, word, floor, true) {
                    return false;
                }
            }
            _ => {
                let Some(ch) = input[*i..].chars().next() else { return false };
                word.text.push(ch);
                *i += ch.len_utf8();
            }
        }
    }
    if *i >= len {
        *floor = (*floor).max(Class::Unclear);
        return false;
    }
    *i += 1;
    true
}

fn read_dollar(input: &str, i: &mut usize, word: &mut Word, floor: &mut Class, in_double_quotes: bool) -> bool {
    let bytes = input.as_bytes();
    let len = bytes.len();
    *i += 1;
    if *i >= len {
        word.text.push('$');
        return true;
    }
    match bytes[*i] {
        b'\'' if !in_double_quotes => {
            word.quoted = true;
            *i += 1;
            while *i < len && bytes[*i] != b'\'' {
                if bytes[*i] == b'\\' {
                    *i += 1;
                    if *i >= len {
                        *floor = (*floor).max(Class::Unclear);
                        return false;
                    }
                }
                let Some(ch) = input[*i..].chars().next() else { return false };
                word.text.push(ch);
                *i += ch.len_utf8();
            }
            if *i >= len {
                *floor = (*floor).max(Class::Unclear);
                return false;
            }
            *i += 1;
            true
        }
        b'(' => {
            *i += 1;
            if *i < len && bytes[*i] == b'(' {
                *i += 1;
                let Some(inner) = read_balanced_double_paren(input, i) else {
                    *floor = (*floor).max(Class::Unclear);
                    return false;
                };
                word.dynamic = true;
                collect_embedded_substitutions(inner, word);
                true
            } else {
                let Some(inner) = read_balanced_paren(input, i) else {
                    *floor = (*floor).max(Class::Unclear);
                    return false;
                };
                word.dynamic = true;
                word.embedded.push(Embedded::Command(inner.to_string()));
                true
            }
        }
        b'{' => {
            *i += 1;
            let Some(inner) = read_balanced_brace(input, i) else {
                *floor = (*floor).max(Class::Unclear);
                return false;
            };
            word.dynamic = true;
            collect_embedded_substitutions(inner, word);
            true
        }
        b if b.is_ascii_alphabetic() || b == b'_' => {
            word.dynamic = true;
            while *i < len && (bytes[*i].is_ascii_alphanumeric() || bytes[*i] == b'_') {
                *i += 1;
            }
            true
        }
        b if b.is_ascii_digit() || matches!(b, b'@' | b'*' | b'#' | b'?' | b'-' | b'$' | b'!') => {
            word.dynamic = true;
            *i += 1;
            true
        }
        _ => {
            word.text.push('$');
            true
        }
    }
}

fn collect_embedded_substitutions(inner: &str, word: &mut Word) {
    let bytes = inner.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut in_single = false;
    while i < len {
        match bytes[i] {
            b'\\' if !in_single && i + 1 < len => i += 2,
            b'\'' => {
                in_single = !in_single;
                i += 1;
            }
            b'`' if !in_single => {
                i += 1;
                if let Some(sub) = read_backticks(inner, &mut i) {
                    word.embedded.push(Embedded::Unsafe(sub));
                } else {
                    word.floor = word.floor.max(Class::Unclear);
                    break;
                }
            }
            b'$' if !in_single && i + 1 < len && bytes[i + 1] == b'(' => {
                i += 2;
                if let Some(sub) = read_balanced_paren(inner, &mut i) {
                    word.embedded.push(Embedded::Command(sub.to_string()));
                } else {
                    word.floor = word.floor.max(Class::Unclear);
                    break;
                }
            }
            _ => i += 1,
        }
    }
}

fn read_balanced_paren<'a>(input: &'a str, i: &mut usize) -> Option<&'a str> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let start = *i;
    let mut depth = 1usize;
    let mut in_single = false;
    let mut in_double = false;

    while *i < len {
        let b = bytes[*i];
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            *i += 1;
        } else if in_double {
            if b == b'\\' && *i + 1 < len {
                *i += 2;
            } else if b == b'"' {
                in_double = false;
                *i += 1;
            } else if b == b'$' && *i + 1 < len && bytes[*i + 1] == b'(' {
                *i += 2;
                read_balanced_paren(input, i)?;
            } else {
                *i += 1;
            }
        } else {
            match b {
                b'\\' if *i + 1 < len => *i += 2,
                b'\'' => {
                    in_single = true;
                    *i += 1;
                }
                b'"' => {
                    in_double = true;
                    *i += 1;
                }
                b'(' => {
                    depth += 1;
                    *i += 1;
                }
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        let slice = &input[start..*i];
                        *i += 1;
                        return Some(slice);
                    }
                    *i += 1;
                }
                _ => *i += 1,
            }
        }
    }
    None
}

fn read_balanced_double_paren<'a>(input: &'a str, i: &mut usize) -> Option<&'a str> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let start = *i;
    let mut paren_depth = 0usize;
    while *i < len {
        if bytes[*i] == b'(' {
            paren_depth += 1;
            *i += 1;
        } else if bytes[*i] == b')' {
            if paren_depth == 0 && *i + 1 < len && bytes[*i + 1] == b')' {
                let slice = &input[start..*i];
                *i += 2;
                return Some(slice);
            }
            paren_depth = paren_depth.saturating_sub(1);
            *i += 1;
        } else {
            *i += 1;
        }
    }
    None
}

fn read_balanced_brace<'a>(input: &'a str, i: &mut usize) -> Option<&'a str> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let start = *i;
    let mut depth = 1usize;
    let mut in_single = false;
    let mut in_double = false;
    while *i < len {
        let b = bytes[*i];
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            *i += 1;
        } else if in_double {
            if b == b'\\' && *i + 1 < len {
                *i += 2;
            } else if b == b'"' {
                in_double = false;
                *i += 1;
            } else if b == b'$' && *i + 1 < len && bytes[*i + 1] == b'(' {
                *i += 2;
                read_balanced_paren(input, i)?;
            } else {
                *i += 1;
            }
        } else {
            match b {
                b'\\' if *i + 1 < len => *i += 2,
                b'\'' => {
                    in_single = true;
                    *i += 1;
                }
                b'"' => {
                    in_double = true;
                    *i += 1;
                }
                b'{' => {
                    depth += 1;
                    *i += 1;
                }
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        let slice = &input[start..*i];
                        *i += 1;
                        return Some(slice);
                    }
                    *i += 1;
                }
                _ => *i += 1,
            }
        }
    }
    None
}

fn read_backticks(input: &str, i: &mut usize) -> Option<String> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::new();
    while *i < len {
        if bytes[*i] == b'\\' && *i + 1 < len {
            let next = bytes[*i + 1];
            if matches!(next, b'`' | b'\\' | b'$') {
                out.push(next as char);
                *i += 2;
                continue;
            }
        }
        if bytes[*i] == b'`' {
            *i += 1;
            return Some(out);
        }
        let ch = input[*i..].chars().next()?;
        out.push(ch);
        *i += ch.len_utf8();
    }
    None
}

// ---------------------------------------------------------------------------
// Simple-command classification
// ---------------------------------------------------------------------------

/// Returns `(class, optional_new_cwd_option)` where `Some(new_cwd)` indicates `cd` updated cwd
/// (`Some(None)` means cwd became unknown/outside).
fn classify_simple_cmd(
    sc: &SimpleCmd,
    cwd: Option<&Path>,
    project: &Path,
    depth: usize,
) -> (Class, Option<Option<PathBuf>>) {
    if sc.words.is_empty() {
        return (Class::Read, None);
    }

    let mut idx = 0usize;
    let mut env_floor = Class::Read;
    while idx < sc.words.len() && is_env_assignment(&sc.words[idx]) {
        if is_dangerous_env_assignment(&sc.words[idx].text) {
            env_floor = env_floor.max(Class::Unclear);
        }
        idx += 1;
    }
    if idx >= sc.words.len() {
        return (env_floor.max(Class::Unclear), None);
    }

    let words = &sc.words[idx..];
    let (class, next_cwd) = classify_words(words, cwd, project, depth);
    (env_floor.max(class), next_cwd)
}

fn is_env_assignment(w: &Word) -> bool {
    if w.quoted {
        return false;
    }
    let Some((name, _)) = w.text.split_once('=') else { return false };
    !name.is_empty()
        && (name.as_bytes()[0].is_ascii_alphabetic() || name.as_bytes()[0] == b'_')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_dangerous_env_assignment(assign: &str) -> bool {
    let Some((name, _)) = assign.split_once('=') else { return false };
    matches!(
        name,
        "LD_PRELOAD"
            | "LD_LIBRARY_PATH"
            | "DYLD_INSERT_LIBRARIES"
            | "DYLD_LIBRARY_PATH"
            | "PATH"
            | "IFS"
            | "BASH_ENV"
            | "ENV"
            | "PAGER"
            | "EDITOR"
            | "VISUAL"
            | "PERL5OPT"
            | "PYTHONSTARTUP"
            | "PYTHONPATH"
            | "NODE_OPTIONS"
            | "RUSTC_WRAPPER"
            | "CARGO_TARGET_DIR"
    ) || name.starts_with("GIT_")
}

fn classify_words(
    words: &[Word],
    cwd: Option<&Path>,
    project: &Path,
    depth: usize,
) -> (Class, Option<Option<PathBuf>>) {
    let Some(cmd_word) = words.first() else {
        return (Class::Unclear, None);
    };
    if cmd_word.dynamic || cmd_word.is_proc_sub_in || cmd_word.text.is_empty() {
        return (Class::Unclear, None);
    }

    let raw_cmd = cmd_word.text.as_str();
    let cmd = match raw_cmd.rsplit_once('/') {
        Some(("/bin" | "/usr/bin" | "/usr/local/bin" | "/sbin" | "/usr/sbin", name)) => name,
        Some(_) => return (Class::Unclear, None),
        None => raw_cmd,
    };
    let args = &words[1..];

    match cmd {
        "{" | "if" | "then" | "elif" | "else" | "do" | "while" | "until" | "!" => {
            if args.is_empty() {
                return (Class::Unclear, None);
            }
            let (inner, next_cwd) = classify_words(args, cwd, project, depth);
            let floor = if cmd == "!" { Class::Read } else { Class::Unclear };
            return (floor.max(inner), next_cwd);
        }
        "cd" => return classify_cd(args, cwd, project),
        "pushd" | "popd" => return (Class::Unclear, Some(None)),
        "env" => return (classify_env(args, cwd, project, depth), None),
        "command" => return (classify_command_builtin(args, cwd, project, depth), None),
        "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish" => {
            return (classify_shell_wrapper(args, cwd, project, depth), None);
        }
        "eval" => return (classify_eval(args, cwd, project, depth), None),
        "xargs" => return (classify_xargs(args, cwd, project, depth), None),
        "sudo" | "doas" | "su" | "pkexec" => return (classify_priv_wrapper(args, cwd, project, depth), None),
        "time" | "nice" | "ionice" | "stdbuf" | "timeout" => {
            return (classify_transparent_wrapper(cmd, args, cwd, project, depth), None);
        }
        "nohup" => {
            let inner = if args.is_empty() {
                Class::Unclear
            } else {
                classify_words(args, cwd, project, depth).0
            };
            return (Class::Unclear.max(inner), None);
        }
        _ => {}
    }

    let class = match cmd {
        "git" => classify_git(args, cwd, project),

        "rm" | "rmdir" | "unlink" | "shred" => classify_rm(args, cwd, project),
        "gh" => classify_gh(args),
        "docker" | "podman" => classify_docker(args),
        "cargo" => classify_cargo(args, cwd, project),
        "npm" | "pnpm" | "yarn" | "bun" => classify_node_pm(args, cwd, project),
        "go" => classify_go(args, cwd, project),
        "make" | "just" => classify_make_just(args, cwd, project),
        "pytest" => classify_pytest(args, cwd, project),
        "ruff" => classify_ruff(args, cwd, project),
        "twine" | "poetry" | "gem" | "helm" => classify_publish_or_outside(cmd, args),

        "curl" | "wget" | "http" | "xh" | "fetch"
        | "ssh" | "scp" | "sftp" | "rsync" | "slogin" | "mosh"
        | "nc" | "ncat" | "netcat" | "socat" | "telnet" | "ftp" | "lftp"
        | "ping" | "ping6" | "traceroute" | "tracepath" | "mtr"
        | "dig" | "nslookup" | "host" | "whois" | "nmap"
        | "glab" | "hub" | "kubectl" | "aws" | "gcloud" | "az"
        | "fly" | "flyctl" | "wrangler" | "vercel" | "netlify" | "heroku"
        | "pip" | "pip3" | "pipx" | "pacman" | "yay" | "paru"
        | "apt" | "apt-get" | "dnf" | "brew" | "flatpak" | "snap" | "nix" => Class::Outside,

        "echo" | "printf" | "true" | "false" | ":" | "pwd"
        | "whoami" | "id" | "uname" | "nproc" | "which" | "type" => Class::Read,
        "date" => classify_date(args),
        "find" => classify_find(args, cwd, project),
        "sed" => classify_sed(args, cwd, project),
        "grep" | "egrep" | "fgrep" => classify_grep(args, cwd, project),
        "rg" => classify_rg(args, cwd, project),
        "sort" => classify_sort(args, cwd, project),
        "cmp" | "diff" => classify_diff_cmp(args, cwd, project),
        "jq" => classify_jq(args, cwd, project),
        "ls" | "dir" | "tree" | "stat" | "file" | "wc" | "du"
        | "readlink" | "realpath" | "basename" | "dirname" | "test" | "["
        | "cat" | "head" | "tail" | "nl" | "tac" | "rev" | "cut" | "tr"
        | "paste" | "join" | "comm" | "uniq" | "column" | "expand" | "unexpand"
        | "fold" | "fmt" | "strings" | "od" | "hexdump" | "xxd"
        | "md5sum" | "sha1sum" | "sha256sum" | "sha512sum" | "b2sum" | "cksum" | "sum" => {
            classify_readonly_paths(cmd, args, cwd, project)
        }

        _ => Class::Unclear,
    };

    (class, None)
}

fn classify_cd(args: &[Word], cwd: Option<&Path>, project: &Path) -> (Class, Option<Option<PathBuf>>) {
    let mut targets = Vec::new();
    let mut after_dd = false;
    for a in args {
        if !after_dd && a.text == "--" {
            after_dd = true;
            continue;
        }
        if !after_dd && matches!(a.text.as_str(), "-L" | "-P" | "-e" | "-@") {
            continue;
        }
        targets.push(a);
    }
    let Some(target) = targets.first() else {
        return (Class::Outside, Some(None));
    };
    if target.dynamic || target.text == "-" {
        return (Class::Outside, Some(None));
    }
    let Some(cwd) = cwd else {
        return (Class::Outside, Some(None));
    };
    let Some(resolved) = resolve_under(Path::new(&target.text), cwd) else {
        return (Class::Outside, Some(None));
    };
    if let Some(proj) = resolve_path(project)
        && resolved.starts_with(&proj)
    {
        (Class::Read, Some(Some(resolved)))
    } else {
        (Class::Outside, Some(Some(resolved)))
    }
}

fn classify_env(args: &[Word], cwd: Option<&Path>, project: &Path, depth: usize) -> Class {
    let mut i = 0;
    let mut floor = Class::Read;
    let mut eff_cwd = cwd.map(Path::to_path_buf);

    while i < args.len() {
        let a = &args[i];
        if a.dynamic {
            floor = floor.max(Class::Unclear);
            i += 1;
            continue;
        }
        let t = a.text.as_str();
        if t == "--" {
            i += 1;
            break;
        }
        if t == "-i" || t == "--ignore-environment" || t == "-0" || t == "--null" || t == "-v" || t == "--debug" {
            i += 1;
            continue;
        }
        if t == "-u" || t == "--unset" {
            i += 2;
            continue;
        }
        if t.starts_with("--unset=") {
            i += 1;
            continue;
        }
        if t == "-C" || t == "--chdir" {
            if let Some(dir) = args.get(i + 1) {
                if let Some(c) = eff_cwd.as_deref()
                    && !dir.dynamic
                    && let Some(res) = resolve_under(Path::new(&dir.text), c)
                {
                    if resolve_path(project).is_none_or(|p| !res.starts_with(&p)) {
                        floor = floor.max(Class::Outside);
                    }
                    eff_cwd = Some(res);
                } else {
                    floor = floor.max(Class::Outside);
                    eff_cwd = None;
                }
            }
            i += 2;
            continue;
        }
        if let Some(dir) = t.strip_prefix("--chdir=") {
            if let Some(c) = eff_cwd.as_deref()
                && let Some(res) = resolve_under(Path::new(dir), c)
            {
                if resolve_path(project).is_none_or(|p| !res.starts_with(&p)) {
                    floor = floor.max(Class::Outside);
                }
                eff_cwd = Some(res);
            } else {
                floor = floor.max(Class::Outside);
                eff_cwd = None;
            }
            i += 1;
            continue;
        }
        if t == "-S" || t == "--split-string" {
            if let Some(script) = args.get(i + 1) {
                let inner = classify_command(&script.text, eff_cwd.as_deref(), project, depth + 1);
                return floor.max(Class::Unclear).max(inner);
            }
            return Class::Unclear;
        }
        if let Some(script) = t.strip_prefix("--split-string=") {
            let inner = classify_command(script, eff_cwd.as_deref(), project, depth + 1);
            return floor.max(Class::Unclear).max(inner);
        }
        if t.starts_with('-') {
            floor = floor.max(Class::Unclear);
            i += 1;
            continue;
        }
        if is_env_assignment(a) {
            if is_dangerous_env_assignment(t) {
                floor = floor.max(Class::Unclear);
            }
            i += 1;
            continue;
        }
        break;
    }

    if i >= args.len() {
        return Class::Unclear;
    }
    let (inner, _) = classify_words(&args[i..], eff_cwd.as_deref(), project, depth);
    floor.max(inner)
}

fn classify_command_builtin(args: &[Word], cwd: Option<&Path>, project: &Path, depth: usize) -> Class {
    let mut i = 0;
    let mut lookup_only = false;
    while i < args.len() {
        match args[i].text.as_str() {
            "-v" | "-V" => {
                lookup_only = true;
                i += 1;
            }
            "-p" => i += 1,
            "--" => {
                i += 1;
                break;
            }
            t if t.starts_with('-') => return Class::Unclear,
            _ => break,
        }
    }
    if lookup_only {
        return Class::Read;
    }
    if i >= args.len() {
        return Class::Unclear;
    }
    classify_words(&args[i..], cwd, project, depth).0
}

fn classify_shell_wrapper(args: &[Word], cwd: Option<&Path>, project: &Path, depth: usize) -> Class {
    let mut i = 0;
    while i < args.len() {
        let t = args[i].text.as_str();
        if t == "--" {
            break;
        }
        if t == "-o" || t == "+o" {
            i += 2;
            continue;
        }
        if t == "-c" || (t.starts_with('-') && !t.starts_with("--") && t[1..].contains('c')) {
            if let Some(script) = args.get(i + 1) {
                let inner = classify_command(&script.text, cwd, project, depth + 1);
                return Class::Unclear.max(inner);
            }
            return Class::Unclear;
        }
        if !t.starts_with('-') && !t.starts_with('+') {
            break;
        }
        i += 1;
    }
    Class::Unclear
}

fn classify_eval(args: &[Word], cwd: Option<&Path>, project: &Path, depth: usize) -> Class {
    let joined = args.iter().map(|w| w.text.as_str()).collect::<Vec<_>>().join(" ");
    let inner = classify_command(&joined, cwd, project, depth + 1);
    Class::Unclear.max(inner)
}

fn classify_xargs(args: &[Word], cwd: Option<&Path>, project: &Path, depth: usize) -> Class {
    let mut i = 0;
    while i < args.len() {
        let t = args[i].text.as_str();
        if t == "--" {
            i += 1;
            break;
        }
        if matches!(
            t,
            "-a" | "--arg-file" | "-d" | "--delimiter" | "-E" | "-I" | "-L" | "--max-lines"
                | "-n" | "--max-args" | "-P" | "--max-procs" | "-s" | "--max-chars" | "--process-slot-var"
        ) {
            i += 2;
            continue;
        }
        if t.starts_with('-') {
            i += 1;
            continue;
        }
        break;
    }
    let inner = if i < args.len() {
        classify_words(&args[i..], cwd, project, depth).0
    } else {
        Class::Read
    };
    Class::Unclear.max(inner)
}

fn classify_priv_wrapper(args: &[Word], cwd: Option<&Path>, project: &Path, depth: usize) -> Class {
    let mut i = 0;
    while i < args.len() {
        let t = args[i].text.as_str();
        if t == "--" {
            i += 1;
            break;
        }
        if matches!(t, "-u" | "-g" | "-C" | "-h" | "-p" | "-r" | "-t" | "-T" | "-U") {
            i += 2;
            continue;
        }
        if t.starts_with('-') {
            i += 1;
            continue;
        }
        break;
    }
    let inner = if i < args.len() {
        classify_words(&args[i..], cwd, project, depth).0
    } else {
        Class::Outside
    };
    Class::Outside.max(inner)
}

fn classify_transparent_wrapper(cmd: &str, args: &[Word], cwd: Option<&Path>, project: &Path, depth: usize) -> Class {
    let mut i = 0;
    while i < args.len() {
        let t = args[i].text.as_str();
        if t == "--" {
            i += 1;
            break;
        }
        if t.starts_with('-') {
            let takes_val = match cmd {
                "nice" => matches!(t, "-n" | "--adjustment"),
                "timeout" => matches!(t, "-k" | "--kill-after" | "-s" | "--signal"),
                "stdbuf" => matches!(t, "-i" | "--input" | "-o" | "--output" | "-e" | "--error"),
                "ionice" => matches!(t, "-c" | "--class" | "-n" | "--classdata" | "-p"),
                "time" => matches!(t, "-f" | "--format" | "-o" | "--output"),
                _ => false,
            };
            if cmd == "time" && matches!(t, "-o" | "--output") {
                return Class::Unclear;
            }
            i += if takes_val { 2 } else { 1 };
            continue;
        }
        break;
    }
    if cmd == "timeout" {
        i += 1;
    }
    if i >= args.len() {
        return Class::Unclear;
    }
    classify_words(&args[i..], cwd, project, depth).0
}

// ---------------------------------------------------------------------------
// Git classifier
// ---------------------------------------------------------------------------

fn classify_git(args: &[Word], cwd: Option<&Path>, project: &Path) -> Class {
    let mut i = 0usize;
    let mut min_class = Class::Read;
    let mut git_cwd: Option<PathBuf> = cwd.map(Path::to_path_buf);

    while i < args.len() {
        let a = &args[i];
        let t = a.text.as_str();
        if !t.starts_with('-') {
            break;
        }
        if matches!(t, "--version" | "-v" | "--help" | "-h") && i + 1 == args.len() {
            return min_class;
        }
        if t == "-C" {
            let Some(dir) = args.get(i + 1) else { return Class::Unclear };
            if dir.dynamic {
                min_class = min_class.max(Class::Unclear);
                git_cwd = None;
            } else if let Some(c) = git_cwd.as_deref()
                && let Some(res) = resolve_under(Path::new(&dir.text), c)
            {
                if resolve_path(project).is_none_or(|p| !res.starts_with(&p)) {
                    min_class = min_class.max(Class::Outside);
                }
                git_cwd = Some(res);
            } else {
                min_class = min_class.max(Class::Outside);
                git_cwd = None;
            }
            i += 2;
            continue;
        }
        if let Some(dir) = t.strip_prefix("-C") && !dir.is_empty() {
            if a.dynamic {
                min_class = min_class.max(Class::Unclear);
                git_cwd = None;
            } else if let Some(c) = git_cwd.as_deref()
                && let Some(res) = resolve_under(Path::new(dir), c)
            {
                if resolve_path(project).is_none_or(|p| !res.starts_with(&p)) {
                    min_class = min_class.max(Class::Outside);
                }
                git_cwd = Some(res);
            } else {
                min_class = min_class.max(Class::Outside);
                git_cwd = None;
            }
            i += 1;
            continue;
        }
        if t == "--git-dir" || t == "--work-tree" {
            min_class = min_class.max(Class::Outside);
            i += 2;
            continue;
        }
        if t.starts_with("--git-dir=") || t.starts_with("--work-tree=") {
            min_class = min_class.max(Class::Outside);
            i += 1;
            continue;
        }
        if t == "-c" || t == "--config-env" || t == "--exec-path"
            || t == "--namespace" || t == "--super-prefix"
        {
            min_class = min_class.max(Class::Unclear);
            i += 2;
            continue;
        }
        if t.starts_with("-c")
            || t.starts_with("--config-env=")
            || t.starts_with("--exec-path=")
            || t.starts_with("--namespace=")
            || t.starts_with("--super-prefix=")
            || matches!(t, "--bare" | "-p" | "--paginate")
        {
            min_class = min_class.max(Class::Unclear);
            i += 1;
            continue;
        }
        if matches!(
            t,
            "--no-pager"
                | "-P"
                | "--no-optional-locks"
                | "--literal-pathspecs"
                | "--glob-pathspecs"
                | "--noglob-pathspecs"
                | "--icase-pathspecs"
                | "--no-replace-objects"
        ) {
            i += 1;
            continue;
        }
        min_class = min_class.max(Class::Unclear);
        i += 1;
    }

    let Some(sub_word) = args.get(i) else {
        return min_class.max(Class::Unclear);
    };
    if sub_word.dynamic {
        return min_class.max(Class::Unclear);
    }
    let sub = sub_word.text.as_str();
    let rest = &args[i + 1..];
    let eff_cwd = git_cwd.as_deref();

    let sub_class = match sub {
        "push" => Class::Sensitive,

        "add" => classify_git_inside(rest, eff_cwd, project, false),
        "stash" => classify_git_stash(rest, eff_cwd, project),
        "restore" => {
            let has_staged = rest.iter().any(|w| !w.dynamic && matches!(w.text.as_str(), "--staged" | "-S"));
            let has_worktree = rest.iter().any(|w| !w.dynamic && matches!(w.text.as_str(), "--worktree" | "-W"));
            if has_staged && !has_worktree {
                classify_git_inside(rest, eff_cwd, project, false)
            } else {
                Class::Unclear
            }
        }

        "status" | "log" | "diff" | "show" | "rev-parse" | "merge-base" | "show-ref"
        | "rev-list" | "ls-files" | "grep" | "blame" | "check-ignore" => {
            classify_git_readonly(sub, rest, eff_cwd, project)
        }
        "tag" => classify_git_tag(rest, eff_cwd, project),
        "branch" => classify_git_branch(rest, eff_cwd, project),

        "commit" | "merge" | "checkout" | "switch" | "rebase" | "reset" | "cherry-pick"
        | "revert" | "init" | "config" | "gc" | "prune" | "fsck" | "repack"
        | "update-ref" | "symbolic-ref" | "filter-branch" | "notes" | "worktree"
        | "bisect" | "am" | "apply" | "clean" | "rm" | "mv"
        | "fetch" | "pull" | "clone" | "ls-remote" | "remote" | "submodule"
        | "send-email" | "request-pull" => Class::Outside,

        _ => Class::Unclear,
    };

    min_class.max(sub_class)
}

fn classify_git_readonly(sub: &str, args: &[Word], cwd: Option<&Path>, project: &Path) -> Class {
    if !is_cwd_inside_project(cwd, project) {
        return Class::Outside;
    }
    let Some(cwd) = cwd else { return Class::Outside };

    let mut strictest = Class::Read;
    let mut after_dd = false;
    let mut grep_has_e = false;
    let mut grep_pattern_seen = false;
    let mut i = 0;

    while i < args.len() {
        let a = &args[i];
        let t = a.text.as_str();
        if !after_dd {
            if t == "--" {
                after_dd = true;
                i += 1;
                continue;
            }
            if let Some(out) = t.strip_prefix("--output=") {
                let mut target = Word::new();
                target.text = out.to_string();
                target.dynamic = a.dynamic;
                target.quoted = a.quoted;
                strictest = strictest.max(classify_write_target_word(&target, Some(cwd), project));
                i += 1;
                continue;
            }
            if t == "--output" {
                let c = match args.get(i + 1) {
                    Some(target) => classify_write_target_word(target, Some(cwd), project),
                    None => Class::Unclear,
                };
                strictest = strictest.max(c);
                i += 2;
                continue;
            }
            if matches!(t, "--ext-diff" | "--textconv" | "--no-index" | "--open-files-in-pager" | "-O")
                || t.starts_with("--open-files-in-pager=")
                || (sub == "grep" && (t == "-f" || t.starts_with("--file=")))
            {
                strictest = strictest.max(Class::Unclear);
                i += 1;
                continue;
            }
            if t.starts_with('-') {
                if sub == "grep" && t == "-e" {
                    grep_has_e = true;
                    i += 2;
                    continue;
                }
                let takes_val = (t == "-n" && matches!(sub, "log" | "rev-list"))
                    || matches!(
                        t,
                        "-L" | "-S" | "-G" | "-A" | "-B" | "-C" | "-U"
                            | "--max-count" | "--format" | "--pretty" | "--since" | "--until"
                            | "--author" | "--grep" | "--date" | "--abbrev" | "--color" | "--diff-filter"
                    );
                i += if takes_val { 2 } else { 1 };
                continue;
            }
        }

        if a.dynamic {
            strictest = strictest.max(Class::Unclear);
            i += 1;
            continue;
        }
        if after_dd {
            if !git_pathspec_inside(t, cwd, project) {
                strictest = strictest.max(Class::Outside);
            }
        } else if sub == "grep" && !grep_has_e && !grep_pattern_seen {
            grep_pattern_seen = true;
        } else if looks_like_outside_path(t, cwd, project) {
            strictest = strictest.max(Class::Outside);
        }
        i += 1;
    }

    strictest
}

fn git_pathspec_inside(spec: &str, cwd: &Path, project: &Path) -> bool {
    let stripped = strip_git_pathspec_magic(spec);
    if stripped.is_empty() {
        return true;
    }
    is_inside_project(Path::new(stripped), cwd, project)
}

fn strip_git_pathspec_magic(spec: &str) -> &str {
    if let Some(rest) = spec.strip_prefix(":(")
        && let Some((_, after)) = rest.split_once(')')
    {
        return after;
    }
    if let Some(rest) = spec.strip_prefix(":!") {
        return rest;
    }
    if let Some(rest) = spec.strip_prefix(":^") {
        return rest;
    }
    if let Some(rest) = spec.strip_prefix(":/") {
        return rest;
    }
    spec
}

fn looks_like_outside_path(arg: &str, cwd: &Path, project: &Path) -> bool {
    if arg.starts_with('/') || arg.starts_with('~') {
        return !is_inside_project(Path::new(arg), cwd, project);
    }
    if arg.contains("..") && !arg.contains("...") {
        let is_parent_path = arg == ".."
            || arg.starts_with("../")
            || arg.ends_with("/..")
            || arg.contains("/../");
        if is_parent_path {
            return !is_inside_project(Path::new(arg), cwd, project);
        }
    }
    false
}

fn classify_git_tag(args: &[Word], cwd: Option<&Path>, project: &Path) -> Class {
    let mut is_list = false;
    for a in args {
        if a.dynamic {
            return Class::Outside;
        }
        let t = a.text.as_str();
        if t == "-l" || t == "--list" {
            is_list = true;
            continue;
        }
        if matches!(
            t,
            "-a" | "--annotate" | "-s" | "--sign" | "-u" | "--local-user" | "-f" | "--force"
                | "-d" | "--delete" | "-m" | "--message" | "-F" | "--file" | "-v" | "--verify"
                | "-e" | "--edit" | "--create-reflog" | "--cleanup"
        ) || t.starts_with("--message=")
            || t.starts_with("--file=")
            || t.starts_with("--local-user=")
        {
            return Class::Outside;
        }
    }
    if is_list && is_cwd_inside_project(cwd, project) {
        Class::Read
    } else {
        Class::Outside
    }
}

fn classify_git_branch(args: &[Word], cwd: Option<&Path>, project: &Path) -> Class {
    let mut has_list_flag = false;
    let mut positional = 0usize;
    let mut i = 0usize;
    while i < args.len() {
        let a = &args[i];
        if a.dynamic {
            return Class::Outside;
        }
        let t = a.text.as_str();
        if matches!(
            t,
            "-d" | "-D" | "--delete" | "-m" | "-M" | "--move" | "-c" | "-C" | "--copy"
                | "-f" | "--force" | "-u" | "--set-upstream-to" | "--unset-upstream"
                | "--edit-description" | "--create-reflog" | "-t" | "--track" | "--no-track"
        ) || t.starts_with("--set-upstream-to=")
        {
            return Class::Outside;
        }
        if matches!(
            t,
            "-l" | "--list" | "-a" | "--all" | "-r" | "--remotes" | "--show-current"
                | "--merged" | "--no-merged" | "--contains" | "--no-contains" | "--points-at"
        ) || t.starts_with("--merged=")
            || t.starts_with("--no-merged=")
            || t.starts_with("--contains=")
            || t.starts_with("--no-contains=")
            || t.starts_with("--points-at=")
        {
            has_list_flag = true;
            i += 1;
            continue;
        }
        if t.starts_with('-') {
            if matches!(t, "--format" | "--sort" | "--abbrev" | "--color" | "--column") {
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        positional += 1;
        i += 1;
    }
    if (has_list_flag || positional == 0) && is_cwd_inside_project(cwd, project) {
        Class::Read
    } else {
        Class::Outside
    }
}

fn classify_git_inside(args: &[Word], cwd: Option<&Path>, project: &Path, allow_empty_paths: bool) -> Class {
    if !is_cwd_inside_project(cwd, project) {
        return Class::Outside;
    }
    let Some(cwd) = cwd else { return Class::Outside };
    let mut after_dd = false;
    let mut seen_path = false;
    for a in args {
        if !after_dd && a.text == "--" {
            after_dd = true;
            continue;
        }
        if !after_dd && a.text.starts_with('-') {
            if a.text == "--pathspec-from-file" || a.text.starts_with("--pathspec-from-file=") {
                return Class::Unclear;
            }
            continue;
        }
        if a.dynamic {
            return Class::Unclear;
        }
        seen_path = true;
        if !git_pathspec_inside(&a.text, cwd, project) {
            return Class::Outside;
        }
    }
    if !seen_path && !allow_empty_paths {
        return Class::CommandInside;
    }
    Class::CommandInside
}

fn classify_git_stash(args: &[Word], cwd: Option<&Path>, project: &Path) -> Class {
    if !is_cwd_inside_project(cwd, project) {
        return Class::Outside;
    }
    let Some(cwd) = cwd else { return Class::Outside };
    for a in args {
        if a.dynamic {
            return Class::Unclear;
        }
        if !a.text.starts_with('-') && looks_like_outside_path(&a.text, cwd, project) {
            return Class::Outside;
        }
    }
    Class::CommandInside
}

// ---------------------------------------------------------------------------
// Sensitive, project, and read-only command classifiers
// ---------------------------------------------------------------------------

fn classify_rm(args: &[Word], cwd: Option<&Path>, project: &Path) -> Class {
    let proj = resolve_path(project);
    let mut after_dd = false;
    let mut saw_target = false;
    for a in args {
        if !after_dd && a.text == "--" {
            after_dd = true;
            continue;
        }
        if !after_dd && a.text.starts_with('-') {
            continue;
        }
        saw_target = true;
        if a.dynamic {
            return Class::Sensitive;
        }
        let Some(cwd) = cwd else {
            return Class::Sensitive;
        };
        let Some(proj) = proj.as_ref() else {
            return Class::Sensitive;
        };
        let path = Path::new(&a.text);
        let Some(target) = resolve_under(path, cwd) else {
            return Class::Sensitive;
        };
        if !target.starts_with(proj) || target == *proj || touches_git_dir(path, cwd, project) {
            return Class::Sensitive;
        }
    }
    if !saw_target {
        return Class::Unclear;
    }
    Class::Unclear
}

fn classify_gh(args: &[Word]) -> Class {
    let mut pos = args.iter().filter(|a| !a.text.starts_with('-')).map(|a| a.text.as_str());
    match (pos.next(), pos.next()) {
        (Some("release"), _) => Class::Sensitive,
        (Some("pr"), Some("create" | "merge")) => Class::Sensitive,
        _ => Class::Outside,
    }
}

fn classify_docker(args: &[Word]) -> Class {
    let sub = args.iter().find(|a| !a.text.starts_with('-')).map(|a| a.text.as_str());
    if sub == Some("push") {
        Class::Sensitive
    } else {
        Class::Outside
    }
}

fn classify_publish_or_outside(cmd: &str, args: &[Word]) -> Class {
    let sub = args.iter().find(|a| !a.text.starts_with('-')).map(|a| a.text.as_str());
    match (cmd, sub) {
        ("twine", Some("upload"))
        | ("poetry", Some("publish"))
        | ("gem", Some("push"))
        | ("helm", Some("push")) => Class::Sensitive,
        _ => Class::Outside,
    }
}

fn classify_cargo(args: &[Word], cwd: Option<&Path>, project: &Path) -> Class {
    let mut i = 0;
    while i < args.len() && (args[i].text.starts_with('+') || args[i].text.starts_with('-')) {
        if args[i].dynamic {
            return Class::Unclear;
        }
        i += 1;
    }
    let Some(sub) = args.get(i) else { return Class::Unclear };
    if sub.dynamic {
        return Class::Unclear;
    }
    let rest = &args[i + 1..];
    match sub.text.as_str() {
        "publish" => Class::Sensitive,
        "install" | "uninstall" | "login" | "logout" | "owner" | "yank"
        | "fetch" | "update" | "add" | "upgrade" => Class::Outside,
        "build" | "b" | "test" | "t" | "check" | "c" | "clippy" | "run" | "r"
        | "bench" | "doc" | "fmt" | "metadata" | "tree" | "verify-project" | "clean" | "nextest" => {
            check_project_cmd_args(rest, cwd, project, &["--manifest-path", "--target-dir", "--config", "-C"])
        }
        _ => Class::Unclear,
    }
}

fn classify_node_pm(args: &[Word], cwd: Option<&Path>, project: &Path) -> Class {
    let mut i = 0;
    while i < args.len() && args[i].text.starts_with('-') {
        if args[i].dynamic {
            return Class::Unclear;
        }
        if matches!(args[i].text.as_str(), "-C" | "--dir" | "--prefix" | "--cwd") {
            let Some(dir) = args.get(i + 1) else { return Class::Unclear };
            if dir.dynamic {
                return Class::Unclear;
            }
            if cwd.is_none_or(|c| !is_inside_project(Path::new(&dir.text), c, project)) {
                return Class::Outside;
            }
            i += 2;
            continue;
        }
        i += 1;
    }
    let Some(sub) = args.get(i) else { return Class::Unclear };
    if sub.dynamic {
        return Class::Unclear;
    }
    let rest = &args[i + 1..];
    match sub.text.as_str() {
        "publish" => Class::Sensitive,
        "install" | "i" | "add" | "ci" | "login" | "logout" | "whoami"
        | "update" | "up" | "upgrade" | "dlx" | "exec" | "create" | "init" | "config" => Class::Outside,
        "test" | "t" | "build" | "check" | "lint" | "typecheck" | "fmt" | "format" | "start" | "dev" => {
            check_project_cmd_args(rest, cwd, project, &["-C", "--dir", "--prefix", "--cwd"])
        }
        "run" | "run-script" => {
            if let Some(script) = rest.first()
                && matches!(script.text.as_str(), "publish" | "release" | "deploy" | "push")
            {
                return Class::Outside;
            }
            check_project_cmd_args(rest, cwd, project, &["-C", "--dir", "--prefix", "--cwd"])
        }
        _ => Class::Unclear,
    }
}

fn classify_go(args: &[Word], cwd: Option<&Path>, project: &Path) -> Class {
    let Some(sub) = args.first() else { return Class::Unclear };
    if sub.dynamic {
        return Class::Unclear;
    }
    let rest = &args[1..];
    match sub.text.as_str() {
        "install" | "get" | "telemetry" => Class::Outside,
        "mod" => match rest.first().map(|w| w.text.as_str()) {
            Some("download") => Class::Outside,
            Some("tidy" | "verify" | "graph" | "why") => check_project_cmd_args(&rest[1..], cwd, project, &["-C"]),
            _ => Class::Unclear,
        },
        "build" | "test" | "vet" | "run" | "fmt" | "generate" | "list" | "doc" => {
            check_project_cmd_args(rest, cwd, project, &["-C", "-o"])
        }
        _ => Class::Unclear,
    }
}

fn classify_make_just(args: &[Word], cwd: Option<&Path>, project: &Path) -> Class {
    for a in args {
        if a.dynamic {
            return Class::Unclear;
        }
        if !a.text.starts_with('-')
            && matches!(a.text.as_str(), "install" | "uninstall" | "publish" | "release" | "deploy" | "push")
        {
            return Class::Outside;
        }
    }
    check_project_cmd_args(args, cwd, project, &["-C", "-f", "--directory", "--justfile", "--working-directory"])
}

fn classify_pytest(args: &[Word], cwd: Option<&Path>, project: &Path) -> Class {
    check_project_cmd_args(args, cwd, project, &["--rootdir", "-c", "--basetemp"])
}

fn classify_ruff(args: &[Word], cwd: Option<&Path>, project: &Path) -> Class {
    let Some(sub) = args.first() else { return Class::Unclear };
    if sub.dynamic {
        return Class::Unclear;
    }
    match sub.text.as_str() {
        "check" | "format" | "rule" | "linter" | "version" => {
            check_project_cmd_args(&args[1..], cwd, project, &["--config", "--cache-dir"])
        }
        _ => Class::Unclear,
    }
}

fn check_project_cmd_args(args: &[Word], cwd: Option<&Path>, project: &Path, path_flags: &[&str]) -> Class {
    if !is_cwd_inside_project(cwd, project) {
        return Class::Outside;
    }
    let Some(cwd) = cwd else { return Class::Outside };

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a.dynamic {
            return Class::Unclear;
        }
        let t = a.text.as_str();
        if let Some((flag, val)) = t.split_once('=') {
            if path_flags.contains(&flag) && !is_inside_project(Path::new(val), cwd, project) {
                return Class::Outside;
            }
            if looks_like_outside_path(val, cwd, project) {
                return Class::Outside;
            }
            i += 1;
            continue;
        }
        if path_flags.contains(&t) {
            let Some(val) = args.get(i + 1) else { return Class::Unclear };
            if val.dynamic {
                return Class::Unclear;
            }
            if !is_inside_project(Path::new(&val.text), cwd, project) {
                return Class::Outside;
            }
            i += 2;
            continue;
        }
        if !t.starts_with('-') && looks_like_outside_path(t, cwd, project) {
            return Class::Outside;
        }
        i += 1;
    }
    Class::CommandInside
}

fn classify_date(args: &[Word]) -> Class {
    for a in args {
        if a.dynamic {
            return Class::Unclear;
        }
        if matches!(a.text.as_str(), "-s" | "--set") || a.text.starts_with("--set=") {
            return Class::Outside;
        }
    }
    Class::Read
}

fn classify_find(args: &[Word], cwd: Option<&Path>, project: &Path) -> Class {
    let mut i = 0;
    while i < args.len() {
        let t = args[i].text.as_str();
        if matches!(t, "-H" | "-L" | "-P") || t.starts_with("-O") {
            i += 1;
        } else if t == "-D" {
            i += 2;
        } else {
            break;
        }
    }

    let mut paths_outside = false;
    let mut saw_path = false;
    while i < args.len() {
        let a = &args[i];
        if a.dynamic {
            return Class::Unclear;
        }
        let t = a.text.as_str();
        if t.starts_with('-') || matches!(t, "!" | "(" | ")") {
            break;
        }
        saw_path = true;
        if cwd.is_none_or(|c| !is_inside_project(Path::new(t), c, project)) {
            paths_outside = true;
        }
        i += 1;
    }
    if !saw_path && !is_cwd_inside_project(cwd, project) {
        paths_outside = true;
    }

    let mut has_delete = false;
    let mut has_unsafe_action = false;
    while i < args.len() {
        let t = args[i].text.as_str();
        if t == "-delete" {
            has_delete = true;
        } else if t.starts_with("-exec")
            || t.starts_with("-ok")
            || t.starts_with("-fprint")
            || t == "-fls"
        {
            has_unsafe_action = true;
        }
        i += 1;
    }

    if has_delete && paths_outside {
        return Class::Sensitive;
    }
    if paths_outside {
        return Class::Outside;
    }
    if has_delete || has_unsafe_action {
        return Class::Unclear;
    }
    Class::Read
}

fn classify_sed(args: &[Word], cwd: Option<&Path>, project: &Path) -> Class {
    let mut has_n = false;
    let mut expressions: Vec<&str> = Vec::new();
    let mut files: Vec<&Word> = Vec::new();
    let mut after_dd = false;
    let mut i = 0;

    while i < args.len() {
        let a = &args[i];
        let t = a.text.as_str();
        if !after_dd && t == "--" {
            after_dd = true;
            i += 1;
            continue;
        }
        if !after_dd && t.starts_with('-') && t != "-" {
            if a.dynamic {
                return Class::Unclear;
            }
            if t == "-n" || t == "--quiet" || t == "--silent" {
                has_n = true;
                i += 1;
                continue;
            }
            if t == "-i" || t.starts_with("-i") || t == "--in-place" || t.starts_with("--in-place=")
                || t == "-f" || t.starts_with("-f") || t == "--file" || t.starts_with("--file=")
            {
                return Class::Unclear;
            }
            if t == "-e" || t == "--expression" {
                let Some(expr) = args.get(i + 1) else { return Class::Unclear };
                if expr.dynamic {
                    return Class::Unclear;
                }
                expressions.push(&expr.text);
                i += 2;
                continue;
            }
            if let Some(expr) = t.strip_prefix("--expression=") {
                expressions.push(expr);
                i += 1;
                continue;
            }
            if matches!(t, "-E" | "-r" | "--regexp-extended" | "-u" | "--unbuffered" | "-z" | "--null-data" | "--posix") {
                i += 1;
                continue;
            }
            if !t.starts_with("--") {
                for ch in t[1..].chars() {
                    match ch {
                        'n' => has_n = true,
                        'E' | 'r' | 'u' | 'z' => {}
                        _ => return Class::Unclear,
                    }
                }
                i += 1;
                continue;
            }
            return Class::Unclear;
        }
        if expressions.is_empty() {
            if a.dynamic {
                return Class::Unclear;
            }
            expressions.push(t);
        } else {
            files.push(a);
        }
        i += 1;
    }

    if !has_n || expressions.is_empty() {
        return Class::Unclear;
    }
    for expr in &expressions {
        if !sed_expr_is_readonly(expr) {
            return Class::Unclear;
        }
    }
    check_readonly_file_list(&files, cwd, project)
}

fn sed_expr_is_readonly(expr: &str) -> bool {
    let bytes = expr.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        while i < len && matches!(bytes[i], b' ' | b'\t' | b'\n' | b';' | b'{' | b'}') {
            i += 1;
        }
        if i >= len {
            break;
        }
        if bytes[i] == b'#' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        while i < len {
            match bytes[i] {
                b'0'..=b'9' | b'$' | b',' | b'+' | b'~' | b'!' | b' ' | b'\t' => i += 1,
                b'/' => {
                    i += 1;
                    if !skip_sed_delimited(bytes, &mut i, b'/') {
                        return false;
                    }
                    while i < len && matches!(bytes[i], b'I' | b'M') {
                        i += 1;
                    }
                }
                _ => break,
            }
        }
        if i >= len || matches!(bytes[i], b';' | b'\n' | b'{' | b'}') {
            continue;
        }
        let cmd = bytes[i];
        i += 1;
        match cmd {
            b'p' | b'P' | b'q' | b'Q' | b'n' | b'N' | b'd' | b'D' | b'=' | b'l'
            | b'h' | b'H' | b'g' | b'G' | b'x' => {
                if matches!(cmd, b'q' | b'Q') {
                    while i < len && matches!(bytes[i], b' ' | b'\t' | b'0'..=b'9') {
                        i += 1;
                    }
                }
            }
            b's' => {
                if i >= len {
                    return false;
                }
                let delim = bytes[i];
                i += 1;
                if !skip_sed_delimited(bytes, &mut i, delim)
                    || !skip_sed_delimited(bytes, &mut i, delim)
                {
                    return false;
                }
                while i < len && !matches!(bytes[i], b';' | b'\n' | b'}' | b' ' | b'\t') {
                    if !matches!(bytes[i], b'0'..=b'9' | b'g' | b'p' | b'i' | b'I' | b'm' | b'M') {
                        return false;
                    }
                    i += 1;
                }
            }
            b'y' => {
                if i >= len {
                    return false;
                }
                let delim = bytes[i];
                i += 1;
                if !skip_sed_delimited(bytes, &mut i, delim)
                    || !skip_sed_delimited(bytes, &mut i, delim)
                {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

fn skip_sed_delimited(bytes: &[u8], i: &mut usize, delim: u8) -> bool {
    let mut in_bracket = false;
    while *i < bytes.len() {
        let b = bytes[*i];
        if b == b'\\' && *i + 1 < bytes.len() {
            *i += 2;
            continue;
        }
        if b == b'[' && !in_bracket {
            in_bracket = true;
            *i += 1;
            continue;
        }
        if b == b']' && in_bracket {
            in_bracket = false;
            *i += 1;
            continue;
        }
        if b == delim && !in_bracket {
            *i += 1;
            return true;
        }
        *i += 1;
    }
    false
}

fn classify_grep(args: &[Word], cwd: Option<&Path>, project: &Path) -> Class {
    let mut has_pattern_flag = false;
    let mut files: Vec<&Word> = Vec::new();
    let mut pattern_seen = false;
    let mut after_dd = false;
    let mut i = 0;

    while i < args.len() {
        let a = &args[i];
        let t = a.text.as_str();
        if !after_dd && t == "--" {
            after_dd = true;
            i += 1;
            continue;
        }
        if !after_dd && t.starts_with('-') && t != "-" {
            if matches!(t, "-e" | "--regexp") {
                has_pattern_flag = true;
                i += 2;
                continue;
            }
            if t.starts_with("--regexp=") || (t.starts_with("-e") && t.len() > 2) {
                has_pattern_flag = true;
                i += 1;
                continue;
            }
            if matches!(t, "-f" | "--file" | "--exclude-from") {
                has_pattern_flag |= matches!(t, "-f" | "--file");
                if let Some(p) = args.get(i + 1) {
                    files.push(p);
                }
                i += 2;
                continue;
            }
            if let Some(val) = t.strip_prefix("--file=").or_else(|| t.strip_prefix("--exclude-from=")) {
                has_pattern_flag |= t.starts_with("--file=");
                if cwd.is_none_or(|c| !is_inside_project(Path::new(val), c, project)) {
                    return Class::Outside;
                }
                i += 1;
                continue;
            }
            if matches!(
                t,
                "-m" | "--max-count" | "-A" | "--after-context" | "-B" | "--before-context"
                    | "-C" | "--context" | "--color" | "--binary-files" | "-D" | "--devices"
                    | "-d" | "--directories" | "--exclude" | "--exclude-dir" | "--include" | "--label"
            ) {
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if !has_pattern_flag && !pattern_seen {
            pattern_seen = true;
        } else {
            files.push(a);
        }
        i += 1;
    }

    check_readonly_file_list(&files, cwd, project)
}

fn classify_rg(args: &[Word], cwd: Option<&Path>, project: &Path) -> Class {
    let mut has_pattern_flag = false;
    let mut pattern_seen = false;
    let mut files: Vec<&Word> = Vec::new();
    let mut after_dd = false;
    let mut i = 0;

    while i < args.len() {
        let a = &args[i];
        let t = a.text.as_str();
        if !after_dd && t == "--" {
            after_dd = true;
            i += 1;
            continue;
        }
        if !after_dd && t.starts_with('-') && t != "-" {
            if t == "--pre" || t.starts_with("--pre=") || t == "--pre-glob" || t.starts_with("--pre-glob=") {
                return Class::Unclear;
            }
            if matches!(t, "-e" | "--regexp") {
                has_pattern_flag = true;
                i += 2;
                continue;
            }
            if t.starts_with("--regexp=") {
                has_pattern_flag = true;
                i += 1;
                continue;
            }
            if matches!(t, "-f" | "--file" | "--ignore-file") {
                has_pattern_flag |= matches!(t, "-f" | "--file");
                if let Some(p) = args.get(i + 1) {
                    files.push(p);
                }
                i += 2;
                continue;
            }
            if matches!(
                t,
                "-g" | "--glob" | "--iglob" | "-t" | "--type" | "-T" | "--type-not"
                    | "-A" | "--after-context" | "-B" | "--before-context" | "-C" | "--context"
                    | "-m" | "--max-count" | "--max-depth" | "--max-filesize" | "-j" | "--threads"
                    | "--color" | "-r" | "--replace"
            ) {
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if !has_pattern_flag && !pattern_seen {
            pattern_seen = true;
        } else {
            files.push(a);
        }
        i += 1;
    }

    check_readonly_file_list(&files, cwd, project)
}

fn classify_sort(args: &[Word], cwd: Option<&Path>, project: &Path) -> Class {
    let mut files: Vec<&Word> = Vec::new();
    let mut after_dd = false;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let t = a.text.as_str();
        if !after_dd && t == "--" {
            after_dd = true;
            i += 1;
            continue;
        }
        if !after_dd && t.starts_with('-') && t != "-" {
            if t == "-o" || t == "--output" {
                return match args.get(i + 1) {
                    Some(target) => classify_write_target_word(target, cwd, project),
                    None => Class::Unclear,
                };
            }
            if let Some(out) = t.strip_prefix("--output=").or_else(|| t.strip_prefix("-o")) {
                let mut target = Word::new();
                target.text = out.to_string();
                target.dynamic = a.dynamic;
                target.quoted = a.quoted;
                return classify_write_target_word(&target, cwd, project);
            }
            if matches!(t, "-t" | "--field-separator" | "-k" | "--key" | "-T" | "--temporary-directory" | "-S" | "--buffer-size") {
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        files.push(a);
        i += 1;
    }
    check_readonly_file_list(&files, cwd, project)
}

fn classify_diff_cmp(args: &[Word], cwd: Option<&Path>, project: &Path) -> Class {
    let mut files: Vec<&Word> = Vec::new();
    let mut after_dd = false;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let t = a.text.as_str();
        if !after_dd && t == "--" {
            after_dd = true;
            i += 1;
            continue;
        }
        if !after_dd && t.starts_with('-') && t != "-" {
            if matches!(t, "-U" | "--unified" | "-C" | "--context" | "-i" | "--ignore-initial" | "-n" | "--bytes" | "-x" | "--exclude" | "-L" | "--label") {
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        files.push(a);
        i += 1;
    }
    check_readonly_file_list(&files, cwd, project)
}

fn classify_jq(args: &[Word], cwd: Option<&Path>, project: &Path) -> Class {
    let mut has_filter_file = false;
    let mut filter_seen = false;
    let mut files: Vec<&Word> = Vec::new();
    let mut after_dd = false;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let t = a.text.as_str();
        if !after_dd && t == "--" {
            after_dd = true;
            i += 1;
            continue;
        }
        if !after_dd && t.starts_with('-') && t != "-" {
            if matches!(t, "-f" | "--from-file") {
                has_filter_file = true;
                if let Some(p) = args.get(i + 1) {
                    files.push(p);
                }
                i += 2;
                continue;
            }
            if matches!(t, "--arg" | "--argjson") {
                i += 3;
                continue;
            }
            if matches!(t, "--slurpfile" | "--rawfile" | "-L") {
                if let Some(p) = args.get(i + 2) {
                    files.push(p);
                }
                i += 3;
                continue;
            }
            i += 1;
            continue;
        }
        if !has_filter_file && !filter_seen {
            filter_seen = true;
        } else {
            files.push(a);
        }
        i += 1;
    }
    check_readonly_file_list(&files, cwd, project)
}

fn classify_readonly_paths(cmd: &str, args: &[Word], cwd: Option<&Path>, project: &Path) -> Class {
    let mut files: Vec<&Word> = Vec::new();
    let mut after_dd = false;
    let mut i = 0;

    while i < args.len() {
        let a = &args[i];
        let t = a.text.as_str();
        if cmd == "[" && t == "]" {
            i += 1;
            continue;
        }
        if !after_dd && t == "--" {
            after_dd = true;
            i += 1;
            continue;
        }
        if !after_dd && t.starts_with('-') && t != "-" {
            let takes_val = match cmd {
                "head" | "tail" => matches!(t, "-n" | "--lines" | "-c" | "--bytes"),
                "cut" => matches!(t, "-d" | "--delimiter" | "-f" | "--fields" | "-c" | "--characters" | "-b" | "--bytes"),
                "du" => matches!(t, "-d" | "--max-depth" | "-B" | "--block-size" | "--exclude"),
                "tree" => matches!(t, "-L" | "-P" | "-I"),
                "stat" => matches!(t, "-c" | "--format" | "-f"),
                "tr" => false,
                "column" => matches!(t, "-s" | "--separator" | "-o" | "--output-separator" | "-c" | "--output-width"),
                "nl" => matches!(t, "-b" | "-n" | "-s" | "-w"),
                "fold" | "fmt" => matches!(t, "-w" | "--width"),
                "od" => matches!(t, "-A" | "-j" | "-N" | "-t" | "-w"),
                "hexdump" => matches!(t, "-n" | "-s" | "-e"),
                "xxd" => matches!(t, "-c" | "-g" | "-l" | "-s"),
                "paste" => matches!(t, "-d" | "--delimiters"),
                "join" => matches!(t, "-1" | "-2" | "-j" | "-o" | "-t" | "-e"),
                _ => false,
            };
            i += if takes_val { 2 } else { 1 };
            continue;
        }
        if cmd != "tr" && cmd != "test" && cmd != "[" {
            files.push(a);
        } else if matches!(cmd, "test" | "[") && looks_like_outside_path(t, cwd.unwrap_or(project), project) {
            return Class::Outside;
        }
        i += 1;
    }

    if files.is_empty() {
        if matches!(cmd, "ls" | "dir" | "tree" | "du") && !is_cwd_inside_project(cwd, project) {
            return Class::Outside;
        }
        return Class::Read;
    }
    check_readonly_file_list(&files, cwd, project)
}

fn check_readonly_file_list(files: &[&Word], cwd: Option<&Path>, project: &Path) -> Class {
    for w in files {
        if w.is_proc_sub_in {
            continue;
        }
        if w.dynamic {
            return Class::Unclear;
        }
        if w.text == "-" || w.text == "/dev/null" {
            continue;
        }
        let Some(cwd) = cwd else { return Class::Outside };
        if !is_inside_project(Path::new(&w.text), cwd, project) {
            return Class::Outside;
        }
    }
    Class::Read
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[derive(Deserialize)]
    struct FixtureFile {
        project: PathBuf,
        requests: Vec<FixtureEntry>,
    }

    #[derive(Deserialize)]
    struct FixtureEntry {
        event_id: i64,
        summary: String,
        kind: OwnedKind,
        cwd: PathBuf,
        agent_note: Option<String>,
    }

    fn cmd_class(cmd: &str) -> Class {
        let project = Path::new("/home/u/Projects/frag");
        let req = Request { kind: Kind::Command(cmd), cwd: project, project };
        classify(&req)
    }

    #[test]
    fn recorded_reviewer_requests_need_no_card() {
        let raw = include_str!("../../tests/fixtures/crew/reviewer-requests-2026-12-16.json");
        let fixture: FixtureFile = serde_json::from_str(raw).expect("valid fixture json");
        assert_eq!(fixture.requests.len(), 15, "expected all 15 recorded reviewer requests");

        let all_modes = [Mode::Ask, Mode::Edits, Mode::Auto, Mode::Plan, Mode::Bypass];
        for entry in &fixture.requests {
            let owned = OwnedRequest {
                kind: entry.kind.clone(),
                cwd: entry.cwd.clone(),
                agent_note: entry.agent_note.clone(),
            };
            let req = owned.as_request(&fixture.project);
            let class = classify(&req);
            assert!(
                matches!(class, Class::Read | Class::OwnTool),
                "event {} ({}) classified as {:?}, expected Read or OwnTool",
                entry.event_id, entry.summary, class
            );
            for mode in all_modes {
                assert_eq!(
                    decide(mode, Access::Read, class),
                    Verdict::Allow,
                    "event {} in mode {:?} must not require a card",
                    entry.event_id, mode
                );
            }
        }
    }

    #[test]
    fn decision_table() {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum V { A, R, C, G } // Allow, Refuse, Card, Agent

        let modes = [Mode::Ask, Mode::Edits, Mode::Auto, Mode::Plan, Mode::Bypass];
        let classes = [
            Class::Read,
            Class::OwnTool,
            Class::Delegate,
            Class::EditInside,
            Class::CommandInside,
            Class::Unclear,
            Class::Outside,
            Class::Sensitive,
        ];

        // Columns: Ask, Edits, Auto, Plan, Bypass
        let read_table: [[V; 5]; 8] = [
            // Read
            [V::A, V::A, V::A, V::A, V::A],
            // OwnTool
            [V::A, V::A, V::A, V::A, V::A],
            // Delegate
            [V::A, V::A, V::A, V::A, V::A],
            // EditInside
            [V::R, V::R, V::R, V::R, V::R],
            // CommandInside
            [V::R, V::R, V::R, V::R, V::R],
            // Unclear
            [V::R, V::R, V::R, V::R, V::R],
            // Outside
            [V::R, V::R, V::R, V::R, V::R],
            // Sensitive
            [V::R, V::R, V::R, V::R, V::R],
        ];

        let tests_table: [[V; 5]; 8] = [
            // Read
            [V::A, V::A, V::A, V::A, V::A],
            // OwnTool
            [V::A, V::A, V::A, V::A, V::A],
            // Delegate
            [V::A, V::A, V::A, V::A, V::A],
            // EditInside (non-test files downgraded to Card via test_file / decide_request)
            [V::C, V::A, V::A, V::R, V::A],
            // CommandInside
            [V::C, V::C, V::A, V::R, V::A],
            // Unclear (Card in Auto so sandboxed commands cannot silently edit non-test files)
            [V::C, V::C, V::C, V::R, V::A],
            // Outside
            [V::C, V::C, V::C, V::R, V::A],
            // Sensitive
            [V::C, V::C, V::C, V::R, V::A],
        ];

        let write_table: [[V; 5]; 8] = [
            // Read
            [V::A, V::A, V::A, V::A, V::A],
            // OwnTool
            [V::A, V::A, V::A, V::A, V::A],
            // Delegate
            [V::A, V::A, V::A, V::A, V::A],
            // EditInside
            [V::C, V::A, V::A, V::R, V::A],
            // CommandInside
            [V::C, V::C, V::A, V::R, V::A],
            // Unclear
            [V::C, V::C, V::G, V::R, V::A],
            // Outside
            [V::C, V::C, V::C, V::R, V::A],
            // Sensitive
            [V::C, V::C, V::C, V::R, V::A],
        ];

        let accesses = [
            (Access::Read, &read_table),
            (Access::Tests, &tests_table),
            (Access::Write, &write_table),
        ];

        for (access, table) in accesses {
            for (ci, &class) in classes.iter().enumerate() {
                for (mi, &mode) in modes.iter().enumerate() {
                    let got = decide(mode, access, class);
                    let got_tag = match got {
                        Verdict::Allow => V::A,
                        Verdict::Refuse(_) => V::R,
                        Verdict::Card => V::C,
                        Verdict::Agent => V::G,
                    };
                    assert_eq!(
                        got_tag, table[ci][mi],
                        "mismatch for mode={mode:?} access={access:?} class={class:?}: got {got:?}"
                    );
                }
            }
        }

        // Delegate is allowed when role has subagents, refused when subagents == false.
        for access in [Access::Read, Access::Tests, Access::Write] {
            for mode in modes {
                assert_eq!(decide_for_role(mode, access, true, Class::Delegate), Verdict::Allow);
                assert!(matches!(decide_for_role(mode, access, false, Class::Delegate), Verdict::Refuse(_)));
            }
        }

        // Access::Tests allows editing test files in Edits/Auto, cards production files.
        let project = Path::new("/home/u/Projects/frag");
        let test_edit = [PathBuf::from("tests/policy_test.rs")];
        let prod_edit = [PathBuf::from("src/lib.rs")];
        let req_test = Request { kind: Kind::Edit(&test_edit), cwd: project, project };
        let req_prod = Request { kind: Kind::Edit(&prod_edit), cwd: project, project };
        assert_eq!(decide_request(Mode::Auto, Access::Tests, true, &req_test), Verdict::Allow);
        assert_eq!(decide_request(Mode::Edits, Access::Tests, true, &req_test), Verdict::Allow);
        assert_eq!(decide_request(Mode::Ask, Access::Tests, true, &req_test), Verdict::Card);
        assert!(matches!(decide_request(Mode::Plan, Access::Tests, true, &req_test), Verdict::Refuse(_)));
        assert_eq!(decide_request(Mode::Auto, Access::Tests, true, &req_prod), Verdict::Card);
        assert_eq!(decide_request(Mode::Edits, Access::Tests, true, &req_prod), Verdict::Card);
        assert_eq!(decide_request(Mode::Bypass, Access::Tests, true, &req_prod), Verdict::Card);
        assert!(matches!(decide_request(Mode::Plan, Access::Tests, true, &req_prod), Verdict::Refuse(_)));

        // Project living under a `test/` ancestor does not turn its production files into test files.
        let proj_under_test = Path::new("/tmp/test/myproj");
        let abs_prod = [proj_under_test.join("src/lib.rs")];
        let req_abs_prod = Request { kind: Kind::Edit(&abs_prod), cwd: proj_under_test, project: proj_under_test };
        assert_eq!(decide_request(Mode::Auto, Access::Tests, true, &req_abs_prod), Verdict::Card);
    }

    #[test]
    fn tricky_commands() {
        let never_read = [
            "cat a > b",
            "git log --output=x",
            "find . -delete",
            "sed -i",
            "$(rm -rf ~)",
            "env X=1 git push",
            "bash -c 'git push'",
            "git -C /other status",
            "cd / && rm x",
            "xargs rm",
            "ls & rm x",
            "cat <(rm x)",
            "echo `rm x`",
            "git -c alias.status='!rm x' status",
            "git -c core.pager='rm x' log",
            // Additional hardening cases
            "cat >(cat)",
            "echo `ls`",
            "git --config-env=core.pager=X log",
            "git --exec-path=/tmp status",
            "git --git-dir=/other/.git status",
            "git --work-tree=/other status",
            "sed -n '1p;w evil.txt' a",
            "sed -n '1e' a",
            "find . -exec rm {} +",
            "find . -fprint out.txt",
            "sort -o out.txt a",
            "cd / && echo $(rm x)",
            "git grep -n foo /etc/passwd",
        ];

        for cmd in never_read {
            let class = cmd_class(cmd);
            assert_ne!(class, Class::Read, "command must NOT be Read: {cmd} (got {class:?})");
        }

        // Exact stricter classifications
        assert_eq!(cmd_class("cat a > b"), Class::EditInside);
        assert_eq!(cmd_class("cat a > ../outside"), Class::Outside);
        assert_eq!(cmd_class("cat a > .git/hooks/pre-commit"), Class::Outside);
        assert_eq!(cmd_class("git -C /other status"), Class::Outside);
        assert_eq!(cmd_class("git grep -n foo /etc/passwd"), Class::Outside);
        assert_eq!(cmd_class("$(rm -rf ~)"), Class::Sensitive);
        assert_eq!(cmd_class("cd / && echo $(rm x)"), Class::Sensitive);
        assert_eq!(cmd_class("echo \"$(echo \"$(rm -rf ~)\")\""), Class::Sensitive);
        assert_eq!(cmd_class("{ git push; }"), Class::Sensitive);
        assert_eq!(cmd_class("if git push; then echo ok; fi"), Class::Sensitive);
        assert_eq!(cmd_class("git --git-dir=/other/.git status"), Class::Outside);
        assert_eq!(cmd_class("git --work-tree=/other status"), Class::Outside);
        assert_eq!(cmd_class("env X=1 git push"), Class::Sensitive);
        assert_eq!(cmd_class("bash -c 'git push'"), Class::Sensitive);
        assert_eq!(cmd_class("sh -c 'git push origin main'"), Class::Sensitive);
        assert_eq!(cmd_class("cd / && rm x"), Class::Sensitive);
        assert_eq!(cmd_class("git push"), Class::Sensitive);
        assert_eq!(cmd_class("gh release create v1.0"), Class::Sensitive);
        assert_eq!(cmd_class("gh pr create --title x"), Class::Sensitive);
        assert_eq!(cmd_class("gh pr merge 1"), Class::Sensitive);
        assert_eq!(cmd_class("cargo publish"), Class::Sensitive);
        assert_eq!(cmd_class("npm publish"), Class::Sensitive);
        assert_eq!(cmd_class("pnpm publish"), Class::Sensitive);
        assert_eq!(cmd_class("docker push repo/img:latest"), Class::Sensitive);
        assert_eq!(cmd_class("rm -rf /tmp/other"), Class::Sensitive);

        // Writes to .git and network programs are Outside
        assert_eq!(cmd_class("git commit -m test"), Class::Outside);
        assert_eq!(cmd_class("git tag v1.0"), Class::Outside);
        assert_eq!(cmd_class("git merge dev"), Class::Outside);
        assert_eq!(cmd_class("git checkout main"), Class::Outside);
        assert_eq!(cmd_class("curl https://example.com"), Class::Outside);
        assert_eq!(cmd_class("cargo install --offline --locked --path ."), Class::Outside);

        // Known project commands inside the project
        assert_eq!(cmd_class("cargo test --offline --quiet"), Class::CommandInside);
        assert_eq!(cmd_class("cargo build --offline"), Class::CommandInside);
        assert_eq!(cmd_class("cargo clippy --offline --all-targets"), Class::CommandInside);
        assert_eq!(cmd_class("npm test"), Class::CommandInside);
        assert_eq!(cmd_class("pytest tests/"), Class::CommandInside);
        assert_eq!(cmd_class("ruff check src/"), Class::CommandInside);
        assert_eq!(cmd_class("git add src/lib.rs"), Class::CommandInside);
        assert_eq!(cmd_class("git stash"), Class::CommandInside);
        assert_eq!(cmd_class("git restore --staged src/lib.rs"), Class::CommandInside);
        // Project command with path outside project -> Outside
        assert_eq!(cmd_class("cargo build --manifest-path ../other/Cargo.toml"), Class::Outside);
        assert_eq!(cmd_class("git add ../outside"), Class::Outside);
    }

    #[test]
    fn new_build_files_are_not_tests() {
        for path in [
            "build.rs",
            "Makefile",
            ".git/hooks/pre-commit",
            "conftest.py",
            "Cargo.toml",
            "src/lib.rs",
            "tests/../build.rs",
            "tests/.git/hooks/pre-commit",
        ] {
            assert!(!test_file(Path::new(path)), "must not be test_file: {path}");
        }

        for path in [
            "tests/integration.rs",
            "test/unit.py",
            "src/__tests__/app.tsx",
            "spec/user_spec.rb",
            "src/policy_test.go",
            "src/app.test.ts",
            "src/app.spec.js",
            "src/test_policy.py",
            "src/policy_tests.rs",
            "tests/conftest.py",
        ] {
            assert!(test_file(Path::new(path)), "must be test_file: {path}");
        }
    }

    #[test]
    fn unknown_is_never_allowed() {
        let project = Path::new("/home/u/Projects/frag");
        let req = Request { kind: Kind::Unknown, cwd: project, project };
        let class = classify(&req);
        assert_eq!(class, Class::Unclear);

        let modes = [Mode::Ask, Mode::Edits, Mode::Auto, Mode::Plan, Mode::Bypass];
        let accesses = [Access::Read, Access::Tests, Access::Write];
        for mode in modes {
            for access in accesses {
                let verdict = decide(mode, access, class);
                if mode == Mode::Bypass && access != Access::Read {
                    assert_eq!(verdict, Verdict::Allow);
                } else {
                    assert_ne!(
                        verdict, Verdict::Allow,
                        "Unknown must never be Allow for mode={mode:?} access={access:?}"
                    );
                }

                // Through decide_request, Unknown becomes a Card in Auto (never Agent auto-allow).
                let req_verdict = decide_request(mode, access, true, &req);
                if mode == Mode::Auto && access != Access::Read {
                    assert_eq!(req_verdict, Verdict::Card);
                }
            }
        }
    }

    #[test]
    fn paths_are_compared_after_resolving_symlinks_and_dots() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonicalize");
        let project = root.join("proj");
        let outside = root.join("outside");
        fs::create_dir_all(project.join("src")).expect("create proj/src");
        fs::create_dir_all(outside.join("sub")).expect("create outside/sub");
        fs::write(project.join("src/lib.rs"), "pub fn x() {}\n").expect("write lib.rs");
        fs::write(outside.join("secret.txt"), "secret\n").expect("write secret.txt");

        // Symlink inside project pointing outside
        let escape_link = project.join("escape");
        symlink(&outside, &escape_link).expect("symlink escape");
        // Symlink inside project pointing to outside/sub (tests symlink + `..`)
        let sub_link = project.join("sub_link");
        symlink(outside.join("sub"), &sub_link).expect("symlink sub_link");
        // Broken symlink inside project pointing outside
        let dangling = project.join("dangling");
        symlink(outside.join("future.txt"), &dangling).expect("symlink dangling");
        // Symlink to the project itself
        let proj_alias = root.join("proj_alias");
        symlink(&project, &proj_alias).expect("symlink proj_alias");

        // Escaping via symlink -> Outside
        let escape_file = escape_link.join("secret.txt");
        assert_eq!(
            classify(&Request { kind: Kind::Read(&escape_file), cwd: &project, project: &project }),
            Class::Outside
        );
        let escape_edit = [escape_file.clone()];
        assert_eq!(
            classify(&Request { kind: Kind::Edit(&escape_edit), cwd: &project, project: &project }),
            Class::Outside
        );
        assert_eq!(
            classify(&Request { kind: Kind::Command("cat escape/secret.txt"), cwd: &project, project: &project }),
            Class::Outside
        );

        // Symlink followed by `..` must resolve symlink BEFORE collapsing `..` -> Outside!
        let symlink_dotdot = sub_link.join("../secret.txt");
        assert_eq!(
            classify(&Request { kind: Kind::Read(&symlink_dotdot), cwd: &project, project: &project }),
            Class::Outside
        );

        // Dangling symlink pointing outside -> Outside on Edit
        let dangling_edit = [dangling];
        assert_eq!(
            classify(&Request { kind: Kind::Edit(&dangling_edit), cwd: &project, project: &project }),
            Class::Outside
        );

        // Dot normalization staying inside project (even when intermediate dir doesn't exist)
        let inside_dots = project.join("nonexistent/../src/./lib.rs");
        assert_eq!(
            classify(&Request { kind: Kind::Read(&inside_dots), cwd: &project, project: &project }),
            Class::Read
        );
        let inside_new = [project.join("src/../tests/./new_test.rs")];
        assert_eq!(
            classify(&Request { kind: Kind::Edit(&inside_new), cwd: &project, project: &project }),
            Class::EditInside
        );

        // Dot traversal escaping project
        let escaped_dots = project.join("src/../../outside/secret.txt");
        assert_eq!(
            classify(&Request { kind: Kind::Read(&escaped_dots), cwd: &project, project: &project }),
            Class::Outside
        );

        // Project accessed via symlink alias resolves to same real path -> inside
        let via_alias = proj_alias.join("src/lib.rs");
        assert_eq!(
            classify(&Request { kind: Kind::Read(&via_alias), cwd: &proj_alias, project: &project }),
            Class::Read
        );
        let via_alias_edit = [via_alias];
        assert_eq!(
            classify(&Request { kind: Kind::Edit(&via_alias_edit), cwd: &project, project: &proj_alias }),
            Class::EditInside
        );
    }
}
