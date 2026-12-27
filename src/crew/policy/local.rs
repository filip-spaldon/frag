//! Ordinary work with git and its like that the table of the policy leaves out, because every other mode asks about it.
//! In `auto` some of it needs no card. Only exact forms count; the crude scan judges all others.

use super::outside::credential;
use super::{Class, Place, SHELLS, Simple, Word};
use std::fs;
use std::io::{ErrorKind, Read as _};
use std::path::{Path, PathBuf};

const MAX_INDEX: u64 = 16 * 1024 * 1024;
/// Entries of a folder to delete that are looked at for repositories.
const MAX_CHILDREN: usize = 5_000;
/// Hidden folders that tools make and make again.
const CACHES: &[&str] = &[
    ".next", ".nuxt", ".output", ".svelte-kit", ".turbo", ".cache", ".parcel-cache", ".vite", ".angular", ".gradle", ".venv", ".tox", ".eggs",
    ".pytest_cache", ".mypy_cache", ".ruff_cache", ".nyc_output",
];

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

impl Place {
    /// `Local` is work like an edit in the project, `Unclear` goes to the check of the agent. None: the scan decides.
    pub(super) fn local(&self, command: &Simple, words: &[&Word]) -> Option<Class> {
        let plain = |word: &&Word| word.fixed() && word.caret.is_none() && !word.odd;
        // In a crew of the home folder nearly everything is in the "project".
        if !self.closed.is_empty() || !command.redirects.is_empty() || command.here.is_some() || !words.iter().all(plain) { return None; }
        let texts = words.iter().map(|word| word.text.as_str()).collect::<Vec<_>>();
        match texts[..] {
            ["git", verb @ ("checkout" | "switch" | "stash"), ref rest @ ..] => {
                // Its hooks run then, and those of another repository in the project are not the user's.
                self.repository().filter(|top| super::outside::same_repository(top, &self.project))?;
                self.git(verb, &rest.iter().copied().filter(|word| !matches!(*word, "-q" | "--quiet")).collect::<Vec<_>>())
            }
            ["chmod", "+x" | "u+x" | "a+x" | "ug+x", _, ..] => {
                let file = |word: &&Word| !word.text.starts_with('-') && self.target(word).is_ok() && !self.cwd.join(&word.text).is_dir();
                words[2..].iter().all(file).then_some(Class::Local)
            }
            ["rm", ref rest @ ..] => {
                let (options, operands): (Vec<_>, Vec<_>) = rest.iter().zip(&words[1..]).partition(|(text, _)| text.starts_with('-'));
                let known = |text: &str| matches!(text, "--recursive" | "--force" | "--verbose")
                    || text.len() > 1 && text[1..].chars().all(|letter| "rRfv".contains(letter));
                let ignored = !operands.is_empty() && options.iter().all(|(text, _)| known(text)) && operands.iter().all(|(_, word)| self.ignored(word));
                ignored.then_some(Class::Unclear)
            }
            ["gh", "pr" | "issue" | "run" | "repo" | "release", "view" | "list" | "status" | "diff" | "checks", ref rest @ ..] => {
                // A filter can show the environment, and `--web` opens a browser.
                let quiet = |word: &&str| !matches!(*word, "-w" | "--web") && !word.to_ascii_lowercase().contains("env") && !word.contains("import") && !word.contains("include");
                rest.iter().all(quiet).then_some(Class::Unclear)
            }
            _ => None,
        }
    }

