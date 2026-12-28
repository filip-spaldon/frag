//! What a line only shows, and what in it comes near to a login. A role that only reads may do the first in `auto` wherever the files
//! lie, and a login is a question for the user in every mode in which frag decides.

use super::local;
use super::known;
use super::outside::{CUT, NAMES, NUMBER, Outside, Parts, Redirect, UNKNOWN, UNSET, base, credential, fits, interprets, is_loader, is_shell, kernel, options, plain_get, public, shows_secrets, unread};
use super::{ANY, Place, begins};
use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Programs that only read the files they name.
const READERS: &[&str] = &[
    "cat", "head", "tail", "less", "more", "grep", "egrep", "fgrep", "zgrep", "rg", "ag", "ls", "eza", "tree", "stat", "file", "wc", "jq", "yq", "cut", "sort", "uniq", "tr", "diff",
    "cmp", "comm", "du", "df", "readlink", "realpath", "basename", "dirname", "test", "[", "[[", "echo", "printf", "cd", "pwd", "true", "false", "sleep", "date", "md5sum",
    "sha1sum", "sha256sum", "sha512sum", "cksum", "strings", "xxd", "od", "hexdump", "nl", "tac", "column", "which", "type", "command", "pgrep", "ps", "fold", "bat", "find", "fd", "sed", "awk",
    "gawk", "sqlite3", "git", "gh", "export", "local", "declare", "for", "case", "select", "man", "pacman", "lsof", "ss", "journalctl", "coredumpctl", "zcat", "paste", "join", "seq", "expr", "identify", "exiftool", "ffprobe",
];
/// Programs that only print, whatever the options are that `known` knows.
const PRINTS: &[&str] = &[
    "cat", "head", "tail", "wc", "ls", "eza", "stat", "cut", "tr", "nl", "tac", "basename", "dirname", "readlink", "realpath", "du", "df", "echo", "pwd", "true", "false",
    "sleep", "seq", "cmp", "comm", "md5sum", "sha1sum", "sha256sum", "sha512sum", "cksum", "grep", "egrep", "fgrep", "zgrep", "which", "type", "pgrep", "fold", "paste", "join", "column", "strings", "zcat",
    "expr", "cd", "for", "in", "done", "fi", "esac", "}", ":", "break", "continue", "exit", "wait",
];
/// Folders and files with logins below the home folder.
const LOGINS: &[&str] = &[
    ".ssh", ".aws", ".gnupg", ".kube", ".password-store", ".netrc", ".claude.json", ".claude/.credentials.json", ".codex/auth.json", ".gemini/oauth_creds.json", ".copilot/config.json", ".config/gh", ".config/rclone",
    ".config/frag/mcp.local.toml", ".config/frag/workspaces.local.toml", ".local/share/keyrings", ".zsh_history", ".bash_history", ".mozilla", ".config/chromium", ".config/google-chrome",
    ".docker/config.json", ".azure", ".config/gcloud", ".terraform.d/credentials.tfrc.json", ".config/github-copilot", ".local/share/fish/fish_history",
];

/// Whether a file that a tool of the agent reads, with all that is in it, is or holds a login. What frag cannot follow counts as one.
pub(super) fn holds_logins(path: &Path, cwd: &Path, outside: &Outside) -> bool {
    let Some((text, real)) = path.to_str().and_then(|text| Some((text, outside.at(cwd, text)?))) else { return true };
    if environment(cwd, text, false) || names_file(outside, cwd, text) { return true; }
    if real.is_dir() && (holds_login(outside, &real, true) || outside.away(&real) && outside.finds_login(&real, true, true, &[]) == Some(true)) { return true; }
    // A filter for names that a login fits, below a folder: `src/*.p*`.
    let wild = |part: &str| part.contains(['*', '?', '[', '{']);
    let Some((at, name)) = real.iter().position(|part| wild(&part.to_string_lossy())).zip(real.file_name()) else { return false };
    outside.finds_login(&real.iter().take(at).collect::<PathBuf>(), true, false, &[&name.to_string_lossy()]) == Some(true)
}

/// Whether a path is a login by its names, as it is written or where it leads.
fn names_file(outside: &Outside, folder: &Path, text: &str) -> bool {
    let whole = folder.join(text.strip_prefix("~/").map_or_else(|| text.into(), |rest| outside.home().join(rest)));
    login(outside.own(&whole)) || outside.at(folder, text).is_some_and(|real| login(outside.own(&real)))
}

/// How a command searches a folder with all that is in it. `nosy`: it looks for logins, or shows every line.
#[derive(Clone, Copy)]
struct Searches { hidden: bool, ignores: bool, nosy: bool }

/// What a program shows of files: the words that name them, patterns of names it looks for, and how it searches a folder, if it does.
/// `read`: files that it reads beside those, such as a list of names. It searches no folder of them.
#[derive(Default)]
struct Shown<'t> { files: Vec<&'t str>, read: Vec<Cow<'t, str>>, names: Vec<&'t str>, searches: Option<Searches> }

/// Whether a text looks for logins by a word for them. An author is none.
fn asks_for_login(text: &str) -> bool {
    let text = text.to_lowercase();
    ["token", "secret", "passw", "credential", "api_key", "apikey", "api-key", "bearer", "private", "sk-", "ghp_"].iter().any(|own| text.contains(own))
        || text.match_indices("auth").any(|(at, _)| !text[at..].starts_with("author") || text[at..].starts_with("authori"))
}

/// Whether a pattern finds nearly every line, or lines with logins.
fn nosy(pattern: &str) -> bool {
    if asks_for_login(pattern) { return true; }
    // Without its classes, its marks and what can be missing nothing is left: `.*`, `^`, `[A-Z_]+=`, `\S`, `x*`, `.{1,}`, `x|`.
    let (mut rest, mut letters) = (Vec::new(), pattern.chars().peekable());
    // A letter, or all in brackets.
    let missing = |rest: &mut Vec<char>| {
        let mut depth = 0;
        while let Some(letter) = rest.pop() {
            match letter { ')' => depth += 1, '(' => depth -= 1, _ => {} }
            if depth <= 0 { break; }
        }
    };
    while let Some(letter) = letters.next() {
        // `\?`, `\{` and their like are marks without `-E`.
        let marked = letter == '\\';
        let letter = if marked { match letters.next() { Some(next @ ('?' | '{' | '|' | '(' | ')' | '+' | '}')) => next, _ => { rest.push('.'); continue; } } } else { letter };
        match letter {
            // A bracket at the start is one of its letters, and `[:alnum:]` has some of its own.
            '[' => {
                letters.next_if_eq(&'^');
                letters.next_if_eq(&']');
                while let Some(letter) = letters.next().filter(|letter| *letter != ']') {
                    if letter == '\\' { letters.next(); }
                    if letter == '[' && let Some(mark) = letters.next_if(|mark| ":.=".contains(*mark)) { while letters.next().is_some_and(|letter| letter != mark || letters.peek() != Some(&']')) {} letters.next(); }
                }
                rest.push('.');
            }
            // `(?i)`, `(?:x)`, `(?P<name>x)`, `(?<=x)`
            '(' if !marked && letters.next_if_eq(&'?').is_some() => if letters.by_ref().find(|letter| ":=!>)".contains(*letter)) != Some(')') { rest.push('('); },
            '*' | '?' => missing(&mut rest),
            '{' => {
                if matches!(letters.peek(), Some('0' | ',')) { missing(&mut rest); }
                _ = letters.by_ref().find(|letter| *letter == '}');
            }
            UNKNOWN | NUMBER | UNSET | CUT => rest.push('.'),
            _ => rest.push(letter),
        }
    }
    rest.split(|letter| *letter == '|').any(|part| part.iter().all(|letter| ".+^$=()_ ".contains(*letter)))
}

/// Options of git behind which the next word can be a value: `git show --author --stat`.
const GIT_TAKES: &[&str] = &["--author", "--committer", "--grep", "--since", "--after", "--until", "--before", "--max-count", "--skip", "--date", "--diff-filter", "--exclude", "--glob", "-n"];

/// Whether a command tells nothing of what stands in its files: how much there is, which files have it, or that they differ. An option
/// that frag does not know can take the one that says so for its value.
fn tells_little(name: &str, rest: &[&str]) -> bool {
    let has = |names: &[&str]| !rest.iter().any(|word| can_be_option(name, word)) && known::known(name, rest).is_some_and(|(options, _)| options.iter().any(|(name, _)| names.contains(name)) && !options.iter().any(|(name, _)| *name == "--json"));
    match name {
        "wc" => known::known(name, rest).is_some(),
        "grep" | "egrep" | "fgrep" | "zgrep" => has(&["l", "L", "c", "q", "--files-with-matches", "--files-without-match", "--count", "--quiet", "--silent"]),
        "rg" => has(&["l", "c", "q", "--files-with-matches", "--files-without-match", "--count", "--count-matches", "--quiet"]),
        "diff" => has(&["q", "--brief"]),
        "git" => {
            let Some((verb, words)) = git_verb(rest) else { return false };
            let own = || words.iter().take_while(|word| **word != "--");
            // An option that is not known can show the changes.
            let plain = || own().filter(|word| word.starts_with('-')).all(|word| {
                let name = word.split_once('=').map_or(*word, |(name, _)| name);
                QUIET_LOG.contains(&name) || STATS.contains(&name) || word[1..].bytes().all(|b| b.is_ascii_digit()) || word.starts_with("-n") && word[2..].bytes().all(|b| b.is_ascii_digit())
            });
            let counts = || own().enumerate().any(|(at, word)| STATS.contains(&word.split('=').next().unwrap_or(word)) && !(at > 0 && GIT_TAKES.contains(&words[at - 1])));
            match verb {
                "log" => plain(),
                // `git show --stat HEAD:x` shows the file.
                "diff" | "show" => counts() && plain() && !words.contains(&"--no-index") && !(verb == "show" && own().any(|word| word.contains(':'))),
                _ => false,
            }
        }
        _ => false,
    }
}

/// Files with names of others. What a program finds in them it prints, at the latest when there is no such file: `file -f x`, `date -f x`.
fn lists<'t>(name: &str, rest: &[&'t str]) -> Vec<&'t str> {
    let (letter, long, takes) = match name {
        "file" => ("f", "--files-from", "fFeP"),
        "date" => ("f", "--file", "fdr"),
        "xargs" => ("a", "--arg-file", "aIEdnPsL"),
        "du" | "wc" | "sort" => ("", "--files0-from", ""),
        // A script that is none is shown with what is wrong in it.
        "jq" => ("f", "--from-file", "fL"),
        "sed" | "awk" | "gawk" | "mawk" => ("f", "--file", "feFv"),
        "tree" if rest.iter().any(|word| cut_short(word, "--fromfile")) => return rest.iter().copied().filter(|word| !word.starts_with('-')).collect(),
        "find" => return rest.windows(2).filter(|pair| pair[0] == "-files0-from").map(|pair| pair[1]).collect(),
        _ => return Vec::new(),
    };
    options(rest, takes, &[long]).0.into_iter().filter(|(name, _)| *name == letter || name.len() > 2 && long.starts_with(name)).filter_map(|(_, value)| value).collect()
}

