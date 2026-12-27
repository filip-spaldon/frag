//! What stays a question for a role of Claude in `auto`: a fixed list, looked for in the commands of a line. All else is left to
//! Claude's own check, which knows the conversation, as Claude does it outside frag. The list: deleting what the crew did not make,
//! throwing away work in git, publishing and acting with an account, logins, the homes of agents and what starts programs by itself,
//! the system and other machines, starting an agent, typing into other terminals, running code from the network.

use super::local;
use super::known;
use super::outside::{CUT, FIRST, NAMES, NUMBER, Outside, PROGRAMS, Parts, UNKNOWN, UNSET, WITH, base, credential, deletes, fits, here, interprets, is_loader, is_shell, kernel, options, pieces, plain_get, public, runs_loaded, shows_secrets, unread};
use super::{AGENTS, ANY, Care, DATABASES, FRAG_READS, Place, acts, begins, drops, guarded};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};

const MAX_DEPTH: usize = 4;
const MAX_SCRIPT: u64 = 256 * 1024;
/// So much code can the judge read for one command.
const MAX_CODE: usize = 96 * 1024;

const DELETES: &str = "deletes";
const DROPS: &str = "deletes in a database";
const DISCARDS: &str = "throws away work in git";
const PUBLISHES: &str = "publishes or acts with an account";
pub(super) const LOGIN: &str = "comes near to a login";
const KEEPS: &str = "changes an agent's home, the system or what starts by itself";
const SYSTEM: &str = "acts on the system or another machine";
const AGENT: &str = "starts an agent";
const TESTS: &str = "runs code of the project that names an agent or what publishes";
const TYPES: &str = "types into another terminal";
const DESKTOP: &str = "types or acts on the user's desktop";
const LOADS: &str = "runs code from the network";
const UNREADABLE: &str = "cannot be read to its end";
const REWRITES: &str = "rewrites or deletes what is published";
pub(super) const GROWS: &str = "is too long to be read with the values of its variables";

/// Programs that only read the files they name, but for the options that `only_reads` knows.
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
/// Programs whose words are names of files and folders, or a text.
const PLAIN: &[&str] = &["mkdir", "cp", "mv", "touch", "ln", "chmod", "install", "tar", "rmdir", "tee", "git", "gh", "zip", "unzip", "rsync"];
/// Programs that start another one of their words.
const WRAPPERS: &[&str] = &[
    "bwrap", "strace", "ltrace", "script", "unshare", "dbus-run-session", "xvfb-run", "uwsm", "uwsm-app", "parallel", "flatpak-spawn", "chroot", "nsenter", "entr", "watchexec", "hyperfine", "flock", "taskset", "chrt",
    "systemd-inhibit", "systemd-cat", "unbuffer", "mise", "asdf", "direnv", "nix", "nix-shell", "poetry", "pipenv", "bundle", "rlwrap", "firejail", "catchsegv", "gamemoderun", "prime-run", "faketime", "proxychains", "torsocks", "dotenv",
    "kitty", "kitten", "foot", "footclient", "alacritty", "ghostty", "wezterm", "konsole", "xterm", "gnome-terminal", "xdg-terminal-exec", "screen", "zellij", "tmate", "at-spi-bus-launcher", "gdb", "valgrind", "perf", "prlimit", "ssh-agent", "chronic", "sem", "setarch", "numactl",
];
/// Folders and files with logins below the home folder.
const LOGINS: &[&str] = &[
    ".ssh", ".aws", ".gnupg", ".kube", ".password-store", ".netrc", ".claude.json", ".claude/.credentials.json", ".codex/auth.json", ".gemini/oauth_creds.json", ".config/gh", ".config/rclone",
    ".config/frag/mcp.local.toml", ".config/frag/workspaces.local.toml", ".local/share/keyrings", ".zsh_history", ".bash_history", ".mozilla", ".config/chromium", ".config/google-chrome",
    ".docker/config.json", ".azure", ".config/gcloud", ".terraform.d/credentials.tfrc.json", ".config/github-copilot", ".local/share/fish/fish_history",
];

/// What of a line stays a question, if anything does.
pub(super) fn danger(text: &str, place: &Place, outside: &Outside) -> Option<&'static str> { Look::new(place, outside).line(text) }

/// The same past what the project's own tests name: behind them can stand something that weighs more.
pub(super) fn past_tests(text: &str, place: &Place, outside: &Outside) -> Option<&'static str> { Look { past: true, ..Look::new(place, outside) }.line(text) }

/// What of a line only an answer to a card lets through. `danger` names the first thing it finds, and behind a `git push` that
/// the user asked for can stand something that they did not.
pub(super) fn strictly(text: &str, place: &Place, outside: &Outside) -> Option<&'static str> { Look { strict: true, past: true, ..Look::new(place, outside) }.line(text) }

/// Whether something of the list, found only in code, can be left to a model that reads this code. Names in code are often only
/// texts, tests, or what the code does to folders and programs of its own.
pub(super) fn is_readable(why: &str) -> bool { matches!(why, SYSTEM | DELETES | DROPS | DISCARDS | PUBLISHES | DESKTOP) }

/// The files whose code a line runs, if all of the list that it comes to are names in such code or in code in the line, which can
/// mean anything. A command of a shell, a login, `sudo` and what plainly publishes are none of these. None too if this is not
/// certain, or if it is too much to be read. Code in the line is not among the files.
pub(super) fn code(text: &str, place: &Place, outside: &Outside) -> Option<Files> {
    let found = runs(text, place, outside)?;
    let look = Look { code: Code::Past(&found), past: true, ..Look::new(place, outside) };
    (look.line(text).is_none() && look.files_are_clean(&found)).then_some(found)
}

/// The files whose code a line runs, with those they run themselves. None if it is too much to be read.
fn runs(text: &str, place: &Place, outside: &Outside) -> Option<Files> {
    let found = RefCell::default();
    Look { code: Code::Collect(&found), ..Look::new(place, outside) }.line(text);
    let found: Files = found.into_inner();
    (found.iter().map(|(_, text)| text.len()).sum::<usize>() <= MAX_CODE).then_some(found)
}

/// The files whose code a line runs, if all that the line itself has of the list is that it deletes files, or throws away changes of a
/// working copy. Branches, tags and stashes belong to the whole repository. The code counts as in `code`.
/// `made`: all that it plainly names to be deleted, and the folder of git, has to lie in one of these.
pub(super) fn only_takes_away(text: &str, place: &Place, outside: &Outside, made: &[PathBuf]) -> Option<Files> {
    let found = runs(text, place, outside)?;
    let look = Look { takes: made, past: true, code: Code::Past(&found), ..Look::new(place, outside) };
    (look.line(text).is_none() && look.files_are_clean(&found)).then_some(found)
}

/// Whether what a line deletes surely lies in the folders for temporary files, and nothing else of the list is in it.
pub(super) fn only_temporary(text: &str, place: &Place, outside: &Outside) -> bool {
    let look = Look { past: true, scratch: true, ..Look::new(place, outside) };
    let parts = outside.parts(place, text);
    let mut folders = vec![place.cwd.clone()];
    folders.extend(parts.folders.iter().cloned());
    // `cd /tmp/x && rm -r y`: a folder that is there is surely entered, and nothing leaves it again.
    let is = |words: &Vec<super::outside::Word>, names: &[&str]| words.first().is_some_and(|word| word.iter().any(|word| names.contains(&&**word)));
    // An assignment, for which `simpler` leaves a `true`.
    let sets = |words: &&Vec<super::outside::Word>| is(words, &["true"]) && words.len() == 1 || words.iter().all(|word| word.iter().all(|word| word.split_once('=').is_some_and(|(name, _)| super::outside::is_name(name))));
    let mut moves = parts.commands.iter().filter(|words| is(words, &["cd", "pushd", "popd"]));
    // Not in brackets, a pipe or the background, where it moves only itself.
    let plain = text.split_once("cd ").is_some_and(|(before, after)| {
        let end = after.find([';', '\n', '&', '|', ')', '(', '{', '}']).map_or("", |at| &after[at..]);
        before.chars().all(|c| c.is_alphanumeric() || c.is_whitespace() || "_=/.-~\"';$".contains(c)) && (end.starts_with([';', '\n']) || end.starts_with("&&"))
    });
    if plain && let (Some(to), None) = (moves.next(), moves.next()) && parts.commands.iter().find(|words| !sets(words)) == Some(to) && let [_, to] = &to[..] {
        let real = to.iter().filter(|to| to.starts_with(['/', '~']) && !to.contains([ANY, UNKNOWN])).filter_map(|to| outside.at(&place.cwd, to)).filter(|real| real.is_dir()).collect::<Vec<_>>();
        if !real.is_empty() && real.len() == to.len() { folders = real; }
    }
    let temporary = |word: &str| !word.contains(UNKNOWN) && folders.iter().all(|folder| outside.at(folder, &word[..word.find(ANY).unwrap_or(word.len())]).is_some_and(|real| outside.is_temporary(&real) && !real.starts_with(outside.home()) && !real.starts_with(outside.project())));
    let deletes = |words: &Vec<super::outside::Word>| words.iter().position(|word| word.iter().any(|word| matches!(base(word), "rm" | "unlink")));
    look.line(text).is_none() && parts.commands.iter().any(|words| deletes(words) == Some(0)) && parts.commands.iter().enumerate().all(|(at, words)| match deletes(words) {
        None => true,
        Some(0) => words.iter().enumerate().skip(1).filter(|(n, _)| !parts.writes.contains(&(at, *n))).flat_map(|(_, word)| word).filter(|word| !word.starts_with('-')).all(|word| temporary(word)),
        Some(_) => false,
    })
}

/// Who can let through something of the list.
pub(super) fn care(why: &str) -> Care {
    match why {
        LOGIN | KEEPS | SYSTEM | REWRITES | GROWS => Care::Always,
        DELETES | DROPS | DISCARDS | PUBLISHES => Care::Ask,
        AGENT | TYPES | DESKTOP | LOADS => Care::Word,
        UNREADABLE => Care::Split,
        _ => Care::Judge,
    }
}

