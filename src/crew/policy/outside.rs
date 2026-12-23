//! What a command or an edit outside the project comes near to. In `auto` the check of the agent itself decides about
//! ordinary files and programs of the user. Private places, what starts programs by itself, accounts and the system are
//! never left to it, and neither is what frag cannot tell from them.
//!
//! Unlike the plain grammar this reads any shell text, so it is loose where that makes the answer stricter.

use super::{ANY, MAX_ENTRIES, Place, SHELLS, below, guarded, resolve, starts_nothing};
use crate::crew::policy::Class;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read as _;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Text that only the running shell knows. No control character stands in a word otherwise.
const UNKNOWN: char = '\u{2}';
const MAX_DEPTH: usize = 6;
/// Values of one word, folders a command may stand in, words of one line, and bytes of one word.
const MAX_VALUES: usize = 32;
const MAX_FOLDERS: usize = 24;
const MAX_WORDS: usize = 20_000;
const MAX_WORD: usize = 256 * 1024;
const MAX_SCRIPT: u64 = 32 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Reach {
    Ordinary,
    /// It may be a protected place.
    Doubt,
    Protected,
    /// A script that publishes, deletes or starts an agent.
    Sensitive,
}

/// Names that are private or start programs wherever they stand.
const NAMES: &[&str] = &[
    ".ssh", ".aws", ".gnupg", ".kube", ".password-store", ".netrc", ".pgpass", ".pypirc", ".git-credentials", ".gitconfig",
    ".vault-token", ".bash_history", ".zsh_history", ".bashrc", ".bash_profile", ".bash_login", ".bash_logout", ".bash_aliases",
    ".profile", ".zshrc", ".zshenv", ".zprofile", ".zlogin", ".zlogout", ".xinitrc", ".xprofile", ".xsession", "authorized_keys",
    "id_rsa", "id_ed25519", "id_ecdsa", "id_dsa",
];
/// The same for names that follow each other.
const PAIRS: &[&str] = &[
    ".config/autostart", ".config/systemd", ".config/environment.d", ".config/fish", ".config/frag", ".config/gh", ".config/git",
    ".local/bin", ".local/share/frag", ".local/state/frag", ".local/share/keyrings", ".local/share/systemd", ".local/share/applications",
    "library/launchagents", "library/keychains",
];
/// Settings that may be read outside the project. Most of the others can hold a login, and all of them can name programs to start.
const READABLE: &[&str] = &[
    "hypr", "waybar", "omarchy", "alacritty", "foot", "kitty", "ghostty", "tmux", "nvim", "btop", "fastfetch", "mako", "walker",
    "starship.toml", "mimeapps.list",
];
/// Programs that act on the system, on another machine or with an account of the user.
const PROGRAMS: &[&str] = &[
    "systemctl", "systemd-run", "run0", "loginctl", "launchctl", "crontab", "chsh", "visudo", "usermod", "useradd", "docker", "podman",
    "kubectl", "helm", "terraform", "aws", "gcloud", "az", "ssh", "scp", "sftp", "rsync", "ftp", "telnet", "nc", "ncat", "netcat",
    "socat", "nmap", "apt", "apt-get", "dnf", "yum", "pacman", "yay", "paru", "apk", "snap", "flatpak", "secret-tool", "ssh-add",
    "ssh-keygen", "ssh-copy-id", "gpg", "gpg2", "kwallet-query", "gopass", "hyprctl", "swaymsg", "wtype", "ydotool", "xdotool",
    "gsettings", "dconf", "nmcli", "sysctl", "iptables", "nft", "busctl", "dbus-send", "gdbus", "sendmail", "msmtp", "twine", "glab", "heroku",
];
/// Such programs with names that are also ordinary words: only where a command begins.
const FIRST: &[&str] = &["at", "batch", "mount", "umount", "passwd", "pass", "op", "bw"];
/// A program and what makes it one of these.
const WITH: &[(&[&str], &[&str])] = &[
    (&["cargo"], &["login", "logout", "owner", "yank", "install", "uninstall"]),
    (&["npm", "pnpm", "yarn", "bun"], &["login", "logout", "adduser", "token", "access", "owner", "link", "unpublish", "deprecate", "dist-tag", "-g", "--global", "global"]),
    (&["go", "gem", "brew", "pipx", "make", "just"], &["install", "uninstall", "inject"]),
    (&["uv"], &["tool"]),
    (&["mise"], &["-g", "--global"]),
    (&["curl"], &["-K", "--config", "-n", "--netrc", "--netrc-file", "--netrc-optional"]),
    (&["shopt", "setopt"], &["dotglob", "extglob", "globdots", "globstar"]),
];
/// What git does with its settings, with its other repositories, and what it cannot take back.
const GIT: &[&str] = &[
    "config", "remote", "submodule", "update-ref", "symbolic-ref", "replace", "gc", "prune", "filter-branch", "reflog", "update-index",
    "credential", "hook", "daemon", "send-email", "maintenance",
];
/// Commands that only show how something is.
const SHOWS: &[(&str, &[&str])] = &[
    ("hyprctl", &["activewindow", "activeworkspace", "binds", "clients", "configerrors", "devices", "instances", "layers", "monitors", "version", "workspaces"]),
    ("systemctl", &["status", "is-active", "is-enabled", "is-failed", "list-units", "list-timers", "list-unit-files"]),
    ("docker", &["ps", "images", "version", "info", "top", "stats"]),
    ("podman", &["ps", "images", "version", "info", "top", "stats"]),
];
/// Hidden files of a project that hold no login, for reading.
const HARMLESS: &[&str] = &[
    ".gitignore", ".gitattributes", ".gitmodules", ".github", ".gitlab-ci.yml", ".editorconfig", ".dockerignore", ".ignore", ".rgignore", ".nvmrc",
    ".node-version", ".python-version", ".prettierrc", ".prettierignore", ".eslintrc", ".eslintrc.json", ".eslintrc.js", ".eslintignore",
    ".rustfmt.toml", ".clippy.toml", ".env.example", ".env.sample", ".env.template",
];
/// Source code is named after what it is about, such as `token.rs`.
const CODE: &[&str] = &[
    "rs", "py", "js", "mjs", "cjs", "ts", "tsx", "jsx", "go", "java", "kt", "c", "h", "cc", "cpp", "hpp", "rb", "php", "swift", "lua", "css",
    "scss", "html", "vue", "svelte",
];
const INTERPRETERS: &[&str] = &["node", "deno", "bun", "perl", "ruby", "php", "lua", "source", "."];