/// The files that an address names: `file:///x`, also with `%2e` for a dot and with the patterns of curl.
fn addressed(word: &str) -> Vec<String> {
    let Some(at) = word.to_ascii_lowercase().find("file:") else { return Vec::new() };
    let rest = &word[at + 5..];
    let rest = rest.strip_prefix("//").unwrap_or(rest);
    let rest = rest.get(..9).filter(|host| host.eq_ignore_ascii_case("localhost")).map_or(rest, |_| &rest[9..]);
    let (mut bytes, mut at) = (Vec::new(), 0);
    while let Some(b) = rest.as_bytes().get(at) {
        let own = rest.get(at + 1..at + 3).filter(|_| *b == b'%').and_then(|two| u8::from_str_radix(two, 16).ok());
        bytes.push(own.unwrap_or(*b));
        at += if own.is_some() { 3 } else { 1 };
    }
    let mut all = vec![String::from_utf8_lossy(&bytes).into_owned()];
    // `{a,b}`
    while let Some((at, (before, rest))) = all.iter().enumerate().find_map(|(at, one)| Some((at, one.split_once('{').filter(|(_, rest)| rest.contains('}'))?))) && all.len() < 32 {
        let (inner, after) = rest.split_once('}').unwrap_or((rest, ""));
        let more = inner.split(',').map(|part| format!("{before}{part}{after}")).collect::<Vec<_>>();
        all.splice(at..=at, more);
    }
    all.into_iter().map(|one| match (one.find('['), one.rfind(']')) { (Some(from), Some(to)) if from < to => format!("{}{ANY}{}", &one[..from], &one[to + 1..]), _ => one }).collect()
}

/// Options of `git log` without which and with which it shows no changes.
const QUIET_LOG: &[&str] = &[
    "--oneline", "--graph", "--decorate", "--no-decorate", "--all", "--branches", "--remotes", "--tags", "--format", "--pretty", "--abbrev-commit", "--no-abbrev-commit", "--abbrev", "--merges", "--no-merges", "--first-parent", "--follow", "--reverse",
    "--since", "--after", "--until", "--before", "--author", "--committer", "--grep", "-i", "-E", "-F", "--max-count", "--skip", "--date", "--diff-filter", "--topo-order", "--date-order", "--left-right", "--cherry-pick", "--cherry", "--no-color", "--color",
    "--show-signature", "-z", "-M", "-C", "--find-renames", "--not", "--exclude", "--glob", "--no-walk", "--no-ext-diff", "--no-textconv", "--no-notes", "--notes", "--source", "--exit-code", "--staged", "--cached", "--relative",
];
/// Options of git that show names and numbers in place of the changes.
const STATS: &[&str] = &["--stat", "--numstat", "--shortstat", "--dirstat", "--name-only", "--name-status", "--summary", "--no-patch", "-s", "-q", "--quiet"];

fn shown<'t>(name: &str, rest: &[&'t str]) -> Shown<'t> {
    let mut shown = if tells_little(name, rest) { Shown::default() } else { shown_by(name, rest) };
    shown.read.extend(lists(name, rest).into_iter().map(Cow::from));
    shown
}

fn shown_by<'t>(name: &str, rest: &[&'t str]) -> Shown<'t> {
    // The start of a long name is enough for many programs.
    let is = |name: &str, names: &[&str]| names.iter().any(|own| *own == name || name.len() > 3 && name.starts_with("--") && own.starts_with(name));
    let has = |options: &[(&'t str, Option<&'t str>)], names: &[&str]| options.iter().any(|(name, _)| is(name, names));
    let values = |options: &[(&'t str, Option<&'t str>)], names: &[&str]| options.iter().filter(|(name, _)| is(name, names)).filter_map(|(_, value)| *value).collect::<Vec<_>>();
    match name {
        // Names, sizes and times tell no login.
        "ls" | "eza" | "tree" | "stat" | "du" | "df" | "file" | "test" | "[" | "[[" | "readlink" | "realpath" | "basename" | "dirname" | "cd" | "pwd" | "echo" | "printf" | "export" | "local" | "declare" | "for" | "case" | "select"
            | "which" | "type" | "command" | "find" | "fd" | "seq" | "expr" | "sleep" | "date" | "true" | "false" | "ps" | "pgrep" | "lsof" | "ss" => Shown::default(),
        "grep" | "egrep" | "fgrep" | "zgrep" | "rg" | "ag" => {
            let grep = !matches!(name, "rg" | "ag");
            let (options, mut files) = known::loosely(name, rest);
            let mut patterns = values(&options, &["e", "--regexp"]);
            let only_names = options.iter().any(|(name, _)| matches!(*name, "--files" | "--type-list"));
            if !has(&options, &["e", "f", "--regexp", "--file"]) && !only_names && !files.is_empty() { patterns.push(files.remove(0)); }
            let read = values(&options, &["f", "--file"]).into_iter().map(Cow::from).collect();
            let names = values(&options, &["g", "--glob", "--iglob", "--include"]).into_iter().filter(|name| !name.starts_with('!')).collect::<Vec<_>>();
            let deep = !grep || has(&options, &["r", "R", "--recursive", "--dereference-recursive"]) || values(&options, &["d", "--directories"]).iter().any(|how| !how.is_empty() && "recurse".starts_with(how));
            // What `-g` names rg also finds where it is hidden or ignored.
            let named = !grep && !names.is_empty();
            let all = named || has(&options, &["u", "--no-ignore", "--no-ignore-vcs", "--unrestricted"]);
            // `-v` shows what does not fit.
            let nosy = patterns.iter().any(|pattern| nosy(pattern)) || has(&options, &["v", "--invert-match", "f", "--file"]) || options.iter().any(|(name, _)| name.starts_with("--passthr"));
            let searches = (deep && !only_names).then_some(Searches { hidden: grep || named || has(&options, &[".", "--hidden", "u", "--unrestricted"]), ignores: !grep && !all, nosy });
            Shown { files, read, names, searches }
        }
        "sed" | "awk" | "gawk" | "mawk" | "jq" => {
            let (options, mut files) = options(rest, match name { "sed" => "efl", "jq" => "fL", _ => "fFve" }, &["--expression", "--file", "--from-file", "--field-separator", "--assign", "--source"]);
            if !has(&options, &["e", "f", "--expression", "--file", "--from-file"]) && !files.is_empty() { files.remove(0); }
            Shown { files, ..Shown::default() }
        }
        "diff" => {
            let (options, files) = options(rest, "UCWIxXFS", &["--exclude", "--exclude-from", "--ignore-matching-lines", "--label", "--width"]);
            Shown { files, searches: has(&options, &["r", "--recursive"]).then_some(Searches { hidden: true, ignores: false, nosy: true }), ..Shown::default() }
        }
        "git" => {
            let Some((verb, words)) = git_verb(rest) else { return Shown::default() };
            let own = |name: &str| words.iter().take_while(|word| **word != "--").any(|word| *word == name);
            match verb {
                // It compares any two folders.
                "diff" if own("--no-index") => Shown { files: words.iter().copied().filter(|word| !word.starts_with('-')).collect(), searches: Some(Searches { hidden: true, ignores: false, nosy: true }), ..Shown::default() },
                "diff" | "show" | "blame" | "annotate" | "cat-file" | "log" | "stash" | "archive" => Shown { files: words.iter().copied().filter(|word| !word.starts_with('-') || word.starts_with("-L")).collect(), ..Shown::default() },
                "grep" => {
                    let (options, mut files) = known::loosely("git grep", words);
                    let mut patterns = values(&options, &["e"]);
                    if !has(&options, &["e", "f"]) && !files.is_empty() { patterns.push(files.remove(0)); }
                    let nosy = patterns.iter().any(|pattern| nosy(pattern)) || has(&options, &["v", "--invert-match", "f"]);
                    // Else it only looks at what git knows.
                    let all = own("--no-index") || own("--untracked") && own("--no-exclude-standard");
                    Shown { files, read: values(&options, &["f"]).into_iter().map(Cow::from).collect(), searches: all.then_some(Searches { hidden: true, ignores: false, nosy }), ..Shown::default() }
                }
                _ => Shown::default(),
            }
        }
        // Files that are sent: `-d @file`, `-F x=@file`, `-T file`, `file://`.
        "curl" | "wget" => Shown { read: rest.iter().flat_map(|word| addressed(word)).map(Cow::from).collect(), files: rest.iter().map(|word| {
            let word = *word;
            let word = if word.contains("://") { word } else { word.rsplit_once('@').or_else(|| word.split_once("=<")).or_else(|| word.split_once('=')).map_or(word, |(_, file)| file) };
            word.strip_prefix("-T").or_else(|| word.strip_prefix("-K")).unwrap_or(word).split(';').next().unwrap_or_default()
        }).collect(), ..Shown::default() },
        "gh" => {
            let (options, others) = options(rest, "XfFHqtpRb", &["--method", "--field", "--raw-field", "--header", "--jq", "--template", "--preview", "--hostname", "--input", "--cache", "--repo"]);
            let sent = values(&options, &["F", "--field"]).into_iter().filter_map(|field| field.split_once("=@")).map(|(_, file)| file);
            Shown { files: others.into_iter().chain(sent).chain(values(&options, &["--input"])).collect(), ..Shown::default() }
        }
        // The last one is where it goes.
        "cp" | "mv" => {
            let (options, mut files) = options(rest, "tS", &["--target-directory", "--suffix"]);
            if !has(&options, &["t", "--target-directory"]) { files.pop(); }
            Shown { files, ..Shown::default() }
        }
        _ if is_shell(name) || interprets(name) => Shown { files: rest.iter().copied().find(|word| !word.starts_with('-')).into_iter().collect(), ..Shown::default() },
        _ if READERS.contains(&name) || matches!(name, "tar" | "zip" | "base64" | "base32" | "dd" | "gzip" | "bzip2" | "xz" | "zstd" | "openssl" | "envsubst") =>
            Shown { files: rest.iter().flat_map(|word| if word.starts_with('-') || name == "dd" { word.split_once('=').map(|(_, value)| value) } else { Some(*word) }).collect(), ..Shown::default() },
        _ => Shown::default(),
    }
}

/// Names that files with logins have.
const SAMPLES: &[&str] = &[".env", ".npmrc", ".netrc", "id_rsa", "id_ed25519", "~.pem", "~.key", "~.p12", "auth.json", "credentials.json", "~.tfvars"];

/// Whether a pattern for names of files is one for logins: `.env*`, `*.{pem,key}`.
pub(super) fn looks_for_login(name: &str) -> bool {
    if name.starts_with('!') { return false; }
    let last = base(name);
    if last.len() > 200 || last.matches('{').count() > 4 { return true; }
    // `.e*`, `*.p*`, but not what every file can be: `*`, `*.json`.
    if last.contains(['*', '?', '[', ANY, UNKNOWN]) && SAMPLES.iter().any(|own| fits(last, own))
        && !["main.rs", "index.php", "app.py", "package.json", "README.md", "config.yml", "config.yaml", "Cargo.toml", "a.txt", "nginx.conf", "Makefile"].iter().any(|own| fits(last, own)) { return true; }
    name.split(['{', ',', '}']).any(|part| login(Path::new(&part.replace([ANY, '*', '?'], ""))) || name.contains('{') && login(Path::new(&format!("x.{part}"))))
}