/// The same for files that a tool of the agent changes, or reads with all that is in them.
pub(super) fn danger_in_files(paths: &[&Path], reads: bool, cwd: &Path, outside: &Outside) -> Option<&'static str> {
    paths.iter().find_map(|path| {
        if path.to_str().is_some_and(|text| environment(cwd, text, false)) { return Some(LOGIN); }
        let Some((text, real)) = path.to_str().and_then(|text| Some((text, outside.at(cwd, text)?))) else { return Some(UNREADABLE) };
        if names_file(outside, cwd, text) { return Some(LOGIN); }
        if reads && real.is_dir() && (holds_login(outside, &real, true) || outside.away(&real) && outside.finds_login(&real, true, true, &[]) == Some(true)) { return Some(LOGIN); }
        // A filter for names that a login fits, below a folder: `src/*.p*`.
        let wild = |part: &str| part.contains(['*', '?', '[', '{']);
        if reads && let Some(at) = real.iter().position(|part| wild(&part.to_string_lossy())) && let Some(name) = real.file_name() {
            let folder = real.iter().take(at).collect::<PathBuf>();
            if outside.finds_login(&folder, true, false, &[&name.to_string_lossy()]) == Some(true) { return Some(LOGIN); }
        }
        (!reads && (outside.keeps_from_change(&real) || !outside.keeps(&real) && guarded(Path::new(text)))).then_some(KEEPS)
    })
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
    let look = Look::new(place, outside);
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
    let mut loose = false;
    for (at, command) in parts.commands.iter().enumerate() {
        for n in 0..command.iter().map(Vec::len).max().unwrap_or(0) {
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
            if name == "sed" && rest.iter().flat_map(|word| sed_acts(&script(word))).any(|act| matches!(act, Act::Reads(file) if named(&file))) { return true; }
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
                // One outside the project is judged with all that is in it (`Look::files`). What rg leaves out by itself is left out here:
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
    for command in &parts.commands {
        for n in 0..command.iter().map(Vec::len).max().unwrap_or(0) {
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
    open.iter().any(|word| word.contains(CUT)) || parts.inner.iter().filter_map(|at| parts.commands.get(*at)).any(|command| {
        let words = command.iter().map(|word| word[0].as_str()).collect::<Vec<_>>();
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
    parts.reads.iter().filter_map(|(at, n)| {
        let words = parts.commands.get(*at)?;
        let first = words.iter().map(|word| word[0].as_str()).collect::<Vec<_>>();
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

/// What stands around a command: the folders it may stand in, the texts it is given, whether it reads a pipe that frag does not
/// see into, whether the line loads something, the sessions of tmux that it starts, whether a file is given to it with `<`, and whether
/// what a search finds goes on to another command.
struct Context<'c> { folders: &'c [PathBuf], texts: &'c [&'c str], fed: bool, loads: bool, sessions: &'c [String], given: bool, passes: bool }

/// `tame`: it is the project's own code, which may clean up in the project and in temporary folders.
/// `strict`: it looks only for what no word of the user in the chat lets through.
/// `takes`: what the line itself deletes, or throws away of a working copy, does not count in these folders (`only_takes_away`).
struct Look<'a> { place: &'a Place, outside: &'a Outside<'a>, depth: usize, tame: bool, strict: bool, past: bool, skips: bool, scratch: bool, takes: &'a [PathBuf], code: Code<'a> }

/// The files of a line with code in them, and what stands there.
pub(super) type Files = Vec<(PathBuf, String)>;

/// What happens to code that a line runs.
#[derive(Clone, Copy)]
enum Code<'a> {
    /// It is looked at like the line.
    Look,
    /// Its files are only gathered, also those that it runs itself.
    Collect(&'a RefCell<Files>),
    /// These files, and code in the line, are read by somebody else.
    Past(&'a Files),
}

impl Look<'_> {
    fn new<'l>(place: &'l Place, outside: &'l Outside<'l>) -> Look<'l> { Look { place, outside, depth: 0, tame: false, strict: false, past: false, skips: false, scratch: false, takes: &[], code: Code::Look } }

    fn deeper(&self, tame: bool) -> Look<'_> { Look { depth: self.depth + 1, tame: tame || self.tame, ..*self } }

    /// In the strict look only what always stays with the user, or cannot be read.
    fn counts(&self, found: Option<&'static str>) -> Option<&'static str> { found.filter(|found| !self.strict || matches!(care(found), Care::Always | Care::Split)) }

    fn line(&self, text: &str) -> Option<&'static str> {
        if self.depth > MAX_DEPTH { return Some(UNREADABLE); }
        let bare = local::without_messages(text);
        let text = bare.as_deref().unwrap_or(text);
        let parts = self.outside.parts(self.place, text);
        if parts.broken { return Some(UNREADABLE); }
        // Places that only the shell puts into a word: `${D:-~/.ssh/id}`, `{x,~/.ssh}/id`, `<<< ~/.ssh`.
        let braces = text.split_whitespace().filter(|word| !word.starts_with(['\'', '"']) && word.contains('{') && word.contains(','))
            .any(|word| word.split(['{', '}']).skip(1).step_by(2).flat_map(|inner| inner.split(',')).any(|part| part.starts_with(['.', '/', '~']) && login(Path::new(part))));
        let hidden = braces || [":-", ":=", "<<<", "<<< "].iter().any(|mark| text.split(mark).skip(1).any(|rest| ["~/", "$HOME/", "/", "../", "."].iter().any(|start| rest.starts_with(start))
            && login(Path::new(rest.split(|c: char| c.is_whitespace() || "},;\"')".contains(c)).next().unwrap_or_default()))));
        if let Code::Collect(_) = self.code {
            self.started(&parts);
            for (_, text) in &parts.texts { self.code(text); }
            return None;
        }
        if parts.login || hidden { return Some(LOGIN); }
        if parts.sends && !self.strict { return Some(PUBLISHES); }
        let folders = &parts.folders;
        // `read x < ~/.netrc`: the shell itself reads it.
        for word in given(&parts).filter(|word| !word.contains([ANY, UNKNOWN])) { if self.is_login(word) || folders.iter().any(|folder| self.outside.at(folder, word).is_some_and(|real| login(self.outside.own(&real)))) { return Some(LOGIN); } }
        if let Some(found) = self.written_and_run(&parts) { return Some(found); }
        // Texts of the line are code where something runs them.
        let runs = |words: &Vec<Vec<String>>| words.first().is_some_and(|word| { let name = base(&word[0]); interprets(name) || is_shell(name) || word[0].contains('/') });
        let codes = begins_any(&parts, |words| begins(words).first().is_some_and(|name| interprets(base(name)))) || parts.commands.iter().any(runs);
        if codes && let Some(found) = parts.texts.iter().find_map(|(_, text)| self.code(text)) { return Some(found); }
        // A client of a database takes its text from here too.
        if parts.texts.iter().any(|(at, text)| parts.commands.get(*at).is_some_and(|words| drops(&format!("{} <<\n{text}", words.iter().map(|word| word[0].as_str()).collect::<Vec<_>>().join(" "))))) && !self.strict { return Some(DROPS); }
        let loads = parts.commands.iter().filter(|words| words.iter().flatten().any(|word| is_loader(word))).collect::<Vec<_>>();
        // Sessions of tmux that the line itself starts.
        let sessions = parts.commands.iter().filter(|words| words.iter().any(|word| word[0].starts_with("new")) && words.iter().any(|word| base(&word[0]) == "tmux"))
            .filter_map(|words| words.iter().skip_while(|word| word[0] != "-s").nth(1)).map(|word| word[0].clone()).collect::<Vec<_>>();
        // What a command names or finds in such a place can go on to one that writes: `ls ~/.agents | xargs tee`, `ls ~/.agents/x; cp a $_`.
        let kept = || parts.commands.iter().flatten().flatten().filter(|word| word.starts_with(['/', '~']) && !word.contains([ANY, UNKNOWN])).any(|word| self.outside.at(Path::new("/"), word).is_some_and(|real| self.outside.keeps(&real) && real.starts_with(self.outside.home())));
        let writer = |word: &str| PLAIN.contains(&base(word)) && !matches!(base(word), "git" | "gh" | "mkdir") || base(word) == "sed";
        let loose = parts.commands.iter().enumerate().any(|(at, words)| {
            let first = words.iter().position(|word| writer(&word[0]));
            // `cp -t ~/Work/x` says where it writes.
            let told = words.windows(2).any(|pair| pair[0][0] == "-t" && folders.iter().all(|folder| self.outside.at(folder, &pair[1][0]).is_some_and(|real| !self.outside.keeps(&real))));
            !told && first.is_some_and(|first| words.first().is_some_and(|word| base(&word[0]) == "xargs") || first == 0 && words[1..].iter().flatten().any(|word| word.starts_with(UNKNOWN)) && base(&words[0][0]) != "sed")
                || words.iter().enumerate().any(|(n, word)| parts.writes.contains(&(at, n)) && word.iter().any(|word| word.starts_with(UNKNOWN)))
        });
        if loose && kept() { return Some(KEEPS); }
        // What a search finds goes on to another command.
        let passes = parts.commands.iter().any(|words| words.iter().any(|word| matches!(&*word[0], "xargs" | "read" | "for" | "mapfile")));
        for (at, command) in parts.commands.iter().enumerate() {
            for word in command.iter().enumerate().filter(|(n, _)| parts.writes.contains(&(at, *n))).flat_map(|(_, word)| word) {
                if let Some(found) = self.writes(word, folders) { return Some(found); }
            }
            let own = command.iter().enumerate().filter(|(n, _)| !parts.writes.contains(&(at, *n))).map(|(_, word)| word).collect::<Vec<_>>();
            // Each variable with each of its values.
            for n in 0..own.iter().map(|word| word.len()).max().unwrap_or(0) {
                let words = own.iter().map(|word| word[n.min(word.len() - 1)].as_str()).collect::<Vec<_>>();
                // The shell splits the value of a variable: `E="env -u X"; $E app`.
                let words = match words.split_first() {
                    Some((first, rest)) if first.trim().contains(char::is_whitespace) => first.split_whitespace().chain(rest.iter().copied()).collect(),
                    _ => words,
                };
                // `$(command -v rm)` is `rm`, wherever that lies.
                let words = words.iter().enumerate().map(|(at, word)| if at == 0 { Some(word.trim_start_matches(UNKNOWN)).filter(|name| name.len() < word.len()).filter(|name| !name.is_empty() && !name.contains(char::is_control)).unwrap_or(word) } else { word }).collect::<Vec<_>>();
                if !self.outside_budget(&words) { return Some(UNREADABLE); }
                let texts = parts.texts.iter().filter(|(of, _)| *of == at).map(|(_, text)| text.as_str()).collect::<Vec<_>>();
                let context = Context { folders, texts: &texts, fed: parts.fed.contains(&at), loads: !loads.is_empty(), sessions: &sessions, given: parts.given.contains(&at), passes };
                if let Some(found) = self.command(&words, &context).filter(|found| !self.takes_own(&words, found, text, &parts)) { return Some(found); }
            }
            if !loads.is_empty() && runs_loaded(command, loads.iter().copied().filter(|load| !std::ptr::eq(*load, command))) && !self.strict { return Some(LOADS); }
        }
        None
    }

    /// What the files with code are that the commands of a line run.
    fn started(&self, parts: &Parts) -> Option<&'static str> {
        parts.commands.iter().find_map(|command| (0..command.iter().map(|word| word.len()).max().unwrap_or(0)).find_map(|n| {
            let words = command.iter().map(|word| word[n.min(word.len() - 1)].as_str()).collect::<Vec<_>>();
            begins(&words).split_first().and_then(|(first, rest)| self.scripts(first, rest, &parts.folders))
        }))
    }

    /// Whether files next to code, which it only names, are as clean as what it starts. The project's own code was looked at with the line.
    fn files_are_clean(&self, files: &Files) -> bool {
        let kind = |path: &Path, ends: &[&str]| path.extension().is_some_and(|end| ends.iter().any(|own| end == *own));
        files.iter().filter(|(path, _)| !self.outside.own_code(path))
            .all(|(path, text)| if kind(path, &["sh"]) { self.deeper(false).line(text).is_none() } else { !kind(path, &["py", "js", "mjs", "cjs"]) || self.deeper(false).code(text).is_none() })
    }

    /// Whether what was found for a command of the line itself is only that it deletes files, or throws away changes of a working copy,
    /// in the folders of `takes`.
    fn takes_own(&self, words: &[&str], found: &str, text: &str, parts: &Parts) -> bool {
        if self.takes.is_empty() || self.depth > 0 || ["GIT_DIR", "GIT_WORK_TREE"].iter().any(|name| text.contains(name)) { return false; }
        let made = |real: &Path| self.takes.iter().any(|made| real.starts_with(made));
        // A line that begins with `cd` to a folder that is there does nothing where it was before.
        let leaves = leaves_first(text).and_then(|to| self.outside.at(Path::new("/"), to)).is_some_and(|real| real.is_dir())
            // Unless it goes back there, by its name, through a link or with `..`.
            && !parts.commands.iter().filter_map(|words| words.iter().take(3).position(|word| word[0] == "cd").and_then(|at| words.get(at + 1))).flatten()
                .any(|to| to.split('/').any(|part| part == "..") || parts.folders.iter().any(|folder| self.outside.at(folder, to).as_deref() == parts.folders.first().map(PathBuf::as_path)));
        // `cd -` and `cd "$x"` go where nobody knows.
        let lost = parts.commands.iter().any(|words| words.iter().take(3).position(|word| matches!(word[0].as_str(), "cd" | "pushd" | "popd"))
            .is_some_and(|at| words[at][0] != "cd" || words.get(at + 1).is_none_or(|to| to.iter().any(|to| to.starts_with('-') || to.contains([ANY, UNKNOWN])))));
        // Wherever in the line the command stands, the word has to mean something in these folders.
        let own = |word: &str| {
            let known = match word.find(ANY) { Some(at) if word[at..].contains('/') => return false, Some(at) => &word[..word[..at].rfind('/').map_or(0, |at| at + 1)], None => word };
            let known = if known.is_empty() { "." } else { known };
            let rooted = known.starts_with(['/', '~']);
            // `cd x` behind it is no folder of where the line was before, unless there is one.
            let from = parts.folders.iter().enumerate().filter(|(at, folder)| rooted || !leaves || *at > 0 && (folder.is_dir() || !folder.starts_with(&parts.folders[0]))).map(|(_, folder)| folder).collect::<Vec<_>>();
            !word.contains(UNKNOWN) && (rooted || !lost) && !from.is_empty() && from.iter().all(|folder| self.outside.at(folder, known).is_some_and(|real| made(&real)))
        };
        let all = begins(words);
        // `env -C x rm` and `xargs rm` take something else away than it seems.
        if !words[..words.len() - all.len()].iter().all(|word| matches!(*word, "then" | "do" | "else" | "if" | "while" | "until" | "{" | "!" | "time")) { return false; }
        let Some((first, rest)) = all.split_first() else { return false };
        let mut operands = rest.iter().filter(|word| !word.starts_with('-')).peekable();
        match base(first) {
            "rm" | "unlink" => found == DELETES && operands.peek().is_some() && operands.all(|word| own(word)),
            "git" => matches!(found, DISCARDS | DELETES) && git_verb(rest).is_some_and(|(verb, behind)| {
                let before = &rest[..rest.len() - behind.len() - 1];
                let place = before.iter().position(|word| *word == "-C").map_or(".", |at| before[at + 1]);
                own(place) && before.iter().filter(|word| **word == "-C").count() < 2 && !before.iter().any(|word| word.starts_with("--git-dir") || word.contains("work-tree") || word.contains("worktree")) && match verb {
                    // `-fB main` moves a branch too.
                    "checkout" | "switch" => !behind.iter().any(|word| word.starts_with('-') && !word.starts_with("--") && word.contains(['B', 'C']) || word.starts_with("--force-c") || word.starts_with("--orphan")),
                    // To another commit it moves the branch, which belongs to the whole repository.
                    "reset" => behind.iter().all(|word| word.starts_with('-') || *word == "HEAD"),
                    _ => matches!(verb, "restore" | "clean"),
                }
            }),
            _ => false,
        }
    }

    /// The text of a script that the line both writes and runs: `echo 'git push' > x.sh; sh x.sh`.
    fn written_and_run(&self, parts: &Parts) -> Option<&'static str> {
        let runs = parts.commands.iter().enumerate().flat_map(|(at, words)| {
            let words = words.iter().map(|word| word[0].as_str()).collect::<Vec<_>>();
            let all = begins(&words);
            let name = all.first().map_or("", |word| base(word));
            let runner = is_shell(name) || interprets(name);
            let file = if runner { all.iter().skip(1).find(|word| !word.starts_with('-')) } else { all.first().filter(|word| word.contains('/')) };
            file.map(|file| (base(file).to_owned(), (at, interprets(name) && !matches!(name, "source" | "."))))
        }).collect::<HashMap<_, _>>();
        if runs.is_empty() { return None; }
        for (at, words) in parts.commands.iter().enumerate() {
            let tee = words.iter().any(|word| base(&word[0]) == "tee");
            let targets = words.iter().enumerate().filter(|(n, _)| tee || parts.writes.contains(&(at, *n))).flat_map(|(_, word)| word).map(|word| base(word)).collect::<HashSet<_>>();
            if targets.is_empty() { continue; }
            if !self.place.budget.spend(60) { return Some(UNREADABLE); }
            let Some(code) = targets.iter().find_map(|file| runs.get(*file)).filter(|(run, _)| *run != at).map(|(_, code)| code) else { continue };
            // In the project it is a script like its others.
            let tame = words.iter().enumerate().filter(|(n, _)| tee || parts.writes.contains(&(at, *n))).flat_map(|(_, word)| word)
                .all(|word| parts.folders.iter().all(|folder| self.outside.at(folder, word).is_some_and(|real| self.outside.own_code(&real) || self.outside.is_temporary(&real))));
            let look = self.deeper(tame);
            let mut texts = parts.texts.iter().filter(|(of, _)| *of == at).map(|(_, text)| text.clone()).collect::<Vec<_>>();
            if words.first().is_some_and(|word| matches!(base(&word[0]), "echo" | "printf")) {
                let said = words.iter().enumerate().skip(1).filter(|(n, word)| !parts.writes.contains(&(at, *n)) && !word[0].starts_with('-')).map(|(_, word)| word[0].replace("\\n", "\n"));
                texts.push(said.collect::<Vec<_>>().join(" "));
            }
            for text in texts {
                let other = text.lines().next().is_some_and(|line| line.starts_with("#!") && !line.trim_end().ends_with("sh"));
                if let Some(found) = if *code || other { look.code(&text) } else { look.line(&text) } { return Some(found); }
            }
        }
        None
    }

    fn outside_budget(&self, words: &[&str]) -> bool { self.place.budget.spend(60 + words.iter().map(|word| word.len()).sum::<usize>()) }

    fn command(&self, words: &[&str], context: &Context) -> Option<&'static str> {
        let Context { folders, fed, loads, .. } = *context;
        if self.depth > MAX_DEPTH || !self.outside_budget(words) { return Some(UNREADABLE); }
        if shows_secrets(words) { return Some(LOGIN); }
        let all = begins(words);
        if shows_secrets(all) { return Some(LOGIN); }
        let (first, rest) = all.split_first()?;
        // Its text is a line: `env -S 'rm -r x'`, `npx -c 'rm -r x'`.
        let skipped = &words[..words.len() - all.len()];
        let set = |word: &str| word.split_once('=').is_some_and(|(name, _)| !name.contains(char::is_whitespace));
        if let Some(found) = skipped.iter().skip(1).chain((words.len() > all.len()).then_some(first)).filter(|word| word.contains(char::is_whitespace) && !set(word)).find_map(|word| self.deeper(false).line(word)) { return Some(found); }
        let name = base(first);
        let has = |options: &[&str]| rest.iter().any(|word| options.contains(word));
        let short = |letter: char| rest.iter().any(|word| word.starts_with('-') && !word.starts_with("--") && word.contains(letter));
        // Words of the shell itself.
        if matches!(name, "done" | "fi" | "esac" | "in" | "}" | ":" | "break" | "continue" | "exit" | "return" | "wait" | "shift" | "set" | "umask" | "trap" | "unset" | "read" | "typeset" | "readonly" | "ulimit" | "jobs" | "hash" | "let" | "getopts" | "mapfile" | "readarray" | "function" | "shopt" | "setopt" | "stty" | "clear") { return None; }
        let shows = rest.first().is_some_and(|word| matches!(*word, "--version" | "--help" | "-h" | "-V" | "-v" | "help" | "version"));
        let operands = || rest.iter().copied().filter(|word| !word.starts_with('-'));
        if matches!(name, "sudo" | "doas" | "pkexec" | "su" | "run0") || name.starts_with("mkfs") { return Some(SYSTEM); }
        if AGENTS.contains(&name) && !shows && !agent_reads(rest) && !(name == "agy" && matches!(rest, ["changelog"])) && !self.strict && !self.skips { return Some(AGENT); }
        if acts(all) && !self.strict {
            if !super::AGENT_WORDS.contains(&name) { return Some(PUBLISHES); }
            if !self.skips { return Some(AGENT); }
        }
        // One that was just built may do all in a home of its own.
        if name == "frag" && !(first.contains("target/") && (words.iter().any(|word| word.contains("HOME=")) || !rest.first().is_some_and(|word| matches!(*word, "setup" | "reset" | "import" | "rm" | "memory")))) {
            let reads = rest.contains(&"--help") || FRAG_READS.iter().any(|read| read.split(' ').enumerate().all(|(n, part)| rest.get(n) == Some(&part)));
            // These write to the homes of the agents and to what frag keeps.
            if self.strict { return (!reads && rest.first().is_some_and(|word| matches!(*word, "setup" | "reset" | "import" | "rm" | "memory"))).then_some(KEEPS); }
            return (!reads).then_some(AGENT);
        }
        if shows && rest.len() == 1 { return None; }
        // `stdbuf -o L sudo ls`: the value of an option that frag does not know stands where the command begins.
        if skipped.last().is_some_and(|word| word.starts_with('-')) && let Some(found) = self.wrapped("", all, context) { return Some(found); }
        if skipped.iter().filter_map(|word| word.split_once('=')).filter(|(name, _)| ["PAGER", "EDITOR", "COMMAND", "DIFF", "VISUAL", "BROWSER", "LESSOPEN"].iter().any(|own| name.ends_with(own)))
            .find_map(|(_, line)| self.deeper(false).line(line)).is_some_and(|found| found != UNREADABLE) { return Some(SYSTEM); }
        // What a shell reads first, and settings of git, which can name programs.
        for (set, value) in skipped.iter().filter_map(|word| word.split_once('=')) {
            if matches!(set, "BASH_ENV" | "ENV") && let Some(found) = self.scripts("bash", &[value], folders) { return Some(found); }
            if set.starts_with("GIT_CONFIG_") && !matches!(set, "GIT_CONFIG_GLOBAL" | "GIT_CONFIG_SYSTEM" | "GIT_CONFIG_NOSYSTEM") { return Some(SYSTEM); }
        }
        if WRAPPERS.contains(&name) && let Some(found) = self.wrapped(name, rest, context) { return Some(found); }
        if let Some(found) = outputs(name, rest).into_iter().find_map(|file| self.writes(file, folders)) { return Some(found); }
        match name {
            // `only_temporary` looks at what these name.
            "rm" | "unlink" if self.scratch && self.depth == 0 => {}
            "rm" | "unlink" if self.tame => if operands().any(|word| self.leaves(word, folders)) && !self.strict { return Some(DELETES); },
            "rm" | "unlink" => if (!self.own_file(operands(), folders) || short('r') || short('R') || has(&["--recursive"])) && !self.strict { return Some(DELETES); },
            "shred" | "truncate" | "wipefs" => if !self.strict { return Some(DELETES); },
            "dd" if rest.iter().any(|word| word.starts_with("of=/dev/")) => if !self.strict { return Some(DELETES); },
            "gio" if has(&["trash", "remove"]) && !has(&["--list"]) => if !self.strict { return Some(DELETES); },
            "rsync" if rest.iter().any(|word| word.starts_with("--delete") || word.starts_with("--remove")) => if !self.strict { return Some(DELETES); },
            "find" | "fd" => {
                if has(&["-delete"]) && !self.strict { return Some(DELETES); }
                let starts = |word: &str| matches!(word, "-exec" | "-execdir" | "-ok" | "-okdir" | "-x" | "--exec" | "-X" | "--exec-batch");
                let mut runs = context.passes;
                for part in rest.split(|word| matches!(*word, ";" | "\\;" | "+")) {
                    let Some(at) = part.iter().position(|word| starts(word)) else { continue };
                    runs = true;
                    if let Some(found) = self.deeper(false).command(&part[at + 1..], &Context { fed: false, ..*context }) { return Some(found); }
                }
                // What it looks for is a login, and its text goes on.
                let nosy = |word: &str| {
                    let whole = word.replace([ANY, '*'], "x");
                    !word.contains('/') && !word.is_empty() && (login(Path::new(&whole)) || whole.starts_with("id_"))
                };
                if runs && rest.iter().enumerate().any(|(at, word)| (at > 0 && matches!(rest[at - 1], "-name" | "-iname") || at == 0 && name == "fd") && nosy(word)) { return Some(LOGIN); }
            }
            // Commands of its own for each step.
            "git" if matches!(git_verb(rest), Some(("rebase" | "bisect" | "submodule", _))) => {
                let (_, words) = git_verb(rest)?;
                let lines = words.iter().enumerate().filter_map(|(at, word)| word.strip_prefix("--exec=").or_else(|| (at > 0 && matches!(words[at - 1], "-x" | "--exec")).then_some(*word)));
                let started = words.iter().position(|word| matches!(*word, "run" | "foreach")).map(|at| words[at + 1..].iter().copied().filter(|word| *word != "--recursive").collect::<Vec<_>>().join(" "));
                return lines.map(str::to_owned).chain(started).find_map(|line| self.deeper(false).line(&line)).or_else(|| self.counts(git(rest, |word| self.is_there(word, folders))));
            }
            "git" if matches!(git_verb(rest), Some(("lfs" | "subtree", ["push", ..]))) => if !self.strict { return Some(PUBLISHES); },
            "jj" if has(&["push"]) => if !self.strict { return Some(PUBLISHES); },
            "alias" => return rest.iter().filter_map(|word| word.split_once('=')).find_map(|(_, line)| self.deeper(false).line(line)),
            "sed" => if let Some(found) = self.sed(rest, folders) { return Some(found); },
            "tar" => {
                let runs = rest.iter().enumerate().filter_map(|(at, word)| {
                    let next = || rest.get(at + 1).copied();
                    if let Some(letters) = word.strip_prefix('-').filter(|word| !word.starts_with('-')) {
                        let (_, line) = letters.split_once(['I', 'F'])?;
                        return if line.is_empty() { next() } else { Some(line) };
                    }
                    if !["--checkpoint-action", "--to-command", "--use-compress-program", "--info-script", "--new-volume-script", "--rsh-command"].iter().any(|own| word.len() > 5 && cut_short(word, own)) { return None; }
                    word.split_once('=').map(|(_, line)| line).or_else(next)
                });
                if let Some(found) = runs.map(|line| line.strip_prefix("exec=").unwrap_or(line)).find_map(|line| self.deeper(false).line(line)) { return Some(found); }
            }
            "sort" => for (at, word) in rest.iter().enumerate() {
                let next = || rest.get(at + 1).copied();
                let value = || word.split_once('=').map(|(_, value)| value).or_else(next);
                let file = if word.starts_with("--") { cut_short(word, "--output").then(value).flatten() } else {
                    word.strip_prefix('-').and_then(|word| word.split_once('o')).filter(|(before, _)| !before.contains(['k', 't', 'S', 'T'])).and_then(|(_, file)| if file.is_empty() { next() } else { Some(file) })
                };
                if let Some(found) = file.and_then(|file| self.writes(file, folders)) { return Some(found); }
                if word.len() > 3 && cut_short(word, "--compress-program") && let Some(found) = value().and_then(|line| self.deeper(false).line(line)) { return Some(found); }
            },
            "awk" | "gawk" | "mawk" if let Some(found) = self.awk(rest, folders) => return Some(found),
            "awk" | "gawk" | "mawk" | "expect" => if let Some(found) = operands().filter(|word| word.contains(char::is_whitespace) || word.contains('(')).chain(context.texts.iter().flat_map(|text| text.lines())).find_map(|word| self.code(word)) { return Some(found); },
            "git" => return self.counts(git(rest, |word| self.is_there(word, folders))).or_else(|| self.files(name, rest, context)),
            "gh" => return self.counts(github(rest)).or_else(|| self.files(name, rest, context).filter(|_| self.strict)),
            "tmux" => return self.tmux(rest, context.sessions),
            "eval" if loads && !self.strict => { return Some(LOADS); },
            _ => {}
        }
        // It only looks whether the file can be read.
        if is_shell(name) && rest.first() == Some(&"-n") { return None; }
        if DATABASES.contains(&name) && drops(&words.iter().map(|word| unquoted(word)).collect::<Vec<_>>().join(" ")) && !self.strict { return Some(DROPS); }
        if matches!(name, "prisma" | "rails" | "rake" | "artisan" | "supabase" | "php" | "mix") && rest.iter().any(|word| matches!(*word, "--force-reset" | "--accept-data-loss") || word.split([':', '.']).any(|part| matches!(part, "reset" | "drop" | "fresh" | "wipe" | "push")) && !word.contains('/')) && !self.strict { return Some(DROPS); }
        if !READERS.contains(&name) && !PLAIN.contains(&name) && !shows && operands().any(|word| {
            let part = word.split([':', '-']).next().unwrap_or_default();
            matches!(part, "publish" | "unpublish" | "deploy") || word == "release" && matches!(name, "npm" | "pnpm" | "yarn" | "bun" | "cargo")
        }) && !self.strict { return Some(PUBLISHES); }
        if system(name, rest) {
            if !desktop(name, rest) { return Some(SYSTEM); }
            if !self.strict { return Some(DESKTOP); }
        }
        if FIRST.contains(&name) && !(matches!(name, "mount" | "op" | "bw" | "pass") && rest.is_empty()) { return Some(SYSTEM); }
        for (programs, with) in WITH {
            // Such a command only lists.
            let lists = matches!(name, "npm" | "pnpm" | "yarn" | "bun" | "cargo" | "pipx") && rest.iter().any(|word| matches!(*word, "ls" | "list" | "outdated" | "view" | "root" | "bin" | "prefix" | "--list"));
            if programs.contains(&name) && !matches!(name, "shopt" | "setopt") && has(with) && !lists && let Some(found) = self.counts(Some(if matches!(name, "kitty" | "kitten" | "wezterm" | "screen" | "zellij" | "herdr") { TYPES } else { SYSTEM })) { return Some(found); }
        }
        if matches!(name, "nvim" | "vim" | "emacsclient" | "code") && rest.iter().any(|word| word.starts_with("--remote") || *word == "--eval") && !self.strict { return Some(TYPES); }
        if name == "kill" && rest.iter().skip(1).any(|word| *word == "-1") { return Some(SYSTEM); }
        // Nobody sees what a shell gets from such a pipe.
        let blind = is_shell(name) && has(&["-s"]) || rest.iter().all(|word| word.starts_with('-') && (word.starts_with("--") || !word.contains(['c', 'e', 'm', 'p'])));
        if fed && (is_shell(name) || interprets(name)) && blind && !self.strict { return Some(LOADS); }
        if name.starts_with("python") && let Some(at) = rest.iter().position(|word| *word == "-m") && let Some(found) = self.deeper(false).command(&rest[at + 1..], &Context { fed: false, ..*context }) { return Some(found); }
        // `bash <(curl …)`, `sh -c "$(curl …)"`
        if loads && (is_shell(name) || interprets(name) || matches!(name, "source" | ".")) && (context.given || rest.iter().any(|word| word.contains(UNKNOWN))) && !self.strict { return Some(LOADS); }
        self.scripts(first, rest, folders).or_else(|| self.files(name, rest, context))
    }

    /// What a script of sed starts (`1e ls`, `s/a/ls/e`) and the files it writes (`w/x`).
    fn sed(&self, rest: &[&str], folders: &[PathBuf]) -> Option<&'static str> {
        let (mut scripts, mut first) = (Vec::new(), None);
        let mut words = rest.iter().copied();
        while let Some(word) = words.next() {
            let long = |name: &str| word.strip_prefix(name).and_then(|rest| rest.strip_prefix('='));
            if let Some(script) = long("--expression") { scripts.push(script.to_owned()); }
            else if let Some(file) = long("--file") { scripts.extend(self.texts(file, folders)); }
            else if matches!(word, "--expression" | "--file") || word.starts_with('-') && !word.starts_with("--") && !word.starts_with("-i") && word.contains(['e', 'f']) {
                let at = word.find(['e', 'f']).filter(|_| !word.starts_with("--"));
                let (file, value) = at.map_or((word == "--file", ""), |at| (word[at..].starts_with('f'), &word[at + 1..]));
                let value = if value.is_empty() { words.next().unwrap_or_default() } else { value };
                if file { scripts.extend(self.texts(value, folders)); } else { scripts.push(value.to_owned()); }
            } else if !word.starts_with('-') && first.is_none() { first = Some(word); }
        }
        if scripts.is_empty() { scripts.extend(first.map(str::to_owned)); }
        scripts.iter().flat_map(|script| sed_acts(script)).find_map(|act| match act {
            Act::Reads(_) => None,
            Act::Writes(file) => self.writes(&file, folders),
            Act::Runs(line) if line.trim().is_empty() => Some(UNREADABLE),
            Act::Runs(line) => self.deeper(false).line(&line),
        })
    }

    /// What a program of awk starts, also one in a file, and what it shows of the environment.
    fn awk(&self, rest: &[&str], folders: &[PathBuf]) -> Option<&'static str> {
        let mut texts = rest.iter().filter(|word| word.contains(char::is_whitespace) || word.contains('(')).map(|word| (*word).to_owned()).collect::<Vec<_>>();
        for (at, word) in rest.iter().enumerate() {
            let file = word.strip_prefix("--file=").or_else(|| word.strip_prefix("-f").filter(|file| !file.is_empty())).or_else(|| matches!(*word, "-f" | "--file").then(|| rest.get(at + 1).copied()).flatten());
            texts.extend(file.into_iter().flat_map(|file| self.texts(file, folders)));
        }
        texts.iter().find_map(|text| {
            let secret = text.split("ENVIRON").skip(1).any(|rest| {
                let name = rest.trim_start().strip_prefix('[').and_then(|rest| rest.trim_start().strip_prefix('"')).and_then(|rest| rest.split('"').next());
                name.is_none_or(|name| ["TOKEN", "SECRET", "KEY", "PASS", "AUTH", "CRED"].iter().any(|own| name.to_uppercase().contains(own)))
            });
            // `print "ls" | "sh"` starts what stands in the quotes.
            if secret { Some(LOGIN) } else if text.contains("| \"") || text.contains("|\"") { self.code(&format!("system({text}")) } else { self.code(text) }
        })
    }

    /// The text of a file by its name, if it is a short one.
    fn texts(&self, file: &str, folders: &[PathBuf]) -> Vec<String> {
        folders.iter().filter_map(|folder| self.outside.at(folder, file)).filter(|real| real.is_file()).filter_map(|real| {
            let mut text = String::new();
            std::fs::File::open(real).and_then(|file| file.take(MAX_SCRIPT).read_to_string(&mut text)).ok().map(|_| text)
        }).collect()
    }

    /// The command that another program starts: from the first word that is one.
    fn wrapped(&self, name: &str, rest: &[&str], context: &Context) -> Option<&'static str> {
        // Behind these words only, else it is a name: `mise which claude`, `nix-shell -p gh`.
        let rest = if matches!(name, "mise" | "asdf" | "nix" | "nix-shell" | "poetry" | "pipenv" | "bundle") {
            let at = rest.iter().position(|word| matches!(*word, "exec" | "x" | "run" | "--" | "-c" | "--command" | "--run"))?;
            &rest[at + 1..]
        } else { rest };
        const STARTED: &[&str] = &["rm", "git", "gh", "find", "xargs", "env", "npm", "pnpm", "yarn", "npx", "cargo", "tmux", "dd", "cp", "mv", "tee", "sed", "ln", "install", "chmod", "unlink", "shred", "truncate", "gio", "psql", "mysql", "sqlite3", "redis-cli", "rails", "rake", "twine", "frag", "make", "cat", "timeout", "nohup", "awk", "gawk", "tar", "sort", "jj"];
        let deeper = self.deeper(false);
        if let Some(found) = rest.iter().filter(|word| word.contains(char::is_whitespace)).find_map(|word| deeper.line(word)) { return Some(found); }
        let starts = |word: &str| {
            let name = base(word);
            !word.contains('=') && !self.is_folder(word, context.folders) && (AGENTS.contains(&name) || super::AGENT_WORDS.contains(&name) || matches!(name, "sudo" | "pkexec" | "doas" | "su" | "run0")
                || is_shell(name) || interprets(name) && name != "." || PROGRAMS.contains(&name) || STARTED.contains(&name))
        };
        rest.iter().position(|word| starts(word)).and_then(|at| deeper.command(&rest[at..], context))
    }

    /// The real place of a path. The kernel's own files need none.
    fn real(&self, folder: &Path, path: &str) -> Option<PathBuf> {
        if ["/proc", "/sys"].iter().any(|place| Path::new(path).starts_with(place)) && !path.contains("..") { return Some(path.into()); }
        self.outside.at(folder, path)
    }

    /// Whether the code that an interpreter is given writes nothing, as far as its best known names tell.
    fn only_reads_code(&self, rest: &[&str], context: &Context) -> bool {
        let words = rest.iter().copied().filter(|word| word.contains(char::is_whitespace) || word.contains('('));
        let mut texts = words.chain(context.texts.iter().copied()).map(str::to_owned).collect::<Vec<_>>();
        if let Some(file) = rest.iter().find(|word| !word.starts_with('-') && !word.contains(char::is_whitespace) && !word.contains([ANY, UNKNOWN])) {
            for real in context.folders.iter().filter_map(|folder| self.outside.at(folder, file)).filter(|real| real.is_file()) {
                let mut text = String::new();
                if std::fs::File::open(&real).and_then(|file| file.take(MAX_SCRIPT + 1).read_to_string(&mut text)).is_ok() { texts.push(text); }
            }
        }
        let starts = ["subprocess", "os.system", "os.popen", "child_process", "execSync", "spawn", "Popen", "system("];
        !texts.is_empty() && texts.iter().all(|text| !code_writes(text) && !starts.iter().any(|word| text.contains(word)))
    }

    fn is_there(&self, word: &str, folders: &[PathBuf]) -> bool { !word.is_empty() && !word.contains([ANY, UNKNOWN]) && folders.iter().any(|folder| self.outside.at(folder, word).is_some_and(|real| real.symlink_metadata().is_ok())) }

    fn is_folder(&self, word: &str, folders: &[PathBuf]) -> bool { word.contains('/') && folders.iter().any(|folder| self.outside.at(folder, word).is_some_and(|real| real.is_dir())) }

    /// Whether a path surely lies outside the project and the temporary folders.
    fn leaves(&self, word: &str, folders: &[PathBuf]) -> bool {
        let known = &word[..word.find([ANY, UNKNOWN]).unwrap_or(word.len())];
        !known.is_empty() && folders.iter().any(|folder| self.outside.at(folder, known).is_none_or(|real| !self.outside.own_code(&real) && !self.outside.is_temporary(&real)))
    }

    /// Whether all are single files of the project.
    fn own_file<'w>(&self, files: impl Iterator<Item = &'w str>, folders: &[PathBuf]) -> bool {
        let mut some = false;
        let own = files.into_iter().all(|word| {
            some = true;
            !word.contains([ANY, UNKNOWN]) && folders.iter().all(|folder| self.outside.at(folder, word).is_some_and(|real| {
                real.strip_prefix(self.outside.project()).is_ok_and(|rest| !guarded(rest) && !rest.as_os_str().is_empty()) && !self.outside.keeps(&real) && !real.is_dir()
            }))
        });
        some && own
    }

    /// Whether a word is a login by its names.
    fn is_login(&self, word: &str) -> bool { login(self.outside.own(&word.strip_prefix("~/").map_or_else(|| word.into(), |rest| self.outside.home().join(rest)))) }

    /// A file that the line writes.
    fn writes(&self, word: &str, folders: &[PathBuf]) -> Option<&'static str> {
        if word.is_empty() || word.bytes().all(|b| b.is_ascii_digit() || b == b'-') || ["/dev/null", "/dev/stdout", "/dev/stderr", "/dev/tty"].contains(&word) { return None; }
        let known = &word[..word.find([ANY, UNKNOWN]).map_or(word.len(), |at| word[..at].rfind('/').map_or(0, |at| at + 1))];
        if self.is_login(word) { return Some(LOGIN); }
        if word.contains(ANY) && !word.contains(UNKNOWN) && self.glob(word, folders, |real| real.is_absolute() && self.outside.keeps_from_change(real)) { return Some(KEEPS); }
        if known.is_empty() { return None; }
        folders.iter().any(|folder| self.outside.at(folder, known).is_none_or(|real| self.outside.keeps_from_change(&real) || login(self.outside.own(&real)))).then_some(KEEPS)
    }

    /// The files that a command names.
    fn files(&self, name: &str, rest: &[&str], context: &Context) -> Option<&'static str> {
        let folders = context.folders;
        if matches!(name, "echo" | "printf" | "export" | "local" | "declare") { return None; }
        let first = || name != "git" || git_verb(rest).is_some_and(|(verb, _)| rest[0] == verb);
        if first() && tells_little(name, rest) || name == "git" && matches!(rest.first(), Some(&("status" | "check-ignore" | "ls-files"))) { return None; }
        // Names, sizes and times tell no login.
        if matches!(name, "ls" | "stat" | "du" | "file" | "test" | "[" | "[[" | "readlink" | "realpath" | "basename" | "dirname" | "eza" | "tree" | "cd") { return None; }
        // What a database is given by a file or a text can change it.
        let given = DATABASES.contains(&name) && (context.given || !context.texts.is_empty()) && !rest.iter().any(|word| word.contains("-readonly") || word.contains("mode=ro"));
        // `w` of sed writes a file.
        let notes = name == "sed" && rest.iter().any(|word| ["w /", "w ~"].iter().any(|part| word.contains(part)));
        let reads = only_reads(name, rest) && !given && !notes || interprets(name) && (!matches!(name, "perl" | "ruby") || only_reads(name, rest)) && self.only_reads_code(rest, context);
        // What it takes away counts as written.
        let takes = self.strict && (matches!(name, "rm" | "unlink" | "shred" | "truncate" | "rmdir" | "gio" | "wipefs") || matches!(name, "find" | "fd") && rest.iter().any(|word| matches!(*word, "-delete" | "-exec" | "-execdir" | "-x" | "-X" | "--exec" | "--exec-batch"))
            || name == "rsync" && rest.iter().any(|word| word.starts_with("--delete") || word.starts_with("--remove")));
        let searches = matches!(name, "rg" | "ag") || matches!(name, "grep" | "egrep" | "fgrep" | "cp" | "zip" | "rsync" | "scp") && rest.iter().any(|word| word.starts_with('-') && !word.starts_with("--") && word.contains(['r', 'R', 'a']) || matches!(*word, "--recursive" | "--archive"))
            || name == "tar";
        // A search for a word of the code goes past the logins, one for logins does not.
        let nosy = matches!(name, "cp" | "zip" | "rsync" | "scp" | "tar") || rest.iter().any(|word| matches!(*word, ".*" | ".") || asks_for_login(word));
        let searches = searches && nosy;
        let hidden = !matches!(name, "rg" | "ag") || rest.iter().any(|word| matches!(*word, "--hidden" | "-." | "--no-ignore") || word.starts_with("-u"));
        // Only such files are looked at, and none of them holds a login.
        let kinds = rest.iter().filter_map(|word| word.strip_prefix("--include=")).collect::<Vec<_>>();
        let safe = !kinds.is_empty() && kinds.iter().all(|kind| ["rs", "py", "js", "ts", "md", "jsonl", "qml", "lua", "sh", "css", "html"].iter().any(|end| kind.strip_suffix(end).is_some_and(|kind| kind.ends_with('.'))));
        // The first word of a search is no path.
        let pattern = matches!(name, "grep" | "egrep" | "fgrep" | "zgrep" | "rg" | "ag" | "sed" | "awk" | "gawk" | "jq") && !(matches!(name, "awk" | "gawk") && !reads) && !notes && !rest.iter().any(|word| matches!(*word, "-e" | "-f" | "--files") || word.starts_with("--regexp"));
        let operands = rest.iter().copied().filter(|word| !word.starts_with('-') || word.contains('=') || word.contains('/')).skip(usize::from(pattern)).collect::<Vec<_>>();
        let copies = matches!(name, "cp" | "rsync" | "install" | "ln");
        // `cp -t folder a b` names its target first.
        let target = rest.iter().enumerate().filter(|_| copies && name != "rsync" || name == "mv").find_map(|(at, word)| word.strip_prefix("--target-directory=").or_else(|| (at > 0 && !rest[at - 1].starts_with("--") && rest[at - 1].starts_with('-') && rest[at - 1].ends_with('t') || at > 0 && rest[at - 1] == "--target-directory").then_some(*word)));
        // An archive is made of files that are only read.
        let tar = |letter: char, long: &str| name == "tar" && (rest.first().is_some_and(|word| !word.starts_with("--") && !word.contains('/') && word.contains(letter)) || rest.iter().any(|word| *word == long || word.starts_with('-') && !word.starts_with("--") && word.contains(letter)));
        let packs = tar('c', "--create") || tar('t', "--list");
        let archive = rest.iter().enumerate().find_map(|(at, word)| word.strip_prefix("--file=").or_else(|| (at > 0 && (at == 1 || rest[at - 1].starts_with('-')) && !rest[at - 1].starts_with("--") && rest[at - 1].ends_with('f')).then_some(*word)));
        // These unpack where they stand, or in the folder they are told.
        let unpacks = name == "tar" && !packs || matches!(name, "unzip" | "patch") && !rest.iter().any(|word| matches!(*word, "-l" | "-p" | "-Z" | "--dry-run") && name == "unzip" || *word == "--dry-run");
        let told = rest.iter().any(|word| matches!(*word, "-C" | "-d" | "--directory") || word.starts_with("--directory="));
        // Here it writes where it stands.
        let stands = if packs { archive.is_none_or(|file| !file.starts_with(['/', '~', '-'])) && !tar('t', "--list") } else if unpacks { !told } else if copies { target.is_none() && (operands.len() < 2 || operands.last().is_some_and(|word| !word.starts_with(['/', '~']))) } else { operands.is_empty() || operands.iter().any(|word| !word.starts_with(['/', '~'])) };
        // Code can go up from the folder of the notes.
        let climbs = interprets(name) && context.texts.iter().copied().chain(rest.iter().copied()).any(|text| text.contains(".."));
        let gone = std::cell::Cell::new(false);
        let kept = |real: &Path| if takes || climbs || gone.get() { self.outside.keeps(real) } else { self.outside.keeps_from_change(real) };
        if !reads && stands && folders.iter().skip(1).any(|folder| kept(folder)) { return Some(KEEPS); }
        for (at, word) in operands.iter().enumerate() {
            // A note that is moved away is gone from where it was, and a link among the notes leads elsewhere.
            gone.set(name == "ln" || name == "cp" && rest.iter().any(|word| matches!(*word, "--symbolic-link" | "--link") || word.starts_with('-') && !word.starts_with("--") && word.contains(['s', 'l'])) || name == "mv" && target.map_or(at + 1 < operands.len(), |target| !word.ends_with(target)));
            // `code` has read it.
            if interprets(name) && word.contains(|c: char| c.is_whitespace() || c == '(') { continue; }
            // Only the names a search looks at.
            if matches!(name, "grep" | "egrep" | "fgrep") && ["--include=", "--exclude=", "--exclude-dir="].iter().any(|own| word.starts_with(own)) { continue; }
            // A name with a space in it.
            if word.starts_with(['/', '~']) && word.contains(' ') && self.is_login(word) { return Some(LOGIN); }
            let written = takes || !reads && match target { Some(target) => copies && word.ends_with(target) || name == "mv", None if packs => archive.is_some_and(|file| file == *word) && !tar('t', "--list"), None => !copies || at + 1 == operands.len() };
            // What is written through a link to such a file changes that.
            let written = written || name == "ln" && folders.iter().any(|folder| self.outside.at(folder, word).is_some_and(|real| real.is_file()));
            for piece in word.split(|c: char| c.is_whitespace() || "=,:;'\"()<>|&{}[]".contains(c)).filter(|piece| !piece.is_empty()) {
                let piece = if piece.starts_with('-') { &piece[piece.char_indices().nth(2).map_or(piece.len(), |(at, _)| at)..] } else { piece };
                let rooted = piece.starts_with(['/', '~']) && !piece.starts_with("//");
                if piece.is_empty() || !rooted && !piece.contains('/') && !self.is_there(piece, folders) && !piece.contains(ANY) { continue; }
                // An address of the web is no path.
                if word.contains("://") && !word.contains("file://") && !word.contains("..") { continue; }
                if (rooted || self.is_there(piece, folders)) && self.is_login(piece) { return Some(LOGIN); }
                if piece.contains(ANY) && !piece.contains(UNKNOWN) && !matches!(name, "ls" | "find" | "fd" | "stat" | "du") && self.glob(piece, folders, |path| login(self.outside.own(path))) { return Some(LOGIN); }
                if written && piece.contains(ANY) && !piece.contains(UNKNOWN) && self.glob(piece, folders, |real| real.is_absolute() && kept(real)) { return Some(KEEPS); }
                let known = &piece[..piece.find([ANY, UNKNOWN]).map_or(piece.len(), |at| piece[..at].rfind('/').map_or(0, |at| at + 1))];
                if known.is_empty() { continue; }
                for folder in folders {
                    let Some(real) = self.real(folder, known) else { return Some(UNREADABLE) };
                    if (rooted || real.symlink_metadata().is_ok()) && login(self.outside.own(&real)) { return Some(LOGIN); }
                    if searches && !safe && known == piece && holds_login(self.outside, &real, hidden) { return Some(LOGIN); }
                    if written && kept(&real) { return Some(KEEPS); }
                    if (takes || matches!(name, "mv" | "chmod" | "chown")) && (self.outside.home().starts_with(&real) || takes && (self.outside.project().starts_with(&real) || real.strip_prefix(self.outside.project()).is_ok_and(guarded))) { return Some(KEEPS); }
                }
            }
        }
        // Another folder than the project counts with all that a search of its text can find.
        if self.found(name, rest, folders) == Some(true) { return Some(LOGIN); }
        // Without a folder it searches where it stands.
        let here = searches && operands.is_empty() && !matches!(name, "tar" | "cp" | "zip" | "rsync" | "scp");
        (here && !safe && folders.iter().any(|folder| holds_login(self.outside, folder, hidden))).then_some(LOGIN)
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

    /// The text of a file that a command runs.
    fn scripts(&self, first: &str, rest: &[&str], folders: &[PathBuf]) -> Option<&'static str> {
        let name = base(first);
        let runner = is_shell(name) || interprets(name);
        if runner {
            // Code in a word of the command itself. The shell of a line is read with it.
            // In these a text in backticks is a command, and `unlink` needs no bracket.
            if matches!(name, "perl" | "ruby" | "php") {
                let words = rest.iter().filter(|word| word.contains(char::is_whitespace) || word.contains('('));
                for word in words {
                    if (word.contains("unlink") || word.contains("rmdir")) && !self.strict { return Some(DELETES); }
                    if let Some(found) = word.split('`').skip(1).step_by(2).find_map(|line| self.deeper(false).line(line)) { return Some(found); }
                }
            }
            if interprets(name) && let Some(found) = rest.iter().filter(|word| word.contains(char::is_whitespace) || word.contains('(')).find_map(|word| self.code(word)) { return Some(found); }
        }
        let file = if runner {
            // `bash -o errexit x.sh`: a word behind an option can be its value.
            let mut words = rest.iter().enumerate().filter(|(_, word)| !word.starts_with(['-', '+']));
            let (at, first) = words.next()?;
            let code = at > 0 && matches!(rest[at - 1], "-c" | "-e" | "-m" | "-p" | "-E");
            if at > 0 && !code && !self.is_there(first, folders) { words.map(|(_, word)| *word).find(|word| self.is_there(word, folders)).unwrap_or(first) } else { *first }
        } else if first.contains('/') { first } else { return None };
        if file.contains([ANY, UNKNOWN]) || file.contains(char::is_whitespace) { return None; }
        let mut seen = HashSet::new();
        for real in folders.iter().filter_map(|folder| self.outside.at(folder, file)).filter(|real| real.is_file()) {
            if !seen.insert(real.clone()) || ["/usr", "/bin", "/opt", "/nix"].iter().any(|place| real.starts_with(place)) { continue; }
            let own = self.outside.own_code(&real);
            let mut text = Vec::new();
            let read = std::fs::File::open(&real).and_then(|file| file.take(MAX_SCRIPT + 1).read_to_end(&mut text));
            if text.contains(&0) { continue; }
            if read.is_err() || text.len() as u64 > MAX_SCRIPT { if own { continue } else { return Some(UNREADABLE) } }
            let text = String::from_utf8_lossy(&text);
            let head = text.lines().next().unwrap_or_default();
            let shell = is_shell(name) || matches!(name, "source" | ".") || !interprets(name) && (!head.starts_with("#!") || ["bash", "sh", "zsh"].iter().any(|own| head.trim_end().ends_with(own)));
            let look = match self.code {
                Code::Look => self.deeper(own),
                Code::Collect(files) => {
                    if files.borrow().iter().any(|(path, _)| *path == real) { continue; }
                    let folder = real.parent().map(Path::to_path_buf).unwrap_or_default();
                    files.borrow_mut().push((real, text.to_string()));
                    if shell { self.deeper(own).line(&text); continue; }
                    self.deeper(own).code(&text);
                    // The project's own tools name many of each other.
                    if own { continue; }
                    for (program, file) in beside(&text, &folder) { self.deeper(own).scripts(program, &[&file], std::slice::from_ref(&folder)); }
                    continue;
                }
                Code::Past(files) if files.iter().any(|(path, _)| *path == real) => self.deeper(own),
                Code::Past(_) => Look { code: Code::Look, ..self.deeper(own) },
            };
            let found = if shell { look.line(&text) } else { look.code(&text) };
            // The project's own code reads its logins and may be long, as its tests do.
            // Tests name agents and what publishes too, and mostly do neither. What is a command there counts.
            let found = if own && !shell && matches!(found, Some(AGENT | PUBLISHES)) {
                let command = Look { skips: true, ..look }.code(&text);
                if command.is_none() && !self.past { return Some(TESTS); }
                command
            } else { found };
            if found.is_some_and(|found| !own || ![LOGIN, KEEPS, UNREADABLE].contains(&found)) { return found; }
        }
        None
    }

    /// Code of a language, by the best known names for what it does.
    fn code(&self, text: &str) -> Option<&'static str> {
        if self.depth > MAX_DEPTH || !self.place.budget.spend(text.len()) { return Some(UNREADABLE); }
        // Somebody reads it, so names in it that can mean anything do not count. What it plainly sends or takes from a login does.
        let read = matches!(self.code, Code::Past(_));
        if let Code::Collect(_) = self.code {
            for line in commands_in(text, true) { self.deeper(false).started(&self.outside.parts(self.place, &line)); }
            return None;
        }
        if deletes(text) && !read && !self.tame && !self.strict { return Some(DELETES); }
        let targets = written(text);
        if ["print(os.environ)", "dict(os.environ))", "console.log(process.env)"].iter().any(|word| text.contains(word)) { return Some(LOGIN); }
        let writes = code_writes(text);
        let at_home = ["homedir", "expanduser", "Path.home", "getpwuid", "HOME"].iter().any(|word| text.contains(word));
        for word in pieces(text).filter(|word| word.contains('/') || word.starts_with('.') && word.len() > 1) {
            if !self.place.budget.spend(60) { return Some(UNREADABLE); }
            let rooted = word.starts_with(['/', '~']) && !word.starts_with("//");
            // Text about such a file is none.
            if (rooted || word.starts_with('.') && at_home) && login(Path::new(word)) { return Some(LOGIN); }
            // `Path.home() / '.bashrc'`, `homedir() + '/.bashrc'`
            if writes && at_home && word.trim_start_matches('/').starts_with('.') && !word.contains("..") && self.outside.keeps_from_change(&self.outside.home().join(word.trim_start_matches('/'))) { return Some(KEEPS); }
            // Whose data is only read is not told from what is written, but the logs of the agents are read all the time.
            if writes && rooted && targets.as_ref().is_none_or(|targets| targets.contains(word)) && word.len() > 2 && !word.contains(".claude/projects") && !word.contains(".codex/sessions") && !word.contains("/dev/")
                && self.outside.at(Path::new("/"), word).is_some_and(|real| (real.starts_with(self.outside.home()) || real.symlink_metadata().is_ok()) && self.outside.keeps_from_change(&real)) { return Some(KEEPS); }
        }
        if ["requests.post(", "requests.put(", "requests.patch(", "requests.delete(", "method='POST'", "method=\"POST\"", "method: 'POST'", "method: \"POST\""].iter().any(|word| text.contains(word))
            && text.split("://").skip(1).any(|url| !here(url)) && !self.strict { return Some(PUBLISHES); }
        let starts = ["subprocess", "os.system", "os.popen", "child_process", "execSync", "spawn", "Popen", "Deno.Command", "getline", "system(", "exec(", "run(", "call(", "check_output", "os.exec", "os.execute", "spawn ", "Bun.$"].iter().any(|word| text.contains(word));
        if !starts { return None; }
        let bare = without_inspected(text);
        let text = bare.as_str();
        // Single words, however the code puts them together.
        let words = text.split(['\'', '"', '`']).filter(|part| part.len() < 200 && !part.contains('\n')).flat_map(str::split_whitespace).collect::<HashSet<_>>();
        let has = |own: &[&str]| own.iter().any(|word| words.contains(word));
        if words.iter().any(|word| AGENTS.contains(&base(word))) && !self.strict && !self.skips { return Some(AGENT); }
        if has(&["sudo", "pkexec", "doas"]) { return Some(SYSTEM); }
        if (!self.skips && has(&["publish", "unpublish", "deploy", "gh", "vercel"]) || has(&["push"]) && has(&["git", "docker", "podman"])) && (!read || has(&["push"])) && !self.strict { return Some(PUBLISHES); }
        if has(&["rm", "unlink", "shred"]) && !read && !self.tame && !self.strict { return Some(DELETES); }
        if DATABASES.iter().any(|name| words.contains(name)) && drops(&format!("psql {text}")) && !read && !self.strict { return Some(DROPS); }
        // The files that they run count as such.
        let hard = |found: &&'static str| !read || *found == PUBLISHES || !is_readable(found);
        if let Some(found) = commands_in(text, false).iter().find_map(|line| self.deeper(false).line(line).filter(hard)) { return Some(found); }
        if !read { return None; }
        // The first thing found in a line can stand before one that weighs more, so the strict look goes past it.
        commands_in(text, true).iter().find_map(|line| Look { strict: true, ..self.deeper(false) }.line(line).filter(|found| matches!(*found, KEEPS | LOGIN))
            .or_else(|| self.deeper(false).started(&self.outside.parts(self.place, line))))
    }

    /// tmux with a server of its own is no terminal of the user. What is typed there is a command.
    fn tmux(&self, rest: &[&str], sessions: &[String]) -> Option<&'static str> {
        let mut own = false;
        let mut at = 0;
        while let Some(word) = rest.get(at).filter(|word| word.starts_with('-')) {
            let value = rest.get(at + 1).copied().unwrap_or_default();
            own |= matches!(*word, "-L" | "-S") && !value.is_empty() && value != "default" && !value.contains(UNKNOWN) || word.starts_with("-L") && word.len() > 2 && *word != "-Ldefault";
            at += if matches!(*word, "-L" | "-S" | "-f" | "-c" | "-T") { 2 } else { 1 };
        }
        let rest = rest.get(at..)?;
        let verb = rest.first()?;
        own |= rest.iter().skip_while(|word| **word != "-t").nth(1).is_some_and(|target| sessions.iter().any(|name| target.split([':', '.']).next() == Some(name)));
        if !own && ["send", "paste", "pipe", "respawn", "source", "bind", "kill"].iter().any(|start| verb.starts_with(start)) && !self.strict { return Some(TYPES); }
        if !["send", "new", "split", "respawn", "run", "pipe"].iter().any(|start| verb.starts_with(start)) { return None; }
        let text = rest[1..].iter().filter(|word| !matches!(**word, "Enter" | "C-m" | "-l")).copied().collect::<Vec<_>>();
        let line = |text: &str| if text.contains(['\'', '"']) && text.matches(['\'', '"']).count() % 2 == 1 { None } else { self.deeper(false).line(text) };
        // `tmux neww git push`: the words behind its options are a command too.
        let mut at = 0;
        while let Some(word) = rest[1..].get(at).filter(|word| word.starts_with('-')) { at += if matches!(*word, "-t" | "-n" | "-s" | "-c" | "-e" | "-F" | "-x" | "-y" | "-l" | "-p") { 2 } else { 1 }; }
        let words = rest[1..].get(at..).unwrap_or_default();
        text.iter().filter(|word| word.contains(char::is_whitespace)).find_map(|word| line(word))
            .or_else(|| if verb.starts_with("send") || words.len() < 2 { None } else { line(&words.join(" ")) })
            .or_else(|| (!self.strict && !self.skips && text.iter().any(|word| AGENTS.contains(&base(word)) && !word.contains('/'))).then_some(AGENT))
    }
}

