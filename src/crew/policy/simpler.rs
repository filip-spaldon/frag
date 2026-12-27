//! A command in words that the policy can judge, for a role of Claude in `auto`: fixed variables with their values, the
//! agent's own stored outputs as plain files, and without the removal of what the crew made itself. Such a line is only
//! ever left to Claude's own check, never allowed, and that check sees the line as it is. What is not certain stays.

use super::local::{Mark, marks};
use super::outside::{closed_by, is_name, is_shell, options};
use super::resolve;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

/// A longer line stays as it is.
const MAX_TEXT: usize = 16 * 1024;
/// So long may a line be with the values of its variables.
const MAX_VALUES: usize = 64 * 1024;
const MAX_VARIABLES: usize = 20;
/// So deep may commands stand in each other.
const MAX_DEPTH: usize = 12;
/// Places that look like the start of an assignment.
const MAX_TRIES: usize = 200;
/// Programs that only show the files they name.
const READERS: &[&str] = &["cat", "head", "tail", "wc", "ls", "grep", "rg", "awk", "jq", "cut", "diff", "file", "stat", "du", "nl", "tac"];
/// Stands for a file of the agent, and for a new one of `mktemp`.
const OUTPUT: &str = "/tmp/frag-output.txt";
const NEW: &str = "/tmp/frag-new";

/// Where a line stands and what of the disk belongs to the crew.
pub(super) struct Own<'a> {
    pub home: &'a Path,
    pub project: &'a Path,
    /// Whether a command of this crew made a file or folder that is there.
    pub made: &'a dyn Fn(&Path) -> bool,
}

/// What the values of its variables make of a line is too long to be looked at.
#[derive(Debug)]
pub(super) struct TooLong;

/// None if there is nothing to make simpler.
pub(super) fn simpler(text: &str, own: &Own) -> Result<Option<String>, TooLong> {
    if text.len() > MAX_TEXT { return Ok(None); }
    let known = with_values(&without_trap(text), own.home)?;
    let out = known.and_then(|text| without_removals(&with_outputs(&text, own)?, own));
    Ok(out.filter(|out| out != text))
}

/// Whether a path is a long output that Claude stored for a session of this project:
/// `~/.claude/projects/<project>/<session>/tool-results/<name>`. Nothing in it may be a link.
pub(super) fn stored_output(path: &Path, home: &Path, project: &Path) -> bool {
    let Some(project) = project.to_str() else { return false };
    let folder = home.join(".claude/projects").join(project.replace(|c: char| !c.is_ascii_alphanumeric(), "-"));
    let Ok(rest) = path.strip_prefix(&folder) else { return false };
    let parts = rest.components().map(|part| part.as_os_str().to_str()).collect::<Option<Vec<_>>>();
    let Some([session, "tool-results", name]) = parts.as_deref() else { return false };
    session.len() == 36 && session.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
        && !name.starts_with('.') && matches!(name.rsplit_once('.'), Some((_, "txt" | "json")))
        && resolve(Path::new(""), path).as_deref() == Some(path) && path.is_file()
}

/// Code of others that a line brings here: a pull request, or what lies at an address. The same number is another pull request in
/// another repository.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Foreign {
    /// The repository, or a folder and the name that its git has for one. None if that is not certain.
    from: Option<String>,
    /// The number, the address, or the whole line if neither is certain.
    what: String,
}

impl Foreign {
    /// Whether the user has let through the same. What is not certain is asked again each time.
    pub fn is_among(&self, known: &BTreeSet<Self>) -> bool { self.from.is_some() && known.contains(self) }

    /// How a card names it, next to the line itself.
    pub fn name(&self, line: &str) -> String {
        if self.what == line { return "a number only the shell knows".into(); }
        if !self.what.bytes().all(|b| b.is_ascii_digit()) { return self.what.clone(); }
        format!("{}#{}", self.from.as_deref().filter(|from| !from.contains('\n')).unwrap_or_default(), self.what)
    }

    #[cfg(test)]
    pub fn what(&self) -> &str { &self.what }
}

/// A repository on GitHub as `-R` or an address names it.
fn hub(text: &str) -> String {
    let text = text.split_once("://").map_or(text, |(_, rest)| rest).to_ascii_lowercase();
    text.trim_start_matches("www.").trim_start_matches("github.com/").trim_end_matches('/').trim_end_matches(".git").to_owned()
}

/// Pull requests whose code a line brings here, by their repositories and numbers, or an address it is loaded from. The whole line, if
/// that is not certain. Others can have written that code, and later commands may run it. A patch that is saved first and applied by
/// a later command is not seen.
pub(super) fn foreign_code(text: &str, cwd: &Path) -> BTreeSet<Foreign> { foreign_code_in(text, cwd, 0) }

