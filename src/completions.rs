//! Completion for zsh. The file zsh loads only asks frag (`frag complete`), which answers from its own command
//! line, the config and the database, so a new version needs no new file. Asking only reads.

use crate::cli::{home_rel, plain, relative_time, short, truncate};
use crate::config::{self, Config, Paths};
use crate::crew;
use crate::fs_safe;
use crate::model::{AgentKind, now_ms};
use crate::store::{SessionFilter, Store};
use anyhow::{Context, Result, bail, ensure};
use clap::{Arg, ArgAction, Command, ValueHint};
use std::fs;
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

const SCRIPT: &str = r#"#compdef frag
# Written by frag completions zsh. frag itself answers, so this file stays the same.
_frag() {
  local -a typed lines
  local name="${(Q)words[1]}"
  (( $+commands[$name] )) || name=frag
  (( CURRENT > 2 )) && typed=("${(@Q)words[2,CURRENT-1]}")
  typed+=("${(Q)PREFIX}")
  lines=("${(@f)$(command $name complete -- "${typed[@]}" 2>/dev/null)}")
  [[ $PREFIX == --*=* ]] && compset -P '*='
  case "$lines[1]" in
    '') return 1 ;;
    ' files') _files ;;
    ' folders') _files -/ ;;
    *) _describe -V -t frag frag lines ;;
  esac
}
if [[ $funcstack[1] == _frag ]]; then _frag "$@"; else compdef _frag frag; fi
"#;
/// The second line of the file, by which frag knows its own.
const OURS: &str = "# Written by frag completions zsh.";
const NAME: &str = "_frag";
/// Around the line in .zshrc.
const RC_MARK: &str = "# frag completions";
const SESSIONS: usize = 200;
const ZSH_WAIT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Shell {
    Zsh,
}

// ---------------------------------------------------------------------------
// Answers
// ---------------------------------------------------------------------------

/// What can stand for an argument besides fixed words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Want {
    Sessions,
    /// Archived and trashed ones.
    PutAway,
    Crews,
    CrewNames,
    Solos,
    Agents,
    Workspaces,
    /// Workspaces, `personal` and `all`.
    Scopes,
    Files,
    Folders,
}

/// A word and what it means.
type Offer = (String, String);

fn want(path: &[&str], arg: &Arg) -> Option<Want> {
    Some(match (path, arg.get_id().as_str()) {
        (_, "agent") => Want::Agents,
        (["reopen"], "session") => Want::PutAway,
        (["crew", "new"], "crew") => Want::CrewNames,
        (["crew", "new"], "session") => Want::Sessions,
        (["crew", ..], "session") => Want::Crews,
        (["solo", "new"], "helper") => Want::Agents,
        (["solo", "new"], "session") => Want::Sessions,
        (["solo", ..], "session") => Want::Solos,
        (_, "session" | "sid") => Want::Sessions,
        (["ls"] | ["memory", "search"], "workspace") => Want::Scopes,
        (["workspace", "join"], "workspace") => return None,
        (_, "workspace") | (["workspace", "sync" | "rm"] | ["workspace", "assets", "sync"], "name") => Want::Workspaces,
        (_, "dir" | "backup") => Want::Folders,
        _ if arg.get_value_hint() == ValueHint::AnyPath => Want::Files,
        _ => return None,
    })
}