/// Whether any part of a path has a name that is protected everywhere.
fn named(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    let parts = || path.split('/').filter(|part| !matches!(*part, "" | "."));
    let own = |part: &str| NAMES.contains(&part) || [".claude.json", ".claude-", ".codex-"].iter().any(|start| part.starts_with(start)) && !part.ends_with("-plugin");
    let joined = format!("/{}/", parts().collect::<Vec<_>>().join("/"));
    parts().any(own) || guarded(Path::new(&path)) || PAIRS.iter().any(|pair| joined.contains(&format!("/{pair}/")))
}

/// Names of keys and logins in any folder.
fn credential(name: &str) -> bool {
    let name = name.to_lowercase();
    let end = name.rsplit_once('.').map_or("", |(_, end)| end);
    NAMES.contains(&&*name) || [".env", ".claude.json", "id_rsa", "id_ed25519", "id_ecdsa"].iter().any(|start| name.starts_with(start)) && !HARMLESS.contains(&&*name)
        || matches!(end, "pem" | "key" | "p12" | "pfx" | "kdbx" | "keystore" | "jks" | "gpg")
        || matches!(&*name, "auth.json" | "hosts.yml" | "rclone.conf" | ".npmrc" | "credentials" | "credentials.json" | "credentials.toml" | "keyrings" | "secrets"
            | "secrets.json" | "secrets.toml" | "secrets.yml" | "secrets.yaml" | "cookies" | "cookies.sqlite")
}

/// Names that keys, logins and what starts programs may have in any folder.
fn suspicious(real: &Path) -> bool {
    let name = real.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    let end = name.rsplit_once('.').map_or("", |(_, end)| end);
    !CODE.contains(&end) && ["token", "secret", "credential", "password", "cookies"].iter().any(|part| name.contains(part))
        || matches!(end, "desktop" | "service" | "timer" | "socket") || real.iter().any(|part| credential(&part.to_string_lossy()))
}

/// How a command searches folders.
#[derive(Debug, Clone, Copy)]
pub(super) struct Search { pub hidden: bool, pub git: bool, pub links: bool }

pub(super) fn home(closed: &[PathBuf]) -> Option<PathBuf> {
    let is_home = |home: &&Path| [".ssh", ".aws", ".gnupg", ".codex", ".agents"].iter().all(|name| closed.contains(&home.join(name)));
    resolve(Path::new(""), closed.iter().filter_map(|place| place.parent()).find(is_home)?)
}

/// Whether the settings of a repository name no program that git would start to show something.
fn quiet_config(config: &Path) -> bool {
    let mut text = String::new();
    let read = fs::File::open(config).and_then(|file| file.take(MAX_SCRIPT + 1).read_to_string(&mut text));
    if read.is_err() || text.len() as u64 > MAX_SCRIPT { return false; }
    let mut section = String::new();
    text.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with(['#', ';'])).all(|line| {
        if let Some(name) = line.strip_prefix('[') {
            let Some(name) = name.strip_suffix(']') else { return false };
            section = name.split([' ', '.']).next().unwrap_or_default().to_ascii_lowercase();
            return true;
        }
        let key = line.split(['=', ' ', '\t']).next().unwrap_or_default().to_ascii_lowercase();
        !line.ends_with('\\') && match &*section {
            "branch" | "user" | "pull" | "push" | "fetch" | "init" | "color" | "advice" => true,
            "core" => matches!(&*key, "repositoryformatversion" | "filemode" | "bare" | "logallrefupdates" | "ignorecase" | "precomposeunicode"
                | "symlinks" | "autocrlf" | "safecrlf" | "eol" | "quotepath"),
            "remote" => matches!(&*key, "url" | "pushurl" | "fetch" | "tagopt" | "prune" | "gh-resolved"),
            "extensions" => key == "objectformat",
            _ => false,
        }
    })
}

fn writable(path: &Path) -> bool {
    let there = path.ancestors().find(|path| path.symlink_metadata().is_ok()).unwrap_or(Path::new("/"));
    std::ffi::CString::new(there.as_os_str().as_bytes()).is_ok_and(|path| unsafe { libc::access(path.as_ptr(), libc::W_OK) } == 0)
}

pub(super) struct Outside<'a> {
    project: &'a Path,
    closed: &'a [PathBuf],
    home: PathBuf,
    /// Whether what lies in the project is as good as it is anywhere else. Not in a crew of the home folder.
    inside: bool,
    temp: Vec<PathBuf>,
    /// Folders of programs, and where links in the settings of the user lead.
    starts: Vec<PathBuf>,
    /// The commands only read.
    pub reads: bool,
}