/// The files next to some code that it imports or names, each with a program that runs such a file.
fn beside(text: &str, folder: &Path) -> Vec<(&'static str, String)> {
    let imported = text.lines().filter_map(|line| line.trim().strip_prefix("import ").or_else(|| line.trim().strip_prefix("from ")))
        .flat_map(|rest| rest.split(" import ").next().unwrap_or_default().split(',').filter_map(|name| name.split_whitespace().next())).map(|name| format!("{}.py", name.replace('.', "/")));
    let named = super::outside::pieces(text).map(|word| word.trim_start_matches("./")).filter(|word| !word.contains('/')).map(str::to_owned);
    imported.chain(named).collect::<std::collections::BTreeSet<_>>().into_iter().filter_map(|name| {
        let program = match Path::new(&name).extension()?.to_str()? { "py" => "python3", "sh" => "bash", "js" | "mjs" | "cjs" => "node", _ => return None };
        let file = folder.join(&name);
        file.is_file().then(|| (program, file.to_string_lossy().into_owned()))
    }).collect()
}

/// Where a line goes with its first command, if all else in it runs there: `cd ~/Work/x && …`.
fn leaves_first(text: &str) -> Option<&str> {
    let rest = text.trim_start().strip_prefix("cd ")?;
    let (to, then) = rest.split_at(rest.find([';', '&', '|', '\n'])?);
    let to = to.trim();
    (to.starts_with(['/', '~']) && !to.contains(|c: char| c.is_whitespace() || "'\"`$()<>\\*?[]{}#".contains(c)) && (then.starts_with([';', '\n']) || then.starts_with("&&"))).then_some(to)
}