/// What can stand for the last of `words`, the words after `frag`.
fn offers(root: &Command, words: &[String], live: &dyn Fn(Want) -> Vec<Offer>) -> Vec<Offer> {
    let Some((last, before)) = words.split_last() else { return Vec::new() };
    let (mut command, mut path) = (root, Vec::new());
    let (mut waits, mut at, mut only_words): (Option<&Arg>, usize, bool) = (None, 0, false);
    let mut given = Vec::new();
    for word in before {
        if waits.take().is_some() {
            continue;
        }
        if !only_words && word == "--" {
            only_words = true;
        } else if !only_words && word.starts_with('-') && word.len() > 1 {
            let (name, joined) = word.split_once('=').map_or((word.as_str(), false), |(name, _)| (name, true));
            let option = options(command).find(|arg| arg.get_long().is_some_and(|long| name.strip_prefix("--") == Some(long)));
            given.extend(option.map(Arg::get_id));
            waits = option.filter(|arg| takes_value(arg) && !joined);
        } else if let Some(below) = command.find_subcommand(word).filter(|_| at == 0 && !only_words) {
            (command, given) = (below, Vec::new());
            path.push(below.get_name());
        } else {
            at += 1;
        }
    }
    let values = |arg: &Arg| -> Vec<Offer> {
        let fixed = arg.get_possible_values().iter().filter(|value| !value.is_hide_set())
            .map(|value| (value.get_name().to_owned(), value.get_help().map(ToString::to_string).unwrap_or_default())).collect::<Vec<_>>();
        if fixed.is_empty() { want(&path, arg).map(live).unwrap_or_default() } else { fixed }
    };
    if let Some(arg) = waits {
        return values(arg);
    }
    let flags = || options(command).filter(|arg| !given.contains(&arg.get_id()) || matches!(arg.get_action(), ArgAction::Append))
        .filter_map(|arg| Some((format!("--{}", arg.get_long()?), arg.get_help().map(ToString::to_string).unwrap_or_default()))).collect();
    if !only_words && last.starts_with('-') {
        return match last.split_once('=') {
            Some((name, _)) => options(command).find(|arg| arg.get_long().is_some_and(|long| name.strip_prefix("--") == Some(long)))
                .filter(|arg| takes_value(arg)).map(values).unwrap_or_default(),
            None => flags(),
        };
    }
    let mut found = Vec::new();
    if at == 0 && !only_words {
        found.extend(command.get_subcommands().filter(|below| !below.is_hide_set())
            .map(|below| (below.get_name().to_owned(), below.get_about().map(ToString::to_string).unwrap_or_default())));
    }
    let places = command.get_positionals().collect::<Vec<_>>();
    // The last place can take any number of words.
    let place = places.get(at).or(places.last().filter(|arg| matches!(arg.get_action(), ArgAction::Append))).copied();
    let free = place.is_some();
    found.extend(place.map(values).unwrap_or_default());
    // Where only options can follow, they are what is asked for.
    if found.is_empty() && !free && !only_words && last.is_empty() { flags() } else { found }
}

fn options(command: &Command) -> impl Iterator<Item = &Arg> {
    command.get_arguments().filter(|arg| !arg.is_positional() && !arg.is_hide_set())
}

fn takes_value(arg: &Arg) -> bool { matches!(arg.get_action(), ArgAction::Set | ArgAction::Append) }

/// From the config and the database. Whatever cannot be read offers nothing: a key press is no place for an error.
fn live(paths: &Paths, want: Want) -> Vec<Offer> {
    let named = |names: Vec<String>| names.into_iter().map(|name| (name, String::new())).collect::<Vec<Offer>>();
    let remote = || Config::load(paths).map(|cfg| cfg.workspaces.remote.into_iter().map(|w| w.name).collect::<Vec<_>>()).unwrap_or_default();
    match want {
        Want::Files | Want::Folders => vec![(if want == Want::Files { " files" } else { " folders" }.into(), String::new())],
        Want::Agents => AgentKind::ALL.map(|agent| (agent.as_str().to_owned(), agent.name().to_owned())).into(),
        Want::Workspaces => named(remote()),
        Want::Scopes => named(["personal".to_owned(), "all".to_owned()].into_iter().chain(remote()).collect()),
        Want::CrewNames => {
            let defined = Config::load(paths).map(|cfg| cfg.crews.keys().filter(|name| *name != "default").cloned().collect()).unwrap_or_else(|_| Vec::new());
            named(std::iter::once("default".to_owned()).chain(defined).collect())
        }
        Want::Crews | Want::Solos | Want::Sessions | Want::PutAway => stored(paths, want).unwrap_or_default(),
    }
}

fn stored(paths: &Paths, want: Want) -> Result<Vec<Offer>> {
    let store = Store::open_to_read(&paths.db)?;
    let now = now_ms();
    if matches!(want, Want::Crews | Want::Solos) {
        let solos = crew::db::solos(&store.conn)?;
        let solo = want == Want::Solos;
        return Ok(crew::db::crews(&store.conn)?.into_iter().filter(|crew| solos.contains(&crew.session) == solo).take(SESSIONS).map(|crew| {
            let name = if solo { String::new() } else { format!("{}, ", crew.name) };
            let about = format!("{}  {name}{}", truncate(&crew.title, 60), relative_time(Some(crew.updated_at), now));
            (short(&crew.session), about)
        }).collect());
    }
    let statuses = if want == Want::PutAway { vec!["archived".to_owned(), "trashed".to_owned()] } else { Vec::new() };
    let rows = store.list_sessions(&SessionFilter { statuses, limit: Some(SESSIONS), ..Default::default() })?;
    Ok(rows.iter().map(|session| {
        let agent = session.chain.last().map(|agent| format!("{}, ", agent.name())).unwrap_or_default();
        let when = relative_time(session.last_activity_at.or(Some(session.updated_at)), now);
        let about = format!("{}  {agent}{when}, {}", truncate(&session.title, 60), truncate(&home_rel(paths, &session.cwd), 40));
        (short(&session.id), about)
    }).collect())
}