impl<'a> Outside<'a> {
    /// None if the home folder is not known: then nothing outside is ordinary.
    pub fn new(project: &'a Path, closed: &'a [PathBuf]) -> Option<Self> {
        let home = home(closed)?;
        let real = |path: PathBuf| resolve(Path::new(""), &path);
        let temp = [std::env::temp_dir(), "/tmp".into(), "/var/tmp".into()].into_iter().filter_map(real).collect();
        let programs = std::env::var_os("PATH").map(|all| std::env::split_paths(&all).collect::<Vec<_>>()).unwrap_or_default();
        let links = |folder: &Path, hidden: bool| fs::read_dir(folder).into_iter().flatten().flatten().take(2_000)
            .filter(|entry| !hidden || entry.file_name().as_bytes().starts_with(b"."))
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_symlink())).map(|entry| entry.path()).collect::<Vec<_>>();
        let starts = programs.into_iter().filter(|path| path.is_absolute()).chain(links(&home, true)).chain(links(&home.join(".config"), false))
            .filter_map(real).filter(|place| below(place, &home) && !below(&home, place)).collect();
        let inside = !closed.iter().any(|place| below(place, project) || below(project, place));
        Some(Self { project, closed, home, inside, temp, starts, reads: false })
    }

    /// What a real path is.
    fn place(&self, real: &Path) -> Reach {
        if self.closed.iter().any(|place| below(real, place)) { return Reach::Protected; }
        let holds = |real: &Path| self.closed.iter().any(|place| below(place, real));
        if self.inside && let Ok(rest) = real.strip_prefix(self.project) {
            return if named(&rest.to_string_lossy()) { Reach::Protected } else { Reach::Ordinary };
        }
        if named(&real.to_string_lossy()) { return Reach::Protected; }
        if holds(real) || suspicious(real) { return Reach::Doubt; }
        let ordinary = if below(real, &self.home) {
            let parts = real.components().skip(self.home.components().count()).map(|part| part.as_os_str().to_string_lossy()).collect::<Vec<_>>();
            let hidden = |parts: &[std::borrow::Cow<str>]| parts.iter().any(|part| part.starts_with('.') && !(self.reads && HARMLESS.contains(&&**part)));
            let settings = self.reads && matches!(&parts[..], [config, name, rest @ ..] if config == ".config" && READABLE.contains(&&**name) && !hidden(rest));
            let known = settings || !hidden(&parts) && !matches!(parts[0].to_ascii_lowercase().as_str(), "bin" | "library");
            // Also a folder that has one of them in it.
            known && (self.reads || !self.starts.iter().any(|place| below(real, place) || below(place, real)))
        } else if let Some(temp) = self.temp.iter().find(|temp| below(real, temp)) {
            // Sockets of an ssh agent and private folders of services lie there too.
            let private = |part: &str| part.starts_with('.') || part.starts_with("ssh-") || part.starts_with("systemd-private");
            !real.components().skip(temp.components().count()).any(|part| private(&part.as_os_str().to_string_lossy()))
        } else {
            // Nobody but root can change these, and what is private there cannot be read.
            ["/usr", "/etc", "/opt"].iter().any(|place| real.starts_with(place)) && !writable(real)
        };
        if ordinary { Reach::Ordinary } else { Reach::Doubt }
    }

    /// A path as a tool of an agent names it, from the real folder `base`.
    pub fn path(&self, base: &Path, path: &Path) -> Reach {
        let Some(text) = path.to_str() else { return Reach::Doubt };
        if named(text) && !self.is_project_name(text) { return Reach::Protected; }
        let path = self.expand_home(text);
        if path.to_str().is_some_and(|path| path.starts_with('~')) { return Reach::Doubt; }
        if ["null", "zero", "stdin", "stdout", "stderr", "tty", "random", "urandom"].iter().any(|name| text.strip_prefix("/dev/") == Some(name)) { return Reach::Ordinary; }
        let Some(real) = resolve(base, &path) else { return Reach::Doubt };
        // Such a folder is not there, and only root can make one: it is an address of a web page.
        if real.components().nth(1).is_some_and(|first| Path::new("/").join(first).symlink_metadata().is_err()) { return Reach::Ordinary; }
        self.place(&real)
    }

    /// What commands that only read come near to. None: a check of the agent has to say more.
    pub fn read(&self, places: &Place) -> Option<Class> {
        // In the project all may be read, as by its other commands.
        let own = |real: &Path| self.inside && real.starts_with(self.project);
        let (mut worst, mut away) = (Reach::Ordinary, false);
        let root = Path::new("/");
        for (path, search) in places.seen.borrow().iter().filter(|(path, _)| !resolve(root, path).is_some_and(|real| own(&real))) {
            away = true;
            if self.path(root, path) != Reach::Ordinary { return Some(Class::Protected); }
            if let Some(search) = search { worst = worst.max(self.search(root, path, *search)); }
        }
        if worst >= Reach::Protected { return Some(Class::Protected); }
        let quiet = worst == Reach::Ordinary && places.repositories.borrow().iter().all(|folder| own(folder) || self.repository(folder));
        quiet.then_some(if away { Class::ReadOutside } else { Class::Look })
    }

    /// What a search finds in a folder: `Doubt` also if there is too much to look at.
    pub fn search(&self, base: &Path, path: &Path, search: Search) -> Reach {
        let Some(real) = path.to_str().and_then(|text| resolve(base, &self.expand_home(text))) else { return Reach::Doubt };
        let (mut left, mut worst, mut folders) = (MAX_ENTRIES, Reach::Ordinary, vec![real]);
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(&folder).into_iter().flatten().flatten() {
                if left == 0 { return Reach::Doubt; }
                left -= 1;
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with('.') && !search.hidden || name == ".git" && !search.git { continue; }
                if credential(&name) { return Reach::Protected; }
                if name.starts_with('.') && !HARMLESS.contains(&&*name) || suspicious(Path::new(&*name)) { worst = Reach::Doubt; }
                match entry.file_type() {
                    Ok(kind) if kind.is_dir() => folders.push(entry.path()),
                    Ok(kind) if kind.is_symlink() && search.links => {
                        let found = resolve(&folder, Path::new(&entry.file_name())).map_or(Reach::Doubt, |real| self.place(&real));
                        // A folder behind it would have to be searched too.
                        worst = worst.max(if entry.path().is_dir() { found.max(Reach::Doubt) } else { found });
                        if worst >= Reach::Protected { return worst; }
                    }
                    Ok(_) => {}
                    Err(_) => worst = worst.max(Reach::Doubt),
                }
            }
        }
        worst
    }

    /// Whether git may show something of the repository around a folder: its settings and hooks can start programs.
    fn repository(&self, folder: &Path) -> bool {
        for folder in folder.ancestors() {
            let git = folder.join(".git");
            let Ok(meta) = git.symlink_metadata() else {
                // The folder itself can be a repository.
                if folder.join("HEAD").symlink_metadata().is_ok() && folder.join("objects").exists() { return false; }
                continue;
            };
            let common = if meta.is_dir() && !git.join("commondir").exists() { git } else if meta.is_file() {
                // A worktree names its folder in the repository.
                let own = fs::read_to_string(&git).ok().and_then(|text| resolve(folder, Path::new(text.trim().strip_prefix("gitdir:")?.trim())));
                let Some(own) = own.filter(|own| fs::read_to_string(own.join("commondir")).is_ok_and(|text| text.trim() == "../..")) else { return false };
                let Some(common) = own.ancestors().nth(2).filter(|common| common.ends_with(".git") && own.starts_with(common.join("worktrees"))) else { return false };
                common.to_path_buf()
            } else { return false };
            let place = |folder: &Path| self.place(folder) == Reach::Ordinary;
            // Git also asks the repositories in it, each with settings of its own.
            return folder.join(".gitmodules").symlink_metadata().is_err() && place(folder) && common.parent().is_some_and(place) && quiet_config(&common.join("config"))
                && common.join("hooks/post-index-change").symlink_metadata().is_err();
        }
        true
    }

    /// The project may lie in a folder with such a name, and everything in it would have it too.
    fn is_project_name(&self, text: &str) -> bool {
        self.inside && Path::new(text).strip_prefix(self.project).is_ok_and(|rest| !named(&rest.to_string_lossy()))
    }

    /// The worst place that a line comes near to. `scripts`: files that it runs are read too.
    pub fn line(&self, place: &Place, text: &str, scripts: bool) -> Reach {
        // The whole text without any grammar first, only for names that need no context.
        if self.text(text, &[], false) == Reach::Protected { return Reach::Protected; }
        let repeats = ["while", "until", "for ", "()", "function"].iter().any(|word| text.contains(word));
        let new = |vars| Shell { outside: self, place, vars, commands: Vec::new(), texts: Vec::new(), bodies: Vec::new(), repeats, worst: Reach::Ordinary };
        // Twice, because a variable can be used above the place where it is set.
        let mut shell = new(HashMap::new());
        shell.read(text, 0);
        shell.unfold();
        shell = new(shell.vars);
        shell.read(text, 0);
        shell.judge(scripts)
    }

    fn expand_home(&self, text: &str) -> PathBuf {
        match text.strip_prefix('~') {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => self.home.join(rest.trim_start_matches('/')),
            _ => text.into(),
        }
    }

    /// Words of a text that is no shell command: code, or what a file will hold. Its paths need not be paths. In `code` the
    /// names of programs count too, but for words of a language and `hyprctl`, which scripts ask about their windows.
    fn text(&self, text: &str, folders: &[PathBuf], code: bool) -> Reach {
        if pieces(text).any(|word| word.contains("/.") && named(word) && !self.is_project_name(word)) { return Reach::Protected; }
        let text = without_urls(text);
        let (mut worst, mut seen) = (Reach::Ordinary, HashSet::new());
        if ["homedir", "expanduser", "Path.home", "getpwuid"].iter().any(|word| text.contains(word)) { worst = Reach::Doubt; }
        let plain = text.replace(['\'', '"', '\\'], "");
        for text in [&text, &plain] {
            for word in pieces(text).filter(|word| word.len() > 1) {
                if !seen.insert(word) { continue; }
                let first = word.split('/').next().unwrap_or_default();
                let found = if named(word) && !self.is_project_name(word) {
                    Reach::Protected
                } else if code && word.len() > 2 && !matches!(word, "snap" | "helm" | "hyprctl") && PROGRAMS.contains(&word) || first == "HOME" || first.ends_with(".HOME") {
                    Reach::Doubt
                } else if word.starts_with('~') {
                    if word.contains('/') { self.path(Path::new("/"), Path::new(word)) } else { Reach::Ordinary }
                } else if word.starts_with('/') {
                    // As in `'/../server.js'` or `url === '/'`.
                    if word.split('/').all(|part| matches!(part, "" | "." | "..")) { Reach::Ordinary } else { self.path(Path::new("/"), Path::new(word)) }
                } else if word.split('/').any(|part| part == "..") {
                    // From where it starts is not known, so only a hit counts.
                    folders.iter().map(|folder| self.path(folder, Path::new(word))).max().filter(|reach| *reach == Reach::Protected).unwrap_or(Reach::Ordinary)
                } else {
                    Reach::Ordinary
                };
                worst = worst.max(found);
                if worst == Reach::Protected { return worst; }
            }
        }
        worst
    }
}

