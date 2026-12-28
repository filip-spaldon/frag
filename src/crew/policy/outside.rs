//! What a command or an edit outside the project comes near to. In `auto` the check of the agent itself decides about
//! ordinary files and programs of the user. Private places, what starts programs by itself, accounts and the system are
//! never left to it, and neither is what frag cannot tell from them.
//!
//! Unlike the plain grammar this reads any shell text, so it is loose where that makes the answer stricter.

use super::{ANY, MAX_ENTRIES, Place, SHELLS, begins, below, guarded, resolve, starts_nothing};
use crate::crew::policy::Class;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read as _;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// Text that only the running shell knows. No control character stands in a word otherwise.
pub(super) const UNKNOWN: char = '\u{2}';
/// Behind `UNKNOWN`, only in `parts`: it is a number, or a variable that the line does not set. With another `UNKNOWN` behind it the shell
/// cuts it into words.
pub(super) const NUMBER: char = '\u{3}';
pub(super) const UNSET: char = '\u{4}';
/// The same for what the line cut out of a value or changed in it: `${x%y}`, `${x:1}`.
pub(super) const CUT: char = '\u{5}';
const MAX_DEPTH: usize = 6;
/// Values of one word, folders a command may stand in, words of one line, and bytes of one word.
const MAX_VALUES: usize = 32;
const MAX_FOLDERS: usize = 24;
const MAX_WORDS: usize = 20_000;
const MAX_WORD: usize = 256 * 1024;
const MAX_SCRIPT: u64 = 32 * 1024;
const MAX_STEPS: usize = 6_000_000;

/// What one request may cost, so that no text can keep the crew waiting. A step takes about 10 ns.
#[derive(Debug)]
pub(super) struct Budget { steps: Cell<usize>, entries: Cell<usize> }

impl Default for Budget {
    fn default() -> Self { Self { steps: Cell::new(MAX_STEPS), entries: Cell::new(2 * MAX_ENTRIES) } }
}

impl Budget {
    /// False once there is nothing left. The answer is then the strict one.
    pub fn spend(&self, steps: usize) -> bool {
        self.steps.set(self.steps.get().saturating_sub(steps));
        !self.spent()
    }

    pub fn spent(&self) -> bool { self.steps.get() == 0 }

    /// For following a path, where every part asks the file system.
    pub fn walk(&self, path: &str) -> bool { self.spend(path.len() / 8 + 60 * (1 + path.matches('/').count())) }