    fn git(&self, verb: &str, rest: &[&str]) -> Option<Class> {
        let named = |text: &str| !text.is_empty() && !text.starts_with('-') && !text.contains("..") && text.chars().all(|c| c.is_alphanumeric() || "_-./~@".contains(c));
        match (verb, rest) {
            // Git refuses if there is such a branch, or if a change would be lost.
            ("checkout", ["-b", name]) | ("switch", ["-c" | "--create", name]) => named(name).then_some(Class::Local),
            // It takes over the files of another place, also the settings of agents.
            ("checkout", ["-b", name, start]) | ("switch", ["-c" | "--create", name, start]) => (named(name) && named(start)).then_some(Class::Unclear),
            // The name of a file would bring back its old content.
            ("checkout", [name]) => (*name == "-" || named(name) && self.cwd.join(name).symlink_metadata().is_err()).then_some(Class::Unclear),
            ("stash", []) => Some(Class::Unclear),
            ("stash", ["pop" | "apply", rest @ ..]) => {
                let which = |word: &&str| *word == "--index" || word.bytes().all(|b| b.is_ascii_digit())
                    || word.strip_prefix("stash@{").and_then(|rest| rest.strip_suffix('}')).is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()));
                rest.iter().all(which).then_some(Class::Unclear)
            }
            ("stash", ["push", rest @ ..]) => {
                let mut rest = rest.iter();
                while let Some(word) = rest.next() {
                    match *word {
                        "-u" | "--include-untracked" | "-k" | "--keep-index" | "-S" | "--staged" => {}
                        "-m" | "--message" => _ = rest.next()?,
                        _ => return None,
                    }
                }
                Some(Class::Unclear)
            }
            _ => None,
        }
    }

    /// The top of the repository around the folder of the command, if it is not above the project.
    fn repository(&self) -> Option<PathBuf> {
        let top = self.cwd.ancestors().take_while(|folder| folder.starts_with(&self.project)).find(|folder| folder.join(".git").symlink_metadata().is_ok())?;
        // A folder below it could be a repository as well, with settings that an agent may have written.
        (top == self.cwd || !self.in_planted_repository()).then(|| top.to_path_buf())
    }

    /// Whether git ignores a folder of the project by its name and knows no file in it: what a build made.
    fn ignored(&self, word: &Word) -> bool {
        let text = word.text.trim_end_matches('/');
        let text = text.strip_prefix("./").unwrap_or(text);
        let fixed = |part: &str| !part.is_empty() && part != ".." && part != "." && (!part.starts_with('.') || CACHES.contains(&part)) && !credential(part);
        if !text.split('/').all(fixed) || self.target(word).is_err() { return false; }
        let Some(top) = self.repository() else { return false };
        let Ok(folder) = self.cwd.strip_prefix(&top) else { return false };
        // A link in the path leads elsewhere, where other rules may count.
        if super::resolve(&self.cwd, Path::new(text)).as_deref() != Some(&*self.cwd.join(text)) { return false; }
        let path = folder.join(text);
        let Some(path) = path.to_str() else { return false };
        let Some(files) = git_folder(&top).and_then(|git| index(&git)) else { return false };
        if files.iter().any(|(_, name)| name.strip_prefix(path.as_bytes()).is_some_and(|rest| rest.is_empty() || rest[0] == b'/')) { return false; }
        // Somebody's history, such as the worktrees of a repository.
        let children = fs::read_dir(top.join(path)).into_iter().flatten().flatten().take(MAX_CHILDREN + 1).map(|entry| entry.path()).collect::<Vec<_>>();
        if children.len() > MAX_CHILDREN || children.iter().any(|child| child.join(".git").symlink_metadata().is_ok()) { return false; }
        let parts = path.split('/').collect::<Vec<_>>();
        (0..parts.len()).any(|depth| {
            let Ok(rules) = fs::read_to_string(top.join(parts[..depth].join("/")).join(".gitignore")) else { return false };
            names(&rules, &parts[depth..])
        })
    }
}

/// Whether rules of git name the start of a path, without a pattern. A rule that takes some of it back ends this.
fn names(rules: &str, parts: &[&str]) -> bool {
    let mut found = false;
    for rule in rules.lines().map(str::trim_end).filter(|rule| !rule.is_empty() && !rule.starts_with('#')) {
        if rule.starts_with('!') { if parts.iter().any(|part| rule.contains(part)) || rule.contains('*') { return false; } else { continue; } }
        let rule = rule.strip_suffix('/').unwrap_or(rule);
        let rule = rule.strip_prefix("**/").unwrap_or(rule);
        found |= if rule.contains('/') {
            let rule = rule.trim_start_matches('/').split('/').collect::<Vec<_>>();
            parts.starts_with(&rule)
        } else { parts.contains(&rule) };
    }
    found
}

// ---------------------------------------------------------------------------
// Files of git
// ---------------------------------------------------------------------------