/// Parts of a text that can be a path or a name.
fn pieces(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric() && !"_-./~".contains(c)).filter(|word| !word.is_empty())
}

/// An address of the web is no path, but `file://` is one.
fn without_urls(text: &str) -> String {
    let (mut out, mut rest) = (String::new(), text);
    while let Some(at) = rest.find("://") {
        let start = rest[..at].rfind(|c: char| !c.is_ascii_alphanumeric()).map_or(0, |at| at + rest[at..].chars().next().map_or(1, char::len_utf8));
        out.push_str(&rest[..start]);
        out.push(' ');
        let after = &rest[at + 3..];
        if rest[start..at].eq_ignore_ascii_case("file") { rest = after; continue; }
        rest = &after[after.find(|c: char| c.is_whitespace() || "'\"`<>);,".contains(c)).unwrap_or(after.len())..];
    }
    out + rest
}

/// All that a word can be, once for each value of its variables.
type Word = Vec<String>;

struct Shell<'a> {
    outside: &'a Outside<'a>,
    place: &'a Place,
    vars: HashMap<String, Vec<String>>,
    commands: Vec<Vec<Word>>,
    /// Quoted words with more than one word in them, and texts for a program or a file.
    texts: Vec<String>,
    /// Here-documents, which a shell of the line can run.
    bodies: Vec<String>,
    /// A loop or a function can change the folder more than once.
    repeats: bool,
    worst: Reach,
}

/// The words of the command that is being read.
#[derive(Default)]
struct Open { words: Vec<Word>, word: Option<Word>, heres: Vec<(String, bool, bool)> }

impl Open {
    fn push(&mut self, text: &str) { self.word.get_or_insert_with(|| vec![String::new()]).iter_mut().for_each(|word| word.push_str(text)); }
}

/// The length of a text up to the `close` that ends it.
fn closed_by(text: &str, open: char, close: char) -> Option<usize> {
    let (mut depth, mut quote, mut escaped) = (0, None, false);
    for (at, c) in text.char_indices() {
        if escaped { escaped = false; continue; }
        match c {
            '\\' if quote != Some('\'') => escaped = true,
            '\'' | '"' if quote.is_none() => quote = Some(c),
            _ if quote == Some(c) => quote = None,
            _ if quote.is_some() => {}
            _ if c == open => depth += 1,
            _ if c == close && depth == 0 => return Some(at),
            _ if c == close => depth -= 1,
            _ => {}
        }
    }
    None
}

/// Where text between double quotes ends. A command in it has quotes of its own.
fn quote_end(text: &str) -> Option<usize> {
    let mut at = 0;
    while let Some(c) = text[at..].chars().next() {
        match c {
            '"' => return Some(at),
            '\\' => at += 1 + text[at + 1..].chars().next().map_or(0, char::len_utf8),
            '`' => at += 2 + text[at + 1..].find('`')?,
            '$' if text[at + 1..].starts_with('(') => at += 3 + closed_by(&text[at + 2..], '(', ')')?,
            _ => at += c.len_utf8(),
        }
    }
    None
}