/// One line each, as `_describe` reads them.
fn print_lines(offers: &[Offer]) -> String {
    let flat = |text: &str| plain(text.lines().next().unwrap_or_default()).replace('\t', " ");
    offers.iter().map(|(word, about)| {
        let word = flat(word).replace('\\', "\\\\").replace(':', "\\:");
        if about.is_empty() { format!("{word}\n") } else { format!("{word}:{}\n", flat(about)) }
    }).collect()
}

/// `frag complete -- WORDS`: the last word is the one at the cursor.
pub fn complete(mut root: Command, words: &[String]) -> Result<()> {
    root.build();
    let paths = Paths::from_env()?;
    print!("{}", print_lines(&offers(&root, words, &|want| live(&paths, want))));
    Ok(())
}

// ---------------------------------------------------------------------------
// Installing
// ---------------------------------------------------------------------------

pub fn run(_: Shell, install: bool, uninstall: bool) -> Result<()> {
    if !install && !uninstall {
        print!("{SCRIPT}");
        return Ok(());
    }
    let paths = Paths::from_env()?;
    let zsh = ask_zsh().context("asking zsh for its folders")?;
    let data = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).filter(|dir| dir.is_absolute()).unwrap_or_else(|| paths.home.join(".local/share"));
    let own = data.join("zsh/site-functions");
    let rc = zsh.dotdir.clone().unwrap_or_else(|| paths.home.clone()).join(".zshrc");
    let mut ask = |question: &str| -> Result<bool> {
        if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
            return Ok(false);
        }
        print!("{question} [y/N] ");
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        Ok(matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"))
    };
    let said = if uninstall { remove(&zsh.fpath, &own, &rc, &mut ask)? } else { put(&paths.home, &zsh.fpath, &own, &rc, &mut ask)? };
    println!("{}", said.trim_end());
    Ok(())
}

struct Zsh {
    dotdir: Option<PathBuf>,
    fpath: Vec<PathBuf>,
}

/// What an interactive zsh has after the user's own files. They can print anything, so the answer is marked.
fn ask_zsh() -> Result<Zsh> {
    const MARK: &str = "\u{1e}frag\u{1e}";
    let mut child = std::process::Command::new("zsh")
        .args(["-ic", &format!("print -rl -- '{MARK}' \"$ZDOTDIR\" $fpath '{MARK}'")])
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().context("starting zsh")?;
    let out = child.stdout.take().context("no output")?;
    // Only up to the answer: a program that .zshrc started can keep the pipe open.
    let (send, answer) = std::sync::mpsc::channel();
    std::thread::spawn(move || send.send(read_answer(out, MARK)));
    let answer = answer.recv_timeout(ZSH_WAIT);
    let begun = Instant::now();
    while child.try_wait()?.is_none() {
        if answer.is_err() || begun.elapsed() > Duration::from_secs(1) {
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let Ok(answer) = answer else { bail!("zsh did not answer in {} s", ZSH_WAIT.as_secs()) };
    let answer = answer.context("zsh gave no answer")?;
    let mut lines = answer.lines().skip(1);
    let dotdir = lines.next().map(PathBuf::from).filter(|dir| dir.is_absolute());
    Ok(Zsh { dotdir, fpath: lines.map(PathBuf::from).filter(|dir| dir.is_absolute()).collect() })
}

/// What stands between the first two marks.
fn read_answer(mut from: impl Read, mark: &str) -> Option<String> {
    let (mut text, mut part) = (Vec::new(), [0; 4096]);
    loop {
        let said = String::from_utf8_lossy(&text);
        let mut parts = said.split(mark).skip(1);
        if let (Some(answer), Some(_)) = (parts.next(), parts.next()) {
            return Some(answer.to_owned());
        }
        match from.read(&mut part) {
            Ok(n) if n > 0 => text.extend(&part[..n]),
            _ => return None,
        }
    }
}

/// A folder of the user's own for completions: right in the place of zsh's own files. Frameworks and plugins have
/// theirs deeper or elsewhere.
fn fits(home: &Path, rc: &Path, dir: &Path) -> bool {
    let places = [rc.parent().unwrap_or(home).to_owned(), home.join(".zsh"), home.join(".config/zsh"), home.join(".local/share/zsh")];
    let known = ["completions", "site-functions", "functions", "zfunc", ".zfunc"];
    let named = dir.file_name().is_some_and(|last| known.iter().any(|known| last == *known));
    dir.starts_with(home) && dir.is_dir() && named && dir.parent().is_some_and(|parent| places.iter().any(|place| parent == place))
}

/// Whether the file is there and written by frag; an error if somebody else wrote it.
fn is_ours(file: &Path) -> Result<bool> {
    match fs_safe::read_regular(file, 64 * 1024) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("reading {}", file.display())),
        Ok((_, text)) => {
            let ours = String::from_utf8_lossy(&text).lines().nth(1).is_some_and(|line| line.starts_with(OURS));
            ensure!(ours, "{} is there and frag did not write it; nothing was changed", file.display());
            Ok(true)
        }
    }
}