/// `depth`: in how many other lines it stands. No ordinary one is in so many.
fn foreign_code_in(text: &str, cwd: &Path, depth: usize) -> BTreeSet<Foreign> {
    let whole = || BTreeSet::from([Foreign { from: None, what: text.to_owned() }]);
    // Without what the shell takes away: `"gh" pr check""out`, `\gh`.
    let flat = text.replace("\\\n", "").replace(['"', '\'', '\\'], "").replace('\t', " ");
    if !["pull/", "gh ", "://", "git@", "*"].iter().any(|part| flat.contains(part)) || !["fetch", "pull", "checkout", " co ", "diff"].iter().any(|part| flat.contains(part)) { return BTreeSet::new(); }
    if depth > MAX_DEPTH { return whole(); }
    if text.len() > MAX_TEXT {
        let brings = text.contains("fetch") && text.contains("pull/") || text.contains("pr checkout");
        return if brings { whole() } else { BTreeSet::new() };
    }
    // What sets another repository for the commands behind it.
    let moves = |text: &str| ["GH_REPO", "GH_HOST", "GH_CONFIG", "GIT_DIR", "GIT_COMMON_DIR", "GIT_CONFIG", "GIT_SSH", "GIT_PROXY", "set-default", "set-url", "insteadOf", "insteadof", "pushd", "popd"].iter().any(|part| text.contains(part));
    // A script of a shell, as Codex sends each command: with the text around it, each judged on its own.
    let script = ["sh -lc ", "sh -c "].iter().filter_map(|start| text.match_indices(start).map(|(at, _)| at + start.len()).next()).min();
    if let Some(at) = script && let Some(quote) = text[at..].chars().next().filter(|c| matches!(c, '"' | '\'')) && let Some(end) = text.rfind(quote).filter(|end| *end > at) {
        // Each step is shorter, and only the first few can matter.
        if text.matches("sh -").count() > 8 { return whole(); }
        let around = text[..at].contains("cd ") || moves(&flat) || strange(text) || other_words(&flat);
        return [&text[..at], &text[at + 1..end], &text[end + 1..]].into_iter().flat_map(|part| foreign_code_in(part, cwd, depth + 1)).map(|code| if around { Foreign { from: None, ..code } } else { code }).collect();
    }
    let Ok(known) = with_values(text, Path::new("/")) else { return whole() };
    let known = known.unwrap_or_else(|| text.to_owned());
    let lines = match commands(&known) {
        Some(parts) => parts.into_iter().map(|(from, to)| &known[from..to]).collect::<Vec<_>>(),
        None => known.split([';', '|', '&', '\n', '(', ')', '`']).map(|line| ["do ", "then ", "else "].iter().find_map(|word| line.trim().strip_prefix(word)).unwrap_or(line)).collect(),
    };
    // What the shell runs may not be what stands there: a comment, a name with another meaning, a script that goes elsewhere.
    let mut strays = strange(&known) || other_words(&flat) || flat.contains("GH_HOST") || flat.contains("GH_CONFIG");
    // What stands before the program: other words of the shell, variables, and programs that start another one.
    let before = |word: &&str| matches!(*word, "{" | "!" | "if" | "while" | "until" | "do" | "then" | "else" | "time" | "command" | "env" | "nohup" | "nice" | "timeout" | "exec" | "sudo")
        || word.starts_with('-') || word.split_once('=').is_some_and(|(name, _)| is_name(name)) || word.trim_end_matches(['s', 'm', 'h']).bytes().all(|b| b.is_ascii_digit());
    let lines = lines.into_iter().map(|line| shell_words(line).unwrap_or_else(|| line.split_whitespace().map(|word| word.trim_matches(['"', '\'']).to_owned()).collect())).collect::<Vec<_>>();
    let lines = lines.iter().map(|all| {
        let all = all.iter().map(String::as_str).collect::<Vec<_>>();
        let start = all.iter().take_while(|word| before(word)).count();
        let mut words = all[start..].to_vec();
        // An option of the program in front can name another folder or user: `env -C x git fetch`.
        strays |= all[..start].iter().any(|word| matches!(*word, "env" | "sudo")) && all[..start].iter().any(|word| word.starts_with('-'));
        let called_at = |word: &str| matches!(word.rsplit('/').next(), Some("git" | "gh"));
        if all.iter().take(start + 1).any(|word| matches!(*word, "env" | "sudo" | "timeout" | "nice" | "nohup" | "command" | "exec" | "time" | "builtin" | "xargs" | "stdbuf" | "setsid" | "ionice" | "doas" | "flock" | "strace"))
            && !words.first().is_some_and(|word| called_at(word)) && let Some(at) = words.iter().position(|word| called_at(word)) { words.drain(..at); strays = true; }
        if let Some(program) = words.first_mut() && let Some((_, name)) = program.rsplit_once('/') { *program = name; }
        words
    }).filter(|words| !words.is_empty()).collect::<Vec<_>>();
    // The command of git behind its own options, and the folders these name.
    fn verb<'w, 't>(words: &'w [&'t str]) -> Option<(&'t str, &'w [&'t str], Vec<&'t str>)> {
        let mut rest = words.strip_prefix(&["git"])?;
        let mut folders = Vec::new();
        while let Some((option, more)) = rest.split_first().filter(|(word, _)| word.starts_with('-')) {
            let takes = matches!(*option, "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--config-env" | "--attr-source");
            // Another option can name another repository.
            if *option == "-C" { folders.push(*more.first()?); } else if takes || option.contains('=') { folders.push("$"); }
            rest = if takes { more.get(1..)? } else { more };
        }
        rest.split_first().map(|(verb, rest)| (*verb, rest, folders))
    }
    // The folder that relative names count from. A `cd` is followed only where the line begins with it.
    let fixed = |text: &str| !text.is_empty() && !text.contains(['$', '`', '*', '?', '[', '{', '\\', '~']) && !text.starts_with('-');
    let inner = |folder: PathBuf, to: &str| fixed(to).then(|| resolve(&folder, Path::new(to)).unwrap_or_else(|| folder.join(to)));
    let place = match &lines[..] {
        _ if moves(&known) || moves(&flat) => None,
        [first, rest @ ..] if !rest.iter().any(|words| words[0] == "cd") => match first[..] { ["cd", to] => inner(cwd.to_owned(), to), ["cd", ..] => None, _ => Some(cwd.to_owned()) },
        _ => None,
    };
    let at = |folders: &[&str], name: &str| folders.iter().try_fold(place.clone()?, |folder, to| inner(folder, to)).filter(|_| name.is_empty() || fixed(name)).map(|folder| format!("{}\n{name}", folder.display()));
    let applies = lines.iter().any(|words| words.first() == Some(&"patch") || matches!(verb(words), Some(("apply" | "am", ..))));
    let (mut found, mut names) = (BTreeSet::new(), Vec::new());
    for words in &lines {
        let (options, others) = options(&words[1..], "Rb", &["--repo", "--branch", "--color"]);
        match (words[0], &others[..]) {
            ("gh", ["pr", verb @ ("checkout" | "co" | "diff"), rest @ ..]) if *verb != "diff" || applies => names.push((rest.first().copied().unwrap_or_default(), hub_of(&options, rest.first(), &at))),
            ("gh", ["co", rest @ ..]) => names.push((rest.first().copied().unwrap_or_default(), hub_of(&options, rest.first(), &at))),
            ("curl" | "wget", _) if applies => names.extend(words.iter().filter_map(|word| { let (repo, rest) = word.split_once("/pull/")?; Some((rest.split(['.', '/']).next()?, fixed(repo).then(|| hub(repo)))) })),
            _ => {}
        }
        let Some(("fetch" | "pull", rest, folders)) = verb(words) else { continue };
        let (_, others) = self::options(rest, "josX", &["--depth", "--deepen", "--upload-pack", "--server-option", "--refmap", "--negotiation-tip", "--jobs", "--shallow-since", "--shallow-exclude", "--filter", "--strategy", "--strategy-option"]);
        let remote = others.first().copied().unwrap_or_default();
        // An option that is not known can take the word behind it.
        strays |= rest.iter().any(|word| word.starts_with('-') && !FETCH.contains(&word.split('=').next().unwrap_or(word)) && !word.strip_prefix("-j").is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit())));
        let is_address = |word: &str| word.contains("://") || word.starts_with("git@");
        let from = if is_address(remote) { fixed(remote).then(|| hub(remote)) } else if remote.contains("pull/") || remote.contains('/') { None } else { at(&folders, remote) };
        for word in rest {
            if is_address(word) { found.insert(Foreign { from: fixed(word).then(|| hub(word)), what: (*word).to_owned() }); }
            let name = word.split_once("pull/").and_then(|(_, after)| after.split_once('/')).filter(|(_, end)| ["head", "merge", "*"].iter().any(|own| end.starts_with(own)));
            names.extend(name.map(|(name, _)| (name, from.clone())));
            // `refs/*`, `refs/pull/*`: every one of them.
            let start = word.split(':').next().and_then(|from| from.trim_start_matches('+').split_once('*')).map(|(start, _)| start);
            if name.is_none() && start.is_some_and(|start| "refs/pull/".starts_with(start) || start.starts_with("refs/pull/")) { found.extend(whole()); }
        }
    }
    let mut loops = BTreeMap::new();
    for (name, from) in names {
        // `https://github.com/a/b/pull/7`
        let name = name.split_once("/pull/").map_or(name, |(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or_default()).trim_start_matches('#');
        if !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()) { found.insert(Foreign { from, what: name.to_owned() }); continue; }
        let numbers = loops.entry(name).or_insert_with(|| numbers(&known, name.strip_prefix('$')?.trim_start_matches('{').trim_end_matches('}')));
        match numbers { Some(numbers) => found.extend(numbers.iter().map(|what| Foreign { from: from.clone(), what: what.clone() })), None => found.extend(whole()) }
    }
    let mut found = if strays { found.into_iter().map(|code| Foreign { from: None, ..code }).collect() } else { found };
    // Where these stand is not followed.
    for code in inner_lines(text).iter().filter(|line| line.len() < text.len()).flat_map(|line| foreign_code_in(line, cwd, depth + 1)) {
        if !found.contains(&code) { found.insert(Foreign { from: None, ..code }); }
    }
    found
}

