//! What the user names with `@` in a message: a skill, a file or a folder (no drawing).

use super::commands::{Skills, skill_files};
use super::driver::AgentCommand;
use crate::config::Paths;
use crate::model::AgentKind;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Names read of one folder.
const MAX_NAMES: usize = 10_000;
/// Things of one message an agent is told about.
const MAX_NAMED: usize = 20;

/// One `@` word: `@name`, or `@"name with spaces"`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Word {
    /// Where its `@` stands.
    pub start: usize,
    end: usize,
    pub name: String,
    quoted: bool,
    /// A quote without its end.
    open: bool,
}

/// An `@` counts only where a word begins, so an e-mail address names nothing.
fn words(text: &str) -> Vec<Word> {
    let mut found = Vec::new();
    let (mut at, mut before) = (0, None);
    while let Some(c) = text[at..].chars().next() {
        let begins = c == '@' && before.is_none_or(|c: char| c.is_whitespace() || "([{\"'".contains(c));
        before = Some(c);
        let start = at;
        at += c.len_utf8();
        if !begins { continue; }
        let rest = &text[at..];
        let word = if let Some(rest) = rest.strip_prefix('"') {
            let line = rest.find('\n').unwrap_or(rest.len());
            let close = rest[..line].find('"');
            let size = close.unwrap_or(line);
            Word { start, end: at + 1 + size + usize::from(close.is_some()), name: rest[..size].into(), quoted: true, open: close.is_none() }
        } else {
            let size = rest.find(char::is_whitespace).unwrap_or(rest.len());
            Word { start, end: at + size, name: rest[..size].into(), quoted: false, open: false }
        };
        at = word.end;
        before = text[..at].chars().next_back();
        found.push(word);
    }
    found
}

/// The `@` word that ends at the cursor; `before` is the text up to there.
pub fn at_cursor(before: &str) -> Option<Word> {
    words(before).pop().filter(|word| word.end == before.len() && (!word.quoted || word.open))
}

/// The folder in front of the last `/`, as it is typed.
pub fn folder_of(name: &str) -> &str { &name[..name.rfind('/').map_or(0, |at| at + 1)] }

fn place(name: &str, cwd: &Path, home: &Path) -> PathBuf {
    match name.strip_prefix('~') {
        Some("") => home.into(),
        Some(rest) if rest.starts_with('/') => home.join(rest.trim_start_matches('/')),
        _ => cwd.join(name),
    }
}

/// The names in one folder, each with whether it is a folder itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listing { pub folder: String, names: Vec<(String, bool)> }

impl Listing {
    pub fn folders(&self) -> impl Iterator<Item = &str> { self.names.iter().filter(|(_, is_dir)| *is_dir).map(|(name, _)| name.as_str()) }
}

pub fn list(folder: &str, cwd: &Path, home: &Path) -> Listing {
    let entries = fs::read_dir(place(folder, cwd, home)).into_iter().flatten().take(MAX_NAMES).flatten();
    let mut names: Vec<_> = entries.filter_map(|entry| {
        let name = entry.file_name().into_string().ok().filter(|name| !name.contains(|c: char| c.is_control() || c == '"'))?;
        let kind = entry.file_type().ok()?;
        let is_dir = kind.is_dir() || kind.is_symlink() && fs::metadata(entry.path()).is_ok_and(|data| data.is_dir());
        Some((name, is_dir))
    }).collect();
    names.sort_by_cached_key(|(name, _)| (name.to_lowercase(), name.clone()));
    Listing { folder: folder.into(), names }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind { Skill, File, Folder }

/// Something the user can take for what he has typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// As it stands behind the `@`; a folder ends with `/`.
    pub name: String,
    pub about: String,
    pub kind: Kind,
}

impl Entry {
    /// What replaces the `@` word. `into`: the user goes on in this folder.
    pub fn text(&self, into: bool) -> String {
        let into = into && self.kind == Kind::Folder;
        let name = if into || self.name == "/" { &self.name } else { self.name.trim_end_matches('/') };
        let quote = if name.contains(char::is_whitespace) { "\"" } else { "" };
        if into { format!("@{quote}{name}") } else { format!("@{quote}{name}{quote} ") }
    }
}