type Ask<'a> = &'a mut dyn FnMut(&str) -> Result<bool>;

fn put(home: &Path, fpath: &[PathBuf], own: &Path, rc: &Path, ask: Ask) -> Result<String> {
    let known = fpath.iter().find(|dir| fits(home, rc, dir));
    let dir = known.map_or(own, |dir| dir.as_path());
    let file = dir.join(NAME);
    is_ours(&file)?;
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    // A dotfiles folder is often a link.
    fs_safe::write_file(&dir.canonicalize()?.join(NAME), &[], SCRIPT.as_bytes(), None)?;
    let mut said = format!("wrote {}\n", file.display());
    if known.is_none() && !fpath.iter().any(|known| known == dir) {
        let line = format!("fpath=({} $fpath)", quoted(dir));
        if ask(&format!("{said}zsh does not look there yet. Add this line at the top of {} (with a backup)?\n  {line}\n", rc.display()))? {
            change_rc(rc, |text| format!("{line} {RC_MARK}\n{text}"))?;
            said = format!("added it to {}\n", rc.display());
        } else {
            said += &format!("zsh does not look there yet: add this line to {} before compinit\n  {line}\n", rc.display());
        }
    }
    Ok(said + "open a new terminal, or run: exec zsh")
}

fn remove(fpath: &[PathBuf], own: &Path, rc: &Path, ask: Ask) -> Result<String> {
    let mut said = String::new();
    let mut dirs = fpath.iter().map(PathBuf::as_path).chain([own]).collect::<Vec<_>>();
    dirs.sort_unstable();
    dirs.dedup();
    for file in dirs.iter().map(|dir| dir.join(NAME)) {
        // A package can have put its own file elsewhere.
        if is_ours(&file).unwrap_or(false) {
            said += &match fs::remove_file(&file) {
                Ok(()) => format!("removed {}\n", file.display()),
                Err(e) => format!("left {}: {e}\n", file.display()),
            };
        }
    }
    let marked = |line: &&str| line.ends_with(RC_MARK) && line.starts_with("fpath=(");
    let lines = fs::read_to_string(rc).unwrap_or_default().lines().filter(marked).map(str::to_owned).collect::<Vec<_>>();
    if !lines.is_empty() {
        if ask(&format!("Remove this from {} (with a backup)?\n  {}\n", rc.display(), lines.join("\n  ")))? {
            change_rc(rc, |text| text.split_inclusive('\n').filter(|line| !marked(&line.trim_end_matches('\n'))).collect())?;
            said += &format!("removed the line from {}\n", rc.display());
        } else {
            said += &format!("left in {}:\n  {}\n", rc.display(), lines.join("\n  "));
        }
    }
    Ok(if said.is_empty() { "nothing to remove".into() } else { said })
}

fn quoted(path: &Path) -> String { format!("'{}'", path.to_string_lossy().replace('\'', r"'\''")) }