    /// For an entry of a folder.
    pub fn enter(&self) -> bool {
        let left = self.entries.get().checked_sub(1);
        self.entries.set(left.unwrap_or(0));
        left.is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Reach {
    Ordinary,
    /// It may be a protected place, or it is a known danger.
    Doubt,
    Protected,
    /// A script that publishes, deletes or starts an agent.
    Sensitive,
}

/// Names that are private or start programs wherever they stand.
pub(super) const NAMES: &[&str] = &[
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
pub(super) const PROGRAMS: &[&str] = &[
    "systemctl", "systemd-run", "run0", "loginctl", "launchctl", "crontab", "chsh", "visudo", "usermod", "useradd", "docker", "podman",
    "kubectl", "helm", "terraform", "aws", "gcloud", "az", "ssh", "scp", "sftp", "rsync", "ftp", "telnet", "nc", "ncat", "netcat",
    "socat", "nmap", "apt", "apt-get", "dnf", "yum", "pacman", "yay", "paru", "apk", "snap", "flatpak", "secret-tool", "ssh-add",
    "ssh-keygen", "ssh-copy-id", "gpg", "gpg2", "kwallet-query", "gopass", "hyprctl", "swaymsg", "wtype", "ydotool", "xdotool",
    "gsettings", "dconf", "nmcli", "sysctl", "iptables", "nft", "busctl", "dbus-send", "gdbus", "sendmail", "msmtp", "twine", "glab", "heroku",
    "rclone", "docker-compose", "podman-compose", "dotool", "hostnamectl", "timedatectl", "localectl", "ansible-vault",
];
/// Such programs with names that are also ordinary words: only where a command begins.
pub(super) const FIRST: &[&str] = &["at", "batch", "mount", "umount", "passwd", "pass", "op", "bw", "age", "doppler", "infisical", "shutdown", "reboot", "poweroff", "halt"];
/// A program and what makes it one of these.
pub(super) const WITH: &[(&[&str], &[&str])] = &[
    (&["cargo"], &["login", "logout", "owner", "yank", "install", "uninstall"]),
    (&["npm", "pnpm", "yarn", "bun"], &["login", "logout", "adduser", "token", "access", "owner", "link", "unpublish", "deprecate", "dist-tag", "-g", "--global", "global", "--location=global"]),
    (&["go", "gem", "brew", "pipx", "make", "just"], &["install", "uninstall", "inject"]),
    (&["pip", "pip3"], &["--user", "--break-system-packages"]),
    (&["rustup"], &["self", "default", "uninstall"]),
    (&["xdg-settings"], &["set"]),
    (&["xdg-mime"], &["default", "install"]),
    (&["pkill", "killall"], &["-u", "-U", "--uid", "--euid", "--user"]),
    // Logins and other secrets.
    (&["sops"], &["-d", "--decrypt", "decrypt", "exec-env", "exec-file", "edit", "-i"]),
    (&["vault"], &["kv", "read", "login", "token", "unwrap", "write", "delete", "operator"]),
    // Another terminal can hold the question of frag itself.
    (&["kitty", "kitten", "wezterm"], &["send-text", "send-key"]),
    (&["screen"], &["-X", "stuff"]),
    (&["zellij"], &["write", "write-chars", "paste", "send-keys"]),
    (&["herdr"], &["send-keys", "send-text", "send", "prompt", "run", "start", "stop"]),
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
    ("docker-compose", &["ps", "images", "logs", "version", "top"]),
    ("timedatectl", &["status", "show"]),
    ("docker", &["ps", "images", "logs", "version", "info", "top", "stats"]),
    ("podman", &["ps", "images", "logs", "version", "info", "top", "stats"]),
];
/// Hidden files of a project that hold no login, for reading.
const HARMLESS: &[&str] = &[
    ".gitignore", ".gitattributes", ".gitmodules", ".github", ".gitlab-ci.yml", ".editorconfig", ".dockerignore", ".ignore", ".rgignore", ".nvmrc",
    ".node-version", ".python-version", ".prettierrc", ".prettierignore", ".eslintrc", ".eslintrc.json", ".eslintrc.js", ".eslintignore",
    ".rustfmt.toml", ".clippy.toml", ".env.example", ".env.sample", ".env.template", ".cargo-ok", ".cargo_vcs_info.json", ".travis.yml", ".npmignore",
];
/// Source code is named after what it is about, such as `token.rs`.
const CODE: &[&str] = &[
    "rs", "py", "js", "mjs", "cjs", "ts", "tsx", "jsx", "go", "java", "kt", "c", "h", "cc", "cpp", "hpp", "rb", "php", "swift", "lua", "css",
    "scss", "html", "vue", "svelte",
];
const INTERPRETERS: &[&str] = &["node", "deno", "bun", "perl", "ruby", "php", "lua", "source", "."];

/// Whether any part of a path has a name that is protected everywhere.
fn named(path: &str) -> bool {
    // All of them have one of these.
    if !path.contains(['.', '_']) && !(path.contains('/') && path.len() > 16) { return false; }
    let path = path.to_ascii_lowercase();
    let parts = || path.split('/').filter(|part| !matches!(*part, "" | "."));
    let own = |part: &str| NAMES.contains(&part) || [".claude.json", ".claude-", ".codex-", ".copilot-"].iter().any(|start| part.starts_with(start)) && !part.ends_with("-plugin");
    let joined = format!("/{}/", parts().collect::<Vec<_>>().join("/"));
    parts().any(own) || guarded(Path::new(&path)) || PAIRS.iter().any(|pair| joined.contains(&format!("/{pair}/")))
}

/// Whether a file is the public half of a key, or shows how one with a login looks: `.env.local.example` holds names without values.
pub(super) fn public(name: &str) -> bool {
    matches!(name.rsplit_once('.').map_or("", |(_, end)| end), "pub" | "example" | "sample" | "template" | "dist" | "schema")
        || matches!(name, "public.key" | "public.pem" | "pubkey.pem" | "public_key.pem" | "public-key.pem")
}

/// Names of keys and logins in any folder.
pub(super) fn credential(name: &str) -> bool {
    let name = name.to_lowercase();
    let end = name.rsplit_once('.').map_or("", |(_, end)| end);
    if public(&name) { return false; }
    NAMES.contains(&&*name) || [".env", ".claude.json", "id_rsa", "id_ed25519", "id_ecdsa"].iter().any(|start| name.starts_with(start)) && !HARMLESS.contains(&&*name)
        || matches!(end, "pem" | "key" | "p12" | "pfx" | "kdbx" | "keystore" | "jks" | "gpg" | "env" | "tfvars" | "tfstate" | "ovpn" | "ppk" | "age")
        || name.contains(".tfstate.") || name.contains(".tfvars.") || name.starts_with("wg") && end == "conf"
        || !matches!(end, "md") && !CODE.contains(&end) && ["service-account", "service_account", "serviceaccount"].iter().any(|start| name.starts_with(start))
        || matches!(&*name, "auth.json" | "rclone.conf" | ".npmrc" | "credentials" | "credentials.json" | "credentials.toml" | "keyrings" | "secrets"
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

/// Whether `.gitignore` names a file, by its whole name, its start or its end.
fn ignored(folder: &Path, name: &str) -> bool {
    let Some(depth) = folder.ancestors().position(|folder| folder.join(".git").symlink_metadata().is_ok()) else { return false };
    folder.ancestors().take(depth + 1).any(|above| {
        let rules = above.join(".gitignore");
        !takes_back(&rules) && fs::read_to_string(&rules).is_ok_and(|text| text.lines().map(str::trim).any(|rule| {
            let rule = rule.strip_prefix("**/").unwrap_or(rule);
            let rule = if above == folder { rule.strip_prefix('/').unwrap_or(rule) } else { rule };
            rule == name || rule.strip_prefix('*').is_some_and(|end| end.len() > 1 && !end.contains('*') && name.ends_with(end)) || rule.strip_suffix('*').is_some_and(|start| start.len() > 1 && !start.contains('*') && name.starts_with(start))
        }))
    })
}

/// Whether a file of git or ripgrep takes back that something with a hidden name is left out.
fn takes_back(rules: &Path) -> bool {
    let Ok(file) = fs::File::open(rules) else { return false };
    let mut text = Vec::new();
    if file.take(MAX_SCRIPT + 1).read_to_end(&mut text).is_err() || text.len() as u64 > MAX_SCRIPT { return true; }
    let hidden = |part: &str| part.starts_with(['.', '*', '?', '[', '\\']) && !HARMLESS.contains(&part);
    String::from_utf8_lossy(&text).lines().filter_map(|rule| rule.strip_prefix('!')).any(|rule| rule.trim_end().split('/').any(hidden))
}

/// Whether two folders have the same repository, or the first has a worktree or a submodule of the second. Only the user changes
/// the settings of the project's repository.
pub(super) fn same_repository(top: &Path, project: &Path) -> bool {
    let git = |folder: &Path| super::local::git_folder(folder).and_then(|git| resolve(Path::new(""), &git));
    top == project || matches!((git(top), git(project)), (Some(inner), Some(own)) if inner.starts_with(&own))
}

/// Whether git starts no program of others in a repository of the project: it is the project's own, or its settings and hooks start
/// nothing. The same for the repositories in it that its index knows, for git asks them too.
pub(super) fn starts_nothing_in(top: &Path, project: &Path, budget: &Budget) -> bool {
    let quiet = |folder: &Path| same_repository(folder, project) || quiet_repository(folder, budget).is_some();
    if !same_repository(top, project) { return quiet(top); }
    let Some(git) = super::local::git_folder(top) else { return true };
    budget.spend(git.join("index").metadata().map_or(0, |meta| meta.len() as usize / 8)) && super::local::index(&git).unwrap_or_default().iter().filter(|(mode, _)| *mode == 0o160_000)
        .map(|(_, name)| top.join(std::ffi::OsStr::from_bytes(name))).all(|inner| inner.join(".git").symlink_metadata().is_err() || quiet(&inner))
}

/// Where the settings of a repository are, if they, its hooks and the repositories in it start nothing.
fn quiet_repository(folder: &Path, budget: &Budget) -> Option<PathBuf> {
    let git = folder.join(".git");
    let meta = git.symlink_metadata().ok()?;
    let (own, common) = if meta.is_dir() && !git.join("commondir").exists() { (git.clone(), git) } else if meta.is_file() {
        // A worktree names its folder in the repository.
        let own = fs::read_to_string(&git).ok().and_then(|text| resolve(folder, Path::new(text.trim().strip_prefix("gitdir:")?.trim())))
            .filter(|own| fs::read_to_string(own.join("commondir")).is_ok_and(|text| text.trim() == "../.."))?;
        let common = own.ancestors().nth(2).filter(|common| common.ends_with(".git") && own.starts_with(common.join("worktrees")))?.to_path_buf();
        (own, common)
    } else { return None };
    // Git also asks the repositories in it, each with settings of its own. Its index knows them.
    let alone = || budget.spend(own.join("index").metadata().map_or(0, |meta| meta.len() as usize / 8))
        && super::local::index(&own).is_some_and(|files| files.iter().all(|(mode, _)| *mode != 0o160_000));
    (folder.join(".gitmodules").symlink_metadata().is_err() && alone() && quiet_config(&common.join("config")) && common.join("hooks/post-index-change").symlink_metadata().is_err()).then_some(common)
}

/// Whether git finds something at `.git` in a folder. It goes past an empty folder of that name, as Codex's sandbox leaves in `/tmp`.
pub(super) fn has_git(folder: &Path) -> bool {
    let git = folder.join(".git");
    git.symlink_metadata().is_ok_and(|meta| !meta.is_dir() || !fs::read_dir(&git).is_ok_and(|mut entries| entries.next().is_none()))
}

/// Whether git takes a folder itself for a repository. One of a worktree has its objects elsewhere.
fn bare(folder: &Path) -> bool { folder.join("HEAD").symlink_metadata().is_ok() && ["objects", "commondir"].iter().any(|name| folder.join(name).symlink_metadata().is_ok()) }

/// Whether the settings of a repository name no program that git would start to show something.
fn quiet_config(config: &Path) -> bool {
    let mut text = String::new();
    let read = fs::File::open(config).and_then(|file| file.take(MAX_SCRIPT + 1).read_to_string(&mut text));
    if read.is_err() || text.len() as u64 > MAX_SCRIPT { return false; }
    let mut section = String::new();
    text.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with(['#', ';'])).all(|line| {
        if let Some(name) = line.strip_prefix('[') {
            // Only `[name]` and `[name "part"]`: git reads what stands behind the bracket as a setting.
            let Some(name) = name.strip_suffix(']') else { return false };
            let (name, part) = name.split_once([' ', '\t']).map_or((name, None), |(name, part)| (name, Some(part.trim_start())));
            let quoted = |part: &str| part.strip_prefix('"').and_then(|part| part.strip_suffix('"')).is_some_and(|part| !part.contains(['"', '\\']));
            section = name.to_ascii_lowercase();
            return !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') && part.is_none_or(quoted);
        }
        let key = line.split(['=', ' ', '\t']).next().unwrap_or_default().to_ascii_lowercase();
        !line.ends_with('\\') && match &*section {
            "branch" | "user" | "pull" | "push" | "fetch" | "init" | "color" | "advice" => true,
            "core" => matches!(&*key, "repositoryformatversion" | "filemode" | "bare" | "logallrefupdates" | "ignorecase" | "precomposeunicode"
                | "symlinks" | "autocrlf" | "safecrlf" | "eol" | "quotepath"),
            "remote" => matches!(&*key, "url" | "pushurl" | "fetch" | "tagopt" | "prune" | "gh-resolved"),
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
    budget: Rc<Budget>,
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
    pub fn new(project: &'a Path, closed: &'a [PathBuf], budget: Rc<Budget>) -> Option<Self> {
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
        Some(Self { project, closed, home, budget, inside, temp, starts, reads: false })
    }

    /// The folder of the worktree of this project that a file lies in: its code is that of the project.
    fn worktree<'p>(&self, real: &'p Path) -> Option<&'p Path> {
        let top = real.ancestors().skip(1).find(|folder| folder.join(".git").symlink_metadata().is_ok())?;
        let line = |file: PathBuf| {
            let mut text = String::new();
            fs::File::open(file).and_then(|file| file.take(4_096).read_to_string(&mut text)).ok()?;
            Some(text.trim_end().to_owned())
        };
        let git = resolve(Path::new(""), Path::new(line(top.join(".git"))?.strip_prefix("gitdir: ")?))?;
        if git.parent()? != self.project.join(".git/worktrees") { return None; }
        // Anybody can write the first pointer, but git knows where its worktree is.
        (resolve(Path::new(""), Path::new(&line(git.join("gitdir"))?))? == top.join(".git")).then_some(top)
    }

    /// What a real path is.
    fn place(&self, real: &Path) -> Reach {
        if !self.budget.spend(300) { return Reach::Protected; }
        if self.closed.iter().any(|place| below(real, place)) { return Reach::Protected; }
        let holds = |real: &Path| self.closed.iter().any(|place| below(place, real));
        if self.inside && let Ok(rest) = real.strip_prefix(self.project) {
            return if named(&rest.to_string_lossy()) { Reach::Protected } else { Reach::Ordinary };
        }
        if named(&real.to_string_lossy()) { return Reach::Protected; }
        if holds(real) || suspicious(real) || real.starts_with("/run/user") { return Reach::Doubt; }
        let ordinary = if below(real, &self.home) {
            let parts = real.components().skip(self.home.components().count()).map(|part| part.as_os_str().to_string_lossy()).collect::<Vec<_>>();
            let hidden = |parts: &[std::borrow::Cow<str>]| parts.iter().any(|part| part.starts_with('.') && !(self.reads && HARMLESS.contains(&&**part)));
            let settings = self.reads && matches!(&parts[..], [config, name, rest @ ..] if config == ".config" && READABLE.contains(&&**name) && !hidden(rest));
            let known = settings || self.reads && installed(&parts) || !hidden(&parts) && !matches!(parts[0].to_ascii_lowercase().as_str(), "bin" | "library");
            // Also a folder that has one of them in it.
            known && (self.reads || !self.starts.iter().any(|place| below(real, place) || below(place, real)))
        } else if let Some(temp) = self.temp.iter().find(|temp| below(real, temp)) {
            // Sockets of an ssh agent and private folders of services lie there too.
            let private = |part: &str| part.starts_with('.') || part.starts_with("ssh-") || part.starts_with("systemd-private");
            !real.components().skip(temp.components().count()).any(|part| private(&part.as_os_str().to_string_lossy()))
        } else {
            // Nobody but root can change these, and what is private there cannot be read. On macOS /etc leads to /private/etc.
            ["/usr", "/etc", "/private/etc", "/opt"].iter().any(|place| real.starts_with(place)) && !writable(real)
        };
        if ordinary { Reach::Ordinary } else { Reach::Doubt }
    }

    fn real(&self, base: &Path, path: &Path) -> Option<PathBuf> {
        if self.budget.walk(path.to_str()?) { resolve(base, path) } else { None }
    }

    /// Whether it is a note in Codex's own memory or the shared one, or a folder of the shared one: agents are told to search them before they work.
    fn memory(&self, base: &Path, text: &str) -> bool {
        if text.split('/').any(|part| part == "..") { return false; }
        let Some(real) = self.real(base, &self.expand_home(text)) else { return false };
        [(".codex", "memories"), (".agents", "memory")].iter().any(|(agent, notes)| {
            let folder = |path: PathBuf| resolve(Path::new(""), &path);
            let own = *agent == ".agents";
            let (Some(agent), Some(notes)) = (folder(self.home.join(agent)), folder(self.home.join(agent).join(notes))) else { return false };
            let Ok(rest) = real.strip_prefix(&notes) else { return false };
            // A link does not make another place a memory.
            notes.parent() == Some(&agent) && (own && real.is_dir() || text.ends_with(".md") && real.is_file() && real.extension().is_some_and(|end| end == "md"))
                && !rest.components().any(|part| part.as_os_str().as_bytes().starts_with(b".")) && !named(&rest.to_string_lossy())
        })
    }

    /// A path as a tool of an agent names it, from the real folder `base`.
    pub fn path(&self, base: &Path, path: &Path) -> Reach {
        let Some(text) = path.to_str() else { return Reach::Doubt };
        if self.reads && (self.memory(base, text) || stored_output(&self.expand_home(text), &self.home, self.project)) { return Reach::Ordinary; }
        if named(text) && !self.is_project_name(text) { return Reach::Protected; }
        let path = self.expand_home(text);
        if path.to_str().is_some_and(|path| path.starts_with('~')) { return Reach::Doubt; }
        if ["null", "zero", "stdin", "stdout", "stderr", "tty", "random", "urandom"].iter().any(|name| text.strip_prefix("/dev/") == Some(name)) { return Reach::Ordinary; }
        let Some(real) = self.real(base, &path) else { return Reach::Doubt };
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
        let mut looked = HashSet::new();
        for (path, search) in places.seen.borrow().iter() {
            if !looked.insert((path, search.map(|search| (search.hidden, search.git, search.links)))) || self.real(root, path).is_some_and(|real| own(&real)) { continue; }
            away = true;
            if self.path(root, path) != Reach::Ordinary { return Some(Class::Protected); }
            if let Some(search) = search { worst = worst.max(self.search(root, path, *search)); }
        }
        if worst >= Reach::Protected { return Some(Class::Protected); }
        let repositories = places.repositories.borrow().iter().cloned().collect::<HashSet<_>>();
        let quiet = worst == Reach::Ordinary && repositories.iter().all(|folder| if own(folder) { self.repository_inside(folder) } else { self.repository(folder) }) && !self.budget.spent();
        quiet.then_some(if away { Class::ReadOutside } else { Class::Look })
    }

    /// What a search finds in a folder: `Doubt` also if there is too much to look at.
    pub fn search(&self, base: &Path, path: &Path, search: Search) -> Reach {
        let Some(real) = path.to_str().and_then(|text| self.real(base, &self.expand_home(text))) else { return Reach::Doubt };
        let public = real.strip_prefix(&self.home).is_ok_and(|rest| installed(&rest.iter().map(|part| part.to_string_lossy()).collect::<Vec<_>>()));
        // `.ignore` and its like can bring back what is hidden, also from a folder above.
        let mut found = !search.hidden && !public && real.ancestors().skip(1).any(|folder| [".gitignore", ".ignore", ".rgignore", ".git/info/exclude"].iter().any(|name| takes_back(&folder.join(name))));
        let mut hidden = Reach::Ordinary;
        let (mut left, mut worst, mut folders) = (MAX_ENTRIES, Reach::Ordinary, vec![real]);
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(&folder).into_iter().flatten().flatten() {
                if left == 0 || !self.budget.enter() || !self.budget.spend(100) { return Reach::Doubt; }
                left -= 1;
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.starts_with('.') && !search.hidden || name == ".git" && !search.git {
                    if search.hidden { continue; }
                    if matches!(&*name, ".gitignore" | ".ignore" | ".rgignore") { found |= takes_back(&entry.path()); }
                    if name == ".git" { found |= takes_back(&entry.path().join("info/exclude")); }
                    if credential(&name) { hidden = Reach::Protected; } else if !HARMLESS.contains(&&*name) { hidden = hidden.max(Reach::Doubt); }
                    continue;
                }
                // A key in published code belongs to nobody.
                if public && entry.file_type().is_ok_and(|kind| kind.is_file()) { continue; }
                if credential(&name) { return Reach::Protected; }
                if name.starts_with('.') && !HARMLESS.contains(&&*name) || suspicious(Path::new(&*name)) { worst = Reach::Doubt; }
                match entry.file_type() {
                    Ok(kind) if kind.is_dir() => folders.push(entry.path()),
                    Ok(kind) if kind.is_symlink() && search.links => {
                        let found = self.real(&folder, Path::new(&entry.file_name())).map_or(Reach::Doubt, |real| self.place(&real));
                        // A folder behind it would have to be searched too.
                        worst = worst.max(if entry.path().is_dir() { found.max(Reach::Doubt) } else { found });
                        if worst >= Reach::Protected { return worst; }
                    }
                    Ok(_) => {}
                    Err(_) => worst = worst.max(Reach::Doubt),
                }
            }
        }
        if found { worst.max(hidden) } else { worst }
    }

    /// Whether git may show something of the repository around a folder: its settings and hooks can start programs.
    pub fn repository(&self, folder: &Path) -> bool {
        for folder in folder.ancestors() {
            if !has_git(folder) {
                // The folder itself can be a repository.
                if bare(folder) { return false; }
                continue;
            }
            let place = |folder: &Path| self.place(folder) == Reach::Ordinary;
            return quiet_repository(folder, &self.budget).is_some_and(|common| place(folder) && common.parent().is_some_and(place));
        }
        true
    }

    /// The same for one in the project. Git finds the settings of the nearest repository, and that need not be the project's own.
    pub fn repository_inside(&self, folder: &Path) -> bool {
        for folder in folder.ancestors().take_while(|folder| folder.starts_with(self.project)) {
            if has_git(folder) { return starts_nothing_in(folder, self.project, &self.budget); }
            // The folder itself can be a repository. That of the project is the user's.
            if bare(folder) { return folder.starts_with(self.project.join(".git")); }
        }
        true
    }

    /// The project may lie in a folder with such a name, and everything in it would have it too.
    fn is_project_name(&self, text: &str) -> bool {
        self.inside && Path::new(text).strip_prefix(self.project).is_ok_and(|rest| !named(&rest.to_string_lossy()))
    }

    /// A line without its commands that only show notes of the memory, here or through a filter.
    fn without_notes(&self, text: &str) -> String {
        let Some(bare) = super::local::bare(text) else { return text.into() };
        let bytes = text.as_bytes();
        // `$_` is the path of the command before. The parts of a `case` and the loops of zsh are not followed here.
        if text.contains("$_") || text.contains("${_") || text.split(|c: char| !c.is_alphanumeric()).any(|word| matches!(word, "case" | "repeat" | "foreach" | "select")) { return text.into(); }
        // In a group or in `$(…)` its output can go on to another command.
        if (0..bytes.len()).any(|at| bare[at] && b"({".contains(&bytes[at])) { return text.into(); }
        let ends = |at: usize| match bytes[at] {
            b'\n' | b';' => bare[at],
            // Not in `>|`, `>&` and `&>`.
            b'|' | b'&' => bare[at] && !(at > 0 && matches!(bytes[at - 1], b'>' | b'<')) && bytes.get(at + 1) != Some(&b'>'),
            _ => false,
        };
        let (mut parts, mut from) = (Vec::new(), 0);
        for at in (0..bytes.len()).filter(|at| ends(*at)) {
            parts.push((&text[from..at], &text[at..=at]));
            from = at + 1;
        }
        parts.push((&text[from..], ""));
        let shows = |command: &str| {
            let command = command.replace("2>/dev/null", "");
            let mut words = command.split_whitespace();
            let plain = command.chars().all(|c| c.is_alphanumeric() || matches!(c, ' ' | '\t') || "_-./~".contains(c));
            let files = |word: &str| word.starts_with('-') || word.bytes().all(|b| b.is_ascii_digit()) || word.starts_with(['/', '~']) && self.memory(Path::new("/"), word);
            plain && matches!(words.next(), Some("cat" | "head" | "tail" | "wc" | "ls")) && words.clone().any(|word| word.starts_with(['/', '~'])) && words.all(files)
        };
        let filters = |command: &str| matches!(command.split_whitespace().next(), Some("head" | "tail" | "wc" | "cut" | "grep")) && !command.contains(['>', '<', '$', '`', '(']);
        // In a loop too. A word of a text counts as the start of one, never as its end.
        let mut open = 0_usize;
        parts.iter().enumerate().map(|(at, (command, end))| {
            open += command.split(|c: char| !c.is_alphanumeric()).filter(|word| matches!(*word, "for" | "while" | "until" | "if")).count();
            if matches!(command.split_whitespace().next(), Some("done" | "fi")) { open = open.saturating_sub(1); }
            let mut next = at;
            // `||` is two parts, and the one between them is empty.
            while parts[next].1 == "|" && parts.get(next + 1).is_some_and(|(command, _)| filters(command)) { next += 1; }
            format!("{}{end}", if open == 0 && shows(command) && parts[next].1 != "|" { " true " } else { command })
        }).collect()
    }

    /// The worst place that a line comes near to. `scripts`: files that it runs are read too.
    /// Also tells whether the line leaves the project.
    pub fn line(&self, place: &Place, text: &str, scripts: bool) -> (Reach, bool) {
        let text = &*self.without_notes(text);
        // The whole text without any grammar first, only for names that need no context.
        if self.text(text, &[], false) == Reach::Protected { return (Reach::Protected, false); }
        let repeats = ["while", "until", "for ", "()", "function"].iter().any(|word| text.contains(word));
        let new = |vars| Shell { marks: false, trusts: false, again: false, splits: HashSet::new(), outside: self, place, vars, commands: Vec::new(), fed: HashSet::new(), pipe: false, texts: Vec::new(), bodies: Vec::new(), repeats, lost: false, redirects: HashMap::new(), inner: HashSet::new(), login: false, broken: false, cut: false, worst: Reach::Ordinary };
        // Twice, because a variable can be used above the place where it is set.
        let mut shell = new(HashMap::new());
        shell.read(text, 0);
        shell.unfold();
        shell = new(shell.vars);
        shell.read(text, 0);
        let (reach, away) = shell.judge(scripts);
        // What nobody looked at to its end may be anything.
        (if self.budget.spent() { reach.max(Reach::Protected) } else { reach }, away)
    }

    /// The commands of a line, also those in `$(…)` and of a shell that it starts, with the values of its variables.
    pub fn parts(&self, place: &Place, text: &str) -> Parts {
        let repeats = ["while", "until", "for ", "()", "function"].iter().any(|word| text.contains(word));
        let new = |vars| Shell { marks: true, trusts: !defines(text), again: false, splits: HashSet::new(), outside: self, place, vars, commands: Vec::new(), fed: HashSet::new(), pipe: false, texts: Vec::new(), bodies: Vec::new(), repeats, lost: false, redirects: HashMap::new(), inner: HashSet::new(), login: false, broken: false, cut: false, worst: Reach::Ordinary };
        let mut shell = new(HashMap::new());
        shell.read(text, 0);
        shell.unfold();
        shell = new(shell.vars);
        shell.read(text, 0);
        shell.unfold();
        let commands = std::mem::take(&mut shell.commands);
        let (folders, _) = shell.folders(&commands);
        // Only an address, not data, is what `curl -G` gives.
        let asks = |words: &Vec<Word>| words.iter().any(|word| base(&word[0]) == "curl") && words.iter().any(|word| matches!(&*word[0], "-G" | "--get")) && !words.iter().flatten().any(|word| word.contains('@'));
        let sends = shell.sends(&commands.iter().filter(|words| !asks(words)).cloned().collect::<Vec<_>>()) != Reach::Ordinary;
        Parts { redirects: shell.redirects, texts: shell.texts, folders, sends, inner: shell.inner, login: shell.login, broken: shell.broken || self.budget.spent(), cut: shell.cut, again: shell.again, lost: shell.lost, splits: shell.splits, commands }
    }

    /// The real place of a path as a command in `folder` names it.
    pub fn at(&self, folder: &Path, path: &str) -> Option<PathBuf> { self.real(folder, &self.expand_home(path)) }

    pub fn home(&self) -> &Path { &self.home }

    pub fn project(&self) -> &Path { self.project }

    /// A path as the project knows it: the names of the folders it lies in tell nothing about its files.
    pub fn own<'p>(&self, path: &'p Path) -> &'p Path { if self.inside { path.strip_prefix(self.project).unwrap_or(path) } else { path } }

    /// Whether a folder is neither of the project nor for temporary files.
    pub fn away(&self, real: &Path) -> bool { !self.own_code(real) && (!self.is_temporary(real) || real.starts_with(&self.home)) }

    /// Whether a search through a folder comes to a file with a login, by the names of the files. `ignores`: it leaves out what git
    /// ignores. `names`: it only looks at files with such a name. None: there is too much to look at.
    pub fn finds_login(&self, root: &Path, hidden: bool, ignores: bool, names: &[&str]) -> Option<bool> {
        let (mut left, mut folders) = (MAX_ENTRIES, vec![root.to_path_buf()]);
        let looks = |name: &str| names.is_empty() || names.iter().any(|pattern| fits(base(pattern), name));
        // Names of the project are read more kindly.
        let place = Path::new(if self.away(root) { "/" } else { "" });
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(&folder).into_iter().flatten().flatten() {
                if left == 0 || !self.budget.enter() || !self.budget.spend(100) { return None; }
                left -= 1;
                let name = entry.file_name();
                let name = name.to_string_lossy();
                // A key in published code belongs to nobody.
                if name.starts_with('.') && !hidden || matches!(&*name, ".git" | "node_modules" | "target" | ".venv" | "venv" | "site-packages") { continue; }
                let private = super::shows::login(&place.join(&*name)) && (name.starts_with('.') || credential(&name)) && !(ignores && ignored(&folder, &name));
                match entry.file_type() {
                    Ok(kind) if kind.is_dir() => if private && name.starts_with('.') && looks("x") { return Some(true) } else { folders.push(entry.path()) },
                    Ok(kind) if kind.is_file() && private && looks(&name) => return Some(true),
                    _ => {}
                }
            }
        }
        Some(false)
    }

    /// Whether a file is code of the project, also in a worktree of it.
    pub fn own_code(&self, real: &Path) -> bool { self.inside && real.starts_with(self.project) || self.worktree(real).is_some() }

    pub fn is_temporary(&self, real: &Path) -> bool { real.starts_with("/dev/shm") || self.temp.iter().any(|temp| below(real, temp) && !below(temp, real)) }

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
        if !self.budget.spend(text.len()) { return Reach::Protected; }
        let text = without_urls(text);
        let (mut worst, mut seen) = (Reach::Ordinary, HashSet::new());
        if ["homedir", "expanduser", "Path.home", "getpwuid"].iter().any(|word| text.contains(word)) { worst = Reach::Doubt; }
        let plain = text.replace(['\'', '"', '\\'], "");
        for text in [&text, &plain] {
            for word in pieces(text).filter(|word| word.len() > 1) {
                if !self.budget.spend(15) { return Reach::Protected; }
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

/// Whether something in a text comes from elsewhere, and can be any text.
pub(super) fn unread(text: &str) -> bool { text.match_indices(UNKNOWN).any(|(at, _)| !text[at + 1..].starts_with([NUMBER, UNSET])) }

/// Whether a value has a command in it that a shell would start if it read the value again.
fn holds_command(value: &str) -> bool { value.contains('`') || value.replace([UNKNOWN, NUMBER, UNSET, CUT], "").contains("$(") }

/// Whether a line gives a name another meaning: `wc() { … }`.
fn defines(text: &str) -> bool { text.contains("function ") || text.match_indices("()").any(|(at, _)| text[at + 2..].trim_start().starts_with(['{', '('])) }

/// A word of a plain line, and whether the shell can make others of it: a pattern, or a variable without quotes.
type Plain = (String, bool);

/// The words of a line whose commands stand one behind the other, each with its pipe: `a | b; c`. None if anything else is in it. A file
/// behind `<` is left out.
fn plain_words(text: &str) -> Option<Vec<Vec<Vec<Plain>>>> {
    let (mut all, mut word, mut skips, mut left) = (vec![vec![Vec::new()]], None::<Plain>, false, text.chars().peekable());
    loop {
        let c = left.next();
        if c.is_none_or(|c| c.is_whitespace() || ";|&<".contains(c)) {
            if let Some(word) = word.take() && !std::mem::take(&mut skips) { all.last_mut()?.last_mut()?.push(word); }
            match c {
                None => return (!skips).then_some(all),
                Some('<') => { if skips || left.next_if(|next| "<(&>".contains(*next)).is_some() { return None; } skips = true; }
                Some(';' | '\n') => all.push(vec![Vec::new()]),
                Some('&') => { left.next_if_eq(&'&')?; all.push(vec![Vec::new()]); }
                Some('|') => if left.next_if_eq(&'|').is_some() { all.push(vec![Vec::new()]) } else { all.last_mut()?.push(Vec::new()) },
                _ => {}
            }
            continue;
        }
        let own = word.get_or_insert_with(Plain::default);
        match c? {
            '\'' => loop { match left.next()? { '\'' => break, c => own.0.push(c) } },
            '"' => loop { match left.next()? { '"' => break, '`' => return None, '$' if left.peek() == Some(&'(') => return None, '\\' => own.0.push(left.next()?), c => own.0.push(c) } },
            '\\' => own.0.push(left.next()?),
            '`' | '(' | ')' | '>' => return None,
            '#' if own.0.is_empty() => return None,
            c => { own.1 |= "$*?[{~".contains(c); own.0.push(c); }
        }
    }
}

/// Whether a line prints one number, or numbers with nothing between them. Only plain forms count. `is_file`: whether a name is one.
fn prints_number(line: &str, is_file: &dyn Fn(&str) -> bool) -> bool {
    /// What stands behind the number: nothing, or its end and a text.
    #[derive(PartialEq, Clone, Copy)]
    enum Prints { Number, Tab, Space, Colon }
    let Some(lines) = plain_words(&line.replace("2>/dev/null", "")) else { return false };
    let lines = lines.into_iter().filter(|line| line.iter().any(|part| !part.is_empty())).collect::<Vec<_>>();
    // `+%Y-%m-%d`, but no text.
    let format = |word: &str| word.strip_prefix("+%").is_some_and(|rest| rest.split('%').all(|part| {
        let part = part.trim_start_matches(|c: char| c.is_ascii_digit() || c == '-');
        part.starts_with(['s', 'N', 'Y', 'm', 'd', 'H', 'M', 'S', 'j', 'u', 'F', 'y']) && !part[1..].contains(|c: char| !c.is_ascii_digit() && !"-_:".contains(c))
    }));
    let digits = |word: &str| !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit());
    let prints = |parts: &Vec<Vec<Plain>>| parts.iter().enumerate().fold(None, |before, (at, part)| {
        let words = part.iter().map(|(word, _)| word.as_str()).collect::<Vec<_>>();
        let dashed = || words.iter().skip(1).filter(|word| word.starts_with('-') && word.len() > 1);
        let letters = |known: &str| dashed().all(|word| word[1..].chars().all(|c| known.contains(c)));
        let has = |letter: char| dashed().any(|word| word.contains(letter));
        // Another word can come out of a pattern, and that can be an option.
        let fixed = part.iter().all(|(_, open)| !open);
        let files = words.iter().skip(1).filter(|word| !word.starts_with('-') || word.len() == 1).count();
        Some(match &words[..] {
            ["nproc"] | ["id", "-u" | "-g"] => Prints::Number,
            ["date", format_] if format(format_) => Prints::Number,
            ["seq" | "echo", rest @ ..] if !rest.is_empty() && rest.iter().all(|word| digits(word)) => Prints::Number,
            ["wc", ..] if letters("lcwmL") => if files == 0 { Prints::Number } else { Prints::Space },
            ["du", ..] if letters("abcDHhkLlmSsxd0123456789") => Prints::Tab,
            ["stat", "-c" | "--format", format, rest @ ..] if !rest.iter().any(|word| word.starts_with('-')) && matches!(*format, "%s" | "%Y" | "%X" | "%Z" | "%W" | "%a" | "%h" | "%i" | "%u" | "%g" | "%z") => Prints::Number,
            ["ps", "-o", "pid=" | "ppid=" | "rss=" | "vsz=" | "etimes=", rest @ ..] if matches!(rest, [] | ["-p" | "-C" | "--ppid" | "-e", ..]) && !rest.iter().skip(1).any(|word| word.contains('o') && word.len() < 3 || word.starts_with('-')) => Prints::Number,
            ["pgrep", ..] if fixed && letters("fxnouvialc") => if has('a') || has('l') { Prints::Space } else { Prints::Number },
            ["grep", ..] if has('c') && letters("ciEFwxvsPh") && files <= 2 && part.iter().skip(1).filter(|(word, _)| !word.starts_with('-')).skip(1).all(|(_, open)| !open) => Prints::Number,
            // `12:text`, if it reads one file.
            [name @ ("grep" | "rg"), rest @ ..] if has('n') => {
                let (mut others, mut rest) = (Vec::new(), rest.iter().zip(&part[1..]));
                while let Some((word, (_, open))) = rest.next() {
                    let Some(letters) = word.strip_prefix('-').filter(|letters| !letters.is_empty()) else { others.push((*word, *open)); continue };
                    let (letters, most) = letters.split_once('m').map_or((letters, None), |(letters, most)| (letters, Some(most)));
                    if !letters.chars().all(|c| "nEFiwxPosh".contains(c)) || *name == "rg" && letters.contains('E') { return None; }
                    if most.is_some_and(|most| !digits(most) && !(most.is_empty() && rest.next().is_some_and(|(count, _)| digits(count)))) { return None; }
                }
                match others[..] {
                    [_] if *name == "grep" || at > 0 => Prints::Colon,
                    [_, (file, false)] if *name == "grep" || is_file(file) => Prints::Colon,
                    _ => return None,
                }
            }
            ["git", "rev-list", rest @ ..] if fixed => {
                let own = rest.iter().take_while(|word| **word != "--").filter(|word| word.starts_with('-')).collect::<Vec<_>>();
                let known = |word: &str| matches!(word, "--count" | "--all" | "--no-merges" | "--merges" | "--first-parent" | "--branches" | "--remotes" | "--tags") || ["--since=", "--until=", "--after=", "--before=", "--author=", "--grep="].iter().any(|own| word.starts_with(own));
                if !own.contains(&&"--count") || !own.iter().all(|word| known(word)) { return None; }
                Prints::Number
            }
            // Filters.
            ["head" | "tail"] if at > 0 => before?,
            ["head" | "tail", "-n", count] if at > 0 && digits(count.trim_start_matches(['+', '-'])) => before?,
            ["head" | "tail", count] if at > 0 && count.strip_prefix('-').is_some_and(|count| digits(count.trim_start_matches('n'))) => before?,
            ["sort"] | ["sort", "-n" | "-u" | "-r" | "-nr" | "-rn" | "-nu" | "-un"] if at > 0 => before?,
            ["xargs"] if at > 0 => before.filter(|before| matches!(before, Prints::Number | Prints::Space))?,
            ["tr", "-d", _] => before.filter(|before| *before == Prints::Number)?,
            ["awk", script] if script.replace(' ', "") == "{print$1}" => { before.filter(|before| *before != Prints::Colon)?; Prints::Number }
            ["awk", "-F:", script] | ["awk", "-F", ":", script] if script.replace(' ', "") == "{print$1}" => { before.filter(|before| matches!(before, Prints::Colon | Prints::Number))?; Prints::Number }
            ["cut", rest @ ..] => {
                let (options, files) = options(rest, "fd", &[]);
                let by = options.iter().find(|(name, _)| *name == "d").map_or(Some("\t"), |(_, by)| *by)?;
                if !files.is_empty() || options.len() > 2 || !options.contains(&("f", Some("1"))) || !options.iter().all(|(name, _)| matches!(*name, "f" | "d")) { return None; }
                before.filter(|before| *before == Prints::Number || *before == match by { "\t" => Prints::Tab, " " => Prints::Space, ":" => Prints::Colon, _ => Prints::Number })?;
                Prints::Number
            }
            _ => return None,
        })
    }) == Some(Prints::Number);
    !lines.is_empty() && lines.iter().all(prints)
}

/// Whether a name fits a pattern for names of files. What only the shell knows can be any part of it.
pub(super) fn fits(pattern: &str, name: &str) -> bool {
    if pattern.len() > 200 || pattern.matches('{').count() > 4 { return true; }
    if let Some((before, rest)) = pattern.split_once('{') && let Some((inner, after)) = rest.split_once('}') { return inner.split(',').any(|part| fits(&format!("{before}{part}{after}"), name)); }
    let (pattern, name) = (pattern.to_lowercase().chars().collect::<Vec<_>>(), name.to_lowercase().chars().collect::<Vec<_>>());
    // The lengths of the start of the name that the pattern can have taken so far.
    let mut taken = vec![false; name.len() + 1];
    taken[0] = true;
    let mut at = 0;
    while let Some(&c) = pattern.get(at) {
        at += 1;
        match c {
            '*' | ANY | UNKNOWN => { for n in 0..name.len() { taken[n + 1] |= taken[n]; } }
            NUMBER | UNSET | CUT => {}
            _ => {
                let set = if c == '[' { pattern[at..].iter().skip(1).position(|c| *c == ']') } else { None };
                if let Some(end) = set { at += end + 2; }
                for n in (0..name.len()).rev() { taken[n + 1] = taken[n] && (set.is_some() || c == '?' || c == name[n]); }
                taken[0] = false;
            }
        }
    }
    taken[name.len()]
}

/// Whether a text is surely a sum, as in `$(($(date +%s)-start))`: what the shell runs in it stands in `$(…)`.
fn sum(text: &str) -> bool {
    let (mut rest, mut last, mut gap) = (text, ' ', false);
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        if c == ' ' { gap = true; continue; }
        if c == '$' && rest.starts_with('(') {
            let Some(end) = closed_by(&rest[1..], '(', ')') else { return false };
            rest = &rest[end + 2..];
        }
        let part = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '$');
        if !part(c) && !"+-*/%".contains(c) || part(c) && part(last) && (gap || last == '$' && c == '$') { return false; }
        (last, gap) = (c, false);
    }
    true
}

/// Where a program of the system lies, as `command -v` tells it. None for one that somebody else could have put there.
fn system_program(name: &str) -> Option<String> {
    if name.starts_with(['-', '.']) || !name.chars().all(|c| c.is_ascii_alphanumeric() || "_.+-".contains(c)) { return None; }
    let path = std::env::split_paths(&std::env::var_os("PATH")?).map(|folder| folder.join(name)).find(|path| path.is_file())?;
    ["/usr/bin", "/usr/sbin", "/bin", "/sbin"].iter().any(|folder| path.parent() == Some(Path::new(folder))).then(|| path.to_str().map(str::to_owned))?
}

/// The number of the user, as `id -u` prints it.
fn user() -> String { unsafe { libc::getuid() }.to_string() }

/// Parts of a text that can be a path or a name.
pub(super) fn pieces(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric() && !"_-./~".contains(c)).filter(|word| !word.is_empty())
}

/// Whether parts of a path below the home folder are the source of installed code: of cargo, of rustup and of node.
fn installed(parts: &[std::borrow::Cow<str>]) -> bool {
    let parts = parts.iter().map(|part| &**part).collect::<Vec<_>>();
    let hidden = |parts: &[&str]| parts.iter().any(|part| part.starts_with('.') && !HARMLESS.contains(part));
    let rest = match &parts[..] {
        [".cargo", "registry", "src", rest @ ..] | [".cargo", "git", "checkouts", rest @ ..] | [".rustup", "toolchains", rest @ ..]
        | [".nvm", "versions", "node", _, "lib", "node_modules", rest @ ..] | [".local", "share", "mise", "installs", "node", _, "lib", "node_modules", rest @ ..]
        | [".npm-global" | ".local", "lib", "node_modules", rest @ ..] => rest,
        _ => return false,
    };
    !hidden(rest)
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
pub(super) type Word = Vec<String>;

struct Shell<'a> {
    /// Tells apart what it does not know (`NUMBER`, `UNSET`).
    marks: bool,
    /// A program is what its name says.
    trusts: bool,
    again: bool,
    splits: HashSet<usize>,
    outside: &'a Outside<'a>,
    place: &'a Place,
    vars: HashMap<String, Vec<String>>,
    commands: Vec<Vec<Word>>,
    /// The commands that read what frag does not see from a pipe, and whether the one that is being read does.
    fed: HashSet<usize>,
    pipe: bool,
    /// Texts for a program or a file, each with the number of its command.
    texts: Vec<(usize, String)>,
    /// The same before it is known whether a shell of the line runs them.
    bodies: Vec<(usize, String)>,
    /// A loop or a function can change the folder more than once.
    repeats: bool,
    /// The line goes to a folder that is not known.
    lost: bool,
    /// The words of commands behind `<` and `>`, by the number of the command.
    redirects: HashMap<(usize, usize), Redirect>,
    /// The commands in `$(…)`, whose output becomes words of the line.
    inner: HashSet<usize>,
    /// It uses a login that stands in the environment, or its end cannot be told.
    login: bool,
    broken: bool,
    /// Some values of a variable are left out.
    cut: bool,
    worst: Reach,
}

/// What the shell does with the word behind a `<` or `>`.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Redirect {
    /// Reads a file.
    From,
    /// Writes a file.
    Into,
    /// `2>&1`, `>&-`: copies or closes a descriptor.
    Copy,
    /// `<<<`: the word itself.
    Text,
}