/// The commands that code starts, as lines: `["git", "push"]` is `git push`. `files`: also those that run a file with code or write one.
fn commands_in(text: &str, files: bool) -> Vec<String> {
    let joined = ["\", \"", "', '", "\",\"", "','"].iter().fold(text.to_owned(), |text, gap| text.replace(gap, " ")).replace("', ['", " ").replace("\", [\"", " ");
    joined.split(['\'', '"', '`', '\n']).filter(|line| {
        let words = line.split_whitespace().collect::<Vec<_>>();
        let Some(first) = begins(&words).first().map(|word| base(word)) else { return false };
        let known = AGENTS.contains(&first) || PROGRAMS.contains(&first) || matches!(first, "rm" | "sudo" | "pkexec" | "git" | "gh" | "npm" | "cargo" | "tmux" | "gio" | "bash" | "sh") || files && (words.iter().any(|word| interprets(base(word)) || is_shell(word) || word.contains('>') || [".sh", ".py", ".js", ".mjs"].iter().any(|end| word.ends_with(end)))
            || matches!(first, "tee" | "cp" | "mv" | "ln" | "install" | "rsync" | "sed" | "dd" | "touch" | "chmod"));
        // `snap = x()` is a variable.
        let set = words.get(1).is_some_and(|word| word.starts_with('=') || matches!(*word, ":" | "+=" | ":="));
        // The bare name of one that changes nothing without `sudo`, which is looked for on its own.
        let bare = matches!(line.trim(), "pacman" | "apt" | "apt-get" | "dnf" | "yum" | "apk");
        known && !set && !bare
    }).map(str::to_owned).collect()
}