/// The skills, then the files and folders that go on as `name` does. Those that only contain it come last.
pub fn entries(name: &str, skills: &[&Skills], listing: Option<&Listing>) -> Vec<Entry> {
    if name == "~" { return vec![Entry { name: "~/".into(), about: "home folder".into(), kind: Kind::Folder }]; }
    let folder = folder_of(name);
    let typed = name[folder.len()..].to_lowercase();
    let rank = |known: &str| {
        let known = known.to_lowercase();
        if known.starts_with(&typed) { Some(0) } else { (typed.chars().count() > 1 && known.contains(&typed)).then_some(1) }
    };
    let mut found = Vec::new();
    if folder.is_empty() {
        let mut seen = BTreeSet::new();
        for skill in skills.iter().flat_map(|skills| skills.list()) {
            let known = skill.name.trim_start_matches('/');
            if known.is_empty() || known.contains(char::is_whitespace) || !seen.insert(known) { continue; }
            // Of a plugin's skill, `plugin:skill`, both names count.
            let rank = rank(known).filter(|rank| *rank == 0).or_else(|| known.split_once(':').and_then(|(_, own)| rank(own))).or_else(|| rank(known));
            let about = skill.about.split_whitespace().collect::<Vec<_>>().join(" ");
            found.extend(rank.map(|rank| ((rank, 0), Entry { name: known.into(), about, kind: Kind::Skill })));
        }
    }
    for (known, is_dir) in listing.filter(|listing| listing.folder == folder).into_iter().flat_map(|listing| &listing.names) {
        if known.starts_with('.') && !typed.starts_with('.') { continue; }
        let (end, about, kind) = if *is_dir { ("/", "folder", Kind::Folder) } else { ("", "file", Kind::File) };
        found.extend(rank(known).map(|rank| ((rank, 1), Entry { name: format!("{folder}{known}{end}"), about: about.into(), kind })));
    }
    found.sort_by_key(|(rank, _)| *rank);
    found.into_iter().map(|(_, entry)| entry).collect()
}

/// Whether `name` is one of them as it is typed.
pub fn is_whole(name: &str, entries: &[Entry]) -> bool {
    name.is_empty() || name.ends_with('/') || entries.iter().any(|entry| entry.name.trim_end_matches('/') == name)
}

/// What the `@` words of `text` mean, for the agent that gets it. None when they name nothing. `live`: what that agent says it knows.
pub fn note(paths: &Paths, agent: AgentKind, cwd: &Path, text: &str, live: &[AgentCommand]) -> Option<String> {
    named(paths, Some(agent), cwd, text, live)
}

/// A private question can refer to files without asking the Coordinator about its skills.
pub(super) fn files(paths: &Paths, cwd: &Path, text: &str) -> Option<String> {
    named(paths, None, cwd, text, &[])
}