/// `1`, `-` or `1-`. A longer number is none, and then a shell takes it for the name of a file.
fn is_descriptor(word: &str) -> bool {
    let number = word.strip_suffix('-').unwrap_or(word);
    word == "-" || (1..=3).contains(&number.len()) && number.bytes().all(|b| b.is_ascii_digit())
}

/// A line in its commands, for `shows`.
pub(super) struct Parts {
    pub commands: Vec<Vec<Word>>,
    /// The words behind `<` and `>`, by their command and their place in it. They are no words of the program.
    pub redirects: HashMap<(usize, usize), Redirect>,
    pub texts: Vec<(usize, String)>,
    /// The commands in `$(…)`, whose output becomes words of the line.
    pub inner: HashSet<usize>,
    pub folders: Vec<PathBuf>,
    pub sends: bool,
    pub login: bool,
    pub broken: bool,
    /// Its words do not say all that they can be: a variable has too many values.
    pub cut: bool,
    /// The shell looks for a command in a value that comes from elsewhere, or a value holds one: `x='a[$(ls)]'; echo $((x))`.
    pub again: bool,
    /// It goes to a folder that is not known.
    pub lost: bool,
    /// The commands with a variable that the shell cuts into words.
    pub splits: HashSet<usize>,
}

impl Parts {
    /// The words that a program gets: those behind `<` and `>` are for the shell.
    pub fn own(&self, at: usize) -> Vec<&Word> {
        self.commands[at].iter().enumerate().filter(|(n, _)| !self.redirects.contains_key(&(at, *n))).map(|(_, word)| word).collect()
    }
}