/// Where git keeps the index of a repository or a worktree.
pub(super) fn git_folder(top: &Path) -> Option<PathBuf> {
    let git = top.join(".git");
    if git.symlink_metadata().ok()?.is_dir() { return Some(git); }
    super::resolve(top, Path::new(fs::read_to_string(&git).ok()?.trim().strip_prefix("gitdir:")?.trim()))
}

/// The modes and names in git's index. None if this does not understand all of it.
pub(super) fn index(git: &Path) -> Option<Vec<(u32, Vec<u8>)>> {
    let mut bytes = Vec::new();
    match fs::File::open(git.join("index")) {
        Ok(file) => _ = file.take(MAX_INDEX + 1).read_to_end(&mut bytes).ok()?,
        // Nothing was ever added.
        Err(error) if error.kind() == ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    }
    if bytes.len() as u64 > MAX_INDEX || bytes.get(..4)? != b"DIRC" { return None; }
    let number = |at: usize| Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
    let version = number(4).filter(|version| (2..=4).contains(version))?;
    let (mut at, mut found) = (12, Vec::<(u32, Vec<u8>)>::new());
    for _ in 0..number(8)? {
        // Times and numbers of the file, its mode among them, then a hash of 20 bytes.
        let start = at;
        let mode = number(start + 24)?;
        let flags = u16::from_be_bytes(bytes.get(start + 60..start + 62)?.try_into().ok()?);
        at = start + 62 + if flags & 0x4000 != 0 { 2 } else { 0 };
        let mut name = Vec::new();
        if version == 4 {
            // The end of the last name that goes, and what comes in its place.
            let mut cut = 0usize;
            for n in 0.. {
                let byte = *bytes.get(at)?;
                at += 1;
                if n > 3 { return None; }
                cut = (if n > 0 { cut + 1 } else { 0 }) << 7 | usize::from(byte & 127);
                if byte & 128 == 0 { break; }
            }
            let last = found.last().map_or(&[][..], |(_, name)| name);
            name.extend(&last[..last.len().checked_sub(cut)?]);
        }
        let end = at + bytes.get(at..)?.iter().position(|b| *b == 0)?;
        name.extend(&bytes[at..end]);
        if name.is_empty() || usize::from(flags & 0xfff) != name.len().min(0xfff) { return None; }
        at = if version == 4 { end + 1 } else { start + (end - start) / 8 * 8 + 8 };
        found.push((mode, name));
    }
    while at + 20 < bytes.len() {
        // One with a small letter must be understood: with it some files stand elsewhere.
        if !bytes.get(at)?.is_ascii_uppercase() { return None; }
        at = at.checked_add(8)?.checked_add(number(at + 4)? as usize)?;
    }
    (at + 20 == bytes.len()).then_some(found)
}

// ---------------------------------------------------------------------------
// Messages
// ---------------------------------------------------------------------------

/// A longer text is scanned with its messages.
const MAX_TEXT: usize = 32 * 1024;

/// The text without the messages of `git commit`, `git tag` and `git merge`: their words are neither commands nor paths. None
/// if it has none that is surely fixed text, or if anything in the line but plain git could make use of one.
pub(super) fn without_messages(text: &str) -> Option<String> {
    if text.len() > MAX_TEXT || !text.contains("git") || !["commit", "tag", "merge"].iter().any(|verb| text.contains(verb)) { return None; }
    // Codex sends every command as `/usr/bin/bash -lc '…'`.
    let script = SHELLS.iter().find_map(|shell| {
        let rest = text.strip_prefix(shell)?;
        ["-lc", "-c"].iter().find_map(|flag| rest.strip_prefix(' ')?.strip_prefix(flag)?.strip_prefix(' '))
    });
    if let Some(script) = script {
        let (word, rest) = word(script)?;
        if !rest.trim().is_empty() { return None; }
        let script = strip(&word?)?;
        return Some(format!("{}'{}'", &text[..text.len() - self::rest(text, " ")?.len()], script.replace('\'', r"'\''")));
    }
    strip(text)
}

/// How a byte of a line stands there: outside quotes, between double quotes, where a `$` still counts, or as it is.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mark { Bare, Double, Fixed }