/// The file that a word of git names: `HEAD:x`, `:0:x`, `:/x`, `:(top)x`, `-L1,2:x`. None if it only leaves one out.
fn in_git(word: &str) -> Option<&str> {
    let Some(rest) = word.strip_prefix(':') else { return word.split_once(':').map(|(_, file)| file) };
    if let Some(rest) = rest.strip_prefix('(') { return rest.split_once(')').filter(|(magic, _)| !magic.contains("exclude")).map(|(_, file)| file); }
    let rest = rest.trim_start_matches('/');
    if rest.starts_with(['!', '^']) { return None; }
    Some(rest.split_once(':').filter(|(stage, _)| stage.bytes().all(|b| b.is_ascii_digit())).map_or(rest, |(_, file)| file))
}

/// Whether a word leads to the environment of a process, also by a pattern. `deep`: all that is below it is read.
fn environment(folder: &Path, word: &str, deep: bool) -> bool {
    let path = kernel(&folder.join(word));
    let mut parts = path.iter().skip(1).map(|part| part.to_string_lossy()).collect::<Vec<_>>();
    // Also behind a pattern: `/p*/self/environ`.
    if !path.has_root() || !parts.first().is_some_and(|first| fits(first, "proc")) { return false; }
    parts.remove(0);
    let Some(first) = parts.first() else { return deep };
    let process = first.starts_with(|c: char| c.is_ascii_digit()) || first.contains(['*', '?', '[', '{', ANY, UNKNOWN]) || matches!(&**first, "self" | "thread-self");
    process && (deep || parts.len() > 1 && parts.last().is_some_and(|last| fits(last, "environ")))
}

/// The files that code opens by their names: `open('x')`, `fs.readFileSync("x")`, `getline < "x"`.
fn opens(code: &str) -> Vec<&str> {
    const READS: &[&str] = &["open", "read", "path", "load", "slurp", "source", "file"];
    // `f='x'; open(f)`: the name stands somewhere else, so each text can be it.
    let by_value = code.contains("getline <") || code.match_indices('(').any(|(at, _)| {
        let name = code[..at].rsplit(|c: char| !c.is_alphanumeric() && c != '_').next().unwrap_or_default().to_lowercase();
        let rest = code[at + 1..].trim_start();
        let end = rest.find(|c: char| !c.is_alphanumeric() && !"_.$@".contains(c)).unwrap_or(rest.len());
        READS.iter().any(|own| name.contains(own)) && rest.starts_with(|c: char| c.is_alphabetic() || "_$@".contains(c)) && !rest[end..].starts_with('(') && !rest[..end].ends_with("stdin")
    });
    code.match_indices(['\'', '"', '`']).filter_map(|(at, quote)| {
        // Only what stands close before it says what is done with a name.
        let before = code[code.floor_char_boundary(at.saturating_sub(200))..at].trim_end();
        let called = before.strip_suffix('(').map(|before| before.rsplit(|c: char| !c.is_alphanumeric() && !"_.".contains(c)).next().unwrap_or_default().to_lowercase());
        let reads = by_value || called.is_some_and(|name| READS.iter().any(|own| name.contains(own)))
            || before.ends_with('<') || before.ends_with(',') && before.rsplit([';', '\n']).next().is_some_and(|line| line.contains("open"));
        let file = code[at + 1..].split(quote).next()?;
        (reads || file.starts_with('<')).then(|| file.trim_start_matches(['<', ' ']))
    }).collect()
}

/// Whether a line reads a file with a login that it names, itself, by a pattern or through a link, or looks for logins where one is.
pub(super) fn names_login(text: &str, place: &Place, outside: &Outside) -> bool {
    let look = Look { place, outside };
    let bare = local::without_messages(text);
    let text = bare.as_deref().unwrap_or(text);
    let parts = outside.parts(place, text);
    let folders = &parts.folders;
    let file = |folder: &Path, word: &str| folder.join(word.strip_prefix("~/").map_or_else(|| word.into(), |rest| outside.home().join(rest))).is_file() && names_file(outside, folder, word);
    let named = |word: &str| {
        // What only the shell knows stands before the name.
        if let Some(at) = word.rfind(UNKNOWN) { return login(Path::new(word[at..].trim_start_matches([UNKNOWN, NUMBER, UNSET, CUT]))) || looks_for_login(word); }
        // `**` goes through all folders.
        if word.contains([ANY, ANY].iter().collect::<String>().as_str()) {
            let known = &word[..word.find(ANY).map_or(0, |at| word[..at].rfind('/').map_or(0, |at| at + 1))];
            let hidden = base(word).starts_with('.') || word.contains("/.");
            return folders.iter().filter_map(|folder| outside.at(folder, if known.is_empty() { "." } else { known })).any(|root| outside.finds_login(&root, hidden, false, &[base(word)]) == Some(true));
        }
        if word.contains(ANY) { return look.glob(word, folders, |path| if path.is_absolute() { path.is_file() && login(outside.own(path)) } else { login(path) && folders.iter().any(|folder| folder.join(path).is_file()) }); }
        folders.iter().any(|folder| file(folder, word))
    };
    // Its words do not say all that they can be.
    if parts.cut && text.split(|c: char| c.is_whitespace() || "'\"=;|&<>()`".contains(c)).any(|word| !word.is_empty() && folders.iter().any(|folder| file(folder, word))) { return true; }
    if given(&parts).any(|word| named(word) || folders.iter().any(|folder| environment(folder, word, false))) { return true; }
    let mut loose = given(&parts).any(|word| word.contains(UNKNOWN));
    for at in 0..parts.commands.len() {
        let command = parts.own(at);
        for n in 0..command.iter().map(|word| word.len()).max().unwrap_or(0) {
            let words = command.iter().map(|word| word[n.min(word.len() - 1)].as_str()).collect::<Vec<_>>();
            if !look.outside_budget(&words) { return false; }
            // `xargs -a x`
            if let Some(at) = words.iter().position(|word| base(word) == "xargs") && lists("xargs", &words[at + 1..]).into_iter().any(&named) { return true; }
            let Some((first, rest)) = begins(&words).split_first() else { continue };
            let name = base(first);
            let shown = shown(name, rest);
            // `git show main:.env`, `git log -p -- .env`: it need not be there any more.
            let old = |file: &str| login(Path::new(file)) || looks_for_login(file);
            // Git looks from the folder of its `-C`.
            let moved = if name == "git" && rest.first().is_some_and(|word| word.starts_with('-')) { git_folders(rest, folders, place, outside) } else { Some(folders.clone()) };
            if moved.is_none() && shown.files.iter().any(|word| old(word)) { return true; }
            let folders = &moved.unwrap_or_else(|| folders.clone());
            let named = |word: &str| if folders == &parts.folders { named(word) } else { named(word) || folders.iter().any(|folder| file(folder, word)) };
            // Names from its input: `echo HEAD:.env | git cat-file --batch`.
            if name == "git" && rest.iter().any(|word| *word == "--stdin" || word.starts_with("--batch") && !word.starts_with("--batch-check")) {
                let said = parts.commands.iter().flatten().flatten().chain(parts.texts.iter().map(|(_, text)| text)).map(|text| text.replace("\\n", "\n")).collect::<Vec<_>>();
                if said.iter().flat_map(|text| text.split_whitespace()).any(|word| in_git(word).is_some_and(old)) { return true; }
            }
            let past = || rest.iter().skip_while(|word| **word != "--").skip(1).any(|word| if word.starts_with(':') { in_git(word).is_some_and(old) } else { old(word) });
            if name == "git" && !shown.files.is_empty() && (shown.files.iter().filter_map(|word| in_git(word)).any(old) || past()) { return true; }
            if shown.files.iter().any(|word| named(word) || folders.iter().any(|folder| environment(folder, word, shown.searches.is_some()))) { return true; }
            if shown.read.iter().any(|word| named(word) || folders.iter().any(|folder| environment(folder, word, false))) { return true; }
            // The script can stand in the word of its option: `-ne'r x'`.
            let script = |word: &'_ str| if let Some(script) = word.strip_prefix("--expression=") { script.to_owned() } else { word.strip_prefix('-').filter(|word| !word.starts_with('-')).and_then(|word| word.split_once('e')).map_or(word, |(_, script)| script).to_owned() };
            if name == "sed" && rest.iter().flat_map(|word| sed_reads(&script(word))).any(|file| named(&file)) { return true; }
            if interprets(name) || matches!(name, "awk" | "gawk" | "mawk") {
                let texts = parts.texts.iter().filter(|(of, _)| *of == at).map(|(_, text)| text.as_str());
                if rest.iter().copied().filter(|word| word.contains(['(', ' '])).chain(texts).flat_map(opens).any(&named) { return true; }
            }
            // `--include=.env*`, `-g '*.pem'`
            if shown.names.iter().any(|name| looks_for_login(name)) { return true; }
            loose |= shown.files.iter().copied().chain(shown.read.iter().map(|word| &**word)).any(|word| word.contains(UNKNOWN)) || words.iter().any(|word| base(word) == "xargs");
            let Some(searches) = shown.searches else { continue };
            let here = [".".to_owned()];
            let given = shown.files.iter().map(|word| (*word).to_owned()).collect::<Vec<_>>();
            for (folder, word) in folders.iter().flat_map(|folder| if given.is_empty() { &here[..] } else { &given[..] }.iter().map(move |word| (folder, word))) {
                let Some(real) = outside.at(folder, word).filter(|real| real.is_dir()) else { continue };
                // One outside the project is judged with all that is in it . What rg leaves out by itself is left out here:
                // roles search the project all the time, and a key that git knows is mostly one of its tests.
                let own = outside.own(&real);
                if own != real && (searches.hidden || !searches.ignores) && (searches.nosy || login(own)) && outside.finds_login(&real, searches.hidden, searches.ignores, &shown.names) == Some(true) { return true; }
            }
        }
    }
    // The names come from another command: `cat $(echo .env)`, `ls .env | xargs cat`.
    loose && (parts.commands.iter().flatten().flatten().flat_map(|word| word.split_whitespace()).any(|word| !word.contains([UNKNOWN, ANY]) && folders.iter().any(|folder| file(folder, word)))
        || parts.inner.iter().filter_map(|at| parts.commands.get(*at)).any(|words| {
            let words = words.iter().map(|word| word[0].as_str()).collect::<Vec<_>>();
            // `cat $(ls .e*)`, `cat $(find . -name '.e*')`
            let patterns = words.iter().enumerate().filter(|(at, word)| word.contains(ANY) || *at > 0 && matches!(words[at - 1], "-name" | "-iname" | "-g" | "--glob") && looks_for_login(word)).map(|(_, word)| *word);
            patterns.into_iter().any(|word| named(word) || !word.contains('/') && looks_for_login(word) && folders.iter().any(|folder| outside.finds_login(folder, true, false, &[word]) == Some(true)))
        }))
}