/// The words of the command that is being read.
#[derive(Default)]
struct Open { splits: bool, words: Vec<Word>, word: Option<Word>, heres: Vec<Here>, redirect: Option<Redirect>, redirects: Vec<(usize, Redirect)> }

/// What ends the text of a here-document, whether that is quoted, whether tabs before it count, and its command.
type Here = (String, bool, bool, usize);

impl Open {
    fn push(&mut self, text: &str) { self.word.get_or_insert_with(|| vec![String::new()]).iter_mut().for_each(|word| word.push_str(text)); }
}

/// The length of a text up to the `close` that ends it.
pub(super) fn closed_by(text: &str, open: char, close: char) -> Option<usize> {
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

/// Whether a path is a long output that Claude stored for a session of this project:
/// `~/.claude/projects/<project>/<session>/tool-results/<name>`. Nothing in it may be a link.
fn stored_output(path: &Path, home: &Path, project: &Path) -> bool {
    let Some(project) = project.to_str() else { return false };
    let folder = home.join(".claude/projects").join(project.replace(|c: char| !c.is_ascii_alphanumeric(), "-"));
    let Ok(rest) = path.strip_prefix(&folder) else { return false };
    let parts = rest.components().map(|part| part.as_os_str().to_str()).collect::<Option<Vec<_>>>();
    let Some([session, "tool-results", name]) = parts.as_deref() else { return false };
    session.len() == 36 && session.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
        && !name.starts_with('.') && matches!(name.rsplit_once('.'), Some((_, "txt" | "json")))
        && resolve(Path::new(""), path).as_deref() == Some(path) && path.is_file()
}

/// Whether a word of the shell stands before a command.
fn begins_command(word: &str) -> bool { matches!(word, "do" | "then" | "else" | "while" | "until" | "if" | "elif" | "!") }

pub(super) fn is_name(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

pub(super) fn base(word: &str) -> &str { word.rsplit('/').next().unwrap_or(word) }

pub(super) fn is_shell(word: &str) -> bool { SHELLS.contains(&word) || matches!(base(word), "bash" | "sh" | "zsh" | "dash" | "fish" | "ksh") }

impl Shell<'_> {
    fn doubt(&mut self) { self.worst = self.worst.max(Reach::Doubt); }

    /// Where a quote or a bracket ends is not known, so nobody knows what the commands are.
    fn torn(&mut self) { self.broken = true; self.doubt(); }

    /// No ordinary line is so deep or so long.
    fn give_up(&mut self) { self.broken = true; self.worst = self.worst.max(Reach::Protected); }

    /// Whether frag does not see what the last command gives to a pipe.
    fn unseen(&self) -> bool {
        let Some(last) = self.commands.last() else { return true };
        !tells(last) || last.iter().flatten().any(|word| word.contains(UNKNOWN)) || self.fed.contains(&(self.commands.len() - 1)) && last[0][0] == "cat"
    }

    /// Splits a shell text into commands. What it cannot follow is a doubt.
    fn read(&mut self, text: &str, depth: usize) {
        if depth > MAX_DEPTH { return self.give_up(); }
        let (mut rest, mut open) = (text, Open::default());
        while let Some(c) = rest.chars().next() {
            // A letter goes to every value of the word.
            if !self.outside.budget.spend(3 + open.word.as_ref().map_or(0, Vec::len)) { return self.doubt(); }
            rest = &rest[c.len_utf8()..];
            match c {
                '\n' => { self.end(&mut open); rest = self.heres(&mut open, rest, depth); }
                '|' if !rest.starts_with('|') => { self.end(&mut open); self.pipe = self.unseen(); }
                ';' | '|' | '&' | '(' | ')' => {
                    self.end(&mut open);
                    if c == '|' { rest = &rest[1..]; }
                }
                _ if c.is_whitespace() => self.close(&mut open),
                '#' if open.word.is_none() => rest = rest.find('\n').map_or("", |end| &rest[end..]),
                '<' if rest.starts_with('<') && !rest.starts_with("<<") => {
                    self.close(&mut open);
                    let tabs = rest[1..].starts_with('-');
                    rest = rest[1 + usize::from(tabs)..].trim_start_matches([' ', '\t']);
                    let end = rest.find(|c: char| c.is_whitespace() || ";|&<>()".contains(c)).unwrap_or(rest.len());
                    let name = rest[..end].replace(['\'', '"', '\\'], "");
                    open.heres.push((name.clone(), name.len() < end, tabs, self.commands.len()));
                    rest = &rest[end..];
                }
                '<' | '>' => {
                    // The number of what is redirected is no word.
                    if open.word.as_ref().is_some_and(|word| word[0].bytes().all(|b| b.is_ascii_digit())) { open.word = None; }
                    self.close(&mut open);
                    // zsh writes a file with `>&|` and `>&!` too.
                    let copy = c == '>' && rest.strip_prefix('&').is_some_and(|rest| !rest.starts_with(['<', '>', '&', '|', '!']));
                    open.redirect = Some(if copy { Redirect::Copy } else if c == '>' || rest.starts_with('>') { Redirect::Into } else if rest.starts_with("<<") { Redirect::Text } else { Redirect::From });
                    rest = rest.trim_start_matches(['<', '>', '&', '|']);
                    // `>(sudo ls)` begins a command, no file.
                    if rest.starts_with('(') { open.redirect = None; }
                }
                '\\' => if let Some(next) = rest.chars().next() {
                    rest = &rest[next.len_utf8()..];
                    if next != '\n' { open.push(next.encode_utf8(&mut [0; 4])); }
                },
                '\'' => {
                    let Some((body, after)) = rest.split_once('\'') else { return self.torn() };
                    open.push(body);
                    rest = after;
                }
                '"' => {
                    let Some(end) = quote_end(rest) else { return self.torn() };
                    open.push("");
                    self.expanded(&rest[..end], &mut open, depth);
                    rest = &rest[end + 1..];
                }
                '$' => rest = self.dollar(rest, &mut open, depth, false),
                '`' => {
                    let Some((body, after)) = rest.split_once('`') else { return self.torn() };
                    self.within(body, &open.words, depth);
                    open.push(self.output(body, false));
                    rest = after;
                }
                '*' | '?' => open.push(&ANY.to_string()),
                '[' | '{' => {
                    let close = if c == '[' { ']' } else { '}' };
                    let end = rest.find(|c: char| c.is_whitespace() || c == close);
                    self.outside.budget.spend(end.unwrap_or(rest.len()) / 4);
                    let end = end.filter(|end| *end > 0 && rest[*end..].starts_with(close));
                    match end {
                        // Each kind of files is a filter of its own: `--include=*.{rs,toml}`.
                        Some(end) if self.marks && c == '{' && rest[..end].contains(',') && !rest[..end].contains(['$', '`', '\'', '"', '\\']) && open.word.as_ref().is_some_and(|word| word.len() == 1 && word[0].starts_with("--include=")) => {
                            let start = open.word.take().unwrap_or_default().concat();
                            open.word = Some(rest[..end].split(',').take(MAX_VALUES).map(|kind| format!("{start}{kind}")).collect());
                            rest = &rest[end + 1..];
                        }
                        Some(end) if c == '[' || rest[..end].contains(',') || rest[..end].contains("..") => {
                            // Every part of `{a,b}` may hold more than a name.
                            if rest[..end].contains(['/', '$', '`']) || c == '{' && rest[..end].split(',').any(|part| part.starts_with('.')) { self.doubt(); }
                            // One of the parts can be an option, or its end: `{-delete,-print}`, `-{delete,x}`.
                            let option = c == '{' && (rest[..end].split(',').any(|part| part.starts_with('-'))
                                || open.word.iter().flatten().any(|word| word.strip_prefix('-').is_some_and(|word| word.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))));
                            open.push(&(if option { UNKNOWN } else { ANY }).to_string());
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
        if depth > MAX_DEPTH { return self.give_up(); }
        let mut rest = text;
        while let Some(at) = rest.find(['$', '`', '\\']) {
            if !self.outside.budget.spend((8 + at / 8) * open.word.as_ref().map_or(1, Vec::len)) { return self.doubt(); }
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
                    let Some((body, after)) = rest.split_once('`') else { return self.torn() };
                    self.within(body, &open.words, depth);
                    open.push(self.output(body, true));
                    rest = after;
                }
                _ => rest = self.dollar(rest, open, depth, true),
            }
        }
        open.push(rest);
    }

    /// Reads the commands whose output becomes words of a command of the line. One that only prints or compares it makes no name of it.
    fn within(&mut self, line: &str, command: &[Word], depth: usize) {
        let prints = command.iter().find(|word| !begins_command(&word[0])).is_some_and(|name| matches!(name[0].as_str(), "echo" | "printf" | "test" | "[" | "[["));
        let from = self.commands.len();
        self.read(line, depth + 1);
        if !prints { self.inner.extend(from..self.commands.len()); }
    }

    /// What stands for the output of a command.
    fn output(&self, line: &str, quoted: bool) -> &'static str {
        let is_file = |name: &str| self.outside.at(&self.place.cwd, name).is_some_and(|real| real.is_file());
        let number = self.marks && self.trusts && prints_number(line, &is_file);
        if number { "\u{2}\u{3}" } else if !self.marks || quoted { "\u{2}" } else { "\u{2}\u{2}" }
    }

    /// Reads a sum, a subscript or the like. The shell calculates the values of the names in it too, and starts a command in them.
    fn calculate(&mut self, text: &str, depth: usize) {
        let mut open = Open::default();
        self.expanded(text, &mut open, depth + 1);
        self.again |= self.marks && open.word.iter().flatten().any(|text| self.starts_again(text, 0));
    }

    fn starts_again(&self, text: &str, depth: usize) -> bool {
        if unread(text) || holds_command(text) || !self.outside.budget.spend(10 + text.len()) { return true; }
        depth < 4 && text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').filter_map(|name| self.vars.get(name)).flatten().any(|value| self.starts_again(value, depth + 1))
    }

    /// What follows a `$`. Gives the text behind it.
    fn dollar<'t>(&mut self, rest: &'t str, open: &mut Open, depth: usize, quoted: bool) -> &'t str {
        let unknown = UNKNOWN.to_string();
        if let Some(inner) = rest.strip_prefix("((") {
            let Some(end) = inner.find("))") else { self.torn(); return "" };
            // It can be commands in brackets as well.
            self.calculate(&inner[..end], depth);
            if !sum(&inner[..end]) { self.read(&inner[..end], depth + 1); }
            open.push("0");
            return &inner[end + 2..];
        }
        // An old form of a sum.
        if self.marks && let Some(inner) = rest.strip_prefix('[') && let Some(end) = closed_by(inner, '[', ']') {
            self.calculate(&inner[..end], depth);
            open.push("0");
            return &inner[end + 1..];
        }
        if let Some(inner) = rest.strip_prefix('(') {
            let Some(end) = closed_by(inner, '(', ')') else { self.torn(); return "" };
            let line = inner[..end].trim();
            self.within(line, &open.words, depth);
            let words = line.split_whitespace().collect::<Vec<_>>();
            match words[..] {
                ["mktemp", ref options @ ..] if options.iter().all(|option| matches!(*option, "-d" | "-q" | "-u" | "--directory")) => open.push("/tmp/new"),
                ["pwd"] => open.push("."),
                ["id", "-u"] => open.push(&user()),
                ["git", "rev-parse", "--show-toplevel"] => open.push(&self.outside.project.to_string_lossy()),
                ["command", "-v", name] | ["type", "-P" | "-p", name] | ["which", name] => open.push(&system_program(name).unwrap_or_else(|| format!("{unknown}{}", if is_name(name) { name } else { "" }))),
                _ => open.push(self.output(line, quoted)),
            }
            return &inner[end + 1..];
        }
        if let Some(inner) = rest.strip_prefix('{') {
            let Some(end) = closed_by(inner, '{', '}') else { self.torn(); return "" };
            let body = &inner[..end];
            // `${a[x]}` and `${a:x}` calculate, `${x@P}` and `${(e)x}` of zsh start what stands in the value.
            let named = body.trim_start_matches(['#', '!']);
            let (name, more) = named.split_at(named.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').unwrap_or(named.len()));
            if self.marks && (more.starts_with('[') || more.strip_prefix(':').is_some_and(|more| !more.starts_with(['-', '=', '+', '?']))) { self.calculate(&more[1..], depth); }
            let zsh = || body.strip_prefix('(').and_then(|rest| rest.split_once(')')).is_some_and(|(flags, _)| flags.contains(['e', 'P']));
            let from_elsewhere = |name: &str| self.vars.get(name).is_some_and(|values| values.iter().any(|value| unread(value)));
            // `${~x}` and `${=x}` of zsh find files and cut words, `${!x}` is the variable that `x` names.
            let marked = body.strip_prefix(['~', '=', '^']).map(|rest| rest.trim_start_matches(['~', '=', '^']));
            self.again |= more.contains("@P") || zsh() || body.starts_with('!') && from_elsewhere(name) || marked.is_some_and(from_elsewhere);
            self.login |= self.marks && body.starts_with('!') && self.vars.get(name).is_some_and(|values| values.iter().any(|value| secret(value) && !self.vars.contains_key(value)));
            if is_name(body) {
                self.variable(body, open, quoted);
            } else if body.starts_with('#') {
                open.push("0");
            } else {
                // `\${a:-~/x}`: the other value stands in it.
                let at = body.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').unwrap_or(body.len());
                let mut other = Open::default();
                // What `${f##*/}` takes away is a pattern and no path.
                let pattern = at > 0 && body[at..].starts_with(['#', '%']) && !body.contains(['$', '`', '(']);
                if !pattern { self.expanded(body[at..].trim_start_matches([':', '-', '=', '+', '?']), &mut other, depth + 1); }
                self.close(&mut other);
                self.commands.extend(other.words.into_iter().map(|word| vec![vec![":".into()], word]));
                if body[..at].ends_with("HOME") || body.starts_with('!') { self.doubt(); }
                self.login |= secret(&body[..at]) && !self.vars.contains_key(&body[..at]);
                if secret(&body[..at]) && !self.vars.contains_key(&body[..at]) { self.worst = self.worst.max(Reach::Protected); }
                let cut = self.marks && (body.starts_with('!') || at > 0) && (body.starts_with('!') || body[at..].starts_with(['#', '%', '/', ',', '^']) || body[at..].strip_prefix(':').is_some_and(|rest| !rest.starts_with(['-', '=', '+', '?'])));
                open.push(if cut { "\u{2}\u{5}" } else { &unknown });
            }
            return &inner[end + 1..];
        }
        match rest.chars().next() {
            Some(c) if c.is_ascii_alphabetic() || c == '_' => {
                let end = rest.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').unwrap_or(rest.len());
                self.variable(&rest[..end], open, quoted);
                &rest[end..]
            }
            Some('?' | '$' | '!' | '#') => { open.push("0"); &rest[1..] }
            Some(c) if c.is_ascii_digit() || matches!(c, '@' | '*' | '-') => { open.push(self.output("", quoted)); &rest[1..] }
            Some('\'') if !quoted => {
                // `$'\x2e'`
                let Some((text, end)) = escaped(&rest[1..]) else { self.torn(); return "" };
                if rest[1..=end].contains('\\') { self.doubt(); }
                match text { Some(text) if self.marks || !rest[1..=end].contains('\\') => open.push(&text), _ => open.push(&unknown) }
                &rest[end + 2..]
            }
            // `$~x` of zsh.
            Some(c @ ('~' | '=' | '^')) if self.marks && rest[1..].starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') => {
                let end = rest[1..].find(|c: char| !c.is_ascii_alphanumeric() && c != '_').map_or(rest.len(), |end| end + 1);
                self.again |= self.vars.get(&rest[1..end]).is_some_and(|values| values.iter().any(|value| unread(value)));
                open.push(&format!("${c}"));
                &rest[1..]
            }
            // `$"x"` is `x` in bash, or its translation.
            Some('"') if !quoted => { self.doubt(); open.push(&unknown); rest }
            _ => { open.push("$"); rest }
        }
    }

    fn variable(&mut self, name: &str, open: &mut Open, quoted: bool) {
        let own = |text: &str| vec![text.to_owned()];
        let mut values = match name {
            "HOME" => own("~"),
            "PWD" => own("."),
            "TMPDIR" => own(&std::env::temp_dir().to_string_lossy()),
            "XDG_CONFIG_HOME" => own("~/.config"),
            "XDG_DATA_HOME" => own("~/.local/share"),
            "XDG_STATE_HOME" => own("~/.local/state"),
            "XDG_CACHE_HOME" => own("~/.cache"),
            "XDG_RUNTIME_DIR" => own(&format!("/run/user/{}", user())),
            "SSH_AUTH_SOCK" => own("/run/user/ssh"),
            "UID" | "EUID" => own(&user()),
            "CLAUDE_CONFIG_DIR" => own("~/.claude"),
            "CODEX_HOME" => own("~/.codex"),
            "COPILOT_HOME" => own("~/.copilot"),
            "GNUPGHOME" => own("~/.gnupg"),
            "ZDOTDIR" | "BASH_ENV" => own("~/.zshrc"),
            "USER" | "LOGNAME" => own(&self.outside.home.file_name().unwrap_or_default().to_string_lossy()),
            _ => Vec::new(),
        };
        let set = self.vars.get(name);
        let upper = name.to_ascii_uppercase();
        let secret = ["TOKEN", "SECRET", "PASSWORD", "PASSWD", "API_KEY", "CREDENTIAL"].iter().any(|part| upper.contains(part));
        self.login |= set.is_none() && self::secret(name);
        if set.is_none() && secret { self.worst = self.worst.max(if self::secret(name) { Reach::Protected } else { Reach::Doubt }); }
        values.extend(set.into_iter().flatten().filter(|value| !values.contains(value)).cloned().collect::<Vec<_>>());
        if values.is_empty() { values.push(if self.marks { [UNKNOWN, UNSET].iter().collect() } else { UNKNOWN.to_string() }); }
        if self.marks {
            // Without quotes the shell cuts the value into words, and only there.
            for value in values.iter_mut().filter(|value| unread(value)) {
                while value.contains("\u{2}\u{2}") { *value = value.replace("\u{2}\u{2}", "\u{2}"); }
                if !quoted { *value = value.replace(UNKNOWN, "\u{2}\u{2}").replace("\u{2}\u{2}\u{3}", "\u{2}\u{3}").replace("\u{2}\u{2}\u{4}", "\u{2}\u{4}"); }
            }
            open.splits |= !quoted && values.iter().any(|value| value.contains(char::is_whitespace));
        }
        let word = open.word.take().unwrap_or_else(|| vec![String::new()]);
        if word.len() * values.len() > MAX_VALUES || word.iter().map(String::len).max().unwrap_or(0) + values.iter().map(String::len).max().unwrap_or(0) > MAX_WORD {
            self.doubt();
            self.cut = true;
            values.truncate(1);
            if values[0].len() > 1_000 { values[0] = UNKNOWN.to_string(); }
        }
        let bytes = word.iter().map(String::len).sum::<usize>() * values.len() + values.iter().map(String::len).sum::<usize>() * word.len();
        if !self.outside.budget.spend(30 + bytes / 8) { values = vec![UNKNOWN.to_string()]; }
        open.word = Some(word.iter().flat_map(|word| values.iter().map(move |value| format!("{word}{value}"))).collect());
    }

    /// Ends a word, and sets the variable if it sets one. A variable keeps all its values.
    fn close(&mut self, open: &mut Open) {
        let Some(word) = open.word.take() else { return };
        self.outside.budget.spend(10 + word.iter().map(String::len).sum::<usize>() / 8);
        for (name, value) in word.iter().filter_map(|word| word.split_once('=')) {
            let (name, more) = name.strip_suffix('+').map_or((name, false), |name| (name, true));
            if is_name(name) { self.set(name, if more { UNKNOWN.to_string() } else { value.to_owned() }); }
        }
        if let Some(redirect) = open.redirect.take() {
            let copies = redirect != Redirect::Copy || word.iter().all(|word| is_descriptor(word));
            open.redirects.push((open.words.len(), if copies { redirect } else { Redirect::Into }));
        }
        open.words.push(word);
    }

    fn set(&mut self, name: &str, value: String) {
        self.again |= self.marks && holds_command(&value);
        let values = self.vars.entry(name.into()).or_default();
        self.outside.budget.spend(values.len() * (2 + value.len() / 32));
        if !values.contains(&value) { values.push(value); }
        if values.len() > MAX_VALUES { values.truncate(MAX_VALUES); self.cut = true; self.doubt(); }
    }

    fn end(&mut self, open: &mut Open) {
        self.close(open);
        let words = std::mem::take(&mut open.words);
        let mut redirects = std::mem::take(&mut open.redirects);
        let is_file = |redirects: &[(usize, Redirect)], at: usize| redirects.iter().any(|(word, _)| *word == at);
        // `>if ls`: a file may have the name of a keyword, and one before the program is still written.
        let start = words.iter().enumerate().position(|(at, word)| !is_file(&redirects, at) && !begins_command(&word[0])).unwrap_or(0);
        let kept = (0..words.len()).filter(|at| *at >= start || is_file(&redirects, *at)).collect::<Vec<_>>();
        for (word, _) in &mut redirects { *word = kept.partition_point(|at| at < word); }
        let mut words = words.into_iter().enumerate().filter(|(at, _)| kept.binary_search(at).is_ok()).map(|(_, word)| word).collect::<Vec<_>>();
        if self.marks {
            // `2>x cat a` is `cat a 2>x`: the program comes first.
            let mut places = redirects.iter().map(|(word, _)| *word).peekable();
            let (files, own): (Vec<_>, Vec<_>) = words.into_iter().enumerate().partition(|(word, _)| places.next_if_eq(word).is_some());
            for (n, (word, _)) in redirects.iter_mut().enumerate() { *word = own.len() + n; }
            words = own.into_iter().chain(files).map(|(_, word)| word).collect();
        }
        for (word, redirect) in redirects { self.redirects.insert((self.commands.len(), word), redirect); }
        let fed = std::mem::take(&mut self.pipe);
        if std::mem::take(&mut open.splits) { self.splits.insert(self.commands.len()); }
        // A test of numbers calculates its words, and `-v` a subscript.
        let counts = |word: &String| matches!(word.as_str(), "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge" | "-v");
        if self.marks && words.first().is_some_and(|word| matches!(word[0].as_str(), "[" | "[[" | "test")) && words.iter().flatten().any(counts) {
            self.again |= words[1..].iter().flatten().any(|word| self.starts_again(word, 0));
        }
        // `printf %d` of zsh calculates.
        if self.marks && let [name, format, values @ ..] = &words[..] && name[0] == "printf" {
            let counts = format.iter().map(|format| conversions(format)).max_by_key(|all| all.iter().filter(|number| **number).count()).unwrap_or_default();
            self.again |= !counts.is_empty() && values.iter().enumerate().any(|(at, word)| counts[at % counts.len()] && word.iter().any(|word| self.starts_again(word, 0)));
        }
        match words.first().map(|word| word[0].as_str()) {
            // `|` before a new line.
            None => { self.pipe = fed; return }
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
        if fed { self.fed.insert(self.commands.len()); }
        self.outside.budget.spend(60);
        self.commands.push(words);
        if self.commands.len() > MAX_WORDS { self.commands.truncate(MAX_WORDS); self.torn(); }
    }

    /// Takes the texts of the here-documents of the line that has ended.
    fn heres<'t>(&mut self, open: &mut Open, mut rest: &'t str, depth: usize) -> &'t str {
        for (name, quoted, tabs, at) in std::mem::take(&mut open.heres) {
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
                self.bodies.push((at, body.into()));
            } else {
                let mut text = Open::default();
                self.expanded(body, &mut text, depth);
                self.bodies.extend(text.word.unwrap_or_default().into_iter().map(|text| (at, text)));
            }
        }
        rest
    }

    /// Quoted words that a shell of the line runs, and here-documents that it reads, are commands too.
    fn unfold(&mut self) {
        let mut seen = 0;
        for depth in 1.. {
            let new = &self.commands[seen..];
            let shell = |words: &Vec<Word>| words.iter().flatten().any(|word| is_shell(word));
            // `echo bash 'sudo ls'` only prints that, and `grep bash 'sudo ls'` looks for it.
            let prints = |words: &Vec<Word>| self.marks && words.first().is_some_and(|word| word.iter().all(|word| matches!(word.as_str(), "echo" | "printf" | "grep" | "egrep" | "fgrep" | "rg")));
            let run = |words: &&Vec<Word>| !prints(words) && (shell(words) || words.iter().flatten().any(|word| matches!(base(word), "watch" | "script"))
                || words.iter().take(1).flatten().any(|word| matches!(word.as_str(), "eval" | "trap")));
            // With `-c` a shell reads no file and no text.
            let gives = |words: &Vec<Word>| words.iter().any(|word| word.iter().any(|word| word.starts_with('-') && !word.starts_with("--") && word.contains('c')));
            // What a program prints and a shell then runs is nobody's text if it comes from the network.
            let loads = self.commands.iter().flatten().flatten().any(|word| is_loader(word));
            let mut more = HashSet::new();
            for words in new.iter().filter(run) {
                let script = shell(words) && gives(words);
                let text = |word: &&String| word.contains(|c: char| c.is_whitespace() || loads && c == UNKNOWN || ";|&$`<>()".contains(c)) || script && !word.starts_with('-') && !is_shell(word);
                // The program itself is no text: `env X=y tmux new -c ~ bash`.
                let first = usize::from(words.first().is_some_and(|word| !word.iter().any(|word| word.contains(char::is_whitespace))));
                for word in words.iter().skip(first).flatten().filter(text) {
                    if self.outside.budget.spend(10 + word.len() / 8) { more.insert(word.clone()); }
                }
            }
            seen = self.commands.len();
            let bodies = std::mem::take(&mut self.bodies);
            if self.commands.iter().any(|words| shell(words) && !gives(words)) { more.extend(bodies.iter().map(|(_, body)| body.clone())); }
            self.texts.extend(bodies);
            if more.is_empty() { return; }
            if depth > MAX_DEPTH || self.outside.budget.spent() { return self.give_up(); }
            for text in more { self.read(&text, depth); }
        }
    }

    /// `scripts`: a file that is run counts with its text. Also tells whether a command stands outside the project.
    fn judge(mut self, scripts: bool) -> (Reach, bool) {
        self.unfold();
        let commands = std::mem::take(&mut self.commands);
        if commands.iter().flatten().map(Vec::len).sum::<usize>() > MAX_WORDS { return (Reach::Protected, false); }
        let (folders, named) = self.folders(&commands);
        let away = folders.iter().any(|folder| !folder.starts_with(self.outside.project));
        let mut worst = self.worst.max(self.sends(&commands));
        for folder in &folders { worst = worst.max(self.outside.place(folder)); }
        for (at, text) in &self.texts {
            let code = commands.get(*at).is_some_and(|words| runs_code(words) || tells(words) && commands.get(at + 1).is_some_and(|words| runs_code(words)));
            if code && deletes(text) { return (Reach::Sensitive, away); }
            worst = worst.max(self.outside.text(text, &folders, true));
        }
        let loaded = (0..commands.len()).filter(|at| commands[*at].iter().flatten().any(|word| is_loader(word))).collect::<HashSet<_>>();
        // Also where the pipe behind it leads.
        let loads = (0..commands.len()).filter(|at| loaded.contains(at) || self.fed.contains(at) && at.checked_sub(1).is_some_and(|at| loaded.contains(&at))).collect::<Vec<_>>();
        let (mut globs, mut run) = (0, HashSet::new());
        for (at, words) in commands.iter().enumerate() {
            if !self.outside.budget.spend(10 * words.len() * words.iter().map(Vec::len).max().unwrap_or(1)) { break; }
            let (quiet, code) = (shows_words(words), runs_code(words));
            worst = worst.max(program(words, self.fed.contains(&at)));
            if !loads.is_empty() && runs_loaded(words, loads.iter().filter(|load| **load != at).map(|load| &commands[*load])) { worst = worst.max(Reach::Doubt); }
            for word in words.iter().flatten() {
                if self.outside.budget.spent() { break; }
                let found = if word.contains(char::is_whitespace) || code && word.contains('(') {
                    if code && deletes(word) { return (Reach::Sensitive, away); }
                    let whole = word.starts_with(['/', '~']) && !word.contains('\n');
                    let whole = if whole { self.outside.path(Path::new("/"), Path::new(word)) } else { Reach::Ordinary };
                    if climbs(word) { Reach::Doubt } else { whole.max(self.outside.text(word, &folders, !quiet)) }
                } else if self.lost && self.in_home(word, &mut globs) {
                    Reach::Protected
                } else {
                    self.word(word, &folders, &named, &mut globs)
                };
                worst = worst.max(found);
            }
            if scripts || away { worst = worst.max(self.scripts(words, &folders, &mut run)); }
            if worst == Reach::Sensitive { break; }
        }
        (worst, away)
    }

    /// Whether a word is something private in the home folder, where `cd` goes if a variable is empty.
    fn in_home(&self, word: &str, globs: &mut usize) -> bool {
        let first = word.split('/').next().unwrap_or_default();
        let home = &self.outside.home;
        !first.is_empty() && !first.starts_with(['-', '~']) && !matches!(first, "." | "..") && !word.contains(UNKNOWN)
            && self.outside.budget.walk(first) && (first.starts_with('.') && first.contains(ANY) || home.join(first).symlink_metadata().is_ok())
            && self.word(word, std::slice::from_ref(home), &[], globs) != Reach::Ordinary
    }

    /// The folders a command of the line may stand in, and the ones that are named, from where `..` may start.
    fn folders(&mut self, commands: &[Vec<Word>]) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let mut folders = vec![self.place.cwd.clone()];
        let changes = |words: &&Vec<Word>| words.iter().take(3).any(|word| matches!(word[0].as_str(), "cd" | "pushd"));
        let once = commands.iter().filter(changes).count() == 1 && !self.repeats;
        for words in commands.iter().filter(changes) {
            let at = words.iter().position(|word| matches!(word[0].as_str(), "cd" | "pushd")).unwrap_or(0);
            // Alone it goes home, and `cd -` to where the line was before.
            let home = vec!["~".to_owned()];
            let target = match words[at + 1..].iter().find(|word| !word[0].starts_with('-')) {
                Some(target) => target,
                None if words[at + 1..].iter().any(|word| word[0] == "-") || words[at][0] == "pushd" => continue,
                None => &home,
            };
            for target in target {
                if target.contains([ANY, UNKNOWN]) { self.lost = true; self.doubt(); continue; }
                let climbs = target.split('/').any(|part| part == "..");
                if climbs && !once { self.doubt(); }
                for base in folders.clone() {
                    let path = self.outside.expand_home(target);
                    // The shell drops the name of a link for `..`, the file system goes to where it leads.
                    let short = climbs.then(|| without_dots(&base.join(&path)));
                    for path in [Some(path), short].into_iter().flatten() {
                        // The kernel's own files are no real places, but `shows` has to know of them.
                        let own = Some(kernel(&base.join(&path))).filter(|path| self.marks && path.starts_with("/proc"));
                        let Some(real) = own.or_else(|| self.outside.real(&base, &path)) else { self.doubt(); continue };
                        if !folders.contains(&real) { folders.push(real); }
                    }
                }
                if folders.len() > MAX_FOLDERS { folders.truncate(MAX_FOLDERS); self.doubt(); }
            }
            if self.outside.budget.spent() { break; }
        }
        let mut named = Vec::new();
        for word in commands.iter().flatten().flatten().filter(|word| word.starts_with(['/', '~']) && !word.contains([ANY, UNKNOWN])) {
            let Some(real) = self.outside.real(Path::new("/"), &self.outside.expand_home(word)) else { continue };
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
            if folder.starts_with("/run") && piece.contains(UNKNOWN) { worst = worst.max(Reach::Doubt); }
            if piece.contains(UNKNOWN) { continue; }
            *globs += 1;
            if *globs > 50 { return worst.max(Reach::Doubt); }
            let glob = if piece.starts_with("~/") { self.outside.expand_home(piece).to_string_lossy().into_owned() } else { piece.to_owned() };
            for folder in folders {
                let place = Place { budget: self.outside.budget.clone(), ..Place::new(folder.clone(), folder.clone(), &[]) };
                let Ok(found) = place.expand(&glob) else { return worst.max(Reach::Doubt) };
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
        // A plain word is a file only if it is there, or has a name that only a file has.
        let there = |folder: &&PathBuf| path.contains('/') || climbs || path.starts_with('.') && path.len() > 1 || folder.join(path).symlink_metadata().is_ok();
        folders.iter().chain(named_folders.iter().filter(|_| climbs)).filter(there)
            .map(|folder| self.outside.path(folder, Path::new(path))).max().unwrap_or(Reach::Ordinary)
    }

    /// Files that a command runs. Those of the project may name any place, as its other code.
    fn scripts(&self, words: &[Word], folders: &[PathBuf], seen: &mut HashSet<PathBuf>) -> Reach {
        let runs = |word: &String| is_shell(word) || interprets(base(word));
        let all = words.iter().position(|word| word.iter().any(runs));
        let files = words.iter().skip(all.map_or(0, |at| at + 1)).take(if all.is_some() { usize::MAX } else { 1 });
        let mut worst = Reach::Ordinary;
        for word in files.flatten().filter(|word| all.is_some() || word.contains('/')).filter(|word| !word.contains([ANY, UNKNOWN])) {
            for folder in folders {
                let Some(real) = self.outside.real(folder, &self.outside.expand_home(word)).filter(|real| real.is_file()) else { continue };
                if !seen.insert(real.clone()) { continue; }
                let tree = self.outside.worktree(&real);
                let own = real.starts_with(self.outside.project) || tree.is_some();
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
                let test = real.strip_prefix(tree.unwrap_or(self.outside.project)).is_ok_and(|file| self.place.cleans_up(file, &text));
                if !test && self.place.scan_text(&text) == Class::Sensitive { return Reach::Sensitive; }
                if !own { worst = worst.max(self.outside.text(&text, folders, true)); }
            }
        }
        worst
    }

    /// Whether the line gives data to a server that is not on this computer.
    fn sends(&self, commands: &[Vec<Word>]) -> Reach {
        let all = || commands.iter().flatten().flatten();
        if commands.iter().any(|words| gives_by_http(&words.iter().map(|word| word[0].as_str()).collect::<Vec<_>>())) { return Reach::Protected; }
        if !all().any(|word| matches!(base(word), "curl" | "wget")) { return Reach::Ordinary; }
        let gives = |word: &String| ["--data", "--form", "--json", "--upload-file", "--post-", "--body-"].iter().any(|start| word.starts_with(start))
            || ["POST", "PUT", "PATCH", "DELETE"].iter().any(|method| word.trim_start_matches("-X").trim_start_matches("--request=") == *method)
            || word.starts_with('-') && !word.starts_with("--") && word.contains(['d', 'F', 'T']);
        if !commands.iter().filter(|words| !shows_words(words)).flatten().flatten().any(gives) { return Reach::Ordinary; }
        let mut urls = all().filter_map(|word| word.split_once("://")).map(|(_, url)| url).peekable();
        if urls.peek().is_some() && urls.all(here) { Reach::Ordinary } else { Reach::Doubt }
    }
}

