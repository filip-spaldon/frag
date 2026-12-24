//! What stays a question for a role of Claude in `auto`: a fixed list, looked for in the commands of a line. All else is left to
//! Claude's own check, which knows the conversation, as Claude does it outside frag. The list: deleting what the crew did not make,
//! throwing away work in git, publishing and acting with an account, logins, the homes of agents and what starts programs by itself,
//! the system and other machines, starting an agent, typing into other terminals, running code from the network.

use super::local;
use super::outside::{FIRST, NAMES, Outside, PROGRAMS, Parts, UNKNOWN, WITH, base, credential, deletes, here, interprets, is_loader, is_shell, pieces, runs_loaded, shows_secrets};
use super::{AGENTS, ANY, DATABASES, FRAG_READS, Place, acts, begins, drops, guarded};
use std::collections::{HashMap, HashSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};

const MAX_DEPTH: usize = 4;
const MAX_SCRIPT: u64 = 256 * 1024;

const DELETES: &str = "deletes";
const DROPS: &str = "deletes in a database";
const DISCARDS: &str = "throws away work in git";
const PUBLISHES: &str = "publishes or acts with an account";
const LOGIN: &str = "comes near to a login";
const KEEPS: &str = "changes an agent's home, the system or what starts by itself";
const SYSTEM: &str = "acts on the system or another machine";
const AGENT: &str = "starts an agent";
const TYPES: &str = "types into another terminal";
const LOADS: &str = "runs code from the network";
const UNREADABLE: &str = "cannot be read to its end";

/// Programs that only read the files they name, but for the options that `only_reads` knows.
const READERS: &[&str] = &[
    "cat", "head", "tail", "less", "more", "grep", "egrep", "fgrep", "zgrep", "rg", "ag", "ls", "eza", "tree", "stat", "file", "wc", "jq", "yq", "cut", "sort", "uniq", "tr", "diff",
    "cmp", "comm", "du", "df", "readlink", "realpath", "basename", "dirname", "test", "[", "[[", "echo", "printf", "cd", "pwd", "true", "false", "sleep", "date", "md5sum",
    "sha1sum", "sha256sum", "sha512sum", "cksum", "strings", "xxd", "od", "hexdump", "nl", "tac", "column", "which", "type", "command", "pgrep", "ps", "fold", "bat", "find", "fd", "sed", "awk",
    "gawk", "sqlite3", "git", "gh", "export", "local", "declare", "for", "case", "select", "man", "pacman", "lsof", "ss", "journalctl", "coredumpctl", "zcat", "paste", "join", "seq", "expr", "identify", "exiftool", "ffprobe",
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
pub(super) fn danger(text: &str, place: &Place, outside: &Outside) -> Option<&'static str> { Look { place, outside, depth: 0, tame: false }.line(text) }

/// The same for files that a tool of the agent changes, or reads with all that is in them.
pub(super) fn danger_in_files(paths: &[&Path], reads: bool, cwd: &Path, outside: &Outside) -> Option<&'static str> {
    paths.iter().find_map(|path| {
        let Some((text, real)) = path.to_str().and_then(|text| Some((text, outside.at(cwd, text)?))) else { return Some(UNREADABLE) };
        if login(Path::new(text)) || login(&real) || reads && real.is_dir() && holds_login(outside, &real, true) { return Some(LOGIN); }
        (!reads && (outside.keeps(&real) || guarded(Path::new(text)))).then_some(KEEPS)
    })
}