fn begins_any(parts: &Parts, is: impl Fn(&[&str]) -> bool) -> bool {
    parts.commands.iter().any(|words| is(&words.iter().map(|word| word[0].as_str()).collect::<Vec<_>>()))
}

/// Commands of an agent that only show something.
fn agent_reads(rest: &[&str]) -> bool {
    matches!(rest, ["mcp" | "plugin" | "plugins", "list" | "get", ..] | ["models", ..] | ["login" | "auth", "status", ..] | ["doctor"]) || rest.iter().any(|word| matches!(*word, "--help" | "--version"))
}

#[cfg(test)]
pub(super) fn code_for_test(text: &str) -> String { without_inspected(text) }

/// Code without the paths of agents' programs that it only opens, or gives to a program that shows what is in a file:
/// `open('/usr/bin/agy')`, `['objdump', '-d', '/usr/bin/agy']`.
fn without_inspected(text: &str) -> String {
    const INSPECTS: &[&str] = &["objdump", "readelf", "strings", "file", "stat", "ls", "sha256sum"];
    // An open file knows its own path.
    if text.contains(".name") { return text.to_owned(); }
    let mut found = Vec::new();
    for (at, quote) in text.match_indices(['\'', '"']) {
        let Some(path) = text[at + 1..].split(quote).next().filter(|path| path.starts_with('/') && !path.contains(char::is_whitespace) && AGENTS.contains(&base(path))) else { continue };
        let (before, behind) = (text[..at].trim_end(), &text[at + 1 + path.len()..]);
        let Some(behind) = behind.strip_prefix(quote) else { continue };
        let opened = before.strip_suffix("open(").is_some_and(|before| !before.ends_with(|c: char| c.is_alphanumeric() || "_.".contains(c)));
        let given = before.ends_with(',') && before.rfind('[').is_some_and(|open| {
            let list = before[open + 1..].trim_start();
            let first = list.strip_prefix(['\'', '"']).and_then(|list| list.split(['\'', '"']).next());
            // Only as the words of a call. A part of the list can begin with the agent.
            ["run(", "call(", "check_output(", "check_call(", "Popen("].iter().any(|call| before[..open].trim_end().ends_with(call)) && first.is_some_and(|first| INSPECTS.contains(&first)) && !before[open..].contains(']') && behind.trim_start().strip_prefix(']').is_some_and(|behind| !behind.trim_start().starts_with(['[', '.', '+']))
        });
        if (opened || given) && found.last().is_none_or(|last: &std::ops::Range<usize>| last.end <= at) { found.push(at + 1..at + 1 + path.len()); }
    }
    let mut bare = text.to_owned();
    for range in found.into_iter().rev() { bare.replace_range(range, "x"); }
    bare
}