fn named(paths: &Paths, agent: Option<AgentKind>, cwd: &Path, text: &str, live: &[AgentCommand]) -> Option<String> {
    let words: Vec<_> = words(text).into_iter().filter(|word| !word.open && !word.name.is_empty()).collect();
    if words.is_empty() { return None; }
    // A skill only another agent has is still a text to read.
    let others = AgentKind::ALL.into_iter().filter(|other| agent.is_some_and(|own| *other != own));
    let folders: Vec<_> = agent.into_iter().chain(others).map(|agent| skill_files(paths, agent, cwd)).collect();
    let (mut skills, mut files) = (BTreeSet::new(), BTreeSet::new());
    for word in words.into_iter().take(MAX_NAMED) {
        let bare = word.name.trim_end_matches(|c| ".,;:!?)]}'\"".contains(c));
        let line = bare.rsplit_once(':').filter(|(_, line)| !line.is_empty() && line.bytes().all(|b| b.is_ascii_digit())).map(|(name, _)| name);
        for name in [Some(word.name.as_str()), Some(bare), line].into_iter().flatten().filter(|name| !name.is_empty()) {
            if let Some((_, file)) = folders.iter().find_map(|found| found.get(name)) {
                skills.insert(format!("- {name}: {}", file.display()));
                break;
            }
            let path = place(name, cwd, &paths.home);
            if let Ok(data) = fs::metadata(&path) {
                files.insert(format!("- {} {}", if data.is_dir() { "folder" } else { "file" }, path.display()));
                break;
            }
            if agent.is_none() { continue; }
            // Only the agent knows where these are.
            if live.iter().any(|known| known.skill && known.name == name) {
                skills.insert(format!("- {name}"));
                break;
            }
            let plugin = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b));
            if line.is_none() && name.split_once(':').is_some_and(|(of, own)| plugin(of) && plugin(own)) {
                skills.insert(format!("- {name}"));
                break;
            }
        }
    }
    let part = |head: &str, lines: BTreeSet<String>| (!lines.is_empty()).then(|| format!("{head}\n{}", lines.into_iter().collect::<Vec<_>>().join("\n")));
    let parts: Vec<_> = [part("Skills the user named with @. Load each before the work it is for:", skills), part("Paths the user named with @:", files)]
        .into_iter().flatten().collect();
    (!parts.is_empty()).then(|| parts.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> (tempfile::TempDir, Paths, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        let cwd = dir.path().join("app");
        for folder in ["app/src", "app/.git", "Work/My Files", ".claude/skills/omarchy"] { fs::create_dir_all(dir.path().join(folder)).unwrap(); }
        for file in ["app/server.js", "app/src/main.rs", "app/omarchy.txt"] { fs::write(dir.path().join(file), "").unwrap(); }
        fs::write(dir.path().join(".claude/skills/omarchy/SKILL.md"), "---\nname: omarchy\ndescription: The desktop\n---\n").unwrap();
        (dir, paths, cwd)
    }

    #[test]
    fn a_word_at_the_cursor_begins_with_at() {
        let name = |text: &str| at_cursor(text).map(|word| (word.start, word.name));
        assert_eq!(name("use @oma"), Some((4, "oma".into())));
        assert_eq!(name("@"), Some((0, String::new())));
        assert_eq!(name("(@~/Work/"), Some((1, "~/Work/".into())));
        assert_eq!(name("see @\"~/My Fi"), Some((4, "~/My Fi".into())));
        for text in ["me@example.com", "@omarchy ", "@\"a b\"", "", "@a\n"] { assert_eq!(name(text), None, "{text}"); }
    }

    #[test]
    fn offers_skills_files_and_folders() {
        let (dir, _, cwd) = home();
        let skill = |name: &str| AgentCommand { name: name.into(), about: "The\n desktop".into(), skill: true };
        let skills = Skills::from_protocol(vec![skill("omarchy"), skill("tools:serve"), skill("omarchy")]);
        let offers = |name: &str| {
            let listing = list(folder_of(name), &cwd, dir.path());
            entries(name, &[&skills], Some(&listing)).into_iter().map(|entry| entry.name).collect::<Vec<_>>()
        };
        assert_eq!(offers("oma"), ["omarchy", "omarchy.txt"]);
        assert_eq!(offers("ser"), ["tools:serve", "server.js"]);
        assert_eq!(offers("archy"), ["omarchy", "omarchy.txt"]);
        assert_eq!(offers("src/"), ["src/main.rs"]);
        assert_eq!(offers("~"), ["~/"]);
        assert_eq!(offers("~/w"), ["~/Work/"]);
        assert_eq!(offers("./.g"), ["./.git/"]);
        assert!(!offers("").contains(&".git/".into()) && offers("").contains(&"src/".into()));
        assert!(offers("none/").is_empty() && offers("zzz").is_empty());
        assert!(is_whole("~/Work", &entries("~/Work", &[], Some(&list("~/", &cwd, dir.path())))));
        assert!(!is_whole("~/Wor", &entries("~/Wor", &[], Some(&list("~/", &cwd, dir.path())))));
    }

    #[test]
    fn a_name_with_spaces_stands_in_quotes() {
        let entry = |name: &str, kind| Entry { name: name.into(), about: String::new(), kind };
        assert_eq!(entry("~/Work/", Kind::Folder).text(false), "@~/Work ");
        assert_eq!(entry("~/Work/", Kind::Folder).text(true), "@~/Work/");
        assert_eq!(entry("~/My Files/", Kind::Folder).text(true), "@\"~/My Files/");
        assert_eq!(entry("~/My Files/", Kind::Folder).text(false), "@\"~/My Files\" ");
        assert_eq!(entry("omarchy", Kind::Skill).text(true), "@omarchy ");
        assert_eq!(entry("/", Kind::Folder).text(false), "@/ ");
    }

    #[test]
    fn an_agent_is_told_what_the_names_mean() {
        let (dir, paths, cwd) = home();
        let at = |path: &str| dir.path().join(path).display().to_string();
        let told = |agent, text: &str| note(&paths, agent, &cwd, text, &[]);
        let all = told(AgentKind::Claude, "Use @omarchy, look at @~/Work and (@src/main.rs:12). @\"~/Work/My Files\" too").unwrap();
        for part in [format!("- omarchy: {}", at(".claude/skills/omarchy/SKILL.md")), format!("- folder {}\n", at("Work")),
            format!("- file {}", at("app/src/main.rs")), format!("- folder {}", at("Work/My Files"))] {
            assert!(all.contains(&part), "no {part} in {all}");
        }
        // Another agent gets the file of a skill it does not have itself.
        assert!(told(AgentKind::Codex, "@omarchy").unwrap().contains(&at(".claude/skills/omarchy/SKILL.md")));
        assert!(told(AgentKind::Claude, "@./omarchy.txt").unwrap().contains(&at("app/./omarchy.txt")));
        assert!(told(AgentKind::Claude, "@tools:serve").unwrap().contains("- tools:serve"));
        // One that only the running agent knows. Its commands are none.
        let live = [AgentCommand { name: "docx".into(), skill: true, ..AgentCommand::default() }, AgentCommand { name: "review".into(), ..AgentCommand::default() }];
        assert!(note(&paths, AgentKind::Claude, &cwd, "make a @docx", &live).unwrap().ends_with("\n- docx"));
        for text in ["@docx", "@review"] { assert_eq!(note(&paths, AgentKind::Claude, &cwd, text, &live[1..]), None, "{text}"); }
        for text in ["no names", "me@example.com", "@nobody", "@types/node", "@", "@\"~/Work"] { assert_eq!(told(AgentKind::Claude, text), None, "{text}"); }
    }
}