fn is_name(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn base(word: &str) -> &str { word.rsplit('/').next().unwrap_or(word) }

fn is_shell(word: &str) -> bool { SHELLS.contains(&word) || matches!(base(word), "bash" | "sh" | "zsh" | "dash" | "fish" | "ksh") }

impl Shell<'_> {
    fn doubt(&mut self) { self.worst = self.worst.max(Reach::Doubt); }

    /// Splits a shell text into commands. What it cannot follow is a doubt.
    fn read(&mut self, text: &str, depth: usize) {
        if depth > MAX_DEPTH { return self.doubt(); }
        let (mut rest, mut open) = (text, Open::default());
        while let Some(c) = rest.chars().next() {
            rest = &rest[c.len_utf8()..];
            match c {
                '\n' => { self.end(&mut open); rest = self.heres(&mut open, rest, depth); }
                ';' | '|' | '&' | '(' | ')' => self.end(&mut open),
                _ if c.is_whitespace() => self.close(&mut open),
                '#' if open.word.is_none() => rest = rest.find('\n').map_or("", |end| &rest[end..]),
                '<' if rest.starts_with('<') && !rest.starts_with("<<") => {
                    self.close(&mut open);
                    let tabs = rest[1..].starts_with('-');
                    rest = rest[1 + usize::from(tabs)..].trim_start_matches([' ', '\t']);
                    let end = rest.find(|c: char| c.is_whitespace() || ";|&<>()".contains(c)).unwrap_or(rest.len());
                    let name = rest[..end].replace(['\'', '"', '\\'], "");
                    open.heres.push((name.clone(), name.len() < end, tabs));
                    rest = &rest[end..];
                }
                '<' | '>' => {
                    // The number of what is redirected is no word.
                    if open.word.as_ref().is_some_and(|word| word[0].bytes().all(|b| b.is_ascii_digit())) { open.word = None; }
                    self.close(&mut open);
                    rest = rest.trim_start_matches(['<', '>', '&', '|']);
                }
                '\\' => if let Some(next) = rest.chars().next() {
                    rest = &rest[next.len_utf8()..];
                    if next != '\n' { open.push(next.encode_utf8(&mut [0; 4])); }
                },
                '\'' => {
                    let Some((body, after)) = rest.split_once('\'') else { return self.doubt() };
                    open.push(body);
                    rest = after;
                }
                '"' => {
                    let Some(end) = quote_end(rest) else { return self.doubt() };
                    open.push("");
                    self.expanded(&rest[..end], &mut open, depth);
                    rest = &rest[end + 1..];
                }
                '$' => rest = self.dollar(rest, &mut open, depth, false),
                '`' => {
                    let Some((body, after)) = rest.split_once('`') else { return self.doubt() };
                    self.read(body, depth + 1);
                    open.push(&UNKNOWN.to_string());
                    rest = after;
                }
                '*' | '?' => open.push(&ANY.to_string()),
                '[' | '{' => {
                    let close = if c == '[' { ']' } else { '}' };
                    let end = rest.find(|c: char| c.is_whitespace() || c == close).filter(|end| *end > 0 && rest[*end..].starts_with(close));
                    match end {
                        Some(end) if c == '[' || rest[..end].contains(',') || rest[..end].contains("..") => {
                            // Every part of `{a,b}` may hold more than a name.
                            if rest[..end].contains(['/', '$', '`']) || c == '{' && rest[..end].split(',').any(|part| part.starts_with('.')) { self.doubt(); }
                            open.push(&ANY.to_string());
                            rest = &rest[end + 1..];
                        }
                        _ if c == '{' && open.word.is_none() => self.end(&mut open),
                        _ => open.push(c.encode_utf8(&mut [0; 4])),
                    }
                }
                '}' if open.word.is_none() => self.end(&mut open),
                _ => open.push(c.encode_utf8(&mut [0; 4])),
            }
        }
        self.end(&mut open);
        // The text of a here-document that never begins.
        if !open.heres.is_empty() { self.doubt(); }
    }

    /// Text between double quotes, or of a here-document whose end is not quoted.
    fn expanded(&mut self, text: &str, open: &mut Open, depth: usize) {
        let mut rest = text;
        while let Some(at) = rest.find(['$', '`', '\\']) {
            open.push(&rest[..at]);
            let c = rest.as_bytes()[at];
            rest = &rest[at + 1..];
            match c {
                b'\\' => if let Some(next) = rest.chars().next() {
                    if !"$`\"\\\n".contains(next) { open.push("\\"); }
                    if next != '\n' { open.push(next.encode_utf8(&mut [0; 4])); }
                    rest = &rest[next.len_utf8()..];
                },
                b'`' => {
                    let Some((body, after)) = rest.split_once('`') else { return self.doubt() };
                    self.read(body, depth + 1);
                    open.push(&UNKNOWN.to_string());
                    rest = after;
                }
                _ => rest = self.dollar(rest, open, depth, true),
            }
        }
        open.push(rest);
    }

    /// What follows a `$`. Gives the text behind it.
    fn dollar<'t>(&mut self, rest: &'t str, open: &mut Open, depth: usize, quoted: bool) -> &'t str {
        let unknown = UNKNOWN.to_string();
        if let Some(inner) = rest.strip_prefix("((") {
            let Some(end) = inner.find("))") else { self.doubt(); return "" };
            // It can be commands in brackets as well.
            self.read(&inner[..end], depth + 1);
            open.push("0");
            return &inner[end + 2..];
        }
        if let Some(inner) = rest.strip_prefix('(') {
            let Some(end) = closed_by(inner, '(', ')') else { self.doubt(); return "" };
            let line = inner[..end].trim();
            self.read(line, depth + 1);
            let words = line.split_whitespace().collect::<Vec<_>>();
            match words[..] {
                ["mktemp", ref options @ ..] if options.iter().all(|option| matches!(*option, "-d" | "-q" | "-u" | "--directory")) => open.push("/tmp/new"),
                ["pwd"] => open.push("."),
                ["git", "rev-parse", "--show-toplevel"] => open.push(&self.outside.project.to_string_lossy()),
                _ => open.push(&unknown),
            }
            return &inner[end + 1..];
        }
        if let Some(inner) = rest.strip_prefix('{') {
            let Some(end) = closed_by(inner, '{', '}') else { self.doubt(); return "" };
            let body = &inner[..end];
            if is_name(body) {
                self.variable(body, open);
            } else if body.starts_with('#') {
                open.push("0");
            } else {
                // `\${a:-~/x}`: the other value stands in it.
                let at = body.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').unwrap_or(body.len());
                let mut other = Open::default();
                self.expanded(body[at..].trim_start_matches([':', '-', '=', '+', '?']), &mut other, depth);
                self.close(&mut other);
                self.commands.extend(other.words.into_iter().map(|word| vec![vec![":".into()], word]));
                if body[..at].ends_with("HOME") || body.starts_with('!') { self.doubt(); }
                open.push(&unknown);
            }
            return &inner[end + 1..];
        }
        match rest.chars().next() {
            Some(c) if c.is_ascii_alphabetic() || c == '_' => {
                let end = rest.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').unwrap_or(rest.len());
                self.variable(&rest[..end], open);
                &rest[end..]
            }
            Some('?' | '$' | '!' | '#') => { open.push("0"); &rest[1..] }
            Some(c) if c.is_ascii_digit() || matches!(c, '@' | '*' | '-') => { open.push(&unknown); &rest[1..] }
            Some('\'') if !quoted => {
                // `$'\x2e'`: escapes that frag does not read.
                let Some(end) = rest[1..].find('\'') else { self.doubt(); return "" };
                if rest[1..=end].contains('\\') { self.doubt(); open.push(&unknown); } else { open.push(&rest[1..=end]); }
                &rest[end + 2..]
            }
            _ => { open.push("$"); rest }
        }
    }

    fn variable(&mut self, name: &str, open: &mut Open) {
        let own = |text: &str| vec![text.to_owned()];
        let mut values = match name {
            "HOME" => own("~"),
            "PWD" => own("."),
            "TMPDIR" => own(&std::env::temp_dir().to_string_lossy()),
            "XDG_CONFIG_HOME" => own("~/.config"),
            "XDG_DATA_HOME" => own("~/.local/share"),
            "XDG_STATE_HOME" => own("~/.local/state"),
            "XDG_CACHE_HOME" => own("~/.cache"),
            "XDG_RUNTIME_DIR" | "SSH_AUTH_SOCK" => own("/run/user"),
            "CLAUDE_CONFIG_DIR" => own("~/.claude"),
            "CODEX_HOME" => own("~/.codex"),
            "GNUPGHOME" => own("~/.gnupg"),
            "ZDOTDIR" | "BASH_ENV" => own("~/.zshrc"),
            "USER" | "LOGNAME" => own(&self.outside.home.file_name().unwrap_or_default().to_string_lossy()),
            _ => Vec::new(),
        };
        let set = self.vars.get(name);
        let upper = name.to_ascii_uppercase();
        let secret = ["TOKEN", "SECRET", "PASSWORD", "PASSWD", "API_KEY", "CREDENTIAL"].iter().any(|part| upper.contains(part));
        if set.is_none() && secret { self.worst = self.worst.max(Reach::Doubt); }
        values.extend(set.into_iter().flatten().filter(|value| !values.contains(value)).cloned().collect::<Vec<_>>());
        if values.is_empty() { values.push(UNKNOWN.to_string()); }
        let word = open.word.take().unwrap_or_else(|| vec![String::new()]);
        if word.len() * values.len() > MAX_VALUES || word.iter().map(String::len).max().unwrap_or(0) + values.iter().map(String::len).max().unwrap_or(0) > MAX_WORD {
            self.doubt();
            values.truncate(1);
            if values[0].len() > 1_000 { values[0] = UNKNOWN.to_string(); }
        }
        open.word = Some(word.iter().flat_map(|word| values.iter().map(move |value| format!("{word}{value}"))).collect());
    }

    /// Ends a word, and sets the variable if it sets one. A variable keeps all its values.
    fn close(&mut self, open: &mut Open) {
        let Some(word) = open.word.take() else { return };
        for (name, value) in word.iter().filter_map(|word| word.split_once('=')) {
            let (name, more) = name.strip_suffix('+').map_or((name, false), |name| (name, true));
            if is_name(name) { self.set(name, if more { UNKNOWN.to_string() } else { value.to_owned() }); }
        }
        open.words.push(word);
    }

    fn set(&mut self, name: &str, value: String) {
        let values = self.vars.entry(name.into()).or_default();
        if !values.contains(&value) { values.push(value); }
        if values.len() > MAX_VALUES { values.truncate(MAX_VALUES); self.doubt(); }
    }

    fn end(&mut self, open: &mut Open) {
        self.close(open);
        let words = std::mem::take(&mut open.words);
        let at = words.iter().position(|word| !matches!(word[0].as_str(), "do" | "then" | "else" | "while" | "until" | "if" | "elif" | "!"));
        let words = words.into_iter().skip(at.unwrap_or(0)).collect::<Vec<_>>();
        match words.first().map(|word| word[0].as_str()) {
            None => return,
            Some("for" | "select") if words.len() > 1 => {
                let name = words[1][0].clone();
                // Without `in` it goes through the arguments.
                if words.len() < 3 { self.set(&name, UNKNOWN.to_string()); }
                for value in words.iter().skip(3).flatten() { self.set(&name, value.clone()); }
            }
            Some("read" | "mapfile" | "readarray" | "getopts") => {
                for name in words[1..].iter().map(|word| word[0].clone()).filter(|word| is_name(word)) { self.set(&name, UNKNOWN.to_string()); }
            }
            _ => {}
        }
        self.commands.push(words);
        if self.commands.len() > MAX_WORDS { self.commands.truncate(MAX_WORDS); self.doubt(); }
    }

    /// Takes the texts of the here-documents of the line that has ended.
    fn heres<'t>(&mut self, open: &mut Open, mut rest: &'t str, depth: usize) -> &'t str {
        for (name, quoted, tabs) in std::mem::take(&mut open.heres) {
            let mut size = 0;
            let mut found = false;
            for line in rest.split_inclusive('\n') {
                let end = line.strip_suffix('\n').unwrap_or(line);
                if (if tabs { end.trim_start_matches('\t') } else { end }) == name { found = true; break; }
                size += line.len();
            }
            if !found { self.doubt(); }
            let body = &rest[..size];
            rest = rest[size..].find('\n').map_or("", |end| &rest[size + end..]);
            if quoted {
                self.bodies.push(body.into());
            } else {
                let mut text = Open::default();
                self.expanded(body, &mut text, depth);
                self.bodies.extend(text.word.unwrap_or_default());
            }
        }
        rest
    }

    /// Quoted words that a shell of the line runs, and here-documents that it reads, are commands too.
    fn unfold(&mut self) {
        let mut seen = 0;
        for depth in 1.. {
            let new = &self.commands[seen..];
            let run = |words: &&Vec<Word>| words.iter().flatten().any(|word| is_shell(word) || matches!(base(word), "watch" | "script"))
                || words.iter().take(1).flatten().any(|word| matches!(word.as_str(), "eval" | "trap"));
            let mut more = new.iter().filter(run).flatten().flatten()
                .filter(|word| word.contains(|c: char| c.is_whitespace() || ";|&$`<>()".contains(c))).cloned().collect::<Vec<_>>();
            seen = self.commands.len();
            self.texts.extend(self.bodies.iter().cloned());
            let bodies = std::mem::take(&mut self.bodies);
            // With `-c` a shell reads no file and no text.
            let gives = |words: &Vec<Word>| words.iter().any(|word| word.iter().any(|word| word.starts_with('-') && !word.starts_with("--") && word.contains('c')));
            if self.commands.iter().any(|words| words.iter().flatten().any(|word| is_shell(word)) && !gives(words)) { more.extend(bodies); }
            if more.is_empty() { return; }
            if depth > MAX_DEPTH { return self.doubt(); }
            for text in more { self.read(&text, depth); }
        }
    }

    /// `scripts`: a file that is run counts with its text.
    fn judge(mut self, scripts: bool) -> Reach {
        self.unfold();
        let commands = std::mem::take(&mut self.commands);
        if commands.iter().flatten().map(Vec::len).sum::<usize>() > MAX_WORDS { return Reach::Doubt; }
        let (folders, named) = self.folders(&commands);
        let mut worst = self.worst.max(self.sends(&commands));
        for folder in &folders { worst = worst.max(self.outside.place(folder)); }
        for text in &self.texts { worst = worst.max(self.outside.text(text, &folders, true)); }
        let mut globs = 0;
        for words in &commands {
            let quiet = shows_words(words);
            worst = worst.max(program(words));
            for word in words.iter().flatten() {
                let found = if word.contains(char::is_whitespace) {
                    let whole = word.starts_with(['/', '~']) && !word.contains('\n');
                    let whole = if whole { self.outside.path(Path::new("/"), Path::new(word)) } else { Reach::Ordinary };
                    if climbs(word) { Reach::Doubt } else { whole.max(self.outside.text(word, &folders, !quiet)) }
                } else {
                    self.word(word, &folders, &named, &mut globs)
                };
                worst = worst.max(found);
            }
            if scripts { worst = worst.max(self.scripts(words, &folders)); }
            if worst == Reach::Sensitive { break; }
        }
        worst
    }

    /// The folders a command of the line may stand in, and the ones that are named, from where `..` may start.
    fn folders(&mut self, commands: &[Vec<Word>]) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let mut folders = vec![self.place.cwd.clone()];
        let changes = |words: &&Vec<Word>| words.iter().take(3).any(|word| matches!(word[0].as_str(), "cd" | "pushd"));
        let once = commands.iter().filter(changes).count() == 1 && !self.repeats;
        for words in commands.iter().filter(changes) {
            let at = words.iter().position(|word| matches!(word[0].as_str(), "cd" | "pushd")).unwrap_or(0);
            let Some(target) = words[at + 1..].iter().find(|word| !word[0].starts_with('-')) else {
                // Alone it goes home, and `cd -` to where the line was before.
                if words.len() == at + 1 { self.doubt(); }
                continue;
            };
            for target in target {
                if target.contains([ANY, UNKNOWN]) { self.doubt(); continue; }
                let climbs = target.split('/').any(|part| part == "..");
                if climbs && !once { self.doubt(); }
                for base in folders.clone() {
                    let path = self.outside.expand_home(target);
                    // The shell drops the name of a link for `..`, the file system goes to where it leads.
                    let short = climbs.then(|| without_dots(&base.join(&path)));
                    for path in [Some(path), short].into_iter().flatten() {
                        let Some(real) = resolve(&base, &path) else { self.doubt(); continue };
                        if !folders.contains(&real) { folders.push(real); }
                    }
                }
                if folders.len() > MAX_FOLDERS { folders.truncate(MAX_FOLDERS); self.doubt(); }
            }
        }
        let mut named = Vec::new();
        for word in commands.iter().flatten().flatten().filter(|word| word.starts_with(['/', '~']) && !word.contains([ANY, UNKNOWN])) {
            let Some(real) = resolve(Path::new("/"), &self.outside.expand_home(word)) else { continue };
            if real.is_file() || named.contains(&real) { continue; }
            if named.len() == MAX_FOLDERS { self.doubt(); break; }
            named.push(real);
        }
        (folders, named)
    }

    /// One word without spaces, for everything in it that can be a path.
    fn word(&self, word: &str, folders: &[PathBuf], named_folders: &[PathBuf], globs: &mut usize) -> Reach {
        let mut worst = if climbs(word) { Reach::Doubt } else { Reach::Ordinary };
        // `a://../b` is also a path, if there is a folder `a:`.
        if word.contains("://") && word.contains("..") {
            let known = &word[..word.find([ANY, UNKNOWN]).map_or(word.len(), |at| word[..at].rfind('/').map_or(0, |at| at + 1))];
            worst = folders.iter().map(|folder| self.outside.path(folder, Path::new(known))).fold(worst, Reach::max);
        }
        let word = without_urls(word);
        for piece in word.split(|c: char| !c.is_alphanumeric() && !"_-./~+%".contains(c) && !matches!(c, ANY | UNKNOWN)).filter(|piece| !piece.is_empty()) {
            // The letter of `-C../x`.
            let piece = if piece.starts_with('-') && piece.len() > 1 {
                let value = piece.char_indices().nth(2).map_or("", |(at, _)| &piece[at..]);
                if value == "/" || !value.contains(['/', '~', '.']) { continue; }
                value
            } else { piece };
            if named(piece) && !self.outside.is_project_name(piece) { return Reach::Protected; }
            if piece == "HOME" { worst = worst.max(Reach::Doubt); }
            let Some(at) = piece.find([ANY, UNKNOWN]) else {
                worst = worst.max(self.literal(piece, folders, named_folders));
                continue;
            };
            // What the shell puts there lies below the last folder before it.
            let folder = &piece[..piece[..at].rfind('/').map_or(0, |at| at + 1)];
            if joins(piece) || folder.is_empty() && piece.starts_with('~') { worst = worst.max(Reach::Doubt); }
            if !folder.is_empty() { worst = worst.max(self.literal(folder, folders, named_folders)); }
            if piece.contains(UNKNOWN) { continue; }
            *globs += 1;
            if *globs > 50 { return worst.max(Reach::Doubt); }
            let glob = if piece.starts_with("~/") { self.outside.expand_home(piece).to_string_lossy().into_owned() } else { piece.to_owned() };
            for folder in folders {
                let Ok(found) = Place::new(folder.clone(), folder.clone(), &[]).expand(&glob) else { return worst.max(Reach::Doubt) };
                // A shell finds no hidden file unless the pattern says so.
                let hidden = |path: &str| path.split('/').zip(glob.split('/')).any(|(name, part)| name.starts_with('.') && !part.starts_with('.'));
                for path in found.iter().filter(|path| !hidden(path)) { worst = worst.max(self.outside.path(folder, Path::new(path))); }
            }
        }
        worst
    }

    fn literal(&self, path: &str, folders: &[PathBuf], named_folders: &[PathBuf]) -> Reach {
        if path.starts_with(['/', '~']) { return self.outside.path(Path::new("/"), Path::new(path)); }
        let climbs = path.split('/').any(|part| part == "..");
        // A plain word is a file only if it is there.
        let there = |folder: &&PathBuf| path.contains('/') || climbs || folder.join(path).symlink_metadata().is_ok();
        folders.iter().chain(named_folders.iter().filter(|_| climbs)).filter(there)
            .map(|folder| self.outside.path(folder, Path::new(path))).max().unwrap_or(Reach::Ordinary)
    }

    /// Files that a command runs. Those of the project may name any place, as its other code.
    fn scripts(&self, words: &[Word], folders: &[PathBuf]) -> Reach {
        let runs = |word: &String| is_shell(word) || INTERPRETERS.contains(&base(word)) || base(word).starts_with("python");
        let all = words.iter().position(|word| word.iter().any(runs));
        let files = words.iter().skip(all.map_or(0, |at| at + 1)).take(if all.is_some() { usize::MAX } else { 1 });
        let mut worst = Reach::Ordinary;
        for word in files.flatten().filter(|word| all.is_some() || word.contains('/')).filter(|word| !word.contains([ANY, UNKNOWN])) {
            for folder in folders {
                let Some(real) = resolve(folder, &self.outside.expand_home(word)).filter(|real| real.is_file()) else { continue };
                let own = real.starts_with(self.outside.project);
                if !own && !below(&real, &self.outside.home) && !self.outside.temp.iter().any(|temp| below(&real, temp)) { continue; }
                let mut text = Vec::new();
                let read = fs::File::open(&real).and_then(|file| file.take(MAX_SCRIPT + 1).read_to_end(&mut text));
                if read.is_err() || text.len() as u64 > MAX_SCRIPT {
                    if !own { worst = worst.max(Reach::Doubt); }
                    continue;
                }
                // A built program.
                if text.contains(&0) { continue; }
                let text = String::from_utf8_lossy(&text);
                if self.place.scan_text(&text) == Class::Sensitive { return Reach::Sensitive; }
                if !own { worst = worst.max(self.outside.text(&text, folders, true)); }
            }
        }
        worst
    }

    /// Whether the line gives data to a server that is not on this computer.
    fn sends(&self, commands: &[Vec<Word>]) -> Reach {
        let all = || commands.iter().flatten().flatten();
        if !all().any(|word| matches!(base(word), "curl" | "wget")) { return Reach::Ordinary; }
        let gives = |word: &String| ["--data", "--form", "--json", "--upload-file", "--post-", "--body-"].iter().any(|start| word.starts_with(start))
            || ["POST", "PUT", "PATCH", "DELETE"].iter().any(|method| word.trim_start_matches("-X").trim_start_matches("--request=") == *method)
            || word.starts_with('-') && !word.starts_with("--") && word.contains(['d', 'F', 'T']);
        if !commands.iter().filter(|words| !shows_words(words)).flatten().flatten().any(gives) { return Reach::Ordinary; }
        let here = |url: &str| ["127.0.0.1", "localhost", "[::1]"].iter().filter_map(|host| url.strip_prefix(host)).any(|rest| {
            let rest = rest.strip_prefix(':').map_or(rest, |rest| rest.trim_start_matches(|c: char| c.is_ascii_digit()));
            rest.is_empty() || rest.starts_with(['/', '?'])
        });
        let mut urls = all().filter_map(|word| word.split_once("://")).map(|(_, url)| url).peekable();
        if urls.peek().is_some() && urls.all(here) { Reach::Ordinary } else { Reach::Doubt }
    }
}