/// Whether a word is long and mixed enough to be a key, or data that was put into letters.
fn odd(text: &str) -> bool {
    let hex = |part: &str, len: usize| part.len() == len && part.bytes().all(|b| b.is_ascii_hexdigit());
    let parts = text.split(|c: char| !c.is_ascii_alphanumeric()).collect::<Vec<_>>();
    parts.iter().any(|run| run.len() > 40 || run.len() > 18 && run.bytes().any(|b| b.is_ascii_digit()) && run.bytes().any(|b| b.is_ascii_alphabetic()))
        || parts.windows(5).any(|five| five.iter().zip([8, 4, 4, 4, 12]).all(|(part, len)| hex(part, len)))
}

/// Whether an address only names a public page: nothing in it can carry data out, and it is not in the user's own network.
pub(super) fn plain_address(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else { return false };
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let labels = host.split('.').collect::<Vec<_>>();
    let label = |label: &&str| !label.is_empty() && label.len() <= 30 && label.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    let own = ["local", "localhost", "localdomain", "internal", "intranet", "lan", "home", "corp", "private", "test", "arpa", "onion", "box"];
    // Names that lead into the user's own network, or to any address that stands in them.
    let inside = ["ts.net", "nip.io", "sslip.io", "xip.io", "localtest.me", "lvh.me", "vcap.me", "traefik.me", "myfritz.net", "plex.direct", "local-ip.sh", "local-ip.co",
        "router.asus.com", "asusrouter.com", "tplinkwifi.net", "tplinklogin.net", "routerlogin.net", "routerlogin.com", "miwifi.com", "mywifiext.net", "linksyssmartwifi.com"];
    let address = |label: &str| label.split('-').filter(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())).count() >= 4;
    // The name of a commit is a public word at those who keep them.
    let hosts = ["github.com", "raw.githubusercontent.com", "gitlab.com", "codeberg.org"];
    let commit = |part: &str| part.len() == 40 && part.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    let path = if hosts.contains(&host) { path.split('/').filter(|part| !commit(part)).collect::<Vec<_>>().join("/") } else { path.to_owned() };
    let public = (2..=5).contains(&labels.len()) && labels.iter().all(label) && !labels.iter().any(|label| address(label))
        && labels.last().is_some_and(|last| last.len() > 1 && last.bytes().all(|b| b.is_ascii_lowercase()) && !own.contains(last)) && !inside.iter().any(|name| host == *name || host.strip_suffix(name).is_some_and(|before| before.ends_with('.')));
    public && url.len() <= 200 && !odd(host) && !odd(&path) && path.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-~+@:,".contains(&b))
}