/// Whether a line that only shows something comes near to a login: it names one, searches where some are, or prints the
/// environment. What frag cannot follow counts as one.
pub(super) fn near_login(text: &str, place: &Place, outside: &Outside) -> bool {
    if names_login(text, place, outside) { return true; }
    let parts = outside.parts(place, text);
    // Places that only the shell puts into a word: `${D:-~/.ssh/id}`, `{x,~/.ssh}/id`, `<<< ~/.ssh`.
    let braces = text.split_whitespace().filter(|word| !word.starts_with(['\'', '"']) && word.contains('{') && word.contains(','))
        .any(|word| word.split(['{', '}']).skip(1).step_by(2).flat_map(|inner| inner.split(',')).any(|part| part.starts_with(['.', '/', '~']) && login(Path::new(part))));
    let hidden = braces || [":-", ":=", "<<<", "<<< "].iter().any(|mark| text.split(mark).skip(1).any(|rest| ["~/", "$HOME/", "/", "../", "."].iter().any(|start| rest.starts_with(start))
        && login(Path::new(rest.split(|c: char| c.is_whitespace() || "},;\"')".contains(c)).next().unwrap_or_default()))));
    if parts.broken || parts.login || hidden { return true; }
    let look = Look { place, outside };
    let folders = &parts.folders;
    // What a search for logins finds goes on to another command.
    let passes = parts.commands.iter().any(|words| words.iter().any(|word| matches!(&*word[0], "xargs" | "read" | "for" | "mapfile")));
    let nosy = |word: &str| {
        let whole = word.replace([ANY, '*'], "x");
        !word.contains('/') && !word.is_empty() && (login(Path::new(&whole)) || whole.starts_with("id_"))
    };
    let seeks = |name: &str, rest: &[&str]| passes && matches!(name, "find" | "fd") && rest.iter().enumerate().any(|(at, word)| (at > 0 && matches!(rest[at - 1], "-name" | "-iname") || at == 0 && name == "fd") && nosy(word));
    // `read x < ~/.netrc`: the shell itself reads it.
    given(&parts).filter(|word| !word.contains([ANY, UNKNOWN])).any(|word| look.is_login(word) || folders.iter().any(|folder| outside.at(folder, word).is_some_and(|real| login(outside.own(&real)))))
        || (0..parts.commands.len()).map(|at| parts.own(at)).any(|command| (0..command.iter().map(|word| word.len()).max().unwrap_or(0)).any(|n| {
            let words = command.iter().map(|word| word[n.min(word.len() - 1)].as_str()).collect::<Vec<_>>();
            if !look.outside_budget(&words) || shows_secrets(&words) { return true; }
            let words = begins(&words);
            shows_secrets(words) || words.split_first().is_some_and(|(first, rest)| seeks(base(first), rest) || look.opens_login(base(first), rest, folders))
        }))
}

/// The folders where a command of git looks: each `-C` goes on from the one before it. None if only the shell knows one.
fn git_folders(rest: &[&str], folders: &[PathBuf], place: &Place, outside: &Outside) -> Option<Vec<PathBuf>> {
    let before = &rest[..rest.len() - git_verb(rest).map_or(0, |(_, words)| words.len() + 1)];
    before.iter().enumerate().filter(|(_, word)| **word == "-C").filter_map(|(at, _)| before.get(at + 1)).try_fold(folders.to_vec(), |folders, to| {
        if to.contains(UNKNOWN) { return None; }
        let mut next = Vec::new();
        for folder in &folders {
            if !to.contains(ANY) { next.push(outside.at(folder, to)?); continue; }
            let from = Place { budget: place.budget.clone(), ..Place::new(folder.clone(), folder.clone(), &[]) };
            next.extend(from.expand(to).ok()?.iter().filter_map(|path| outside.at(folder, path)).filter(|real| real.is_dir()));
        }
        Some(next)
    })
}

/// Whether a line reads files whose names frag cannot tell, and they can be those of logins: another command than one that lists or
/// picks names made them, it also lists a login, or they are cut out of a value: `cat $(rev <<< vne.)`, `cat $(ls -A)`, `cat ${x%y}`.
fn reads_blindly(parts: &Parts, outside: &Outside) -> bool {
    let can_be = |word: &str| unread(word) && SAMPLES.iter().any(|own| fits(base(word), own));
    let mut open = Vec::new();
    for at in 0..parts.commands.len() {
        let command = parts.own(at);
        for n in 0..command.iter().map(|word| word.len()).max().unwrap_or(0) {
            let words = command.iter().map(|word| word[n.min(word.len() - 1)].as_str()).collect::<Vec<_>>();
            let Some((first, rest)) = begins(&words).split_first() else { continue };
            let shown = shown(base(first), rest);
            open.extend(shown.files.iter().map(|word| (*word).to_owned()).chain(shown.read.iter().map(|word| word.to_string())).filter(|word| can_be(word)));
        }
    }
    open.extend(given(parts).filter(|word| can_be(word)).cloned());
    if open.is_empty() { return false; }
    // Too much to look at counts as a login too, but not if it only looks for other names.
    let holds = |place: &str, hidden: bool, ignores: bool, names: &[&str]| parts.folders.iter().filter_map(|folder| outside.at(folder, place)).filter(|root| root.is_dir())
        .any(|root| outside.finds_login(&root, hidden, ignores, names).unwrap_or_else(|| names.is_empty() || names.iter().any(|name| looks_for_login(name) || SAMPLES.iter().any(|own| fits(name, own)))));
    open.iter().any(|word| word.contains(CUT)) || parts.inner.iter().filter_map(|at| Some((*at, parts.commands.get(*at)?))).any(|(at, command)| {
        let words = parts.own(at).into_iter().map(|word| word[0].as_str()).collect::<Vec<_>>();
        let Some((first, rest)) = begins(&words).split_first() else { return false };
        let operands = rest.iter().copied().filter(|word| !word.starts_with('-')).collect::<Vec<_>>();
        let has = |letters: &[char], names: &[&str]| rest.iter().any(|word| names.contains(word) || word.starts_with('-') && !word.starts_with("--") && word.contains(letters));
        let all = |places: &[&str], hidden: bool, ignores: bool, names: &[&str]| if places.is_empty() { holds(".", hidden, ignores, names) } else { places.iter().any(|place| holds(place, hidden, ignores, names)) };
        match base(first) {
            "dirname" | "basename" | "readlink" | "realpath" => operands.iter().any(|word| word.split('/').any(|part| login(Path::new(part)))),
            "head" | "tail" | "sort" | "uniq" | "tac" | "pwd" | "cd" | "true" | ":" | "mktemp" | "which" | "command" | "type" | "test" | "[" | "[[" | "for" | "done" | "id" | "whoami" | "uname" | "hostname" | "pgrep" | "nproc" | "wc" => false,
            "ls" | "eza" => all(&operands, has(&['a', 'A', 'f'], &["--all", "--almost-all"]), false, &[]),
            "find" => {
                let places = rest.iter().copied().take_while(|word| !word.starts_with(['-', '(', '!'])).collect::<Vec<_>>();
                let plain = !rest.iter().any(|word| matches!(*word, "-o" | "-or" | "!" | "-not" | "," | "-regex" | "-iregex"));
                let names = rest.windows(2).filter(|pair| plain && matches!(pair[0], "-name" | "-iname")).map(|pair| pair[1]).collect::<Vec<_>>();
                all(&places, true, false, &names)
            }
            "fd" => {
                let options = known::loosely("fd", rest).0;
                let ends = options.iter().filter(|(name, _)| matches!(*name, "e" | "--extension")).filter_map(|(_, end)| end.map(|end| format!("*.{end}"))).collect::<Vec<_>>();
                let text = known::loosely("fd", rest).1.first().filter(|text| text.chars().all(|c| c.is_alphanumeric() || "_-".contains(c))).map(|text| format!("*{text}*"));
                let names = if ends.is_empty() { text.into_iter().collect() } else { ends };
                let all = has(&['u'], &["--unrestricted"]);
                holds(".", all || has(&['H'], &["--hidden"]), !all && !has(&['I'], &["--no-ignore"]), &names.iter().map(String::as_str).collect::<Vec<_>>())
            }
            // The files that git knows, or that are new.
            "git" => match git_verb(rest) {
                Some(("ls-files", words)) => words.iter().any(|word| *word == "--others" || word.starts_with('-') && !word.starts_with("--") && word.contains('o')) && holds(".", true, words.contains(&"--exclude-standard"), &[]),
                Some(("diff" | "show" | "log" | "diff-tree" | "ls-tree", words)) => !words.iter().any(|word| matches!(*word, "--name-only" | "--name-status")) || words.iter().any(|word| (word.starts_with("--format=") || word.starts_with("--pretty=")) && word.contains(|c: char| c == '.' || c.is_ascii_alphabetic() && !"HhsadB".contains(c)) && !word.ends_with('=')),
                Some(("grep", words)) => !words.iter().any(|word| matches!(*word, "--name-only" | "--files-with-matches") || word.starts_with('-') && !word.starts_with("--") && word.contains('l')),
                Some(("rev-parse" | "merge-base" | "branch" | "describe" | "rev-list", _)) => false,
                Some(("status", _)) => holds(".", true, true, &[]),
                _ => true,
            },
            name @ ("grep" | "egrep" | "rg") => {
                let shown = shown_by(name, rest);
                let options = known::loosely(name, rest).0;
                let names = options.iter().any(|(name, _)| matches!(*name, "l" | "--files-with-matches" | "--files" | "L" | "--files-without-match"));
                if !names && options.iter().any(|(name, _)| matches!(*name, "c" | "q" | "--count" | "--quiet")) { return false; }
                // Without files it picks lines of a pipe.
                if !names { return !shown.files.is_empty() || name == "rg" && !parts.inner.iter().any(|at| parts.commands.get(*at).is_some_and(|other| other != command)); }
                let searches = shown.searches.unwrap_or(Searches { hidden: false, ignores: true, nosy: false });
                all(&shown.files, searches.hidden, searches.ignores, &shown.names)
            }
            // One column of a list.
            "cut" => has(&['c', 'b'], &["--characters", "--bytes", "--output-delimiter"]) || rest.iter().any(|word| word.starts_with("--")),
            "awk" => !operands.iter().all(|word| word.replace(' ', "").strip_prefix("{print$").and_then(|rest| rest.strip_suffix('}')).is_some_and(|field| field == "NF" || field.bytes().all(|b| b.is_ascii_digit()))),
            _ => true,
        }
    })
}

/// The files that a line reads with `<`, but for a command that tells nothing of them.
fn given(parts: &Parts) -> impl Iterator<Item = &String> {
    parts.redirects.iter().filter(|(_, redirect)| **redirect == Redirect::From).filter_map(|((at, n), _)| {
        let words = parts.commands.get(*at)?;
        let first = parts.own(*at).into_iter().map(|word| word[0].as_str()).collect::<Vec<_>>();
        let little = words.iter().all(|word| word.len() == 1) && begins(&first).split_first().is_some_and(|(name, rest)| tells_little(base(name), rest));
        words.get(*n).filter(|_| !little)
    }).flatten()
}