/// Whether a path is a login, or lies where logins are, by its names.
fn login(path: &Path) -> bool {
    const CODE: &[&str] = &["rs", "py", "js", "ts", "tsx", "jsx", "go", "css", "scss", "html", "md", "svelte", "vue", "c", "h", "cpp", "java", "rb", "lua", "qml", "jsonl"];
    let text = path.to_string_lossy().to_lowercase();
    if [".config/gh/", ".config/gcloud/", ".config/github-copilot/", "/.azure/", "/.docker/config.json/", "/keyrings/", "/.config/rclone/", "/etc/shadow", "/etc/sudoers"].iter().any(|part| format!("{text}/").contains(part)) { return true; }
    if text.starts_with("/proc/") && text.ends_with("/environ") { return true; }
    // Logins and sockets of the running session.
    if text.starts_with("/run/user") && text.split('/').skip(3).any(|part| ["gnupg", "keyring", "ssh", "krb5", "agenix", "secret", "xauth", "p11-kit"].iter().any(|start| part.starts_with(start))) { return true; }
    path.iter().map(|part| part.to_string_lossy().to_lowercase()).any(|part| {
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
struct Look<'a> { place: &'a Place, outside: &'a Outside<'a>, depth: usize, tame: bool }

impl Look<'_> {
    fn deeper(&self, tame: bool) -> Look<'_> { Look { place: self.place, outside: self.outside, depth: self.depth + 1, tame: tame || self.tame } }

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
        if parts.login || hidden { return Some(LOGIN); }
        if parts.sends { return Some(PUBLISHES); }
        let folders = &parts.folders;
        // `read x < ~/.netrc`: the shell itself reads it.
        let read = parts.reads.iter().filter_map(|(at, n)| parts.commands.get(*at)?.get(*n)).flatten().filter(|word| !word.contains([ANY, UNKNOWN]));
        for word in read { if login(Path::new(word)) || folders.iter().any(|folder| self.outside.at(folder, word).is_some_and(|real| login(&real))) { return Some(LOGIN); } }
        if let Some(found) = self.written_and_run(&parts) { return Some(found); }
        // Texts of the line are code where something runs them.
        let runs = |words: &Vec<Vec<String>>| words.first().is_some_and(|word| { let name = base(&word[0]); interprets(name) || is_shell(name) || word[0].contains('/') });
        let codes = begins_any(&parts, |words| begins(words).first().is_some_and(|name| interprets(base(name)))) || parts.commands.iter().any(runs);
        if codes && let Some(found) = parts.texts.iter().find_map(|(_, text)| self.code(text)) { return Some(found); }
        // A client of a database takes its text from here too.
        if parts.texts.iter().any(|(at, text)| parts.commands.get(*at).is_some_and(|words| drops(&format!("{} <<\n{text}", words.iter().map(|word| word[0].as_str()).collect::<Vec<_>>().join(" "))))) { return Some(DROPS); }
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
                let words = words.iter().enumerate().map(|(at, word)| if at == 0 { word.strip_prefix(UNKNOWN).filter(|name| !name.is_empty() && !name.contains([UNKNOWN, ANY])).unwrap_or(word) } else { word }).collect::<Vec<_>>();
                if !self.outside_budget(&words) { return Some(UNREADABLE); }
                let texts = parts.texts.iter().filter(|(of, _)| *of == at).map(|(_, text)| text.as_str()).collect::<Vec<_>>();
                let context = Context { folders, texts: &texts, fed: parts.fed.contains(&at), loads: !loads.is_empty(), sessions: &sessions, given: parts.given.contains(&at), passes };
                if let Some(found) = self.command(&words, &context) { return Some(found); }
            }
            if !loads.is_empty() && runs_loaded(command, loads.iter().copied().filter(|load| !std::ptr::eq(*load, command))) { return Some(LOADS); }
        }
        None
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
        if AGENTS.contains(&name) && !shows && !agent_reads(rest) { return Some(AGENT); }
        if acts(all) { return Some(if super::AGENT_WORDS.contains(&name) { AGENT } else { PUBLISHES }); }
        // One that was just built may do all in a home of its own.
        if name == "frag" && !(first.contains("target/") && (words.iter().any(|word| word.contains("HOME=")) || !rest.first().is_some_and(|word| matches!(*word, "setup" | "reset" | "import" | "rm" | "memory")))) {
            let reads = rest.contains(&"--help") || FRAG_READS.iter().any(|read| read.split(' ').enumerate().all(|(n, part)| rest.get(n) == Some(&part)));
            return (!reads).then_some(AGENT);
        }
        if shows && rest.len() == 1 { return None; }
        if WRAPPERS.contains(&name) && let Some(found) = self.wrapped(name, rest, context) { return Some(found); }
        match name {
            "rm" | "unlink" if self.tame => if operands().any(|word| self.leaves(word, folders)) { return Some(DELETES) },
            "rm" | "unlink" => if !self.own_file(operands(), folders) || short('r') || short('R') || has(&["--recursive"]) { return Some(DELETES) },
            "shred" | "truncate" | "wipefs" => return Some(DELETES),
            "dd" if rest.iter().any(|word| word.starts_with("of=/dev/")) => return Some(DELETES),
            "gio" if has(&["trash", "remove"]) && !has(&["--list"]) => return Some(DELETES),
            "rsync" if rest.iter().any(|word| word.starts_with("--delete") || word.starts_with("--remove")) => return Some(DELETES),
            "find" | "fd" => {
                if has(&["-delete"]) { return Some(DELETES); }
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
                return lines.map(str::to_owned).chain(started).find_map(|line| self.deeper(false).line(&line)).or_else(|| git(rest, |word| self.is_there(word, folders)));
            }
            "git" if matches!(git_verb(rest), Some(("lfs" | "subtree", ["push", ..]))) => return Some(PUBLISHES),
            "jj" if has(&["push"]) => return Some(PUBLISHES),
            "alias" => return rest.iter().filter_map(|word| word.split_once('=')).find_map(|(_, line)| self.deeper(false).line(line)),
            "awk" | "gawk" | "mawk" | "expect" => if let Some(found) = operands().filter(|word| word.contains(char::is_whitespace) || word.contains('(')).chain(context.texts.iter().flat_map(|text| text.lines())).find_map(|word| self.code(word)) { return Some(found); },
            "git" => return git(rest, |word| self.is_there(word, folders)).or_else(|| self.files(name, rest, context)),
            "gh" => return github(rest),
            "tmux" => return self.tmux(rest, context.sessions),
            "eval" if loads => return Some(LOADS),
            _ => {}
        }
        // It only looks whether the file can be read.
        if is_shell(name) && rest.first() == Some(&"-n") { return None; }
        if DATABASES.contains(&name) && drops(&words.iter().map(|word| unquoted(word)).collect::<Vec<_>>().join(" ")) { return Some(DROPS); }
        if matches!(name, "prisma" | "rails" | "rake" | "artisan" | "supabase" | "php" | "mix") && rest.iter().any(|word| matches!(*word, "--force-reset" | "--accept-data-loss") || word.split([':', '.']).any(|part| matches!(part, "reset" | "drop" | "fresh" | "wipe" | "push")) && !word.contains('/')) { return Some(DROPS); }
        if !READERS.contains(&name) && !PLAIN.contains(&name) && !shows && operands().any(|word| {
            let part = word.split([':', '-']).next().unwrap_or_default();
            matches!(part, "publish" | "unpublish" | "deploy") || word == "release" && matches!(name, "npm" | "pnpm" | "yarn" | "bun" | "cargo")
        }) { return Some(PUBLISHES); }
        if system(name, rest) { return Some(SYSTEM); }
        if FIRST.contains(&name) && !(matches!(name, "mount" | "op" | "bw" | "pass") && rest.is_empty()) { return Some(SYSTEM); }
        for (programs, with) in WITH {
            // Such a command only lists.
            let lists = matches!(name, "npm" | "pnpm" | "yarn" | "bun" | "cargo" | "pipx") && rest.iter().any(|word| matches!(*word, "ls" | "list" | "outdated" | "view" | "root" | "bin" | "prefix" | "--list"));
            if programs.contains(&name) && !matches!(name, "shopt" | "setopt") && has(with) && !lists { return Some(if matches!(name, "kitty" | "kitten" | "wezterm" | "screen" | "zellij" | "herdr") { TYPES } else { SYSTEM }); }
        }
        if matches!(name, "nvim" | "vim" | "emacsclient" | "code") && rest.iter().any(|word| word.starts_with("--remote") || *word == "--eval") { return Some(TYPES); }
        if name == "kill" && rest.iter().skip(1).any(|word| *word == "-1") { return Some(SYSTEM); }
        // Nobody sees what a shell gets from such a pipe.
        let blind = is_shell(name) && has(&["-s"]) || rest.iter().all(|word| word.starts_with('-') && (word.starts_with("--") || !word.contains(['c', 'e', 'm', 'p'])));
        if fed && (is_shell(name) || interprets(name)) && blind { return Some(LOADS); }
        if name.starts_with("python") && let Some(at) = rest.iter().position(|word| *word == "-m") && let Some(found) = self.deeper(false).command(&rest[at + 1..], &Context { fed: false, ..*context }) { return Some(found); }
        // `bash <(curl …)`, `sh -c "$(curl …)"`
        if loads && (is_shell(name) || interprets(name) || matches!(name, "source" | ".")) && (context.given || rest.iter().any(|word| word.contains(UNKNOWN))) { return Some(LOADS); }
        self.scripts(first, rest, folders).or_else(|| self.files(name, rest, context))
    }

    /// The command that another program starts: from the first word that is one.
    fn wrapped(&self, name: &str, rest: &[&str], context: &Context) -> Option<&'static str> {
        // Behind these words only, else it is a name: `mise which claude`, `nix-shell -p gh`.
        let rest = if matches!(name, "mise" | "asdf" | "nix" | "nix-shell" | "poetry" | "pipenv" | "bundle") {
            let at = rest.iter().position(|word| matches!(*word, "exec" | "x" | "run" | "--" | "-c" | "--command" | "--run"))?;
            &rest[at + 1..]
        } else { rest };
        const STARTED: &[&str] = &["rm", "git", "gh", "find", "xargs", "env", "npm", "pnpm", "yarn", "npx", "cargo", "tmux", "dd", "cp", "mv", "tee", "sed", "ln", "install", "chmod", "unlink", "shred", "truncate", "gio", "psql", "mysql", "sqlite3", "redis-cli", "rails", "rake", "twine", "frag", "make", "cat", "timeout", "nohup"];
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

    /// Whether all are single files of the project, which frag can bring back.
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

    /// A file that the line writes.
    fn writes(&self, word: &str, folders: &[PathBuf]) -> Option<&'static str> {
        if word.is_empty() || word.bytes().all(|b| b.is_ascii_digit() || b == b'-') || ["/dev/null", "/dev/stdout", "/dev/stderr", "/dev/tty"].contains(&word) { return None; }
        let known = &word[..word.find([ANY, UNKNOWN]).map_or(word.len(), |at| word[..at].rfind('/').map_or(0, |at| at + 1))];
        if login(Path::new(word)) { return Some(LOGIN); }
        if known.is_empty() { return None; }
        folders.iter().any(|folder| self.outside.at(folder, known).is_none_or(|real| self.outside.keeps(&real) || login(&real))).then_some(KEEPS)
    }

    /// The files that a command names.
    fn files(&self, name: &str, rest: &[&str], context: &Context) -> Option<&'static str> {
        let folders = context.folders;
        if matches!(name, "echo" | "printf" | "export" | "local" | "declare") { return None; }
        // Names, sizes and times tell no login.
        if matches!(name, "ls" | "stat" | "du" | "file" | "test" | "[" | "[[" | "readlink" | "realpath" | "basename" | "dirname" | "eza" | "tree" | "cd") { return None; }
        // What a database is given by a file or a text can change it.
        let given = DATABASES.contains(&name) && (context.given || !context.texts.is_empty()) && !rest.iter().any(|word| word.contains("-readonly") || word.contains("mode=ro"));
        // `w` of sed writes a file.
        let notes = name == "sed" && rest.iter().any(|word| ["w /", "w ~"].iter().any(|part| word.contains(part)));
        let reads = only_reads(name, rest) && !given && !notes || interprets(name) && (!matches!(name, "perl" | "ruby") || only_reads(name, rest)) && self.only_reads_code(rest, context);
        let searches = matches!(name, "rg" | "ag") || matches!(name, "grep" | "egrep" | "fgrep" | "cp" | "zip" | "rsync" | "scp") && rest.iter().any(|word| word.starts_with('-') && !word.starts_with("--") && word.contains(['r', 'R', 'a']) || matches!(*word, "--recursive" | "--archive"))
            || name == "tar";
        // A search for a word of the code goes past the logins, one for logins does not.
        let nosy = matches!(name, "cp" | "zip" | "rsync" | "scp" | "tar") || rest.iter().any(|word| { let word = word.to_lowercase(); ["token", "secret", "passw", "credential", "api_key", "apikey", "api-key", "auth", "bearer", "private", "oauth", "sk-", "ghp_", ".*", "."].iter().any(|own| if own.len() < 3 { word == *own } else { word.contains(own) }) });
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
        if !reads && stands && folders.iter().skip(1).any(|folder| self.outside.keeps(folder)) { return Some(KEEPS); }
        for (at, word) in operands.iter().enumerate() {
            // `code` has read it.
            if interprets(name) && word.contains(|c: char| c.is_whitespace() || c == '(') { continue; }
            // A name with a space in it.
            if word.starts_with(['/', '~']) && word.contains(' ') && login(Path::new(word)) { return Some(LOGIN); }
            let written = !reads && match target { Some(target) => copies && word.ends_with(target) || name == "mv", None if packs => archive.is_some_and(|file| file == *word) && !tar('t', "--list"), None => !copies || at + 1 == operands.len() };
            for piece in word.split(|c: char| c.is_whitespace() || "=,:;'\"()<>|&{}[]".contains(c)).filter(|piece| !piece.is_empty()) {
                let piece = if piece.starts_with('-') { &piece[piece.char_indices().nth(2).map_or(piece.len(), |(at, _)| at)..] } else { piece };
                let rooted = piece.starts_with(['/', '~']) && !piece.starts_with("//");
                if piece.is_empty() || !rooted && !piece.contains('/') && !self.is_there(piece, folders) && !piece.contains(ANY) { continue; }
                // An address of the web is no path.
                if word.contains("://") && !word.contains("file://") && !word.contains("..") { continue; }
                if (rooted || self.is_there(piece, folders)) && login(Path::new(piece)) { return Some(LOGIN); }
                if piece.contains(ANY) && !piece.contains(UNKNOWN) && !matches!(name, "ls" | "find" | "fd" | "stat" | "du") && self.glob(piece, folders) { return Some(LOGIN); }
                let known = &piece[..piece.find([ANY, UNKNOWN]).map_or(piece.len(), |at| piece[..at].rfind('/').map_or(0, |at| at + 1))];
                if known.is_empty() { continue; }
                for folder in folders {
                    let Some(real) = self.real(folder, known) else { return Some(UNREADABLE) };
                    if (rooted || real.symlink_metadata().is_ok()) && login(&real) { return Some(LOGIN); }
                    if searches && !safe && known == piece && holds_login(self.outside, &real, hidden) { return Some(LOGIN); }
                    if written && self.outside.keeps(&real) { return Some(KEEPS); }
                    if matches!(name, "mv" | "chmod" | "chown") && self.outside.home().starts_with(&real) { return Some(KEEPS); }
                }
            }
        }
        // Without a folder it searches where it stands.
        let here = searches && operands.is_empty() && !matches!(name, "tar" | "cp" | "zip" | "rsync" | "scp");
        (here && !safe && folders.iter().any(|folder| holds_login(self.outside, folder, hidden))).then_some(LOGIN)
    }

    /// Whether a pattern finds a login.
    fn glob(&self, piece: &str, folders: &[PathBuf]) -> bool {
        let pattern = piece.strip_prefix("~/").map_or_else(|| piece.to_owned(), |rest| self.outside.home().join(rest).to_string_lossy().into_owned());
        folders.iter().any(|folder| {
            let place = Place { budget: self.place.budget.clone(), ..Place::new(folder.clone(), folder.clone(), &[]) };
            place.expand(&pattern).map_or(self.outside.home().join("").to_str().is_some_and(|home| pattern.starts_with(home)), |found| found.iter().any(|path| login(Path::new(path)) || self.outside.at(folder, path).is_some_and(|real| login(&real))))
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
                    if word.contains("unlink") || word.contains("rmdir") { return Some(DELETES); }
                    if let Some(found) = word.split('`').skip(1).step_by(2).find_map(|line| self.deeper(false).line(line)) { return Some(found); }
                }
            }
            if interprets(name) && let Some(found) = rest.iter().filter(|word| word.contains(char::is_whitespace) || word.contains('(')).find_map(|word| self.code(word)) { return Some(found); }
        }
        let file = if runner { rest.iter().copied().find(|word| !word.starts_with('-'))? } else if first.contains('/') { first } else { return None };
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
            let look = self.deeper(own);
            let found = if shell { look.line(&text) } else { look.code(&text) };
            // The project's own code reads its logins and may be long, as its tests do.
            if found.is_some_and(|found| !own || ![LOGIN, KEEPS, UNREADABLE].contains(&found)) { return found; }
        }
        None
    }

    /// Code of a language, by the best known names for what it does.
    fn code(&self, text: &str) -> Option<&'static str> {
        if self.depth > MAX_DEPTH || !self.place.budget.spend(text.len()) { return Some(UNREADABLE); }
        if deletes(text) && !self.tame { return Some(DELETES); }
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
            if writes && at_home && word.trim_start_matches('/').starts_with('.') && !word.contains("..") && self.outside.keeps(&self.outside.home().join(word.trim_start_matches('/'))) { return Some(KEEPS); }
            // Whose data is only read is not told from what is written, but the logs of the agents are read all the time.
            if writes && rooted && targets.as_ref().is_none_or(|targets| targets.contains(word)) && word.len() > 2 && !word.contains(".claude/projects") && !word.contains(".codex/sessions") && !word.contains("/dev/")
                && self.outside.at(Path::new("/"), word).is_some_and(|real| (real.starts_with(self.outside.home()) || real.symlink_metadata().is_ok()) && self.outside.keeps(&real)) { return Some(KEEPS); }
        }
        if ["requests.post(", "requests.put(", "requests.patch(", "requests.delete(", "method='POST'", "method=\"POST\"", "method: 'POST'", "method: \"POST\""].iter().any(|word| text.contains(word))
            && text.split("://").skip(1).any(|url| !here(url)) { return Some(PUBLISHES); }
        let starts = ["subprocess", "os.system", "os.popen", "child_process", "execSync", "spawn", "Popen", "Deno.Command", "system(", "exec(", "run(", "call(", "check_output", "os.exec", "os.execute", "spawn ", "Bun.$"].iter().any(|word| text.contains(word));
        if !starts { return None; }
        // Single words, however the code puts them together.
        let words = text.split(['\'', '"', '`']).filter(|part| part.len() < 200 && !part.contains('\n')).flat_map(str::split_whitespace).collect::<HashSet<_>>();
        let has = |own: &[&str]| own.iter().any(|word| words.contains(word));
        if words.iter().any(|word| AGENTS.contains(&base(word))) { return Some(AGENT); }
        if has(&["sudo", "pkexec", "doas"]) { return Some(SYSTEM); }
        if has(&["publish", "unpublish", "deploy", "gh", "vercel"]) || has(&["push"]) && has(&["git", "docker", "podman"]) { return Some(PUBLISHES); }
        if has(&["rm", "unlink", "shred"]) && !self.tame { return Some(DELETES); }
        if DATABASES.iter().any(|name| words.contains(name)) && drops(&format!("psql {text}")) { return Some(DROPS); }
        // `["git", "push"]` is `git push`.
        let joined = ["\", \"", "', '", "\",\"", "','"].iter().fold(text.to_owned(), |text, gap| text.replace(gap, " ")).replace("', ['", " ").replace("\", [\"", " ");
        joined.split(['\'', '"', '`', '\n']).find_map(|line| {
            let first = begins(&line.split_whitespace().collect::<Vec<_>>()).first().map(|word| base(word).to_owned())?;
            let known = AGENTS.contains(&&*first) || PROGRAMS.contains(&&*first) || matches!(&*first, "rm" | "sudo" | "pkexec" | "git" | "gh" | "npm" | "cargo" | "tmux" | "gio" | "bash" | "sh");
            if known { self.deeper(false).line(line) } else { None }
        })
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
        if !own && ["send", "paste", "pipe", "respawn", "source", "bind", "kill"].iter().any(|start| verb.starts_with(start)) { return Some(TYPES); }
        if !["send", "new", "split", "respawn", "run", "pipe"].iter().any(|start| verb.starts_with(start)) { return None; }
        let text = rest[1..].iter().filter(|word| !matches!(**word, "Enter" | "C-m" | "-l")).copied().collect::<Vec<_>>();
        let line = |text: &str| if text.contains(['\'', '"']) && text.matches(['\'', '"']).count() % 2 == 1 { None } else { self.deeper(false).line(text) };
        // `tmux neww git push`: the words behind its options are a command too.
        let mut at = 0;
        while let Some(word) = rest[1..].get(at).filter(|word| word.starts_with('-')) { at += if matches!(*word, "-t" | "-n" | "-s" | "-c" | "-e" | "-F" | "-x" | "-y" | "-l" | "-p") { 2 } else { 1 }; }
        let words = rest[1..].get(at..).unwrap_or_default();
        text.iter().filter(|word| word.contains(char::is_whitespace)).find_map(|word| line(word))
            .or_else(|| if verb.starts_with("send") || words.len() < 2 { None } else { line(&words.join(" ")) })
            .or_else(|| text.iter().any(|word| AGENTS.contains(&base(word)) && !word.contains('/')).then_some(AGENT))
    }
}