/// The words of a command as the shell makes them, without quotes and backslashes. None if a quote does not end.
fn shell_words(line: &str) -> Option<Vec<String>> {
    let (mut words, mut word, mut left) = (Vec::new(), None::<String>, line.chars());
    while let Some(c) = left.next() {
        if c.is_whitespace() { words.extend(word.take()); continue; }
        if c == '\\' { match left.next() { Some('\n') => {} next => word.get_or_insert_default().extend(next) } continue; }
        let own = word.get_or_insert_default();
        match c {
            '\'' => loop { match left.next()? { '\'' => break, c => own.push(c) } },
            '"' => loop { match left.next()? { '"' => break, '\\' => match left.next()? { c @ ('$' | '`' | '"' | '\\') => own.push(c), '\n' => {} c => own.extend(['\\', c]) }, c => own.push(c) } },
            c => own.push(c),
        }
    }
    words.extend(word);
    Some(words)
}

/// The commands in `$(…)` and in backticks, and the text that a shell is given behind `<<<`.
fn inner_lines(text: &str) -> Vec<String> {
    let shell = text.split(|c: char| c.is_whitespace() || ";|&()\"'".contains(c)).any(is_shell);
    let (mut lines, mut double, mut at) = (Vec::new(), false, 0);
    while let Some(c) = text[at..].chars().next() {
        let rest = &text[at + c.len_utf8()..];
        at += c.len_utf8();
        match c {
            '\\' => at += rest.chars().next().map_or(0, char::len_utf8),
            '"' => double = !double,
            '\'' if !double => at += rest.find('\'').map_or(rest.len(), |end| end + 1),
            '`' => { let Some(end) = rest.find('`') else { break }; lines.push(rest[..end].to_owned()); at += end + 1; }
            '$' if rest.starts_with('(') => if let Some(end) = closed_by(&rest[1..], '(', ')') { lines.push(rest[1..=end].to_owned()); at += end + 2; },
            '<' if !double && shell && rest.starts_with("<<") => {
                let rest = rest[2..].trim_start();
                // Up to the end of its word, whatever stands behind that.
                let ends = rest.char_indices().map(|(at, _)| at).chain([rest.len()]).skip(1).take(4096).find(|end| (*end == rest.len() || rest[*end..].starts_with(|c: char| c.is_whitespace() || ";|&)".contains(c))) && shell_words(&rest[..*end]).is_some());
                lines.extend(ends.and_then(|end| shell_words(&rest[..end])).into_iter().flatten().take(1));
            }
            _ => {}
        }
    }
    lines
}