/// Whether a path is a login, or lies where logins are, by its names. One without a start is a file of the project: there
/// `tokens.json` is mostly a design or a text, and only a hidden one is a login.
pub(super) fn login(path: &Path) -> bool {
    const CODE: &[&str] = &["rs", "py", "js", "ts", "tsx", "jsx", "go", "css", "scss", "html", "md", "svelte", "vue", "c", "h", "cpp", "java", "rb", "lua", "qml", "jsonl", "mjs", "cjs", "mts", "cts", "cc", "hpp", "cs", "kt", "kts", "swift", "php", "sql", "dart",
        "scala", "ex", "exs", "erl", "hs", "ml", "zig", "graphql", "proto", "snap", "mdx", "astro", "less", "sass", "svg"];
    let text = path.to_string_lossy().to_lowercase();
    if [".config/gh/", ".config/gcloud/", ".config/github-copilot/", "/.azure/", "/.docker/config.json/", "/keyrings/", "/.config/rclone/", "/etc/shadow", "/etc/sudoers"].iter().any(|part| format!("{text}/").contains(part)) { return true; }
    if text.starts_with("/proc/") && text.ends_with("/environ") { return true; }
    // Logins and sockets of the running session.
    if text.starts_with("/run/user") && text.split('/').skip(3).any(|part| ["gnupg", "keyring", "ssh", "krb5", "agenix", "secret", "xauth", "p11-kit"].iter().any(|start| part.starts_with(start))) { return true; }
    // The code of a lexer or of a design lies in such a folder too.
    let end = path.extension().and_then(|end| end.to_str()).unwrap_or_default();
    let last = path.file_name().map(|name| name.to_string_lossy().to_lowercase()).unwrap_or_default();
    if matches!(&*last, "hosts.yml" | "hosts.yaml") && path.parent().is_some_and(|folder| folder.ends_with("gh")) { return true; }
    let said = !path.has_root() && !last.starts_with(['.', '~']) && matches!(end, "json" | "yml" | "yaml" | "txt" | "md") && !last.contains("secret")
        && last.split(|c: char| !c.is_alphanumeric()).any(|word| word == "tokens" || end != "txt" && matches!(word, "token" | "password"));
    // Such a name tells nothing, only the folders do.
    let path = if public(&last) || said { path.parent().unwrap_or(path) } else { path };
    let code = CODE.contains(&end) && !matches!(end, "md" | "html" | "jsonl") || end == "md" && !path.has_root() || public(&last);
    path.iter().map(|part| part.to_string_lossy().to_lowercase()).filter(|part| !(code && matches!(&**part, "token" | "tokens" | "secret" | "secrets" | "credential" | "credentials" | "password" | "passwords" | "cookies"))).any(|part| {
        let start = matches!(&*part, ".bashrc" | ".bash_profile" | ".bash_login" | ".bash_logout" | ".bash_aliases" | ".profile" | ".zshrc" | ".zshenv" | ".zprofile" | ".zlogin" | ".zlogout"
            | ".xinitrc" | ".xprofile" | ".xsession" | ".gitconfig");
        let end = part.rsplit_once('.').map_or("", |(_, end)| end);
        !start && (NAMES.contains(&&*part) || credential(&part)) || matches!(&*part, ".credentials.json" | "oauth_creds.json" | "mcp.local.toml" | "workspaces.local.toml" | "login data" | "key4.db" | "logins.json" | "fish_history")
            || !CODE.contains(&end) && part.split(|c: char| !c.is_alphanumeric()).any(|word| matches!(word, "token" | "tokens" | "secret" | "secrets" | "password" | "passwords" | "credential" | "credentials")) && !part.contains("example")
    })
}

/// Whether a search through a folder comes to one of the places with logins.
fn holds_login(outside: &Outside, folder: &Path, hidden: bool) -> bool {
    LOGINS.iter().map(|name| outside.home().join(name)).any(|place| place.strip_prefix(folder).is_ok_and(|rest| {
        (hidden || !rest.iter().any(|part| part.to_string_lossy().starts_with('.'))) && place.symlink_metadata().is_ok()
    }))
}

/// What stands around the commands of a line.
struct Look<'a> { place: &'a Place, outside: &'a Outside<'a> }

impl Look<'_> {
    fn outside_budget(&self, words: &[&str]) -> bool { self.place.budget.spend(60 + words.iter().map(|word| word.len()).sum::<usize>()) }

    /// The real place of a path. The kernel's own files need none.
    fn real(&self, folder: &Path, path: &str) -> Option<PathBuf> {
        if ["/proc", "/sys"].iter().any(|place| Path::new(path).starts_with(place)) && !path.contains("..") { return Some(path.into()); }
        self.outside.at(folder, path)
    }

    fn is_there(&self, word: &str, folders: &[PathBuf]) -> bool { !word.is_empty() && !word.contains([ANY, UNKNOWN]) && folders.iter().any(|folder| self.outside.at(folder, word).is_some_and(|real| real.symlink_metadata().is_ok())) }

    /// Whether a word is a login by its names.
    fn is_login(&self, word: &str) -> bool { login(self.outside.own(&word.strip_prefix("~/").map_or_else(|| word.into(), |rest| self.outside.home().join(rest)))) }

    /// Whether one of the files that a command names is a login, or lies beside one that its search finds.
    fn opens_login(&self, name: &str, rest: &[&str], folders: &[PathBuf]) -> bool {
        if matches!(name, "echo" | "printf") { return false; }
        let first = || name != "git" || git_verb(rest).is_some_and(|(verb, _)| rest[0] == verb);
        if first() && tells_little(name, rest) || name == "git" && matches!(rest.first(), Some(&("status" | "check-ignore" | "ls-files"))) { return false; }
        // Names, sizes and times tell no login.
        if matches!(name, "ls" | "stat" | "du" | "file" | "test" | "[" | "[[" | "readlink" | "realpath" | "basename" | "dirname" | "eza" | "tree" | "cd") { return false; }
        let searches = name == "rg" || matches!(name, "grep" | "egrep" | "fgrep") && rest.iter().any(|word| word.starts_with('-') && !word.starts_with("--") && word.contains(['r', 'R', 'a']) || matches!(*word, "--recursive" | "--archive"));
        // A search for a word of the code goes past the logins, one for logins does not.
        let searches = searches && rest.iter().any(|word| matches!(*word, ".*" | ".") || asks_for_login(word));
        let hidden = name != "rg" || rest.iter().any(|word| matches!(*word, "--hidden" | "-." | "--no-ignore") || word.starts_with("-u"));
        // Only such files are looked at, and none of them holds a login.
        let kinds = rest.iter().filter_map(|word| word.strip_prefix("--include=")).collect::<Vec<_>>();
        let safe = !kinds.is_empty() && kinds.iter().all(|kind| ["rs", "py", "js", "ts", "md", "jsonl", "qml", "lua", "sh", "css", "html"].iter().any(|end| kind.strip_suffix(end).is_some_and(|kind| kind.ends_with('.'))));
        // The first word of a search is no path.
        let pattern = matches!(name, "grep" | "egrep" | "fgrep" | "zgrep" | "rg" | "sed" | "jq") && !rest.iter().any(|word| matches!(*word, "-e" | "-f" | "--files") || word.starts_with("--regexp"));
        let operands = rest.iter().copied().filter(|word| !word.starts_with('-') || word.contains('=') || word.contains('/')).skip(usize::from(pattern)).collect::<Vec<_>>();
        for word in &operands {
            // Only the names a search looks at.
            if matches!(name, "grep" | "egrep" | "fgrep") && ["--include=", "--exclude=", "--exclude-dir="].iter().any(|own| word.starts_with(own)) { continue; }
            // A name with a space in it.
            if word.starts_with(['/', '~']) && word.contains(' ') && self.is_login(word) { return true; }
            for piece in word.split(|c: char| c.is_whitespace() || "=,:;'\"()<>|&{}[]".contains(c)).filter(|piece| !piece.is_empty()) {
                let piece = if piece.starts_with('-') { &piece[piece.char_indices().nth(2).map_or(piece.len(), |(at, _)| at)..] } else { piece };
                let rooted = piece.starts_with(['/', '~']) && !piece.starts_with("//");
                if piece.is_empty() || !rooted && !piece.contains('/') && !self.is_there(piece, folders) && !piece.contains(ANY) { continue; }
                // An address of the web is no path.
                if word.contains("://") && !word.contains("file://") && !word.contains("..") { continue; }
                if (rooted || self.is_there(piece, folders)) && self.is_login(piece) { return true; }
                if piece.contains(ANY) && !piece.contains(UNKNOWN) && !matches!(name, "find" | "fd") && self.glob(piece, folders, |path| login(self.outside.own(path))) { return true; }
                let known = &piece[..piece.find([ANY, UNKNOWN]).map_or(piece.len(), |at| piece[..at].rfind('/').map_or(0, |at| at + 1))];
                if known.is_empty() { continue; }
                for folder in folders {
                    let Some(real) = self.real(folder, known) else { return true };
                    if (rooted || real.symlink_metadata().is_ok()) && login(self.outside.own(&real)) { return true; }
                    if searches && !safe && known == piece && holds_login(self.outside, &real, hidden) { return true; }
                }
            }
        }
        // Another folder than the project counts with all that a search of its text can find. Without a folder it searches where it stands.
        self.found(name, rest, folders) == Some(true) || searches && operands.is_empty() && !safe && folders.iter().any(|folder| holds_login(self.outside, folder, hidden))
    }

    /// Whether a search of texts outside the project and the temporary folders comes to a login. None: there is too much to look at.
    fn found(&self, name: &str, rest: &[&str], folders: &[PathBuf]) -> Option<bool> {
        let shown = shown(name, rest);
        let Some(searches) = shown.searches else { return Some(false) };
        let words = if shown.files.is_empty() { vec!["."] } else { shown.files };
        let places = folders.iter().flat_map(|folder| words.iter().filter_map(move |word| self.outside.at(folder, word))).filter(|real| real.is_dir() && self.outside.away(real));
        places.collect::<HashSet<_>>().iter().try_fold(false, |found, real| Some(found || self.outside.finds_login(real, searches.hidden, searches.ignores, &shown.names)?))
    }

    /// Whether a pattern finds something of a kind, such as a login.
    fn glob(&self, piece: &str, folders: &[PathBuf], is: impl Fn(&Path) -> bool) -> bool {
        let pattern = piece.strip_prefix("~/").map_or_else(|| piece.to_owned(), |rest| self.outside.home().join(rest).to_string_lossy().into_owned());
        folders.iter().any(|folder| {
            let place = Place { budget: self.place.budget.clone(), ..Place::new(folder.clone(), folder.clone(), &[]) };
            place.expand(&pattern).map_or(self.outside.home().join("").to_str().is_some_and(|home| pattern.starts_with(home)), |found| found.iter().any(|path| is(Path::new(path)) || self.outside.at(folder, path).is_some_and(|real| is(&real))))
        })
    }
}

/// The files that a program writes which else only reads: the second one it names (`uniq - x`), or the value of an option. A pattern
/// can be both files.
fn outputs<'t>(name: &str, rest: &[&'t str]) -> Vec<&'t str> {
    let (short, long, out): (_, &[&str], &[&str]) = match name {
        "uniq" => ("fsw", &["--skip-fields", "--skip-chars", "--check-chars"], &[]),
        "xxd" => ("clsognR", &[], &[]),
        "tree" => ("oLPIHT", &["--output"], &["o", "--output"]),
        "less" => ("oObhjkpPtTxyzD", &["--log-file", "--LOG-FILE"], &["o", "O", "--log-file", "--LOG-FILE"]),
        "gawk" => ("odpFfveEil", &[], &["o", "d", "p", "--dump-variables", "--pretty-print", "--profile"]),
        "ss" => ("DfAFN", &["--diag"], &["D", "--diag"]),
        "ffprobe" | "coredumpctl" => ("o", &["--output"], &["o", "--output"]),
        _ => return Vec::new(),
    };
    let (options, files) = options(rest, short, long);
    let named = options.into_iter().filter(|(name, _)| out.iter().any(|own| own == name || name.starts_with("--") && own.starts_with(name))).filter_map(|(_, value)| value);
    let second = files.iter().enumerate().filter(|(at, file)| matches!(name, "uniq" | "xxd") && (*at > 0 || file.contains([ANY, UNKNOWN]))).map(|(_, file)| *file);
    named.chain(second).collect()
}