fn change_rc(rc: &Path, change: impl Fn(&str) -> String) -> Result<()> {
    let rc = match rc.canonicalize() {
        Ok(real) => real,
        Err(_) => rc.parent().context("no folder")?.canonicalize()?.join(".zshrc"),
    };
    let text = match fs::read_to_string(&rc) {
        Ok(text) => { config::backup_text(&rc, &text)?; text }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", rc.display())),
    };
    fs_safe::write_file(&rc, &[], change(&text).as_bytes(), None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn ask_frag(words: &[&str]) -> Vec<String> {
        let mut root = crate::Cli::command();
        root.build();
        let words = words.iter().map(|word| (*word).to_owned()).collect::<Vec<_>>();
        offers(&root, &words, &|want| vec![(format!("<{want:?}>"), String::new())]).into_iter().map(|(word, _)| word).collect()
    }

    #[test]
    fn commands_options_and_values_come_from_the_command_line() {
        let top = ask_frag(&[""]);
        assert!(["crew", "open", "completions"].iter().all(|word| top.iter().any(|t| t == word)), "{top:?}");
        assert!(!top.iter().any(|word| word == "host" || word == "complete" || word.starts_with('<')), "{top:?}");
        assert!(ask_frag(&["crew", ""]).iter().any(|word| word == "say"));
        assert!(ask_frag(&["ls", ""]).iter().any(|word| word == "--agent"), "only options can follow");
        let left = ask_frag(&["open", "--agent", "codex", "--"]);
        assert!(left.iter().any(|word| word == "--message") && !left.iter().any(|word| word == "--agent"), "{left:?}");
        assert!(!ask_frag(&["mcp", "--"]).iter().any(|word| word == "--crew"), "hidden");
        assert_eq!(ask_frag(&["crew", "answer", "12ab", "3", ""]), ["once", "crew", "no", "use-alternative", "wait"]);
        assert_eq!(ask_frag(&["completions", ""]), ["zsh"]);
        assert!(ask_frag(&[]).is_empty() && ask_frag(&["nothing", "x", "-"]).iter().all(|word| word.starts_with("--")));
    }

    #[test]
    fn live_values_fit_their_place() {
        for (words, wanted) in [
            (&["open", ""][..], "<Sessions>"), (&["show", ""], "<Sessions>"), (&["rename", ""], "<Sessions>"), (&["attach", "x", ""], "<Sessions>"),
            (&["session", "share", ""], "<Sessions>"), (&["reopen", ""], "<PutAway>"), (&["search", "--session", ""], "<Sessions>"),
            (&["crew", "open", ""], "<Crews>"), (&["solo", "open", ""], "<Solos>"), (&["solo", "new", "--helper", ""], "<Agents>"), (&["crew", "say", ""], "<Crews>"), (&["crew", "new", "--session", ""], "<Sessions>"),
            (&["crew", "new", "--crew", ""], "<CrewNames>"), (&["open", "--agent", ""], "<Agents>"), (&["open", "--agent=c"], "<Agents>"),
            (&["usage", ""], "<Agents>"), (&["ls", "--workspace", ""], "<Scopes>"), (&["workspace", "rm", ""], "<Workspaces>"),
            (&["session", "pull", "x", "--workspace", ""], "<Workspaces>"), (&["workspace", "skill", "push", ""], "<Folders>"),
            (&["reset", "--backup", ""], "<Folders>"), (&["crew", "say", "x", "y", "--image", ""], "<Files>"),
            (&["open", "--message", "ls", ""], "<Sessions>"), (&["open", "--", ""], "<Sessions>"),
        ] {
            assert_eq!(ask_frag(words), [wanted], "{words:?}");
        }
        for words in [&["crew", "say", "x", ""][..], &["workspace", "join", "u", "--workspace", ""], &["open", "--message", ""], &["rename", "x", "y", ""]] {
            assert!(ask_frag(words).is_empty(), "{words:?}: free text");
        }
    }

    #[test]
    fn a_line_is_a_word_and_what_it_means() {
        let lines = print_lines(&[("a:b".into(), "one: two\nthree".into()), ("x".into(), String::new()), ("i".into(), "\u{1b}[2J".into())]);
        assert_eq!(lines, "a\\:b:one: two\nx\ni:\\u{1b}[2J\n");
    }

    #[test]
    fn asking_makes_and_changes_nothing() {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(home.path());
        for want in [Want::Sessions, Want::Crews, Want::Solos, Want::PutAway, Want::Workspaces] { assert!(live(&paths, want).is_empty()); }
        assert_eq!(live(&paths, Want::CrewNames), [("default".to_owned(), String::new())]);
        assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
        paths.ensure().unwrap();
        let store = Store::open(&paths.db).unwrap();
        store.conn.execute("INSERT INTO sessions(id,title,cwd,origin,status,created_at,updated_at) VALUES('0123456789ab','fix: login','/p','frag','active',1,1)", []).unwrap();
        let found = live(&paths, Want::Sessions);
        assert!(found.len() == 1 && found[0].0 == "01234567" && found[0].1.starts_with("fix: login  "), "{found:?}");
        assert!(live(&paths, Want::PutAway).is_empty());
        assert!(Store::open_to_read(&paths.db).unwrap().conn.execute("DELETE FROM sessions", []).is_err());
        drop(store);
        let files = || { let mut files = fs::read_dir(paths.db.parent().unwrap()).unwrap().flatten().map(|e| e.file_name()).collect::<Vec<_>>(); files.sort(); files };
        let before = files();
        assert_eq!(live(&paths, Want::Sessions).len(), 1);
        assert_eq!(files(), before);
    }

    #[test]
    fn it_goes_to_a_folder_zsh_knows_and_comes_back_out() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        let (own, rc) = (home.join(".local/share/zsh/site-functions"), home.join("zsh/.zshrc"));
        let known = home.join("zsh/completions");
        let theirs = ["zsh/plugins/x/functions", ".zprezto/modules/git/functions", ".oh-my-zsh/completions"].map(|dir| home.join(dir));
        for dir in theirs.iter().chain([&known]) { fs::create_dir_all(dir).unwrap(); }
        let fpath = theirs.into_iter().chain(["/usr/share/zsh/site-functions".into(), known.clone()]).collect::<Vec<_>>();
        let mut never = |question: &str| -> Result<bool> { panic!("{question}") };
        for _ in 0..2 { put(&home, &fpath, &own, &rc, &mut never).unwrap(); }
        assert_eq!(fs::read_to_string(known.join(NAME)).unwrap(), SCRIPT);
        assert!(!rc.exists() && !own.exists());
        assert!(remove(&fpath, &own, &rc, &mut never).unwrap().contains("removed"));
        assert!(!known.join(NAME).exists());
        assert_eq!(remove(&fpath, &own, &rc, &mut never).unwrap(), "nothing to remove");
        // Somebody else's file stays.
        fs::write(known.join(NAME), "#compdef frag\n# mine\n").unwrap();
        assert!(put(&home, &fpath, &own, &rc, &mut never).is_err());
        remove(&fpath, &own, &rc, &mut never).unwrap();
        assert!(known.join(NAME).exists());
    }

    #[test]
    fn the_answer_of_zsh_ends_at_its_mark() {
        struct Open<'a>(&'a [u8]);
        impl Read for Open<'_> {
            fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
                assert!(!self.0.is_empty(), "waited for the end");
                let n = self.0.len().min(3).min(into.len());
                into[..n].copy_from_slice(&self.0[..n]);
                self.0 = &self.0[n..];
                Ok(n)
            }
        }
        assert_eq!(read_answer(Open("hello <m>\n/a\n<m>\n".as_bytes()), "<m>").as_deref(), Some("\n/a\n"));
        assert_eq!(read_answer(&b"no mark"[..], "<m>"), None);
    }

    #[test]
    fn zshrc_changes_only_after_a_yes_and_with_a_backup() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        let (own, real, rc) = (home.join("it's/site-functions"), home.join("dotfiles-zshrc"), home.join(".zshrc"));
        fs::write(&real, "compinit\n").unwrap();
        std::os::unix::fs::symlink(&real, &rc).unwrap();
        let said = put(&home, &[], &own, &rc, &mut |_| Ok(false)).unwrap();
        assert!(said.contains("before compinit") && said.contains(r"it'\''s"), "{said}");
        assert_eq!(fs::read_to_string(&rc).unwrap(), "compinit\n");
        put(&home, &[], &own, &rc, &mut |_| Ok(true)).unwrap();
        let text = fs::read_to_string(&rc).unwrap();
        assert!(text.starts_with("fpath=('") && text.ends_with(" # frag completions\ncompinit\n"), "{text}");
        assert!(rc.is_symlink());
        let backups = || fs::read_dir(&home).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().contains(".bak.")).count();
        assert_eq!(backups(), 1);
        assert!(remove(&[], &own, &rc, &mut |_| Ok(false)).unwrap().contains("left in"));
        remove(&[], &own, &rc, &mut |_| Ok(true)).unwrap();
        assert_eq!((fs::read_to_string(&rc).unwrap().as_str(), backups()), ("compinit\n", 2));
    }
}