/// Options of `git fetch` and `git pull` that name no repository.
const FETCH: &[&str] = &[
    "-q", "--quiet", "-v", "--verbose", "-p", "--prune", "-P", "--prune-tags", "-t", "--tags", "-n", "--no-tags", "-f", "--force", "-a", "--append", "--atomic", "--dry-run", "--progress", "--no-progress", "-4", "-6", "--ipv4", "--ipv6", "--depth", "--deepen",
    "--unshallow", "--update-shallow", "-u", "--update-head-ok", "-k", "--keep", "-r", "--rebase", "--no-rebase", "--ff", "--ff-only", "--no-ff", "--commit", "--no-commit", "--autostash", "--no-autostash", "--edit", "--no-edit", "--squash", "--stat", "--no-stat",
    "--no-recurse-submodules", "--recurse-submodules", "--jobs", "--refmap", "--filter", "--shallow-since", "--shallow-exclude", "--no-write-fetch-head", "-s", "--strategy", "-X", "--strategy-option", "-fq", "-qf",
];

/// Whether a line has a comment, a function, or a word that changes what its other words do.
fn strange(text: &str) -> bool {
    text.starts_with('#') || text.contains("()") || text.contains("CDPATH") || text.match_indices('#').any(|(at, _)| text[..at].ends_with(|c: char| c.is_whitespace() || ";&|()".contains(c))) || other_words(text)
}