/// The command of git behind its own options, and the words behind it.
fn git_verb<'w, 't>(words: &'w [&'t str]) -> Option<(&'t str, &'w [&'t str])> {
    let mut at = 0;
    while words.get(at).is_some_and(|word| word.starts_with('-')) { at += if matches!(words[at], "-c" | "-C" | "--git-dir" | "--work-tree" | "--namespace") { 2 } else { 1 }; }
    words.get(at..)?.split_first().map(|(verb, rest)| (*verb, rest))
}

/// Whether a command of git that mostly shows something changes what git keeps.
fn changes_git(verb: &str, words: &[&str]) -> bool {
    let has = |names: &[&str]| words.iter().any(|word| names.contains(word));
    let (short, long): (_, &[&str]) = match verb {
        "tag" => ("mFu", &["--message", "--file", "--local-user", "--cleanup", "--trailer"]),
        "branch" => ("u", &["--set-upstream-to"]),
        _ => ("", &[]),
    };
    // The options of the command that take a value, which can look like another option. Git takes the start of a long name for it.
    let (options, names) = options(words, short, long);
    let letter = |letters: &str| options.iter().any(|(name, _)| !name.starts_with('-') && letters.contains(name));
    let long = |names: &[&str]| options.iter().any(|(name, _)| names.iter().any(|own| cut_short(name, own)));
    match verb {
        "tag" => letter("df") || long(&["--delete", "--force"]),
        "branch" => letter("DfMC") || long(&["--force"]),
        "stash" => has(&["drop", "clear"]),
        "reflog" => has(&["expire", "delete"]),
        "remote" => !words.iter().all(|word| matches!(*word, "-v" | "--verbose" | "show" | "get-url" | "origin" | "upstream")),
        "config" => !has(&["--get", "--get-all", "--get-regexp", "--list", "-l", "get", "list"]) && names.len() != 1 || letter("e") || long(&["--edit", "--unset", "--unset-all", "--remove-section", "--rename-section"]),
        _ => false,
    }
}

/// The words of `gh` without the repository in front of its command.
fn past_repo<'t>(words: &[&'t str]) -> Vec<&'t str> {
    let mut own = Vec::new();
    let mut words = words.iter().copied();
    // `gh -R a/b pr view`, `gh pr -R a/b view`. Behind the command it can be the value of another option.
    while own.iter().filter(|word: &&&str| !word.starts_with('-')).count() < 2 && own.first() != Some(&"api") {
        match words.next() {
            Some("-R" | "--repo") => _ = words.next(),
            Some(word) if word.starts_with("-R") || word.starts_with("--repo=") => {}
            Some(word) => own.push(word),
            None => break,
        }
    }
    own.extend(words);
    own
}

/// Whether a command of `gh` only looks, and shows no login.
fn looks_at_github(words: &[&str]) -> bool {
    let words = &past_repo(words)[..];
    // One of the letters in a word like `-iq`.
    let short = |word: &str, letters: &[char]| word.starts_with('-') && !word.starts_with("--") && word.contains(letters);
    // A filter can show the environment.
    let filter = |word: &str| short(word, &['q', 't']) || word.starts_with("--jq") || word.starts_with("--template");
    // Joined to its letter: `-iqenv`.
    let value = |word: &'_ str| word.find(['q', 't']).filter(|_| short(word, &['q', 't'])).map_or(0, |at| at + 1);
    let filters = words.iter().enumerate().filter(|(at, word)| filter(word) || *at > 0 && filter(words[at - 1])).map(|(_, word)| &word[value(word)..]);
    if filters.into_iter().any(|word| word.split(|c: char| !c.is_alphanumeric() && c != '_').any(|part| matches!(part, "env" | "ENV"))) { return false; }
    match words {
        ["api", rest @ ..] => {
            // An option can hide in what is not known.
            if rest.iter().any(|word| word.starts_with(UNKNOWN)) { return false; }
            let (options, paths) = options(rest, "XfFHqtp", &["--method", "--field", "--raw-field", "--header", "--jq", "--template", "--preview", "--hostname", "--input", "--cache"]);
            if !options.iter().all(|(name, _)| matches!(*name, "X" | "f" | "F" | "H" | "q" | "t" | "p" | "i" | "h" | "--method" | "--field" | "--raw-field" | "--header" | "--jq" | "--template" | "--preview" | "--hostname" | "--input" | "--cache" | "--include" | "--paginate" | "--slurp" | "--silent" | "--verbose" | "--help")) { return false; }
            let methods = options.iter().filter(|(name, _)| matches!(*name, "X" | "--method")).map(|(_, method)| method.unwrap_or_default().trim_start_matches('=').to_ascii_lowercase()).collect::<Vec<_>>();
            // It sends a file.
            let input = options.iter().any(|(name, value)| *name == "--input" || matches!(*name, "F" | "--field") && value.is_some_and(|value| value.contains("=@")));
            let fields = input || options.iter().any(|(name, _)| matches!(*name, "f" | "F" | "--field" | "--raw-field"));
            if paths.first().is_some_and(|path| path.trim_start_matches('/') == "graphql") { fields && !input && methods.is_empty() && !rest.iter().any(|word| word.contains("mutation") || word.contains(UNKNOWN) || word.contains("=@")) }
            else if input { false } else if methods.is_empty() { !fields } else { methods.iter().all(|method| matches!(&**method, "get" | "head")) }
        }
        ["search" | "status", ..] => true,
        [_, verb, ..] => !verb.contains(UNKNOWN),
        _ => false,
    }
}

/// Whether a line only shows something: every command of it is known, and none writes, starts another one or changes a setting.
pub(super) fn only_shows(text: &str, place: &Place, outside: &Outside) -> bool {
    // They stand for something else here.
    if text.contains([ANY, UNKNOWN, NUMBER, UNSET, CUT]) { return false; }
    let parts = outside.parts(place, text);
    let writes = |at: usize, n: usize, word: &str| parts.redirects.get(&(at, n)) == Some(&Redirect::Into) && !["/dev/null", "/dev/stdout", "/dev/stderr"].contains(&word);
    // `${x:=y}` sets a variable unseen. What is in an address is sent, so there no value may come from anywhere else.
    let sets = text.split("${").skip(1).any(|rest| rest.split('}').next().is_some_and(|inner| inner.contains('=')));
    let asks = parts.commands.iter().any(|words| words.iter().flatten().any(|word| is_loader(word)));
    if parts.cut || parts.again || sets || asks && text.contains(['$', '`']) { return false; }
    // A file can have the name of an option, and `find *` takes it for one.
    let finds = |word: &String| word.starts_with(ANY) || word.starts_with('-') && word.contains(ANY) && !word.contains('=');
    let dashes = |folder: &PathBuf| std::fs::read_dir(folder).is_ok_and(|entries| entries.take(super::MAX_ENTRIES).any(|entry| entry.is_ok_and(|entry| entry.file_name().as_encoded_bytes().starts_with(b"-"))));
    let harmless = |words: &Vec<Vec<String>>| words.first().is_some_and(|word| word.iter().all(|name| PRINTS.contains(&name.as_str())));
    if parts.commands.iter().filter(|words| !harmless(words)).flatten().flatten().any(finds) && parts.folders.iter().any(dashes) { return false; }
    !parts.broken && !parts.sends && !parts.login && !parts.commands.is_empty() && parts.commands.iter().enumerate().all(|(at, words)| {
        // What `<` reads has to be a file that `cat` could show. Bash makes a connection of `/dev/tcp/x/80`.
        let reads = |n: usize, word: &str| parts.redirects.get(&(at, n)) == Some(&Redirect::From) && (!shows(&["cat", word]) || word.starts_with("/dev/tcp/") || word.starts_with("/dev/udp/"));
        if words.iter().enumerate().any(|(n, word)| word.iter().any(|word| writes(at, n, word) || reads(n, word))) { return false; }
        let own = parts.own(at);
        // A name that is not fixed, or that is one of several. A variable may get one of several values.
        let sets = |word: &String| word.split_once('=').is_some_and(|(name, _)| super::outside::is_name(name));
        if own.first().is_none_or(|word| word.len() != 1 && !(own.len() == 1 && word.iter().all(sets))) { return own.is_empty(); }
        (0..own.iter().map(|word| word.len()).max().unwrap_or(0)).all(|n| {
            let words = own.iter().map(|word| word[n.min(word.len() - 1)].as_str()).collect::<Vec<_>>();
            let look = Look { place, outside };
            // As the shell cuts it.
            let cut = || words.iter().flat_map(|word| word.split_whitespace()).collect::<Vec<_>>();
            shows(&words) && (!parts.splits.contains(&at) || shows(&cut())) && (words[0] != "git" || !parts.lost && shows_own(&words[1..], &parts.folders, place, outside)) && look.found(words[0], &words[1..], &parts.folders) == Some(false)
        })
    }) && !reads_blindly(&parts, outside)
}

/// Whether git looks at a repository whose settings start nothing. Those of the project are guarded.
fn shows_own(rest: &[&str], folders: &[PathBuf], place: &Place, outside: &Outside) -> bool {
    if rest.iter().take_while(|word| Some(**word) != git_verb(rest).map(|(verb, _)| verb)).any(|word| word.starts_with("--git-dir") || word.starts_with("--work-tree")) { return false; }
    git_folders(rest, folders, place, outside).is_some_and(|folders| folders.iter().all(|folder| {
        let top = folder.ancestors().find(|folder| super::outside::has_git(folder));
        if top.is_some_and(|top| top.starts_with(outside.project())) { outside.repository_inside(folder) } else { outside.repository(folder) }
    }))
}