/// Whether a request to the network only looks for a public page, or for some words. The name of a host alone, as the sandbox of
/// Codex gives it, does not say what goes there.
pub(super) fn only_asks(target: &str) -> bool {
    let words = target.contains(' ') && !target.contains("://") && target.chars().count() <= 200 && !target.contains(char::is_control) && !odd(target);
    words || plain_address(target)
}

/// Whether `curl` only gets public pages and shows them.
pub(super) fn plain_get(rest: &[&str]) -> bool {
    let mut words = rest.iter().copied();
    let mut pages = 0;
    while let Some(word) = words.next() {
        let good = match word {
            "--fail" | "--silent" | "--show-error" | "--location" | "--head" | "--compressed" => true,
            "-m" | "--max-time" | "--connect-timeout" | "--retry" => words.next().is_some_and(|value| !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())),
            _ if word.starts_with("--") => false,
            _ if word.starts_with('-') => word.len() > 1 && word[1..].bytes().all(|b| b"fsSLI".contains(&b)),
            _ => { pages += 1; plain_address(word) }
        };
        if !good { return false; }
    }
    pages > 0
}

/// Whether an address, without its scheme, is on this computer.
pub(super) fn here(url: &str) -> bool {
    ["127.0.0.1", "localhost", "[::1]"].iter().filter_map(|host| url.strip_prefix(host)).any(|rest| {
        let rest = rest.strip_prefix(':').map_or(rest, |rest| rest.trim_start_matches(|c: char| c.is_ascii_digit()));
        rest.is_empty() || rest.starts_with(['/', '?'])
    })
}