/// Whether code writes files, by the best known names for it.
fn code_writes(text: &str) -> bool {
    ["'w'", "\"w\"", "'a'", "\"a\"", "'wb'", "\"wb\"", "'r+'", "'w+'", "'x'", "write_text", "write_bytes", "writeFile", "appendFile", "copyFile", "WriteStream", "shutil.", "os.rename", "os.replace", "symlink", "os.chmod", "makedirs",
        ".mkdir(", "File.write", "renameSync", ".rename("].iter().any(|word| text.contains(word))
        || text.contains("sqlite3.connect") && !text.contains("mode=ro") && ["insert ", "update ", "delete ", "drop ", "create ", "alter "].iter().any(|word| text.to_lowercase().contains(word))
}

/// A query without the texts in it: `where op='delete'` deletes nothing.
fn unquoted(query: &str) -> String { if query.matches('\'').count() % 2 == 1 { query.into() } else { query.split('\'').step_by(2).collect::<Vec<_>>().join("x") } }

/// The files that code writes, if each of them stands in it by its name: `open('a', 'w')`, `p = 'a'; open(p, 'w')`, `Path('a').write_text(…)`.
fn written(text: &str) -> Option<HashSet<&str>> {
    const OTHER: &[&str] = &["appendFile", "copyFile", "writeFile", "WriteStream", "shutil.", "os.rename", "os.replace", "symlink", "os.chmod", "makedirs", ".mkdir(", "File.write", "renameSync", ".rename(", "sqlite3.connect", "fileinput", "mode=", ".open(", "os.system", "os.popen", "subprocess", "Popen"];
    if OTHER.iter().any(|word| text.contains(word)) { return None; }
    let mut all = HashSet::new();
    let modes = ["'w'", "\"w\"", "'a'", "\"a\"", "'wb'", "\"wb\"", "'r+'", "'w+'", "'x'"].into_iter().flat_map(|mode| text.match_indices(mode)).filter(|(at, _)| text[..*at].trim_end().ends_with(',')).map(|(at, _)| (at, "open("));
    for (at, start) in modes.chain(["write_text", "write_bytes"].into_iter().flat_map(|name| text.match_indices(name)).map(|(at, _)| (at, "Path("))) {
        let before = text[..at].trim_end().trim_end_matches([',', '.']).trim_end();
        let line = &before[before.rfind('\n').map_or(0, |at| at + 1)..];
        let last = line.rfind(start).map(|at| line[at + start.len()..].trim_end_matches(')').trim())
            // `p.write_text(…)`
            .or_else(|| (start == "Path(").then(|| line.rsplit(|c: char| !c.is_alphanumeric() && c != '_').next().unwrap_or_default()))?;
        let quoted = |word: &'_ str| -> Option<usize> { let quote = word.chars().next().filter(|c| matches!(c, '\'' | '"'))?; (word.len() > 2 && word[1..].find(quote) == Some(word.len() - 2)).then_some(word.len()) };
        if quoted(last).is_some() { all.insert(&last[1..last.len() - 1]); continue; }
        if last.is_empty() || !last.chars().all(|c| c.is_alphanumeric() || c == '_') { return None; }
        // The one value of a variable.
        let sets = text.match_indices(last).filter(|(at, _)| !text[..*at].ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == '.') && text[at + last.len()..].trim_start().strip_prefix('=').is_some_and(|rest| !rest.starts_with('='))).map(|(at, _)| at).collect::<Vec<_>>();
        let [at] = sets[..] else { return None };
        let value = text[at + last.len()..].trim_start()[1..].split(['\n', ';']).next().unwrap_or_default().trim();
        let value = value.strip_prefix("pathlib.").unwrap_or(value);
        let value = value.strip_prefix("Path(").and_then(|value| value.strip_suffix(')')).unwrap_or(value).trim();
        quoted(value)?;
        all.insert(&value[1..value.len() - 1]);
    }
    (!all.is_empty()).then_some(all)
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