/// Whether a command only shows something.
fn shows(words: &[&str]) -> bool {
    let set = words.iter().take_while(|word| word.split_once('=').is_some_and(|(name, _)| super::outside::is_name(name))).count();
    // A variable in front of a command can change what that does.
    let changes = |name: &str| matches!(name, "PATH" | "IFS" | "ENV" | "BASH_ENV" | "HOME" | "SHELL" | "PROMPT_COMMAND" | "CDPATH" | "FPATH" | "PS4" | "ZDOTDIR" | "NULLCMD" | "READNULLCMD") || ["LD_", "GIT_", "GH_", "XDG_", "BASH_FUNC", "RIPGREP_", "BAT_", "SYSTEMD_"].iter().any(|own| name.starts_with(own))
        || ["PAGER", "EDITOR", "VISUAL", "LESSOPEN", "OPTIONS", "OPT"].iter().any(|own| name.ends_with(own));
    if set > 0 { return set == words.len() && !words.iter().any(|word| changes(word.split('=').next().unwrap_or_default())); }
    let Some((first, rest)) = words.split_first() else { return true };
    let name = *first;
    let starts = |options: &[&str]| rest.iter().any(|word| options.iter().any(|option| word.starts_with(option)));
    // One of several letters behind a dash, and a long name that is cut short.
    let short = |letters: &[char]| rest.iter().any(|word| word.starts_with('-') && !word.starts_with("--") && word.contains(letters));
    let long = |names: &[&str]| rest.iter().any(|word| names.iter().any(|name| cut_short(word, name)));
    let known = |name: &str| !name.contains([UNKNOWN, ANY]);
    let installed = ["/usr/bin/", "/usr/sbin/", "/bin/"].iter().find_map(|place| name.strip_prefix(place)).unwrap_or(name);
    if matches!(rest, ["--version" | "--help"]) && known(name) && !installed.contains('/') { return true; }
    if installed == "agy" && matches!(rest, ["changelog"]) { return true; }
    if known::is_known(name) && known::known(name, rest).is_none() { return false; }
    match name {
        // It sets a variable too.
        "for" | "select" => !rest.first().is_some_and(|name| changes(name)),
        // `-v` sets a variable.
        "printf" => !rest.first().is_some_and(|word| word.starts_with("-v") || word.starts_with([UNKNOWN, ANY])),
        "timeout" => matches!(rest, [time, inner @ ..] if time.starts_with(|c: char| c.is_ascii_digit()) && inner.first().is_some_and(|name| !matches!(*name, "git" | "timeout" | "cd")) && shows(inner)),
        // What it adds are names of files, so only for programs that no name makes do something else.
        "xargs" => {
            let inner = match rest { ["-0" | "-r" | "-0r" | "-r0", inner @ ..] => inner, ["-n" | "-L", count, inner @ ..] if count.bytes().all(|b| b.is_ascii_digit()) => inner, _ => rest };
            inner.first().is_some_and(|name| matches!(*name, "wc" | "ls" | "stat" | "basename" | "dirname" | "du" | "readlink" | "realpath" | "md5sum" | "sha256sum")) && shows(inner)
        }
        "curl" => plain_get(rest),
        // A file behind `@` holds more options. `nm` can load a plugin.
        "objdump" | "readelf" | "strings" => !starts(&["@"]),
        _ if PRINTS.contains(&name) => true,
        // `[[ 'a[$(touch x)]' -eq 1 ]]` calculates, and starts what stands in it.
        "test" | "[" | "[[" => !rest.iter().any(|word| word.contains("$(") || word.contains('`')),
        "file" if rest.len() == 1 => !short(&['C']) && !long(&["--compile"]),
        // Which processes there are can come from the shell, but not what it shows of them.
        "ps" => !rest.iter().enumerate().any(|(at, word)| {
            let numbers = |option: &str| matches!(option, "-C" | "--pid" | "--ppid") || option.starts_with('-') && !option.starts_with("--") && option.ends_with(['p', 'q']) && !option.contains('o');
            let own = !word.contains("\u{2}\u{2}") && (at > 0 && numbers(rest[at - 1]) || word.starts_with("--pid=") || word.starts_with("--ppid="));
            word.contains([UNKNOWN, ANY]) && !own && !(word.starts_with(UNKNOWN) && word.trim_matches([UNKNOWN, NUMBER, UNSET, CUT]).is_empty() && !unread(word))
        }),
        // What only the shell knows can be an option, or a part of one: `find . $(echo -delete)`, `find . -$(echo delete)`.
        _ if rest.iter().any(|word| can_be_option(name, word)) => false,
        // It can also be more of a filter, or a command: `systemctl "st$(cat x)"`.
        "jq" | "gh" if rest.iter().any(|word| unread(word)) => false,
        "date" if rest.iter().any(|word| word.contains(UNKNOWN) && word.starts_with(|c: char| c.is_ascii_digit())) => false,
        "file" => !short(&['C']) && !long(&["--compile"]),
        // A filter from a file can show the environment.
        "jq" => !short(&['f', 'L']) && !long(&["--from-file", "--library-path"]),
        "date" => !rest.iter().any(|word| word.starts_with('-') && !word.starts_with("--") && !word.starts_with("-I") && word.contains('s')) && !long(&["--set"]) && !rest.iter().any(|word| !word.starts_with(['-', '+']) && word.bytes().all(|b| b.is_ascii_digit())),
        "diff" => !starts(&["--to-file", "--output"]),
        "sort" => !short(&['o', 'T']) && !long(&["--output", "--compress-program", "--temporary-directory"]),
        "uniq" => outputs(name, rest).is_empty(),
        "rg" => !starts(&["--pre", "--hostname-bin", "--search-zip"]) && !short(&['z']),
        "tree" => !short(&['o', 'R']) && !long(&["--output"]),
        "sed" => {
            let given = rest.windows(2).filter(|pair| matches!(pair[0], "-e" | "-ne")).map(|pair| pair[1]).collect::<Vec<_>>();
            let scripts = if given.is_empty() { rest.iter().copied().filter(|word| !word.starts_with('-')).take(1).collect() } else { given };
            rest.iter().all(|word| matches!(*word, "-n" | "-E" | "-r" | "-e" | "-u" | "-ne" | "-nE" | "-En" | "-nr") || !word.starts_with('-')) && !scripts.is_empty() && scripts.iter().all(|script| quiet_script(script))
        }
        "bat" => !starts(&["--pager", "--config"]) && rest.first() != Some(&"cache"),
        "fd" => !rest.iter().any(|word| word.starts_with("--exec") || word.starts_with('-') && !word.starts_with("--") && word.contains(['x', 'X'])),
        "journalctl" => !long(&["--rotate", "--vacuum-size", "--vacuum-time", "--vacuum-files", "--flush", "--relinquish-var", "--smart-relinquish-var", "--sync", "--setup-keys", "--update-catalog", "--cursor-file"]),
        "find" => known::finds(rest),
        "git" => shows_git(rest),
        "gh" => looks_at_github(rest) && matches!(past_repo(rest)[..], ["pr" | "issue" | "run" | "release" | "repo" | "workflow" | "label" | "gist", "view" | "list" | "ls" | "status" | "diff" | "checks", ..] | ["api" | "search" | "status", ..]) && !short(&['w']) && !long(&["--web"]) && !asks_elsewhere(rest),
        // The state of this computer.
        "hyprctl" | "swaymsg" | "systemctl" | "loginctl" | "pacman" | "yay" | "paru" | "apt" | "apt-get" | "dnf" | "flatpak" | "snap" | "gsettings" | "dconf" | "crontab" | "timedatectl" | "hostnamectl" | "localectl"
            | "nmcli" | "sysctl" | "busctl" => !rest.iter().any(|word| word.contains(UNKNOWN)) && shows_system(name, rest),
        _ => false,
    }
}

/// Whether `gh` asks another host than GitHub.
fn asks_elsewhere(rest: &[&str]) -> bool {
    let other = |address: &str| !["github.com", "api.github.com", "www.github.com"].contains(&address.split(['/', '?', '#']).next().unwrap_or_default());
    rest.iter().any(|word| cut_short(word, "--hostname") || word.split_once("://").is_some_and(|(_, address)| other(address)))
        || options(rest, "RXfFHqtpLlsAaBJS", &["--repo"]).0.iter().any(|(name, repo)| (*name == "R" || name.len() > 2 && "--repo".starts_with(name)) && repo.is_some_and(|repo| !repo.contains("://") && repo.matches('/').count() > 1 && other(repo)))
}

/// Whether a word can be an option by what only the shell knows. Behind `=` and inside a path it cannot, unless the shell cuts it
/// into words.
fn can_be_option(name: &str, word: &str) -> bool {
    let Some(at) = word.find(UNKNOWN) else { return false };
    let before = &word[..at];
    if word.contains("\u{2}\u{2}") { return true; }
    // The start of a path, in a variable of the user: `"$DIR/src"`.
    if before.is_empty() { return !word[1..].starts_with(NUMBER) && !word[1..].strip_prefix(UNSET).is_some_and(|rest| rest.starts_with('/')); }
    before.starts_with('-') && !before.contains('=') && !(name == "sort" && matches!(before, "-k" | "-t"))
}

/// Whether a word can be this long option, as many programs take the start of a name for it.
fn cut_short(word: &str, name: &str) -> bool {
    let word = word.split('=').next().unwrap_or(word);
    word.len() > 2 && word.starts_with("--") && (name.starts_with(word) || word.starts_with(name))
}

/// The files that a script of sed reads into its text.
fn sed_reads(script: &str) -> Vec<String> {
    let text = script.chars().collect::<Vec<_>>();
    let (mut at, mut files) = (0, Vec::new());
    // Up to a mark that stands behind no backslash.
    let until = |at: &mut usize, mark: char| {
        let start = *at;
        while *at < text.len() && text[*at] != mark { *at += if text[*at] == '\\' { 2 } else { 1 }; }
        let part = text[start.min(text.len())..(*at).min(text.len())].iter().collect::<String>();
        *at += 1;
        part
    };
    while at < text.len() {
        match text[at] {
            // Where it counts: `1,$`, `/a/I`, `\\|a|`, `2!`.
            c if c.is_whitespace() || c.is_ascii_digit() || ";{},$!+~IM".contains(c) => at += 1,
            '/' => { at += 1; until(&mut at, '/'); }
            '\\' => { let mark = text.get(at + 1).copied().unwrap_or('/'); at += 2; until(&mut at, mark); }
            c @ ('s' | 'y') => {
                let Some(mark) = text.get(at + 1).copied() else { break };
                at += 2;
                until(&mut at, mark);
                until(&mut at, mark);
                if c == 'y' { continue; }
                while let Some(flag) = text.get(at).copied().filter(|flag| flag.is_ascii_alphanumeric()) {
                    at += 1;
                    if flag == 'w' { until(&mut at, '\n'); }
                }
            }
            'r' | 'R' => { at += 1; files.push(until(&mut at, '\n').trim().into()); }
            // Text, a mark, or a program or file that is not read.
            'e' | 'w' | 'W' | 'a' | 'i' | 'c' | '#' | ':' => { until(&mut at, '\n'); }
            'b' | 't' | 'T' => while at < text.len() && !matches!(text[at], ';' | '\n' | '}') { at += 1; },
            _ => at += 1,
        }
    }
    files
}

/// Whether a script of sed only picks lines or replaces text, and starts or writes nothing.
fn quiet_script(script: &str) -> bool {
    // A number that only the shell knows.
    let script = &*script.replace("\u{2}\u{3}", "1");
    if script.contains([UNKNOWN, ANY, '\n']) { return false; }
    if script.chars().all(|c| c.is_ascii_digit() || matches!(c, ',' | '$' | 'p' | 'd' | 'q' | ';' | ' ')) { return true; }
    // `/text/p`
    if let Some((text, end)) = script.strip_prefix('/').and_then(|rest| rest.split_once('/')) && !text.ends_with('\\') { return matches!(end, "p" | "d" | "=" | "I p" | "Ip"); }
    let Some(rest) = script.strip_prefix('s') else { return false };
    let Some(mark) = rest.chars().next().filter(|c| c.is_ascii_punctuation() && *c != '\\') else { return false };
    // A mark behind a backslash is none. What is not certain is no such script.
    let parts = rest[mark.len_utf8()..].split(mark).collect::<Vec<_>>();
    parts.len() == 3 && !parts[..2].iter().any(|part| part.ends_with('\\')) && parts[2].chars().all(|c| c.is_ascii_digit() || matches!(c, 'g' | 'p' | 'I' | 'i'))
}