/// Whether something unknown may make another path of what stands behind it: `$X/id`, `~/Work/${X}h/id`, `$X.bashrc`.
/// The name of a file or folder of an ordinary place, as in `~/Work/$X/a.md`, does not.
fn joins(piece: &str) -> bool {
    let Some(at) = piece.find(UNKNOWN) else { return false };
    let rest = &piece[at + UNKNOWN.len_utf8()..];
    rest.contains(ANY) || rest.contains('/') && (at == 0 || !rest.starts_with('/')) || rest.contains("/.") || named(rest)
}

/// Whether the shell puts something unknown before a `..`.
fn climbs(word: &str) -> bool {
    word.split(char::is_whitespace).any(|part| part.find([ANY, UNKNOWN]).is_some_and(|at| part[at..].contains("..")))
}

fn without_dots(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        if part == std::path::Component::ParentDir { out.pop(); } else { out.push(part); }
    }
    out
}

/// The names of the words of a command behind its assignments.
fn names(words: &[Word]) -> Vec<&str> {
    let set = |word: &&Word| word[0].split_once('=').is_some_and(|(name, _)| is_name(name));
    words.iter().skip_while(set).map(|word| base(&word[0])).collect()
}

/// Whether the words of a command are only text for it.
fn shows_words(words: &[Word]) -> bool {
    let names = names(words);
    names.first().is_none_or(|name| *name != "cargo" && (starts_nothing(&names) || matches!(*name, ":" | "pgrep" | "man")))
}