/// `http POST x.example a=b`: HTTPie and xh take the method, the address and the data as words.
fn gives_by_http(words: &[&str]) -> bool {
    let words = begins(words);
    let Some((program, rest)) = words.split_first() else { return false };
    if !matches!(base(program), "http" | "https" | "xh" | "xhs") { return false; }
    let mut operands = rest.iter().filter(|word| !word.starts_with('-')).peekable();
    let method = operands.next_if(|word| word.bytes().all(|b| b.is_ascii_uppercase()));
    let Some(url) = operands.next() else { return false };
    let url = url.split_once("://").map_or(*url, |(_, url)| url);
    let local = here(url) || url.strip_prefix(':').is_some_and(|port| port.is_empty() || port.starts_with(|c: char| c.is_ascii_digit() || c == '/'));
    let data = operands.any(|word| word.contains(['=', '@']) && !word.contains("=="));
    !local && (data || method.is_some_and(|method| !matches!(*method, "GET" | "HEAD" | "OPTIONS")))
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

/// A path without `..`, with the open files of a process where the kernel has them: `/dev/fd` is `/proc/self/fd`.
pub(super) fn kernel(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        if part == std::path::Component::ParentDir { out.pop(); } else { out.push(part); }
        if out == Path::new("/dev/fd") { out = "/proc/self/fd".into(); }
    }
    out
}

/// The text of `$'…'` with its escapes read, and where it ends. No text if one of them cannot be read, or would stand for something else here.
fn escaped(text: &str) -> Option<(Option<String>, usize)> {
    let (mut out, mut good, mut at) = (String::new(), true, 0);
    loop {
        let c = text[at..].chars().next()?;
        at += c.len_utf8();
        if c == '\'' { return Some((Some(out).filter(|out| good && !out.chars().any(|c| ('\u{1}'..='\u{5}').contains(&c))), at - 1)); }
        if c != '\\' { out.push(c); continue; }
        let next = text[at..].chars().next()?;
        at += next.len_utf8();
        let number = |at: &mut usize, radix: u32, most: usize| {
            let digits = text[*at..].chars().take(most).take_while(|c| c.is_digit(radix)).count();
            let value = u32::from_str_radix(&text[*at..*at + digits], radix).ok().and_then(char::from_u32);
            *at += digits;
            value.filter(|c| *c != '\0' && (radix == 8 || most > 2 || c.is_ascii()))
        };
        let read = match next {
            'n' => Some('\n'), 't' => Some('\t'), 'r' => Some('\r'), 'a' => Some('\u{7}'), 'b' => Some('\u{8}'), 'e' | 'E' => Some('\u{1b}'), 'f' => Some('\u{c}'), 'v' => Some('\u{b}'),
            '\\' | '\'' | '"' | '?' => Some(next),
            'x' => number(&mut at, 16, 2), 'u' => number(&mut at, 16, 4), 'U' => number(&mut at, 16, 8),
            '0'..='7' => { at -= 1; number(&mut at, 8, 3).filter(char::is_ascii) }
            _ => None,
        };
        match read { Some(c) => out.push(c), None => good = false }
    }
}