fn begins_any(parts: &Parts, is: impl Fn(&[&str]) -> bool) -> bool {
    parts.commands.iter().any(|words| is(&words.iter().map(|word| word[0].as_str()).collect::<Vec<_>>()))
}

/// Commands of an agent that only show something.
fn agent_reads(rest: &[&str]) -> bool {
    matches!(rest, ["mcp" | "plugin" | "plugins", "list" | "get", ..] | ["models", ..] | ["login" | "auth", "status", ..] | ["doctor"]) || rest.iter().any(|word| matches!(*word, "--help" | "--version"))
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
    let letters = |letters: &[char]| rest.iter().any(|word| word.starts_with('-') && !word.starts_with("--") && word.contains(letters));
    let dry = has(&["--dry-run"]) || letters(&['n']);
    match verb {
        "push" => (!dry).then_some(PUBLISHES),
        "send-email" | "credential" | "daemon" | "svn" | "p4" => Some(PUBLISHES),
        "reset" => has(&["--hard", "--merge", "--keep"]).then_some(DISCARDS),
        "clean" => (!dry).then_some(DELETES),
        "checkout" => {
            let new = has(&["-b", "--orphan", "--track", "-t", "--detach"]);
            (has(&["-f", "--force", "--", "-B", "--ours", "--theirs", "-p", "--patch"]) || !new && rest.iter().any(|word| !word.starts_with('-') && (operands > 1 || there(word) || word.contains([UNKNOWN, ANY])))).then_some(DISCARDS)
        }
        "restore" => (!has(&["--staged", "-S"]) || has(&["--worktree", "-W"])).then_some(DISCARDS),
        "stash" => has(&["drop", "clear"]).then_some(DISCARDS),
        "branch" => (has(&["--force"]) || letters(&['D', 'f', 'M', 'C'])).then_some(DISCARDS),
        "tag" => rest.iter().enumerate().any(|(at, word)| (at == 0 || !matches!(rest[at - 1], "-m" | "-F")) && (matches!(*word, "--delete" | "--force") || matches!(*word, "-d" | "-f" | "-af" | "-fa" | "-sf" | "-fs" | "-afm" | "-fm"))).then_some(DISCARDS),
        "switch" => has(&["-f", "--force", "--discard-changes", "-C", "--force-create"]).then_some(DISCARDS),
        "rm" => (!has(&["--cached"]) && rest.iter().any(|word| *word == "--force" || word.starts_with('-') && !word.starts_with("--") && word.contains('f'))).then_some(DELETES),
        "remote" => (!rest.iter().all(|word| matches!(*word, "-v" | "--verbose" | "show" | "get-url" | "origin" | "upstream"))).then_some(SYSTEM),
        "config" => (!has(&["--get", "--get-all", "--get-regexp", "--list", "-l", "get", "list"]) && operands != 1 || has(&["-e", "--edit"])).then_some(SYSTEM),
        "submodule" => has(&["add"]).then_some(LOADS),
        "reflog" => has(&["expire", "delete"]).then_some(DISCARDS),
        "symbolic-ref" => (operands > 1 || has(&["-d", "--delete"])).then_some(DISCARDS),
        "update-index" => (!has(&["--refresh", "-q"])).then_some(SYSTEM),
        "update-ref" | "replace" | "gc" | "prune" | "filter-branch" | "filter-repo" => Some(DISCARDS),
        "hook" | "maintenance" => Some(SYSTEM),
        "fetch" | "pull" | "clone" => rest.iter().any(|word| word.starts_with("--upload-pack") || *word == "-u" && verb == "clone" || word.contains("ext::")).then_some(LOADS),
        verb => verb.contains(UNKNOWN).then_some(UNREADABLE),
    }
}