/// Whether one of the words of a line changes what the others do.
fn other_words(text: &str) -> bool {
    text.split(|c: char| c.is_whitespace() || ";|&(){}'\"".contains(c)).any(|word| matches!(word, "eval" | "builtin" | "alias" | "source" | "function" | "." | "chroot" | "shopt"))
}

/// The repository that a command of `gh` means: the one it names, or that of its folder.
fn hub_of(options: &[(&str, Option<&str>)], pull: Option<&&str>, at: &dyn Fn(&[&str], &str) -> Option<String>) -> Option<String> {
    let named = pull.and_then(|pull| pull.split_once("/pull/")).map(|(repo, _)| repo).or_else(|| options.iter().rfind(|(name, _)| *name == "R" || "--repo".starts_with(name) && name.len() > 2).map(|(_, repo)| repo.unwrap_or("$")));
    match named { Some(repo) => (!repo.contains(['$', '`'])).then(|| hub(repo.trim_start_matches('='))), None => at(&[], "") }
}

/// The numbers that `for n in 19 20` gives a variable, if nothing else in the line sets it.
fn numbers(text: &str, name: &str) -> Option<Vec<String>> {
    if !is_name(name) { return None; }
    let (_, rest) = text.split_once(&format!("for {name} in "))?;
    let list = rest.split([';', '\n']).next()?;
    let numbers = list.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
    (!numbers.is_empty() && numbers.iter().all(|n| n.bytes().all(|b| b.is_ascii_digit())) && set_once(text, name)).then_some(numbers)
}

// ---------------------------------------------------------------------------
// Variables
// ---------------------------------------------------------------------------

/// Whether a name stands only once in a line but where its value is used, so that only one place can set it.
fn set_once(text: &str, name: &str) -> bool {
    let by_name = ["eval", "source", "read", "declare", "typeset", "local", "export", "let", "mapfile", "readarray", "getopts", "vared", "unset"];
    let words = |word: &str| by_name.contains(&word) || word.contains("IFS");
    if text.split(|c: char| c.is_whitespace() || ";|&(){}'\"".contains(c)).any(words) || text.contains("printf -v") { return false; }
    let loads = |command: &str| command.split_whitespace().find(|word| !matches!(*word, "do" | "then" | "else" | "if" | "while" | "until" | "!")) == Some(".");
    if text.split([';', '|', '&', '\n', '(', ')', '{', '}']).any(loads) { return false; }
    let bytes = text.as_bytes();
    let part = |b: Option<&u8>| b.is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_');
    let mut set = 0;
    for (at, _) in text.match_indices(name) {
        if at > 0 && part(bytes.get(at - 1)) || part(bytes.get(at + name.len())) { continue; }
        let (before, after) = (&text[..at], &text[at + name.len()..]);
        if before.ends_with("${") {
            if after.starts_with(['=', '[']) || after.starts_with(":=") { return false; }
        } else if !before.ends_with(['$', '-', '/', '.', '%']) { set += 1; }
    }
    set == 1
}

/// The rest of a path behind `$HOME/`.
fn in_home(text: &str) -> Option<&str> { ["$HOME/", "${HOME}/"].iter().find_map(|start| text.strip_prefix(start)) }

/// The length of a `$(mktemp …)` at the start of a text that makes something new in the folder for temporary files.
fn new_file(text: &str) -> Option<usize> {
    let quoted = text.starts_with('"');
    let inner = text.strip_prefix('"').unwrap_or(text).strip_prefix("$(mktemp")?;
    let (options, after) = inner.split_once(')')?;
    let words = options.split(' ').filter(|word| !word.is_empty()).collect::<Vec<_>>();
    let plain = options.is_empty() || options.starts_with(' ') && options.chars().all(|c| c.is_ascii_alphanumeric() || " _-./".contains(c));
    let there = words.contains(&"-t");
    let known = |word: &&str| matches!(*word, "-d" | "-q" | "-t" | "--directory") || word.contains("XXX") && !word.contains("..") && (word.starts_with("/tmp/") || there && !word.contains('/'));
    if !plain || !words.iter().all(known) || quoted && !after.starts_with('"') { return None; }
    Some(text.len() - after.len() + usize::from(quoted))
}