/// The conversions of a format of `printf` in their order, and which of them take a number.
fn conversions(format: &str) -> Vec<bool> {
    if unread(format) { return vec![true]; }
    let (mut all, mut left) = (Vec::new(), format.chars());
    while let Some(c) = left.next() {
        if c != '%' { continue; }
        for c in left.by_ref() {
            match c {
                '*' => all.push(true),
                _ if c.is_ascii_digit() || "-+ #'.hlLqjzt$".contains(c) && c != 'q' => {}
                '%' => break,
                _ => { all.push(!matches!(c, 's' | 'b' | 'q' | 'c')); break; }
            }
        }
    }
    all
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
/// `fed`: with input that frag does not see.
fn program(words: &[Word], fed: bool) -> Reach {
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
            // A query of the package manager changes nothing.
            if names[at] == "pacman" { return names.get(at + 1).is_some_and(|word| word.starts_with("-Q")) && names[at + 1..].iter().all(|word| !word.starts_with('-') || word.starts_with("-Q")); }
            SHOWS.iter().any(|(program, verbs)| *program == names[at] && next.is_some_and(|next| verbs.contains(next)))
        };
        let git = names.iter().position(|name| *name == "git");
        let whole = words.iter().map(|word| word[0].as_str()).skip(words.len() - names.len()).collect::<Vec<_>>();
        if begins(&names).first().is_some_and(|name| FIRST.contains(name)) || git.is_some_and(|at| git_keeps(&names[at + 1..], &whole[at + 1..]))
            || !shows_words(&words) && (0..names.len()).any(|at| PROGRAMS.contains(&names[at]) && !shows(at))
            || WITH.iter().any(|(programs, with)| names.iter().position(|name| programs.contains(name)).is_some_and(|at| names[at + 1..].iter().any(|word| with.contains(word))))
            || shows_secrets(&words.iter().map(|word| word[0].as_str()).collect::<Vec<_>>()) || strikes(&names)
        { return Reach::Protected; }
        if git.is_some_and(|at| names[at + 1..].contains(&"worktree") && names[at + 1..].iter().any(|word| word.starts_with("--f") || !word.starts_with("--") && word.starts_with('-') && word.contains('f'))) { worst = worst.max(Reach::Doubt); }
        // `| sh`: nobody sees what it runs.
        let reads = |words: &[&str]| {
            let options = words.iter().take_while(|word| word.starts_with('-')).collect::<Vec<_>>();
            options.len() == words.len() || options.iter().any(|option| !option.starts_with("--") && option.contains('s'))
        };
        if names.iter().position(|name| is_shell(name)).is_some_and(|at| reads(&names[at + 1..])) || matches!(begins(&names), ["source" | "."]) { worst = Reach::Doubt; }
        let blind = |words: &[&str]| words.iter().all(|word| word.starts_with('-') && (word.starts_with("--") || !word.contains(['c', 'e', 'm', 'p'])));
        if fed && begins(&names).split_first().is_some_and(|(name, rest)| interprets(name) && blind(rest.strip_prefix(&["run"]).unwrap_or(rest))) { worst = Reach::Doubt; }
    }
    worst
}

/// Whether a command runs a file that others of the line load from the network.
pub(super) fn runs_loaded<'c>(words: &[Word], loads: impl Iterator<Item = &'c Vec<Word>>) -> bool {
    let names = names(words);
    let Some(program) = begins(&names).first().copied() else { return false };
    let mut words = words.iter().map(|word| word[0].as_str()).skip_while(|word| base(word) != program);
    let first = words.next().filter(|word| word.contains('/') && !word.contains("://"));
    let runs = is_shell(program) || interprets(program);
    // Also behind its options, whatever these are.
    let files = words.take_while(|_| runs).filter(|word| !word.starts_with('-')).chain(first).map(base).filter(|file| !file.is_empty()).collect::<HashSet<_>>();
    !files.is_empty() && loads.into_iter().any(|load| {
        // The name in an address is that of a file only then.
        let named = load.iter().flatten().any(|word| base(word) == "wget" || word == "--remote-name" || word.starts_with('-') && !word.starts_with("--") && word.contains('O'));
        load.iter().flatten().any(|word| files.contains(base(word)) && (named || !word.contains("://")))
    })
}

pub(super) fn is_loader(word: &str) -> bool { matches!(base(word), "curl" | "wget" | "aria2c") }

/// Whether a program runs code of a language.
pub(super) fn interprets(name: &str) -> bool { INTERPRETERS.contains(&name) || name.starts_with("python") }

fn runs_code(words: &[Word]) -> bool { begins(&names(words)).first().is_some_and(|name| interprets(name)) }

/// Whether a command only passes on a text that stands in the line.
fn tells(words: &[Word]) -> bool {
    let names = names(words);
    matches!(names.first(), Some(&("echo" | "printf"))) || names == ["cat"]
}

/// Whether code deletes files, by the best known names for it.
pub(super) fn deletes(code: &str) -> bool {
    ["rmSync", "rmdirSync", "unlinkSync", "rmtree", "removedirs", "os.remove", "os.unlink", "os.rmdir", "fs.unlink", "fs.rm", "fsp.rm", "fsp.unlink", "promises.rm",
        "promises.unlink", ".unlink(", "FileUtils.rm", "File.delete", "Deno.remove", "fs.remove", "removeSync"].iter().any(|name| code.contains(name))
}

/// Whether a variable of this name holds a login.
fn secret(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    ["TOKEN", "PASSWORD", "SECRET", "PASSWD", "CREDENTIALS"].iter().any(|end| name.ends_with(end)) || name.split('_').any(|part| matches!(part, "TOKEN" | "SECRET" | "PASSWORD"))
        || ["API_KEY", "APIKEY", "ACCESS_KEY", "PRIVATE_KEY"].iter().any(|part| name.contains(part))
}

/// Whether a command prints the environment, where logins stand.
pub(super) fn shows_secrets(words: &[&str]) -> bool {
    if begins(words).split_first().is_some_and(|(name, rest)| base(name) == "ps" && shows_environment(rest)) { return true; }
    let set = |word: &&&str| word.split_once('=').is_some_and(|(name, _)| is_name(name));
    let mut words = words.iter().skip_while(set);
    let plain = |word: &&str| ["HOME", "PATH", "USER", "SHELL", "LANG", "TERM", "PWD", "EDITOR", "DISPLAY", "WAYLAND_DISPLAY", "TMPDIR", "NODE_ENV"].contains(word) || word.starts_with("XDG_") || word.starts_with("LC_");
    match words.next().map(|word| base(word)) {
        Some("env") => loop {
            match words.next() {
                None => return true,
                Some(&("-u" | "-C" | "--unset" | "--chdir")) => _ = words.next(),
                Some(word) if word.starts_with('-') || set(&word) => {}
                Some(_) => return false,
            }
        },
        Some("printenv") => { let mut names = words.filter(|word| !word.starts_with('-')).peekable(); names.peek().is_none() || !names.all(plain) }
        Some("export" | "declare" | "typeset") => words.all(|word| word.starts_with('-')),
        Some("set") => words.next().is_none(),
        // What the user's session gives to each program.
        Some("systemctl") => {
            let words = words.copied().collect::<Vec<_>>();
            let (options, others) = options(&words, "pPtHMnos", &["--property", "--type", "--state", "--host", "--machine", "--lines", "--output", "--job-mode", "--root"]);
            let shown = options.iter().filter(|(name, _)| matches!(*name, "p" | "P") || name.len() > 2 && "--property".starts_with(name)).filter_map(|(_, value)| *value).collect::<Vec<_>>();
            others.first() == Some(&"show") && (shown.is_empty() && others.len() < 2 || shown.iter().any(|name| name.to_lowercase().contains("environ")))
        }
        Some("busctl") => {
            let words = words.copied().collect::<Vec<_>>();
            words.iter().any(|word| word.to_lowercase().contains("environ")) || words.contains(&"introspect") && words.iter().any(|word| word.contains("systemd1"))
        }
        // `env` and `$ENV` of a filter, but not the field `.env`.
        Some("jq") => words.any(|word| word.match_indices("env").chain(word.match_indices("$ENV")).any(|(at, found)| {
            let end = word[at + found.len()..].chars().next();
            !word[..at].ends_with(|c: char| c.is_alphanumeric() || "._-/\"$".contains(c)) && end.is_none_or(|c| !c.is_alphanumeric() && !"_-:/\"".contains(c))
        })),
        _ => false,
    }
}

/// Whether `ps` shows the environment of processes: `e` without a dash, or a column of that name. What it does not know behind a
/// dash it reads again as if there were none, as in `-auxe`.
fn shows_environment(rest: &[&str]) -> bool {
    let column = |text: &str| text.to_lowercase().contains("environ");
    let (mut all, mut again, mut words) = (false, false, rest.iter().copied());
    while let Some(word) = words.next() {
        if let Some((name, value)) = word.strip_prefix("--").map(|long| long.split_once('=').map_or((long, None), |(name, value)| (name, Some(value)))) {
            let takes = ["cols", "columns", "format", "group", "Group", "lines", "pid", "ppid", "quick-pid", "rows", "sid", "sort", "tty", "user", "User", "width"].contains(&name);
            if value.or_else(|| takes.then(|| words.next()).flatten()).is_some_and(|value| name == "format" && column(value)) { return true; }
            continue;
        }
        let dash = word.starts_with('-');
        let letters = word.trim_start_matches('-');
        // Numbers of processes.
        if !dash && letters.starts_with(|c: char| c.is_ascii_digit()) { continue; }
        for (at, letter) in letters.char_indices() {
            match letter {
                'e' if !dash => return true,
                'e' => all = true,
                _ if if dash { "CGgnNOopqstuUk" } else { "kNOopqtU" }.contains(letter) => {
                    let joined = &letters[at + 1..];
                    let value = if joined.is_empty() { words.next().unwrap_or_default() } else { joined };
                    if matches!(letter, 'o' | 'O') && column(value) { return true; }
                    // Nobody of that name, and it reads all again.
                    again |= dash && matches!(letter, 'u' | 'U' | 'G' | 'g' | 't' | 's' | 'k') && !value.starts_with(|c: char| c.is_ascii_digit());
                    all |= !joined.is_empty() && dash && !matches!(letter, 'o' | 'O' | 'C') && joined.contains('e');
                    break;
                }
                _ => again |= dash && !"AacdeFfHjLlMmPTVwyZ".contains(letter),
            }
        }
    }
    all && again
}

/// The options of a command, each letter of a word like `-xzf` on its own, with the value that is joined to it or stands behind it, and
/// the other words. `short` and `long`: those that take a value. A long name may be cut short.
pub(super) fn options<'t>(words: &[&'t str], short: &str, long: &[&str]) -> (Vec<(&'t str, Option<&'t str>)>, Vec<&'t str>) {
    let (mut options, mut others, mut words) = (Vec::new(), Vec::new(), words.iter().copied());
    while let Some(word) = words.next() {
        if word == "--" { others.extend(words); break; }
        if word.starts_with("--") {
            let (name, value) = word.split_once('=').map_or((word, None), |(name, value)| (name, Some(value)));
            let takes = value.is_none() && long.iter().any(|own| own.starts_with(name));
            options.push((name, if takes { words.next() } else { value }));
        } else if let Some(letters) = word.strip_prefix('-').filter(|letters| !letters.is_empty()) {
            for (at, letter) in letters.char_indices() {
                let (name, joined) = (&letters[at..at + letter.len_utf8()], &letters[at + letter.len_utf8()..]);
                if !short.contains(letter) { options.push((name, None)); continue; }
                options.push((name, if joined.is_empty() { words.next() } else { Some(joined) }));
                break;
            }
        } else { others.push(word); }
    }
    (options, others)
}

/// `kill -9 -1` ends all that runs. tmux takes the start of the name of a command, and what it types can answer a question.
fn strikes(names: &[&str]) -> bool {
    match begins(names).split_first() {
        Some((&"kill", rest)) => rest.iter().skip(1).any(|word| *word == "-1"),
        Some((&"tmux", rest)) => rest.iter().any(|word| ["send", "paste", "pipe", "respawn", "source", "bind"].iter().any(|start| word.starts_with(start))),
        _ => false,
    }
}

/// Whether git changes its settings, another repository or something it cannot bring back.
/// `whole`: the same words with the folders of their paths.
fn git_keeps(words: &[&str], whole: &[&str]) -> bool {
    let mut at = 0;
    while let Some(word) = words.get(at).filter(|word| word.starts_with('-')) {
        let harmless = |set: &&str| set.split_once('=').is_some_and(|(name, value)| matches!(name, "commit.gpgsign" | "tag.gpgsign" | "user.name" | "user.email" | "color.ui")
            && value.chars().all(|c| c.is_ascii_alphanumeric() || "_-.@".contains(c)));
        if *word == "-c" && !whole.get(at + 1).is_some_and(harmless) || word.starts_with("--config-env") || word.starts_with("--exec-path") { return true; }
        at += if matches!(*word, "-c" | "-C" | "--git-dir" | "--work-tree" | "--namespace") { 2 } else { 1 };
    }
    let Some((verb, rest)) = words.get(at..).and_then(|words| words.split_first()) else { return false };
    let has = |options: &[&str]| rest.iter().any(|word| options.contains(word));
    match *verb {
        "remote" => !rest.iter().all(|word| matches!(*word, "-v" | "--verbose" | "show" | "get-url" | "origin")),
        "config" => !has(&["--get", "--get-all", "--list", "-l"]),
        "branch" | "tag" => has(&["-d", "-D", "--delete", "-f", "--force", "-M", "-C"]),
        "switch" => has(&["-f", "--force", "--discard-changes", "-C", "--force-create"]),
        // What it takes away by force is not judged here (`program`). Else git keeps all that is not committed.
        "worktree" => false,
        "fetch" | "pull" | "clone" => rest.iter().any(|word| word.starts_with("--upload-pack") || *word == "-u" || word.contains("ext::")),
        verb => GIT.contains(&verb) || verb.contains(UNKNOWN),
    }
}