/// Everything on GitHub that is more than looking. The code of a pull request is a question of its own (`simpler::foreign_code`).
fn github(words: &[&str]) -> Option<&'static str> {
    // `gh -R a/b pr view`
    let words = if matches!(words.first(), Some(&("-R" | "--repo"))) { words.get(2..).unwrap_or_default() } else { words };
    let has = |options: &[&str]| words.iter().any(|word| options.contains(word));
    // A filter can show the environment.
    let filters = words.iter().enumerate().filter(|(at, word)| word.starts_with("--jq=") || word.starts_with("--template=") || word.starts_with("-q") || *at > 0 && matches!(words[at - 1], "-q" | "--jq" | "-t" | "--template")).map(|(_, word)| word);
    if filters.into_iter().any(|word| word.split(|c: char| !c.is_alphanumeric() && c != '_').any(|part| matches!(part, "env" | "ENV"))) { return Some(LOGIN); }
    let reads = match words {
        [] | ["--version" | "--help" | "help" | "version" | "status" | "search", ..] => true,
        ["auth", "status", ..] => !has(&["-t", "--show-token"]),
        ["secret", ..] => false,
        [_, "view" | "list" | "ls" | "status" | "diff" | "checks" | "watch" | "download" | "verify", ..] | ["pr", "checkout", ..] | ["co", ..] | ["repo", "clone", ..] => !words[1].contains(UNKNOWN),
        ["api", rest @ ..] => {
            // An option can hide in what is not known.
            if rest.iter().any(|word| word.starts_with(UNKNOWN)) { return Some(PUBLISHES); }
            let mut method = None;
            for (at, word) in rest.iter().enumerate() {
                let next = || rest.get(at + 1).copied();
                if *word == "--method" { method = next(); } else if let Some(name) = word.strip_prefix("--method=") { method = Some(name); }
                else if word.starts_with('-') && !word.starts_with("--") && let Some((_, name)) = word.split_once('X') { method = if name.is_empty() { next() } else { Some(name.trim_start_matches('=')) }; }
            }
            let fields = rest.iter().any(|word| word.starts_with("--field") || word.starts_with("--raw-field") || word.starts_with("--input") || word.starts_with("-f") || word.starts_with("-F"));
            let input = rest.iter().any(|word| word.starts_with("--input"));
            let asks = rest.iter().any(|word| word.trim_start_matches('/') == "graphql");
            if asks { fields && !input && method.is_none() && !rest.iter().any(|word| word.contains("mutation") || word.contains(UNKNOWN) || word.contains("=@")) }
            else { method.map_or(!fields, |method| matches!(method, "GET" | "get" | "HEAD")) }
        }
        _ => false,
    };
    (!reads).then_some(PUBLISHES)
}