/// A fixed value behind a `=`, and its length in the text.
fn value(text: &str, home: &str) -> Option<(String, usize)> {
    if let Some(length) = new_file(text) { return Some((NEW.into(), length)); }
    let plain = |c: char| c.is_ascii_alphanumeric() || "_-./:+,@%".contains(c);
    let (body, length) = match text.chars().next()? {
        quote @ ('"' | '\'') => { let (body, _) = text[1..].split_once(quote)?; (body, body.len() + 2) }
        _ => { let end = text.find(|c: char| !plain(c) && !"~${}".contains(c)).unwrap_or(text.len()); (&text[..end], end) }
    };
    let whole = match (body.strip_prefix("~/").filter(|_| length == body.len()), in_home(body).filter(|_| !text.starts_with('\''))) {
        (Some(rest), _) | (_, Some(rest)) => format!("{home}/{rest}"),
        _ => body.to_owned(),
    };
    (!whole.is_empty() && whole.chars().all(plain)).then_some((whole, length))
}

/// Whether the text before a command leaves nothing open that it would stand in, or that decides whether it runs.
fn on_its_own(before: &str, marks: &[Mark]) -> bool {
    if before.trim_end().ends_with(['|', '&', '\\']) { return false; }
    let mut open = 0_i32;
    let mut at = 0;
    for word in before.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
        if marks.get(at) == Some(&Mark::Bare) {
            // The end of a block counts only where a command begins: `echo done` ends nothing.
            let begins = before[..at].trim_end_matches([' ', '\t']).ends_with([';', '\n', '&']);
            match word { "if" | "for" | "while" | "until" | "select" | "case" => open += 1, "fi" | "done" | "esac" if begins => open -= 1, _ => {} }
        }
        at += word.len();
        at += before[at..].chars().next().map_or(0, char::len_utf8);
    }
    open == 0
}

/// The line with the values of variables that it sets once, to a fixed text. None if its quotes are not certain. Each variable can
/// hold another one a few times, so a short line can stand for more than there is memory.
fn with_values(text: &str, home: &Path) -> Result<Option<String>, TooLong> {
    let Some(home) = home.to_str() else { return Ok(None) };
    let mut text = text.to_owned();
    let (mut from, mut tries) = (0, 0);
    for _ in 0..MAX_VARIABLES {
        let Some(marks) = marks(&text) else { return Ok(None) };
        let bytes = text.as_bytes();
        let is = |at: usize, all: &[u8]| marks[at] == Mark::Bare && all.contains(&bytes[at]);
        let count = |to: usize, one: u8| (0..to).filter(|at| is(*at, &[one])).count();
        let found = (from..bytes.len()).find_map(|at| {
            if marks[at] != Mark::Bare || !(bytes[at].is_ascii_alphabetic() || bytes[at] == b'_') { return None; }
            let start = text[..at].trim_end_matches([' ', '\t']);
            if !start.is_empty() && !is(start.len() - 1, b";\n") || tries == MAX_TRIES { return None; }
            tries += 1;
            let (name, rest) = text[at..].split_once('=')?;
            // Not in a group, where it would hold only there. zsh has names of its own.
            // One of the environment could change what other programs do.
            if !is_name(name) || name.to_ascii_lowercase().contains("path") || name == "HOME" || sets_home(&text) || std::env::var_os(name).is_some() || !on_its_own(&text[..at], &marks)
                || count(at, b'(') != count(at, b')') || count(at, b'{') != count(at, b'}') || !set_once(&text, name) { return None; }
            let (value, length) = value(rest, home)?;
            let end = at + name.len() + 1 + length;
            let after = text[end..].trim_start_matches([' ', '\t']);
            (after.is_empty() || after.starts_with([';', '\n']) || after.starts_with("&&")).then(|| (at, name.to_owned(), value, end))
        });
        let Some((at, name, value, end)) = found else { break };
        let (mut out, mut done) = (String::new(), end);
        for dollar in text[end..].match_indices('$').map(|(at, _)| end + at) {
            if dollar < done || marks[dollar] == Mark::Fixed { continue; }
            let rest = &text[dollar + 1..];
            let length = if rest.strip_prefix(&*name).is_some_and(|after| !after.starts_with(|c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '['))) { name.len() + 1 }
                else if rest.starts_with(&format!("{{{name}}}")) { name.len() + 3 }
                else { continue };
            if out.len() + (dollar - done) + value.len() > MAX_VALUES { return Err(TooLong); }
            out.push_str(&text[done..dollar]);
            out.push_str(&value);
            done = dollar + length;
        }
        out.push_str(&text[done..]);
        // What still uses it needs it, also a text that runs later, as in `trap 'rm $f' EXIT`, or what stands before it.
        let part = |after: &str| !after.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
        let left = [&text[..at], &*out].iter().any(|text| ["$", "${"].iter().any(|start| text.match_indices(&format!("{start}{name}")).any(|(at, found)| part(&text[at + found.len()..]))));
        let set = if left { &text[at..end] } else { "true" };
        from = at + set.len();
        text = format!("{}{set}{out}", &text[..at]);
    }
    Ok(Some(text))
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// Where the commands of a line begin and end.
fn commands(text: &str) -> Option<Vec<(usize, usize)>> {
    let marks = marks(text)?;
    let bytes = text.as_bytes();
    let ends = |at: usize| marks[at] == Mark::Bare && match bytes[at] {
        b';' | b'\n' | b'|' | b'(' | b')' => true,
        // Not in `2>&1` and `&>`.
        b'&' => !(at > 0 && matches!(bytes[at - 1], b'>' | b'<')) && bytes.get(at + 1) != Some(&b'>'),
        _ => false,
    };
    let (mut parts, mut from) = (Vec::new(), 0);
    for at in (0..bytes.len()).filter(|at| ends(*at)).chain([bytes.len()]) {
        let mut start = at - text[from..at].trim_start().len();
        while let Some(rest) = ["do ", "then ", "else ", "! "].iter().find_map(|word| text[start..at].strip_prefix(word)) { start = at - rest.trim_start().len(); }
        parts.push((start, at));
        from = (at + 1).min(bytes.len());
    }
    Some(parts)
}