fn only_reads(name: &str, rest: &[&str]) -> bool {
    let has = |options: &[&str]| rest.iter().any(|word| options.iter().any(|option| word.starts_with(option)));
    let code = |parts: &[&str]| rest.iter().any(|word| parts.iter().any(|part| word.contains(part)));
    match name {
        "perl" | "ruby" => !rest.iter().any(|word| word.starts_with('-') && !word.starts_with("--") && word[1..].chars().take_while(|c| c.is_ascii_alphabetic()).any(|c| c == 'i') && !word.starts_with("-I") && !word.starts_with("-M")),
        "sort" => !has(&["-o", "--output"]),
        "yq" => !has(&["-i", "--inplace", "--in-place"]),
        "sed" => !rest.iter().any(|word| word.starts_with("--in-place") || word.starts_with('-') && !word.starts_with("--") && word.contains('i')),
        "awk" | "gawk" => !code(&[">", "system", "inplace"]) && !(code(&["|"]) && code(&["print"])),
        "find" | "fd" => !has(&["-fprint", "-fls", "-delete"]),
        "xxd" => !has(&["-r"]),
        "sqlite3" => {
            let query = rest.iter().map(|word| unquoted(word)).collect::<Vec<_>>().join(" ").to_lowercase();
            has(&["-readonly", "--readonly"]) || query.contains("mode=ro") || query.contains("immutable=1")
                || !query.split(|c: char| !c.is_ascii_alphanumeric()).any(|word| matches!(word, "insert" | "update" | "delete" | "drop" | "create" | "alter" | "replace" | "vacuum" | "attach" | "restore" | "import" | "reindex"))
                    && rest.iter().filter(|word| !word.starts_with('-')).count() > 1
        }
        "git" => {
            let verb = git_verb(rest).map(|(verb, _)| verb);
            verb.is_some_and(|verb| matches!(verb, "status" | "log" | "diff" | "show" | "ls-files" | "ls-tree" | "rev-parse" | "rev-list" | "cat-file" | "blame" | "grep" | "describe" | "merge-base" | "shortlog" | "for-each-ref" | "remote"
                | "branch" | "reflog" | "ls-remote" | "check-ignore" | "config" | "stash"))
        }
        _ => READERS.contains(&name),
    }
}