/// For each byte whether it stands outside quotes and is not escaped. None if that is not certain (`marks`).
pub(super) fn bare(text: &str) -> Option<Vec<bool>> { Some(marks(text)?.into_iter().map(|mark| mark == Mark::Bare).collect()) }

/// How each byte of a line stands there. None if that is not certain: a comment, a
/// here-document, a backtick, a quote without an end, or quotes inside of `"$(…)"` and `"${…}"`.
pub(super) fn marks(text: &str) -> Option<Vec<Mark>> {
    let bytes = text.as_bytes();
    let mut out = vec![Mark::Fixed; bytes.len()];
    let mut at = 0;
    while at < bytes.len() {
        let next = bytes.get(at + 1);
        match bytes[at] {
            b'\\' => { at += 2; continue; }
            b'\'' => { at += text[at + 1..].find('\'')? + 2; continue; }
            b'"' => {
                at += 1;
                loop {
                    match *bytes.get(at)? {
                        b'"' => break,
                        b'\\' => at += 2,
                        b'`' => return None,
                        b'$' if matches!(bytes.get(at + 1), Some(b'(' | b'{')) => {
                            let inner = &text[at + 2..];
                            let end = inner.find(if bytes[at + 1] == b'(' { ')' } else { '}' })?;
                            let inner = &inner[..end];
                            // Only then the first bracket is surely the one that ends it.
                            let whole = if bytes[at + 1] == b'(' { inner.matches('{').count() == inner.matches('}').count() && !inner.contains("case") } else { !inner.contains('{') };
                            if !whole || inner.contains(['"', '\'', '\\', '(', '`', '#', '<']) { return None; }
                            out[at..at + end + 3].fill(Mark::Double);
                            at += end + 3;
                        }
                        _ => { out[at] = Mark::Double; at += 1; }
                    }
                }
            }
            b'`' => return None,
            b'$' if matches!(next, Some(b'\'' | b'"')) => return None,
            b'<' if next == Some(&b'<') => return None,
            b'#' if at == 0 || bytes[at - 1].is_ascii_whitespace() || b";|&()".contains(&bytes[at - 1]) => {
                // In a comment of plain words nothing is special, whether the shell takes it for one or not.
                let comment = text[at..].split('\n').next()?;
                if !comment.chars().all(|c| c == '#' || c.is_alphanumeric() || " _-.,:/+=".contains(c)) { return None; }
                at += comment.len();
                continue;
            }
            _ => out[at] = Mark::Bare,
        }
        at += 1;
    }
    Some(out)
}

/// A line without the commands in it that only read from GitHub (`github_words`). What is not certain stays.
pub(super) fn without_github_reads(text: &str) -> String {
    let Some(bare) = bare(text) else { return text.into() };
    let (mut out, mut done, mut at) = (String::new(), 0, 0);
    while let Some(next) = text[at..].find("gh ") {
        at += next;
        let line = text[..at].rsplit(['\n', ';', '|', '&', '(']).next().unwrap_or_default().trim();
        let begins = bare[at] && matches!(line, "" | "do" | "then" | "else" | "if" | "while" | "until" | "!");
        match begins.then(|| github_read(&text[at..], &|name| counts(text, name))).flatten() {
            Some(length) => {
                out.push_str(&text[done..at]);
                out.push_str("true ");
                at += length;
                done = at;
            }
            None => at += 3,
        }
    }
    out + &text[done..]
}

/// Whether a variable of a line has no values but the numbers of a `for n in 19 20`.
fn counts(text: &str, name: &str) -> bool {
    let words = text.split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '$' | '%')).filter(|word| !word.is_empty()).collect::<Vec<_>>();
    let start = format!("for {name} in ");
    let numbers = |rest: &str| rest.split([';', '\n']).next().is_some_and(|list| !list.trim().is_empty() && list.chars().all(|c| c.is_ascii_digit() || c == ' '));
    let loops = text.split(&start).skip(1).collect::<Vec<_>>();
    !loops.is_empty() && loops.iter().all(|rest| numbers(rest)) && words.iter().filter(|word| **word == name).count() == loops.len()
        && !text.split_whitespace().any(|word| word == ".")
        && !text.contains("IFS")
        && !text.split(|c: char| c.is_whitespace() || ";|&(){}'\"".contains(c))
            .any(|word| matches!(word, "eval" | "source" | "read" | "printf" | "declare" | "typeset" | "local" | "export" | "let" | "mapfile" | "readarray" | "getopts" | "vared"))
}