/// The line with a plain file in the place of each stored output that a reading program names.
fn with_outputs(text: &str, own: &Own) -> Option<String> {
    let home = own.home.to_str()?;
    if !text.contains(".claude/projects/") || text.contains("$_") || text.contains("xargs") { return Some(text.into()); }
    let mut out = text.to_owned();
    for (from, to) in commands(text)?.into_iter().rev() {
        let command = &text[from..to];
        let mut words = command.split_whitespace();
        let Some(name) = words.next().filter(|name| READERS.contains(name)) else { continue };
        // Its scripts and options can write and start programs.
        if name == "awk" && (words.any(|word| word.starts_with("-i") || word.starts_with("-f") || word.starts_with("-l") || word.starts_with("-E") || ["--i", "--f", "--l", "--e"].iter().any(|start| word.starts_with(start))) || command.contains('>') || command.contains('|') && command.contains("print") || command.contains("system") || command.contains("getline")) { continue; }
        for start in [format!("{home}/.claude/projects/"), "~/.claude/projects/".into()] {
            let places = command.match_indices(&start).map(|(at, _)| at).collect::<Vec<_>>();
            for at in places.into_iter().rev() {
                let path = &command[at..];
                let path = &path[..path.find(|c: char| !c.is_ascii_alphanumeric() && !"_-./~".contains(c)).unwrap_or(path.len())];
                let before = command[..at].trim_end_matches(['"', '\'']);
                let whole = before.ends_with([' ', '\t']) && !before.trim_end().ends_with(['>', '<', '&', '|']) && !command[at + path.len()..].starts_with(['$', '*', '?', '[', '{', '\\']);
                let real = path.strip_prefix("~/").map_or_else(|| PathBuf::from(path), |rest| own.home.join(rest));
                if whole && stored_output(&real, own.home, own.project) { out.replace_range(from + at..from + at + path.len(), OUTPUT); }
            }
        }
    }
    Some(out)
}