/// Commands of git that change nothing, whatever stands in them.
fn shows_git(rest: &[&str]) -> bool {
    let Some((verb, words)) = git_verb(rest) else { return false };
    if changes_git(verb, words) { return false; }
    // Settings of the call can name programs.
    if rest.iter().any(|word| *word == "-c" || word.starts_with("--config-env") || word.starts_with("--exec-path")) { return false; }
    if words.iter().any(|word| word.starts_with("-O") || verb == "grep" && word.starts_with('-') && !word.starts_with("--") && word.contains('O')
        || ["--output", "--open-files-in-pager", "--ext-diff", "--textconv"].iter().any(|name| cut_short(word, name))) { return false; }
    let options = |known: &[&str]| words.iter().all(|word| known.iter().any(|own| word == own || own.ends_with('=') && word.starts_with(own)));
    match verb {
        "status" | "log" | "diff" | "show" | "ls-files" | "ls-tree" | "rev-parse" | "rev-list" | "cat-file" | "blame" | "grep" | "describe" | "merge-base" | "shortlog" | "for-each-ref" | "check-ignore" | "name-rev" | "count-objects" => known::shows_in_git(verb, words, &[QUIET_LOG, STATS]),
        "tag" => words.is_empty() || matches!(words[0], "-l" | "--list" | "-n") || options(&["-l", "--list", "--sort=", "--format=", "--merged", "--no-merged", "--column", "-i"]),
        "branch" if words.first().is_some_and(|word| matches!(*word, "-l" | "--list" | "--merged" | "--no-merged" | "--contains" | "--no-contains")) => words[1..].iter().all(|word| !word.starts_with('-')),
        "branch" => options(&["-v", "-vv", "-a", "-r", "-l", "--list", "--all", "--remotes", "--show-current", "--sort=", "--format=", "--merged", "--no-merged", "--column", "--verbose", "--no-color"]),
        "remote" => matches!(words, [] | ["-v" | "--verbose"] | ["get-url", ..]),
        "stash" => matches!(words, ["list" | "show", ..]) && known::shows_in_git(verb, words, &[QUIET_LOG, STATS]),
        "worktree" => matches!(words, ["list", ..]),
        "config" => matches!(words, ["--get" | "--get-all" | "--list" | "-l" | "get" | "list", ..]),
        "reflog" => matches!(words, [] | ["show", ..]) && known::shows_in_git(verb, words, &[QUIET_LOG, STATS]),
        _ => false,
    }
}

/// Whether a program that looks after the system only shows how something is, here and not on another machine.
fn shows_system(name: &str, rest: &[&str]) -> bool {
    let verb = rest.iter().copied().find(|word| !word.starts_with('-')).unwrap_or_default();
    let has = |options: &[&str]| rest.iter().any(|word| options.contains(word));
    // Another machine.
    let away = |word: &&str| word.starts_with("-H") || word.starts_with("-M") || cut_short(word, "--host") || cut_short(word, "--machine");
    if matches!(name, "systemctl" | "loginctl" | "busctl" | "timedatectl" | "hostnamectl" | "localectl") && rest.iter().any(away) { return false; }
    match name {
        "hyprctl" => matches!(verb, "activewindow" | "activeworkspace" | "animations" | "binds" | "clients" | "configerrors" | "cursorpos" | "decorations" | "devices" | "getoption" | "globalshortcuts" | "instances" | "layers" | "layouts"
            | "monitors" | "rollinglog" | "splash" | "systeminfo" | "version" | "workspaces" | "workspacerules") && !has(&["--batch"]),
        "swaymsg" => has(&["-t"]) && rest.iter().any(|word| word.starts_with("get_")),
        "systemctl" => matches!(verb, "status" | "show" | "cat" | "is-active" | "is-enabled" | "is-failed" | "list-units" | "list-timers" | "list-unit-files" | "list-sockets" | "list-dependencies" | "list-jobs" | "is-system-running") || verb.is_empty(),
        "loginctl" => matches!(verb, "" | "list-sessions" | "show-session" | "session-status" | "show-user" | "user-status"),
        "pacman" | "yay" | "paru" => rest.iter().filter(|word| word.starts_with('-') && !word.starts_with("--")).all(|word| word.starts_with("-Q") || *word == "-T" || word.starts_with("-F") && !word.contains('y')
            || word.starts_with("-S") && word.len() > 2 && word[2..].chars().all(|letter| "silgq".contains(letter))) && rest.first().is_some_and(|word| word.starts_with('-') && word.len() > 1) && !rest.iter().any(|word| word.starts_with("--") && *word != "--color=never"),
        "apt" | "apt-get" | "dnf" | "flatpak" | "snap" => matches!(verb, "list" | "search" | "show" | "info"),
        "gsettings" => matches!(verb, "get" | "list-keys" | "list-schemas" | "list-recursively" | "range" | "describe"),
        "dconf" => matches!(verb, "read" | "list" | "dump"),
        "crontab" => rest == ["-l"],
        "timedatectl" | "hostnamectl" | "localectl" => matches!(verb, "" | "status" | "show") || verb.starts_with("list-"),
        "nmcli" => rest.is_empty() || matches!(verb, "general" | "device" | "connection") && !has(&["up", "down", "modify", "delete", "add", "connect", "disconnect", "edit", "-s", "--show-secrets", "reload", "import", "export", "wifi"]),
        "sysctl" => !rest.iter().any(|word| word.contains('=') || matches!(*word, "-w" | "-p" | "--write" | "--load" | "--system")),
        "busctl" => matches!(verb, "list" | "status" | "tree" | "introspect" | "get-property"),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// What a line starts
// ---------------------------------------------------------------------------

/// Programs that start another one of their words, or a text with commands.
const WRAPPERS: &[&str] = &[
    "bwrap", "strace", "ltrace", "script", "unshare", "dbus-run-session", "xvfb-run", "uwsm", "uwsm-app", "parallel", "chroot", "nsenter", "entr", "watchexec", "hyperfine", "flock", "taskset", "chrt", "systemd-run",
    "systemd-inhibit", "systemd-cat", "unbuffer", "mise", "direnv", "nix", "nix-shell", "firejail", "chronic", "setarch", "tmux", "screen", "zellij", "kitty", "foot", "alacritty", "ghostty", "wezterm", "konsole", "xterm",
    "gnome-terminal", "xdg-terminal-exec",
];
const MAX_DEPTH: usize = 4;

/// Whether a line starts one of these programs: as a command, behind one that starts another, or in a text that a shell of the line runs.
pub(super) fn starts(text: &str, programs: &[&str], place: &Place, outside: &Outside) -> bool { starts_at(text, programs, place, outside, 0) }

fn starts_at(text: &str, programs: &[&str], place: &Place, outside: &Outside, depth: usize) -> bool {
    let is = |word: &&str| programs.contains(&base(word));
    if depth > MAX_DEPTH { return false; }
    let line = |text: &str| starts_at(text, programs, place, outside, depth + 1);
    let text = without_documents(text);
    let parts = outside.parts(place, &text);
    // Where its commands end is not certain, as with a quote that never ends.
    if parts.broken && text.split(['\n', ';', '|', '&', '(', '`']).any(|part| begins(&part.split_whitespace().collect::<Vec<_>>()).first().is_some_and(is)) { return true; }
    let mut said = None;
    parts.commands.iter().enumerate().any(|(at, command)| {
        // `2>x sudo ls`
        let command = command.iter().enumerate().filter(|(n, _)| !parts.redirects.contains_key(&(at, *n))).map(|(_, word)| word).collect::<Vec<_>>();
        // `echo 'sudo ls' | sh`
        let words = command.iter().map(|word| word[0].as_str()).collect::<Vec<_>>();
        let before = std::mem::replace(&mut said, words.first().filter(|name| matches!(**name, "echo" | "printf")).map(|_| words[1..].join(" ").replace("\\n", "\n")));
        if words.first().is_some_and(|name| is_shell(name)) && words[1..].iter().all(|word| word.starts_with('-')) && before.is_some_and(|said| line(&said)) { return true; }
        (0..command.iter().map(|word| word.len()).max().unwrap_or(0)).any(|n| {
            let words = command.iter().map(|word| word[n.min(word.len() - 1)].as_str()).collect::<Vec<_>>();
            let own = |words: &[&str]| {
                let all = begins(words);
                let Some((first, rest)) = all.split_first() else { return false };
                // `stdbuf -o L sudo ls`: the value of an option that frag does not know stands where the command begins.
                let value = all.len() < words.len() && words[words.len() - all.len() - 1].starts_with('-');
                is(first) || value && rest.first().is_some_and(is) || first.contains(char::is_whitespace) && line(first)
            };
            let Some((first, rest)) = begins(&words).split_first() else { return false };
            own(&words) || match base(first) {
                "find" | "fd" => rest.iter().enumerate().any(|(at, word)| matches!(*word, "-exec" | "-execdir" | "-ok" | "-okdir" | "-x" | "-X" | "--exec" | "--exec-batch") && own(&rest[at + 1..])),
                name => WRAPPERS.contains(&name) && rest.iter().any(|word| is(word) || word.contains(char::is_whitespace) && line(word)),
            }
        })
    })
}

/// A line without the texts of its here-documents, but for those with commands: a shell reads it, or the line runs the file it goes to.
fn without_documents(text: &str) -> String {
    let (mut out, mut lines, mut read) = (String::new(), text.split_inclusive('\n'), 0);
    while let Some(line) = lines.next() {
        out.push_str(line);
        read += line.len();
        let Some((_, after)) = line.split_once("<<").filter(|(_, after)| !after.starts_with('<')) else { continue };
        let word = after.trim_start_matches('-').trim_start().split(|c: char| c.is_whitespace() || ";|&<>()".contains(c)).next().unwrap_or_default();
        let name = word.replace(['\'', '"', '\\'], "");
        if name.is_empty() { continue; }
        let (mut body, mut end) = (String::new(), None);
        for line in lines.by_ref() {
            read += line.len();
            if line.trim_end_matches('\n').trim_start_matches('\t') == name { end = Some(line); break; }
            body.push_str(line);
        }
        let split = |line: &str| line.split(|c: char| c.is_whitespace() || ";|&<>()".contains(c)).filter(|word| !word.is_empty()).map(|word| word.trim_matches(['\'', '"']).to_owned()).collect::<Vec<_>>();
        let files = split(line);
        let runs = |part: &str| {
            let words = split(part);
            let words = words.iter().map(String::as_str).collect::<Vec<_>>();
            begins(&words).split_first().is_some_and(|(first, rest)| {
                let named = |word: &str| files.iter().any(|file| base(file) == base(word));
                first.contains('/') && named(first) || (is_shell(first) || matches!(*first, "source" | ".")) && rest.iter().any(|word| named(word))
            })
        };
        let commands = files.iter().any(|word| is_shell(word)) || text[read..].split(['\n', ';', '|', '&']).any(runs) || word == name && (body.contains("$(") || body.contains('`'));
        if commands || end.is_none() { out.push_str(&body); }
        out.push_str(end.unwrap_or_default());
    }
    out
}