/// The command of git behind its own options, and the words behind it.
fn git_verb<'w, 't>(words: &'w [&'t str]) -> Option<(&'t str, &'w [&'t str])> {
    let mut at = 0;
    while words.get(at).is_some_and(|word| word.starts_with('-')) { at += if matches!(words[at], "-c" | "-C" | "--git-dir" | "--work-tree" | "--namespace") { 2 } else { 1 }; }
    words.get(at..)?.split_first().map(|(verb, rest)| (*verb, rest))
}

/// What git cannot take back, what it publishes, and what changes its settings.
fn git(words: &[&str], there: impl Fn(&str) -> bool) -> Option<&'static str> {
    for (at, word) in words.iter().enumerate().take_while(|(at, word)| word.starts_with('-') || *at > 0 && matches!(words[at - 1], "-c" | "-C" | "--git-dir" | "--work-tree" | "--namespace")) {
        let harmless = |set: &&str| {
            let Some((name, value)) = set.split_once('=') else { return false };
            matches!(name, "commit.gpgsign" | "tag.gpgsign" | "user.name" | "user.email" | "color.ui" | "color.diff" | "core.quotepath" | "core.quotePath" | "advice.detachedHead" | "init.defaultBranch" | "protocol.version" | "merge.conflictStyle")
                && !value.contains(['!', UNKNOWN]) && !value.contains(char::is_whitespace) || name == "core.hooksPath" && value == "/dev/null" || matches!(name, "core.pager" | "pager.diff" | "pager.log") && matches!(value, "" | "cat") || matches!(name, "core.editor" | "sequence.editor") && matches!(value, "true" | ":")
        };
        if *word == "-c" && !words.get(at + 1).is_some_and(harmless) || word.starts_with("--config-env") || word.starts_with("--exec-path=") { return Some(SYSTEM); }
    }
    let (verb, rest) = git_verb(words)?;
    let has = |options: &[&str]| rest.iter().any(|word| options.contains(word));
    let operands = rest.iter().filter(|word| !word.starts_with('-')).count();
    // The options of the command that take a value, which can look like another option: `-onotify`, `-m '-f x'`.
    let (short, long): (_, &[&str]) = match verb {
        "push" => ("o", &["--push-option", "--repo", "--receive-pack", "--exec", "--recurse-submodules"]),
        "clean" => ("e", &["--exclude"]),
        "tag" => ("mFu", &["--message", "--file", "--local-user", "--cleanup", "--trailer"]),
        "branch" => ("u", &["--set-upstream-to"]),
        "checkout" => ("bB", &["--orphan", "--conflict"]),
        "switch" => ("cC", &["--orphan", "--conflict"]),
        "restore" => ("s", &["--source", "--conflict"]),
        "clone" => ("obujc", &[]),
        _ => ("", &[]),
    };
    let (options, names) = options(rest, short, long);
    let letter = |letters: &str| options.iter().any(|(name, _)| !name.starts_with('-') && letters.contains(name));
    // git takes the start of a long name for it.
    let long = |names: &[&str]| options.iter().any(|(name, _)| names.iter().any(|own| cut_short(name, own)));
    let dry = (letter("n") || options.iter().any(|(name, _)| *name == "--dry-run")) && !options.iter().any(|(name, _)| name.starts_with("--no-d"));
    match verb {
        // It starts a program, also when it only tries.
        "push" if dry && long(&["--receive-pack", "--exec"]) => Some(LOADS),
        "push" => {
            let rewrites = letter("fd") || long(&["--force", "--delete", "--mirror", "--prune"]) || names.iter().any(|word| word.starts_with(['+', ':']));
            (!dry).then_some(if rewrites { REWRITES } else { PUBLISHES })
        }
        "send-email" | "credential" | "daemon" | "svn" | "p4" => Some(PUBLISHES),
        "reset" => long(&["--hard", "--merge", "--keep"]).then_some(DISCARDS),
        "clean" => (!dry).then_some(DELETES),
        "checkout" => {
            let new = letter("bt") || has(&["--orphan", "--track", "--detach"]);
            (has(&["--"]) || letter("fBp") || long(&["--force", "--ours", "--theirs", "--patch", "--pathspec-from-file"]) || !new && rest.iter().any(|word| !word.starts_with('-') && (operands > 1 || there(word) || word.contains([UNKNOWN, ANY])))).then_some(DISCARDS)
        }
        "restore" => (!letter("S") && !has(&["--staged"]) || letter("W") || long(&["--worktree", "--no-staged"])).then_some(DISCARDS),
        "stash" => has(&["drop", "clear"]).then_some(DISCARDS),
        "branch" => (long(&["--force"]) || letter("DfMC")).then_some(DISCARDS),
        "tag" => (letter("df") || long(&["--delete", "--force"])).then_some(DISCARDS),
        "switch" => (letter("fC") || long(&["--force", "--discard-changes", "--force-create"])).then_some(DISCARDS),
        "rm" => (!has(&["--cached"]) && rest.iter().any(|word| *word == "--force" || word.starts_with('-') && !word.starts_with("--") && word.contains('f'))).then_some(DELETES),
        "remote" => (!rest.iter().all(|word| matches!(*word, "-v" | "--verbose" | "show" | "get-url" | "origin" | "upstream"))).then_some(SYSTEM),
        "config" => (!has(&["--get", "--get-all", "--get-regexp", "--list", "-l", "get", "list"]) && operands != 1 || letter("e") || long(&["--edit", "--unset", "--unset-all", "--remove-section", "--rename-section"])).then_some(SYSTEM),
        "submodule" => has(&["add"]).then_some(LOADS),
        "reflog" => has(&["expire", "delete"]).then_some(DISCARDS),
        "symbolic-ref" => (operands > 1 || has(&["-d", "--delete"])).then_some(DISCARDS),
        "update-index" => (!has(&["--refresh", "-q"])).then_some(SYSTEM),
        "update-ref" | "replace" | "gc" | "prune" | "filter-branch" | "filter-repo" => Some(DISCARDS),
        "hook" | "maintenance" => Some(SYSTEM),
        "fetch" | "pull" | "clone" => (long(&["--upload-pack"]) || verb == "clone" && (letter("uc") || long(&["--config", "--template"])) || rest.iter().any(|word| word.contains("ext::"))).then_some(LOADS),
        verb => verb.contains(UNKNOWN).then_some(UNREADABLE),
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

/// Everything on GitHub that is more than looking. The code of a pull request is a question of its own (`simpler::foreign_code`).
fn github(words: &[&str]) -> Option<&'static str> {
    let words = &past_repo(words)[..];
    // One of the letters in a word like `-iq`.
    let short = |word: &str, letters: &[char]| word.starts_with('-') && !word.starts_with("--") && word.contains(letters);
    // A filter can show the environment.
    let filter = |word: &str| short(word, &['q', 't']) || word.starts_with("--jq") || word.starts_with("--template");
    // Joined to its letter: `-iqenv`.
    let value = |word: &'_ str| word.find(['q', 't']).filter(|_| short(word, &['q', 't'])).map_or(0, |at| at + 1);
    let filters = words.iter().enumerate().filter(|(at, word)| filter(word) || *at > 0 && filter(words[at - 1])).map(|(_, word)| &word[value(word)..]);
    if filters.into_iter().any(|word| word.split(|c: char| !c.is_alphanumeric() && c != '_').any(|part| matches!(part, "env" | "ENV"))) { return Some(LOGIN); }
    let reads = match words {
        [] | ["--version" | "--help" | "help" | "version" | "status" | "search", ..] => true,
        ["auth", "status", ..] => !words.iter().any(|word| short(word, &['t']) || word.starts_with("--show-token")),
        ["secret", ..] => false,
        [_, "delete" | "archive" | "unarchive" | "rename" | "transfer", ..] => return Some(REWRITES),
        ["repo", "edit", ..] | ["ruleset" | "ssh-key" | "gpg-key", ..] if !matches!(words.get(1), Some(&("list" | "view" | "check"))) => return Some(REWRITES),
        ["pr", "merge", ..] if words.iter().any(|word| word.starts_with("--admin")) => return Some(REWRITES),
        [_, "view" | "list" | "ls" | "status" | "diff" | "checks" | "watch" | "download" | "verify", ..] | ["pr", "checkout", ..] | ["co", ..] | ["repo", "clone", ..] => !words[1].contains(UNKNOWN),
        ["api", rest @ ..] => {
            // An option can hide in what is not known.
            if rest.iter().any(|word| word.starts_with(UNKNOWN)) { return Some(PUBLISHES); }
            let (options, paths) = options(rest, "XfFHqtp", &["--method", "--field", "--raw-field", "--header", "--jq", "--template", "--preview", "--hostname", "--input", "--cache"]);
            if !options.iter().all(|(name, _)| matches!(*name, "X" | "f" | "F" | "H" | "q" | "t" | "p" | "i" | "h" | "--method" | "--field" | "--raw-field" | "--header" | "--jq" | "--template" | "--preview" | "--hostname" | "--input" | "--cache" | "--include" | "--paginate" | "--slurp" | "--silent" | "--verbose" | "--help")) { return Some(PUBLISHES); }
            let methods = options.iter().filter(|(name, _)| matches!(*name, "X" | "--method")).map(|(_, method)| method.unwrap_or_default().trim_start_matches('=').to_ascii_lowercase()).collect::<Vec<_>>();
            if methods.iter().any(|method| method == "delete") { return Some(REWRITES); }
            // It sends a file.
            let input = options.iter().any(|(name, value)| *name == "--input" || matches!(*name, "F" | "--field") && value.is_some_and(|value| value.contains("=@")));
            let fields = input || options.iter().any(|(name, _)| matches!(*name, "f" | "F" | "--field" | "--raw-field"));
            if paths.first().is_some_and(|path| path.trim_start_matches('/') == "graphql") { fields && !input && methods.is_empty() && !rest.iter().any(|word| word.contains("mutation") || word.contains(UNKNOWN) || word.contains("=@")) }
            else if input { false } else if methods.is_empty() { !fields } else { methods.iter().all(|method| matches!(&**method, "get" | "head")) }
        }
        _ => false,
    };
    (!reads).then_some(PUBLISHES)
}

/// Whether a line only shows something: every command of it is known, and none writes, starts another one or changes a setting.
pub(super) fn only_shows(text: &str, place: &Place, outside: &Outside) -> bool {
    // They stand for something else here.
    if text.contains([ANY, UNKNOWN, NUMBER, UNSET, CUT]) { return false; }
    let parts = outside.parts(place, text);
    let writes = |at: usize, n: usize, word: &str| parts.writes.contains(&(at, n)) && !(["/dev/null", "/dev/stdout", "/dev/stderr"].contains(&word) || word.bytes().all(|b| b.is_ascii_digit() || b == b'-'));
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
        if words.iter().enumerate().any(|(n, word)| word.iter().any(|word| writes(at, n, word))) { return false; }
        let own = words.iter().enumerate().filter(|(n, _)| !parts.writes.contains(&(at, *n))).map(|(_, word)| word).collect::<Vec<_>>();
        // A name that is not fixed, or that is one of several. A variable may get one of several values.
        let sets = |word: &String| word.split_once('=').is_some_and(|(name, _)| super::outside::is_name(name));
        if own.first().is_none_or(|word| word.len() != 1 && !(own.len() == 1 && word.iter().all(sets))) { return own.is_empty(); }
        (0..own.iter().map(|word| word.len()).max().unwrap_or(0)).all(|n| {
            let words = own.iter().map(|word| word[n.min(word.len() - 1)].as_str()).collect::<Vec<_>>();
            let look = Look::new(place, outside);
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
        let top = folder.ancestors().find(|folder| folder.join(".git").symlink_metadata().is_ok());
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
        "gh" => github(rest).is_none() && matches!(past_repo(rest)[..], ["pr" | "issue" | "run" | "release" | "repo" | "workflow" | "label" | "gist", "view" | "list" | "ls" | "status" | "diff" | "checks", ..] | ["api" | "search" | "status", ..]) && !short(&['w']) && !long(&["--web"]) && !asks_elsewhere(rest),
        // The state of this computer.
        "hyprctl" | "swaymsg" | "systemctl" | "loginctl" | "pacman" | "yay" | "paru" | "apt" | "apt-get" | "dnf" | "flatpak" | "snap" | "gsettings" | "dconf" | "crontab" | "timedatectl" | "hostnamectl" | "localectl"
            | "nmcli" | "sysctl" | "busctl" => !rest.iter().any(|word| word.contains(UNKNOWN)) && !system(name, rest),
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

/// What a command of sed does beside its text.
enum Act { Runs(String), Writes(String), Reads(String) }

/// The commands of a script of sed that start a program or write a file.
fn sed_acts(script: &str) -> Vec<Act> {
    let text = script.chars().collect::<Vec<_>>();
    let (mut at, mut acts) = (0, Vec::new());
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
                let new = until(&mut at, mark);
                if c == 'y' { continue; }
                while let Some(flag) = text.get(at).copied().filter(|flag| flag.is_ascii_alphanumeric()) {
                    at += 1;
                    if flag == 'e' { acts.push(Act::Runs(new.clone())); }
                    if flag == 'w' { acts.push(Act::Writes(until(&mut at, '\n').trim().into())); }
                }
            }
            'e' => { at += 1; acts.push(Act::Runs(until(&mut at, '\n').trim().into())); }
            'w' | 'W' => { at += 1; acts.push(Act::Writes(until(&mut at, '\n').trim().into())); }
            'r' | 'R' => { at += 1; acts.push(Act::Reads(until(&mut at, '\n').trim().into())); }
            // Text, or a mark.
            'a' | 'i' | 'c' | '#' | ':' => { until(&mut at, '\n'); }
            'b' | 't' | 'T' => while at < text.len() && !matches!(text[at], ';' | '\n' | '}') { at += 1; },
            _ => at += 1,
        }
    }
    acts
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
    if git(rest, |_| false).is_some() { return false; }
    let Some((verb, words)) = git_verb(rest) else { return false };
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

/// Whether it only presses keys or moves windows, as a live test of something on the desktop does. What starts a program or
/// changes a setting is more than that.
fn desktop(name: &str, rest: &[&str]) -> bool {
    match name {
        "wtype" | "ydotool" => true,
        "xdotool" => rest.first().is_some_and(|word| ["key", "type", "mouse", "click", "search", "window", "getactivewindow", "getmouselocation"].iter().any(|own| word.starts_with(own))) && !rest.iter().any(|word| word.starts_with("exec")),
        "hyprctl" => {
            let mut words = rest.iter().filter(|word| !word.starts_with('-') && **word != "--");
            let known = ["workspace", "focus", "movefocus", "movewindow", "resize", "fullscreen", "togglefloating", "cyclenext", "sendshortcut", "hl.dsp.focus", "hl.dsp.window", "hl.dsp.workspace", "hl.dsp.cursor", "o.workspaces.focus("];
            words.next() == Some(&"dispatch") && words.next().is_some_and(|word| known.iter().any(|own| word.starts_with(own))) && !rest.iter().any(|word| *word == "--batch" || word.contains([';', '[']) || ["exec", "spawn", "exit", "os.", "io.", "load", "require", "dofile"].iter().any(|own| word.contains(own)))
        }
        _ => false,
    }
}

/// Whether a program acts on the system, on another machine or with an account, and does not only show how something is.
fn system(name: &str, rest: &[&str]) -> bool {
    if !PROGRAMS.contains(&name) && name != "brightnessctl" { return false; }
    let verb = rest.iter().copied().find(|word| !word.starts_with('-')).unwrap_or_default();
    let has = |options: &[&str]| rest.iter().any(|word| options.contains(word));
    // Another machine.
    let away = |word: &&str| word.starts_with("-H") || word.starts_with("-M") || cut_short(word, "--host") || cut_short(word, "--machine");
    if matches!(name, "systemctl" | "loginctl" | "busctl" | "timedatectl" | "hostnamectl" | "localectl") && rest.iter().any(away) { return true; }
    if matches!(name, "docker" | "podman") && rest.iter().take_while(|word| word.starts_with('-')).any(|word| word.starts_with("-H") || word.starts_with("-c") || word.starts_with("--host") || word.starts_with("--context")) { return true; }
    let shows = match name {
        "hyprctl" => matches!(verb, "activewindow" | "activeworkspace" | "animations" | "binds" | "clients" | "configerrors" | "cursorpos" | "decorations" | "devices" | "getoption" | "globalshortcuts" | "instances" | "layers" | "layouts"
            | "monitors" | "rollinglog" | "splash" | "systeminfo" | "version" | "workspaces" | "workspacerules") && !has(&["--batch"]),
        "swaymsg" => has(&["-t"]) && rest.iter().any(|word| word.starts_with("get_")),
        "systemctl" => matches!(verb, "status" | "show" | "cat" | "is-active" | "is-enabled" | "is-failed" | "list-units" | "list-timers" | "list-unit-files" | "list-sockets" | "list-dependencies" | "list-jobs" | "is-system-running") || verb.is_empty(),
        "loginctl" => matches!(verb, "" | "list-sessions" | "show-session" | "session-status" | "show-user" | "user-status"),
        "docker" | "podman" => matches!(verb, "ps" | "images" | "logs" | "version" | "info" | "top" | "stats" | "inspect") || matches!(rest, ["compose", "ps" | "logs" | "images" | "version" | "ls" | "config", ..] | ["image" | "container" | "volume" | "network", "ls" | "inspect", ..]),
        "docker-compose" | "podman-compose" => matches!(verb, "ps" | "images" | "logs" | "version" | "top" | "config"),
        "pacman" | "yay" | "paru" => rest.iter().filter(|word| word.starts_with('-') && !word.starts_with("--")).all(|word| word.starts_with("-Q") || *word == "-T" || word.starts_with("-F") && !word.contains('y')
            || word.starts_with("-S") && word.len() > 2 && word[2..].chars().all(|letter| "silgq".contains(letter))) && rest.first().is_some_and(|word| word.starts_with('-') && word.len() > 1) && !rest.iter().any(|word| word.starts_with("--") && *word != "--color=never"),
        "apt" | "apt-get" | "dnf" | "flatpak" | "snap" => matches!(verb, "list" | "search" | "show" | "info"),
        "gsettings" => matches!(verb, "get" | "list-keys" | "list-schemas" | "list-recursively" | "range" | "describe"),
        "dconf" => matches!(verb, "read" | "list" | "dump"),
        "crontab" => rest == ["-l"],
        "nc" | "ncat" | "netcat" => rest.iter().any(|word| word.starts_with("-z") || word.starts_with("-vz") || word.starts_with("-zv"))
            && !rest.iter().any(|word| ["--exec", "--sh-exec", "--lua-exec"].iter().any(|own| cut_short(word, own)) || word.starts_with('-') && !word.starts_with("--") && word.contains(['e', 'c'])),
        "kubectl" => matches!(verb, "get" | "describe" | "logs" | "version" | "top" | "explain") && !rest.iter().any(|word| word.to_lowercase().contains("secret")),
        "terraform" => matches!(verb, "plan" | "validate" | "fmt" | "version" | "providers"),
        "timedatectl" | "hostnamectl" | "localectl" => matches!(verb, "" | "status" | "show") || verb.starts_with("list-"),
        "nmcli" => rest.is_empty() || matches!(verb, "general" | "device" | "connection") && !has(&["up", "down", "modify", "delete", "add", "connect", "disconnect", "edit", "-s", "--show-secrets", "reload", "import", "export", "wifi"]),
        "sysctl" => !rest.iter().any(|word| word.contains('=') || matches!(*word, "-w" | "-p" | "--write" | "--load" | "--system")),
        "busctl" => matches!(verb, "list" | "status" | "tree" | "introspect" | "get-property"),
        // Only copies on this computer.
        "rsync" => !rest.iter().any(|word| !word.starts_with('-') && word.contains(':') || matches!(*word, "-e") || word.starts_with("--rsh") || word.starts_with("--rsync-path")),
        _ => rest.first().is_some_and(|word| matches!(*word, "--version" | "--help")) || rest.is_empty() && !matches!(name, "gpg" | "sftp" | "ssh" | "ssh-add" | "chsh" | "chfn" | "passwd" | "visudo" | "vipw" | "vigr" | "dotool" | "dotoolc" | "ydotoold"),
    };
    !shows
}