/// The line without a `trap 'rm -rf "$t"' EXIT`, if `t` is a new temporary file or folder.
fn without_trap(text: &str) -> String {
    let Some((before, rest)) = text.split_once("trap 'rm ") else { return text.into() };
    let Some((body, after)) = rest.split_once('\'') else { return text.into() };
    let words = body.split_whitespace().skip_while(|word| word.starts_with('-') && word[1..].chars().all(|letter| "rRfv".contains(letter))).collect::<Vec<_>>();
    let [word] = words[..] else { return text.into() };
    let word = word.trim_matches('"');
    let Some(name) = word.strip_prefix('$').map(|name| name.strip_prefix('{').and_then(|name| name.strip_suffix('}')).unwrap_or(name)).filter(|name| is_name(name)) else { return text.into() };
    let new = set_once(text, name) && text.match_indices(&format!("{name}=")).any(|(at, set)| !text[..at].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_') && new_file(&text[at + set.len()..]).is_some());
    let signals = after.split([';', '\n', '&', '|']).next().unwrap_or_default();
    let known = signals.split_whitespace().all(|word| matches!(word, "EXIT" | "INT" | "TERM" | "HUP" | "0"));
    let begins = before.is_empty() || before.trim_end_matches([' ', '\t']).ends_with([';', '\n', '&']);
    if new && known && begins { format!("{before}true{}", &after[signals.len()..]) } else { text.into() }
}

/// Whether a line changes what `~` is. `XDG_DATA_HOME=` does not.
fn sets_home(text: &str) -> bool { text.match_indices("HOME=").any(|(at, _)| !text[..at].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_')) }

/// The line with `touch` in the place of each `rm` that only takes away what the crew made: whether such a place may be
/// changed is still judged.
fn without_removals(text: &str, own: &Own) -> Option<String> {
    let mut out = text.to_owned();
    // What is moved or linked there is not the crew's.
    let moved = text.split(|c: char| !c.is_alphanumeric()).any(|word| matches!(word, "mv" | "ln" | "mount" | "rename" | "renames" | "renameSync" | "symlink" | "symlinkSync"))
        // Not the name of a file, as in `/tmp/move.py`.
        || text.split(|c: char| c.is_whitespace() || "'\"();".contains(c)).any(|word| !word.contains('/') && word.split('.').any(|part| matches!(part, "move" | "link")));
    if moved || !text.contains("rm ") || sets_home(text) { return Some(out); }
    let parts = commands(text)?;
    // Where a line stands that goes to a folder first, and to no other.
    let alone = text.split(|c: char| !c.is_alphanumeric()).filter(|word| matches!(*word, "cd" | "pushd" | "popd" | "chdir")).count() == 1;
    // Only what follows it for certain stands there.
    let base = parts.first().filter(|(_, to)| alone && (text[*to..].starts_with("&&") || text[*to..].starts_with([';', '\n']))).and_then(|(from, to)| text[*from..*to].strip_prefix("cd "))
        .filter(|_| !text.trim_start().starts_with('(')).and_then(|folder| file(folder.trim(), own.home)).filter(|folder| folder.is_absolute() && folder.is_dir());
    for (from, to) in parts.into_iter().rev() {
        let Some(rest) = text[from..to].strip_prefix("rm ") else { continue };
        let Some(files) = removed(rest, base.as_deref(), own) else { continue };
        let paths = files.iter().map(|file| file.to_str()).collect::<Option<Vec<_>>>()?;
        out.replace_range(from..to, &format!("touch {}", paths.join(" ")));
    }
    Some(out)
}

/// The path that a word is for the shell, if that is fixed. It can still be relative.
fn file(word: &str, home: &Path) -> Option<PathBuf> {
    let quoted = ['"', '\''].iter().find_map(|quote| word.strip_prefix(*quote)?.strip_suffix(*quote));
    let single = word.starts_with('\'');
    // The number of the shell, as in `/tmp/x.$$`, makes a name that nobody else has.
    let word = if single { quoted?.to_owned() } else { quoted.unwrap_or(word).replace("$$", "0frag0") };
    let rest = word.strip_prefix("~/").filter(|_| quoted.is_none()).or_else(|| in_home(&word).filter(|_| !single));
    let plain = |text: &str| text.chars().all(|c| c.is_ascii_alphanumeric() || "_-./+,@%".contains(c));
    let path = match rest { Some(rest) if plain(rest) => home.join(rest), None if plain(&word) && !word.is_empty() => PathBuf::from(&word), _ => return None };
    // Without a last slash.
    (!path.components().any(|part| part == Component::ParentDir)).then(|| path.components().filter(|part| *part != Component::CurDir).collect())
}

/// The files behind an `rm`, if all of them are the crew's own outside the project. `base`: where the line stands.
fn removed(text: &str, base: Option<&Path>, own: &Own) -> Option<Vec<PathBuf>> {
    let mut files = Vec::new();
    for word in text.replace("> /dev/null", ">/dev/null").split_whitespace() {
        // A comment, which has nothing special in it here.
        if word.starts_with('#') { break; }
        if matches!(word, "2>/dev/null" | ">/dev/null" | "&>/dev/null" | "2>&1" | "--" | "--recursive" | "--force" | "--verbose") { continue; }
        if let Some(letters) = word.strip_prefix('-') {
            if letters.is_empty() || !letters.chars().all(|letter| "rRfv".contains(letter)) { return None; }
            continue;
        }
        let path = file(word, own.home)?;
        let path = if path.is_absolute() { path } else if path.as_os_str().is_empty() { return None } else { base?.join(path) };
        if path.starts_with(own.project) || own.project.starts_with(&path) || own.home.starts_with(&path) { return None; }
        let theirs = match path.symlink_metadata() {
            // Only this line itself can make it.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(_) => true,
            Ok(_) => resolve(Path::new(""), &path).as_deref() != Some(&*path) || !(own.made)(&path),
        };
        if theirs { return None; }
        files.push(path);
    }
    (!files.is_empty()).then_some(files)
}