/// The length of the command at the start of a text, if it is simple and only reads from GitHub.
/// `number`: whether a variable of the line holds only numbers.
fn github_read(text: &str, number: &dyn Fn(&str) -> bool) -> Option<usize> {
    let ends = |rest: &str| rest.is_empty() || rest.starts_with([' ', '\t', '\n', ';', '|', '&', ')']);
    let (mut words, mut rest) = (Vec::new(), text);
    loop {
        rest = rest.trim_start_matches([' ', '\t']);
        if ends(rest) { break; }
        if let Some(after) = ["2>&1", "2>/dev/null"].iter().find_map(|to| rest.strip_prefix(to)) {
            if !ends(after) { return None; }
            rest = after;
            continue;
        }
        let (word, after) = match rest.chars().next()? {
            quote @ ('\'' | '"') => rest[1..].split_once(quote)?,
            _ => rest.split_at(rest.find(|c: char| !c.is_alphanumeric() && !"_-./:,=@%+$".contains(c)).unwrap_or(rest.len())),
        };
        let single = rest.starts_with('\'');
        if !ends(after) || word.contains('\n') || !single && word.contains(['\\', '`', '(', '{']) { return None; }
        let known = |word: &str| word.split('$').skip(1).all(|part| number(part.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').next().unwrap_or_default()));
        if !single && !known(word) { return None; }
        words.push((word, true));
        rest = after;
    }
    github_words(&words).then(|| text.len() - rest.len())
}

/// Whether these words are a command that only reads from GitHub. With each word: whether the shell leaves it as it is.
pub(super) fn github_words(words: &[(&str, bool)]) -> bool {
    if !words.iter().all(|(_, fixed)| *fixed) { return false; }
    const FLAGS: &[&str] = &[
        "--json", "--jq", "-q", "--template", "-t", "--repo", "-R", "--state", "-s", "--limit", "-L", "--author", "--assignee", "--label", "-l", "--search", "-S", "--milestone",
        "--comments", "--name-only", "--patch", "--color", "--log", "--log-failed", "--exit-status", "--required", "--job", "-j", "--branch", "--event", "--user", "--status", "--commit",
        "--head", "--base", "--draft", "--order", "--sort", "--owner", "--language", "--match", "--merged", "--closed", "--created", "--updated", "--visibility", "--archived",
        "--exclude-drafts", "--exclude-pre-releases", "--all", "-a",
    ];
    const API: &[&str] = &["--jq", "-q", "--paginate", "--slurp", "--cache", "--silent"];
    let texts = words.iter().map(|(text, _)| *text).collect::<Vec<_>>();
    let (flags, known) = match texts[..] {
        ["gh", "pr" | "issue" | "run" | "repo" | "release" | "workflow" | "label", "view" | "list" | "status" | "diff" | "checks", ..]
        | ["gh", "search", "issues" | "prs" | "repos" | "code" | "commits", ..] => (FLAGS, 3),
        ["gh", "api", path, ..] if !path.starts_with('-') && !texts.iter().any(|word| word.contains("graphql")) => (API, 2),
        _ => return false,
    };
    // A filter can show the environment.
    let quiet = |text: &str| !["env", "import", "include"].iter().any(|part| text.to_ascii_lowercase().contains(part));
    texts[known..].iter().all(|text| quiet(text) && (!text.starts_with('-') || flags.contains(&text.split('=').next().unwrap_or_default())))
}

fn rest<'t>(text: &'t str, space: &str) -> Option<&'t str> { text.split_once(space)?.1.split_once(space).map(|(_, rest)| rest) }

/// One word from the start of a text: what it says, if that is fixed, and the text behind it. None if its end is not sure.
fn word(text: &str) -> Option<(Option<String>, &str)> {
    let (mut rest, mut said) = (text, Some(String::new()));
    fn add(said: &mut Option<String>, part: &str) { if let Some(said) = said { said.push_str(part); } }
    while let Some(c) = rest.chars().next() {
        match c {
            _ if " \t\n;|&()<>".contains(c) => break,
            _ if c.is_control() || c.is_whitespace() => return None,
            '\'' => {
                let (body, after) = rest[1..].split_once('\'')?;
                add(&mut said, body);
                rest = after;
            }
            '"' => {
                if let Some(after) = here_in_quotes(rest) { add(&mut said, "message"); rest = after; continue; }
                rest = &rest[1..];
                loop {
                    let at = rest.find(['"', '\\', '$', '`'])?;
                    add(&mut said, &rest[..at]);
                    let mark = rest.as_bytes()[at];
                    rest = &rest[at + 1..];
                    match mark {
                        b'"' => break,
                        b'\\' => {
                            let next = rest.chars().next()?;
                            if !"$`\"\\\n".contains(next) { add(&mut said, "\\"); }
                            if next != '\n' { add(&mut said, next.encode_utf8(&mut [0; 4])); }
                            rest = &rest[next.len_utf8()..];
                        }
                        b'$' => { said = None; rest = expansion(rest)?; }
                        _ => return None,
                    }
                }
            }
            '\\' => {
                let next = rest[1..].chars().next().filter(|next| *next != '\n')?;
                add(&mut said, next.encode_utf8(&mut [0; 4]));
                rest = &rest[1 + next.len_utf8()..];
            }
            '$' => { said = None; rest = expansion(&rest[1..])?; }
            '`' | '#' => return None,
            _ => {
                if "*?[]{}~!=^".contains(c) && !(c == '=' && rest.len() < text.len()) { said = None; }
                add(&mut said, c.encode_utf8(&mut [0; 4]));
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    Some((said, rest))
}

/// What stands behind a `$` and its expansion, if that has no quotes and nothing nested.
fn expansion(text: &str) -> Option<&str> {
    let close = match text.chars().next() { Some('(') => ')', Some('{') => '}', Some('\'' | '"') => return None, _ => return Some(text) };
    let (body, after) = text[1..].split_once(close)?;
    (!body.contains(['\'', '"', '\\', '`', '#', '$', '(', '{', '<', '\n'])).then_some(after)
}

/// `"$(cat <<'EOF' … EOF )"`, as agents write a longer message: gives what stands behind it.
fn here_in_quotes(text: &str) -> Option<&str> {
    let start = text.strip_prefix("\"$(cat <<")?;
    let (name, after) = start.split_once('\n')?;
    let (body, after) = here(name, after)?;
    let after = after.trim_start_matches([' ', '\n', '\t']).strip_prefix(")\"")?;
    // An old bash ends the `$(` at the first bracket, also at one of the text.
    let closed = body.split_once(')').is_some_and(|(_, rest)| rest.contains(['"', '$', '`']));
    (!closed).then_some(after)
}

/// The text of a here-document and what follows the line that ends it. `name`: the word behind the `<<`.
fn here<'t>(name: &str, text: &'t str) -> Option<(&'t str, &'t str)> {
    let end = ["'", "\""].iter().find_map(|quote| name.strip_prefix(quote)?.strip_suffix(quote));
    let quoted = end.is_some();
    let end = end.unwrap_or(name);
    if end.is_empty() || !end.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') { return None; }
    let mut size = 0;
    for line in text.split_inclusive('\n') {
        if line.strip_suffix('\n').unwrap_or(line) == end {
            let body = &text[..size];
            return (quoted || !body.contains(['$', '`', '\\'])).then_some((body, &text[size + end.len()..]));
        }
        size += line.len();
    }
    None
}

/// Reads a line from its start, so that every quote is known. At the first thing that is not known the rest stays.
fn strip(text: &str) -> Option<String> {
    let (mut out, mut rest, mut kept, mut changed) = (String::new(), text, 0, false);
    // The words of this command. `None` for one that only the shell knows.
    let mut words: Vec<Option<String>> = Vec::new();
    while let Some(c) = rest.chars().next() {
        let at = text.len() - rest.len();
        match c {
            '\n' | ';' | '|' | '&' => { if !harmless(&words) { return None; } words.clear(); rest = &rest[1..]; }
            '(' | ')' => return None,
            ' ' | '\t' => rest = &rest[1..],
            '#' => rest = rest.find('\n').map_or("", |end| &rest[end..]),
            '<' if rest.starts_with("<<") => {
                let line = &rest[2..];
                let line = line.strip_prefix(' ').unwrap_or(line);
                let (line, after) = line.split_once('\n')?;
                let (name, more) = line.split_at(line.find([' ', ';', '|', '&', ')']).unwrap_or(line.len()));
                // Another quote or text of this line would come first.
                if more.contains(['<', '\'', '"', '\\', '$', '`', '#', '(', ')', '|']) { return None; }
                let (body, after) = here(name, after)?;
                let given = words.windows(2).any(|two| matches!(two, [Some(file), Some(dash)] if matches!(&**file, "-F" | "--file") && dash == "-"))
                    || words.iter().flatten().any(|word| matches!(&**word, "-F-" | "--file=-"));
                // Only git reads such a text here.
                if !given || verb(&words) != Some("commit") || !harmless(&words) { return None; }
                // What follows in the line is looked at as well.
                let next = more.trim_start_matches(' ');
                if !next.is_empty() && !["&& git status", "; git status", "&& git log -1", "; git log -1"].contains(&next.trim_end()) { return None; }
                {
                    let from = text.len() - after.len() - (name.trim_matches(['\'', '"']).len() + body.len());
                    out.push_str(&text[kept..from]);
                    kept = from + body.len();
                    changed = true;
                }
                words.clear();
                rest = after;
            }
            // Only `2>&1` and its like: a file could hold the message.
            '<' | '>' => rest = rest.strip_prefix(">&").and_then(|rest| rest.strip_prefix(['1', '2']))?,
            _ => {
                let (said, after) = word(rest)?;
                let end = text.len() - after.len();
                let raw = &text[at..end];
                let message = said.is_some() && verb(&words).is_some_and(|verb| {
                    let letters = |word: &str| word.strip_prefix('-').and_then(|word| word.strip_suffix('m')).is_some_and(|word| word.chars().all(|letter| "asqvn".contains(letter)));
                    words.last().and_then(Option::as_deref).is_some_and(|last| last == "--message" || letters(last) && (last == "-m" || verb != "merge"))
                });
                let joined = ["--message=", "-m"].iter().find(|start| said.is_some() && raw.len() > start.len() && raw.starts_with(*start) && verb(&words).is_some())
                    .filter(|_| !message);
                if message || joined.is_some() {
                    out.push_str(&text[kept..at]);
                    out.push_str(joined.map_or("", |start| start));
                    out.push_str("message");
                    kept = end;
                    changed = true;
                }
                words.push(if message { Some("message".into()) } else { said });
                rest = after;
            }
        }
    }
    (changed && harmless(&words)).then(|| out + &text[kept..])
}

/// Whether a command does nothing with a message but to keep or show it: no editor, no settings, no other program.
fn harmless(words: &[Option<String>]) -> bool {
    let Some((first, rest)) = words.split_first() else { return true };
    let Some(first) = first.as_deref() else { return false };
    let short = |word: &str, letter| word.starts_with('-') && !word.starts_with("--") && word.contains(letter);
    match first {
        "git" => rest.first().and_then(Option::as_deref).is_some_and(|verb| matches!(verb, "add" | "commit" | "tag" | "merge" | "status" | "log" | "diff" | "show"))
            && !rest.iter().flatten().any(|word| word.starts_with("--ed") || short(word, 'e') || word.starts_with("--ext") || word.starts_with("--textconv") || word.starts_with("--output")),
        "cd" | "true" => true,
        "head" | "tail" => rest.iter().all(|word| word.as_deref().is_some_and(|word| word.starts_with('-'))),
        _ => false,
    }
}

/// `commit`, if the words begin a `git commit`, and the same for its like.
fn verb(words: &[Option<String>]) -> Option<&str> {
    let mut words = words.iter();
    if words.next()?.as_deref() != Some("git") { return None; }
    let verb = words.next()?.as_deref()?;
    (matches!(verb, "commit" | "tag" | "merge") && !words.any(|word| word.as_deref() == Some("--"))).then_some(verb)
}