/// Whether a program acts on the system, on another machine or with an account, and does not only show how something is.
fn system(name: &str, rest: &[&str]) -> bool {
    if !PROGRAMS.contains(&name) && name != "brightnessctl" { return false; }
    let verb = rest.iter().copied().find(|word| !word.starts_with('-')).unwrap_or_default();
    let has = |options: &[&str]| rest.iter().any(|word| options.contains(word));
    let shows = match name {
        "hyprctl" => matches!(verb, "activewindow" | "activeworkspace" | "animations" | "binds" | "clients" | "configerrors" | "cursorpos" | "decorations" | "devices" | "getoption" | "globalshortcuts" | "instances" | "layers" | "layouts"
            | "monitors" | "rollinglog" | "splash" | "systeminfo" | "version" | "workspaces" | "workspacerules") && !has(&["--batch"]),
        "swaymsg" => has(&["-t"]) && rest.iter().any(|word| word.starts_with("get_")),
        "systemctl" => matches!(verb, "status" | "show" | "cat" | "is-active" | "is-enabled" | "is-failed" | "list-units" | "list-timers" | "list-unit-files" | "list-sockets" | "list-dependencies" | "list-jobs" | "is-system-running") || verb.is_empty(),
        "loginctl" => matches!(verb, "" | "list-sessions" | "show-session" | "session-status" | "show-user" | "user-status"),
        "docker" | "podman" => matches!(verb, "ps" | "images" | "logs" | "version" | "info" | "top" | "stats" | "inspect") || matches!(rest, ["compose", "ps" | "logs" | "images" | "version" | "ls" | "config", ..] | ["image" | "container" | "volume" | "network", "ls" | "inspect", ..]),
        "docker-compose" | "podman-compose" => matches!(verb, "ps" | "images" | "logs" | "version" | "top" | "config"),
        "pacman" | "yay" | "paru" => rest.iter().filter(|word| word.starts_with('-') && !word.starts_with("--")).all(|word| word.starts_with("-Q") || word.starts_with("-F") && !word.contains('y')
            || word.starts_with("-S") && word.len() > 2 && word[2..].chars().all(|letter| "silgq".contains(letter))) && rest.first().is_some_and(|word| word.starts_with('-') && word.len() > 1) && !rest.iter().any(|word| word.starts_with("--") && *word != "--color=never"),
        "apt" | "apt-get" | "dnf" | "flatpak" | "snap" => matches!(verb, "list" | "search" | "show" | "info"),
        "gsettings" => matches!(verb, "get" | "list-keys" | "list-schemas" | "list-recursively" | "range" | "describe"),
        "dconf" => matches!(verb, "read" | "list" | "dump"),
        "crontab" => rest == ["-l"],
        "nc" | "ncat" | "netcat" => rest.iter().any(|word| word.starts_with("-z") || word.starts_with("-vz") || word.starts_with("-zv")),
        "kubectl" => matches!(verb, "get" | "describe" | "logs" | "version" | "top" | "explain") && !rest.iter().any(|word| word.contains("secret")),
        "terraform" => matches!(verb, "plan" | "validate" | "fmt" | "version" | "providers"),
        "timedatectl" | "hostnamectl" | "localectl" => matches!(verb, "" | "status" | "show") || verb.starts_with("list-"),
        "nmcli" => rest.is_empty() || matches!(verb, "general" | "device" | "connection") && !has(&["up", "down", "modify", "delete", "add", "connect", "disconnect", "edit", "-s", "--show-secrets", "reload", "import", "export", "wifi"]),
        "sysctl" => !rest.iter().any(|word| word.contains('=') || matches!(*word, "-w" | "-p" | "--write" | "--load" | "--system")),
        "busctl" => matches!(verb, "list" | "status" | "tree" | "introspect" | "get-property"),
        // Only copies on this computer.
        "rsync" => !rest.iter().any(|word| !word.starts_with('-') && word.contains(':') || matches!(*word, "-e") || word.starts_with("--rsh") || word.starts_with("--rsync-path")),
        _ => rest.iter().any(|word| matches!(*word, "--version" | "--help")) || rest.is_empty() && !matches!(name, "gpg" | "sftp" | "ssh"),
    };
    !shows
}