/// Whether a command acts on the system, on another machine or with an account.
fn program(words: &[Word]) -> Reach {
    let mut worst = Reach::Ordinary;
    if words.iter().take(1).flatten().any(|word| word.starts_with(UNKNOWN)) { worst = Reach::Doubt; }
    // A program can come from a variable with more than one value.
    let most = words.iter().map(Vec::len).max().unwrap_or(0);
    for n in 0..most {
        let words = words.iter().map(|word| vec![word[n.min(word.len() - 1)].clone()]).collect::<Vec<_>>();
        if shows_words(&words) && !names(&words).first().is_some_and(|name| *name == "git") { continue; }
        let names = names(&words);
        let shows = |at: usize| {
            let next = names[at + 1..].iter().find(|word| !word.starts_with('-'));
            SHOWS.iter().any(|(program, verbs)| *program == names[at] && next.is_some_and(|next| verbs.contains(next)))
        };
        let git = names.iter().position(|name| *name == "git");
        if names.first().is_some_and(|name| FIRST.contains(name)) || git.is_some_and(|at| git_keeps(&names[at + 1..]))
            || !shows_words(&words) && (0..names.len()).any(|at| PROGRAMS.contains(&names[at]) && !shows(at))
            || WITH.iter().any(|(programs, with)| names.iter().position(|name| programs.contains(name)).is_some_and(|at| names[at + 1..].iter().any(|word| with.contains(word))))
        { return Reach::Protected; }
        // `| sh`: nobody sees what it runs.
        let reads = |words: &[&str]| {
            let options = words.iter().take_while(|word| word.starts_with('-')).collect::<Vec<_>>();
            options.len() == words.len() || options.iter().any(|option| !option.starts_with("--") && option.contains('s'))
        };
        if names.iter().position(|name| is_shell(name)).is_some_and(|at| reads(&names[at + 1..])) { worst = Reach::Doubt; }
    }
    worst
}

/// Whether git changes its settings, another repository or something it cannot bring back.
fn git_keeps(words: &[&str]) -> bool {
    let mut at = 0;
    while let Some(word) = words.get(at).filter(|word| word.starts_with('-')) {
        if *word == "-c" || word.starts_with("--config-env") || word.starts_with("--exec-path") { return true; }
        at += if matches!(*word, "-C" | "--git-dir" | "--work-tree" | "--namespace") { 2 } else { 1 };
    }
    let Some((verb, rest)) = words.get(at..).and_then(|words| words.split_first()) else { return false };
    let has = |options: &[&str]| rest.iter().any(|word| options.contains(word));
    match *verb {
        "remote" => !rest.iter().all(|word| matches!(*word, "-v" | "--verbose" | "show" | "get-url" | "origin")),
        "config" => !has(&["--get", "--get-all", "--list", "-l"]),
        "branch" | "tag" => has(&["-d", "-D", "--delete", "-f", "--force", "-M", "-C"]),
        "switch" => has(&["-f", "--force", "--discard-changes", "-C", "--force-create"]),
        "worktree" => has(&["remove", "prune", "-f", "--force"]),
        "fetch" | "pull" | "clone" => rest.iter().any(|word| word.starts_with("--upload-pack") || *word == "-u" || word.contains("ext::")),
        verb => GIT.contains(&verb) || verb.contains(UNKNOWN),
    }
}
