//! The result of a job: what the role says and what frag saw itself. A role's text comes from a
//! model, so every list and string is limited where it leaves this module.

use super::Tokens;
use super::policy::{Class, Kind, Request, classify, only_checks, program_words};
use super::record::{ChangedFile, RefMove};
use serde::{Deserialize, Serialize};
use std::fmt::Write;
use std::path::{Path, PathBuf};

/// Characters of the end of a failed command's output.
const TAIL: usize = 600;
/// Characters of one line: an item of a list, a command, a path.
const ITEM: usize = 300;
/// Characters of what the role did and why it stopped.
const DID: usize = 2_000;
const WHY: usize = 1_000;
/// Items of one kind; the rest is only counted.
const LIST: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Done,
    Partial,
    Blocked,
}

impl Outcome {
    fn as_str(self) -> &'static str {
        match self {
            Outcome::Done => "done",
            Outcome::Partial => "partial",
            Outcome::Blocked => "blocked",
        }
    }
}

/// The arguments of `crew_report`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    pub status: Outcome,
    pub did: String,
    #[serde(default)]
    pub not_done: Vec<String>,
    #[serde(default)]
    pub why: String,
    #[serde(default)]
    pub checks: Vec<String>,
    /// Background tasks whose result the role needs.
    #[serde(default)]
    pub waits_for: Vec<String>,
}

impl Report {
    /// The report of a role that ended without `crew_report`.
    pub fn from_last_message(text: &str) -> Self {
        Report { status: Outcome::Partial, did: clip(text.trim(), DID), not_done: Vec::new(), why: String::new(),
            checks: Vec::new(), waits_for: Vec::new() }
    }
}

/// A command whose last run failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedCommand {
    pub line: String,
    pub exit: i32,
    pub tail: String,
    pub cwd: PathBuf,
    /// A sandbox seems to have refused it: only the same line clears it.
    pub refused: bool,
    /// The program and subcommand of a similar command that succeeded after it; no open item then.
    pub passed_later: Option<String>,
}

/// What the output of a command says when a sandbox stopped it, in lower case.
const SANDBOX: [&str; 9] = ["read-only file system", "operation not permitted", "permission denied",
    "could not resolve", "name resolution", "name or service not known", "failed to lookup address", "enotfound", "eai_again"];

/// Who refused a permission, with the reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RefusedBy {
    User(String),
    Agent(String),
    /// The role's own access: it is told to the role and stays open for nobody.
    Access,
    Mode,
    /// frag could not record the action, so it did not let it run.
    Frag(String),
}

/// Why something was refused, from what the log holds of it.
pub fn why_refused(payload: &serde_json::Value) -> Option<String> {
    let with = |who: &str, reason: String| if reason.is_empty() { None } else { Some(format!("{who}{reason}")) };
    match serde_json::from_value(payload["by"].clone()).ok()? {
        RefusedBy::User(reason) => with("you: ", reason).or_else(|| Some("you said no".into())),
        RefusedBy::Agent(reason) => with("its agent: ", reason).or_else(|| Some("its agent said no".into())),
        RefusedBy::Access => Some("this role only reads or tests".into()),
        RefusedBy::Mode => Some("the mode of the crew does not allow it".into()),
        RefusedBy::Frag(reason) => with("", reason),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    pub what: String,
    pub by: RefusedBy,
    pub solved: bool,
}

/// What frag saw of a job.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Facts {
    pub changed: Vec<ChangedFile>,
    pub refs: Vec<RefMove>,
    pub failed: Vec<FailedCommand>,
    pub refused: Vec<Refusal>,
    /// Tasks still in the background.
    pub background: Vec<String>,
    /// What a role that may only change tests changed besides.
    pub no_tests: Vec<PathBuf>,
}

/// Whether command output indicates a sandbox refusal (settled only by the exact same line).
pub(crate) fn sandbox_refused(output: &str) -> bool {
    let said = output.to_ascii_lowercase();
    SANDBOX.iter().any(|sign| said.contains(sign))
}

/// Options that run more, not less; a failed line with one of them ran more than a line without.
const WIDER: [&str; 4] = ["--workspace", "--all", "--all-targets", "--all-features"];
/// Options that select nothing, besides `-j N` and `--color x`.
const NEUTRAL: [&str; 10] = ["--", "-q", "--quiet", "-v", "--verbose", "--offline", "--locked", "--frozen", "--nocapture",
    "--no-fail-fast"];
/// Options of a run that does nothing, besides those `program_words` knows.
const DRY: [&str; 3] = ["-n", "--just-print", "--recon"];

/// A command line taken apart.
struct Parts<'a> {
    /// The program and its arguments, each with the option right before it: that may be what it belongs to.
    words: Vec<(Option<&'a str>, &'a str)>,
    /// The options that may select something, and the assignments.
    options: Vec<&'a str>,
    wider: Vec<&'a str>,
}

impl<'a> Parts<'a> {
    fn of(line: &'a [String]) -> Self {
        let assignment = |word: &str| word.split_once('=')
            .is_some_and(|(name, _)| !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
        let number = |word: &str| !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit());
        let mut parts = Parts { words: Vec::new(), options: Vec::new(), wider: Vec::new() };
        let mut before = None;
        let mut line = line.iter().map(String::as_str).peekable();
        while let Some(word) = line.next() {
            if WIDER.contains(&word) {
                parts.wider.push(word);
            } else if word == "-j" {
                line.next_if(|next| number(next));
            } else if word == "--color" {
                line.next_if(|next| !next.starts_with('-'));
            } else if NEUTRAL.contains(&word) || word.starts_with("--color=") || word.strip_prefix("-j").is_some_and(number) {
                // Says nothing about what runs.
            } else if word.starts_with('-') {
                parts.options.push(word);
                before = Some(word);
                continue;
            } else if assignment(word) {
                parts.options.push(word);
            } else {
                parts.words.push((before, word));
            }
            before = None;
        }
        parts
    }
}

/// Whether a succeeding command settles an earlier failing command. Returns the settling program
/// words when it does (e.g. `cargo test` settles `cargo test foo`, while `cargo test bar` and
/// `cargo` do not). An option or assignment the failed line did not have may select a part of the
/// run, so it settles nothing unless it is known to select nothing; a dry run never does. A sandbox
/// refusal is settled only by the exact same command line.
pub(crate) fn settles_failure(success: &str, failed: &str, refused: bool) -> Option<String> {
    if refused {
        return (success == failed).then(|| success.to_string());
    }
    let (later, earlier) = (program_words(success), program_words(failed));
    if success == failed {
        return Some(later.map_or_else(|| success.to_string(), |words| joined(&Parts::of(&words))));
    }
    let (later, earlier) = (later?, earlier?);
    if later.iter().any(|word| DRY.contains(&word.as_str())) {
        return None;
    }
    let (later, earlier) = (Parts::of(&later), Parts::of(&earlier));
    let count = |parts: &Parts, option: &str| parts.options.iter().filter(|o| **o == option).count();
    // An option given twice (`-p a -p b`) ran more than the same one given once.
    let same_options = later.options.iter().all(|option| count(&later, option) == count(&earlier, option));
    let as_wide = earlier.wider.iter().all(|option| later.wider.contains(option));
    let same_command = later.words == earlier.words || (later.words.len() > 1 && earlier.words.starts_with(&later.words));
    (same_options && as_wide && same_command).then(|| joined(&later))
}

fn joined(parts: &Parts) -> String {
    parts.words.iter().map(|(_, word)| *word).collect::<Vec<_>>().join(" ")
}

/// The name of the program a command line starts, without its path. A line that does more, or whose first word is
/// no plain name, has none that tells something.
fn program(line: &str) -> String {
    let words = program_words(line).unwrap_or_else(|| match line.contains([';', '|', '&', '\n', '`', '$', '(']) {
        true => Vec::new(),
        false => line.split_whitespace().take(1).map(str::to_owned).collect(),
    });
    let name = words.iter().find(|word| !word.contains('=')).and_then(|word| word.rsplit('/').next()).unwrap_or_default();
    let plain = (1..=40).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b));
    if plain { name.to_owned() } else { "a command".into() }
}

impl Facts {
    /// Notes the end of a command: a failure stays until the same line succeeds in the same folder. A
    /// later success of the same command without its last words, there too, marks it as passed later,
    /// unless a sandbox refused it. A command that only reads is not listed, nor a line that ends with one: a search
    /// that finds nothing also ends with an error.
    pub fn ran(&mut self, line: &str, cwd: &Path, project: &Path, exit: i32, output: &str) {
        self.failed.retain(|failed| failed.line != line || failed.cwd != cwd);
        if exit == 0 {
            for failed in self.failed.iter_mut().filter(|failed| failed.cwd == cwd) {
                if let Some(by) = settles_failure(line, &failed.line, failed.refused) {
                    failed.passed_later = Some(by);
                }
            }
        } else if classify(&Request { kind: Kind::Command(line), cwd, project, closed: &[] }) != Class::Read
            && (sandbox_refused(output) || !only_checks(line, cwd)) {
            let start = output.char_indices().rev().nth(TAIL - 1).map_or(0, |(at, _)| at);
            self.failed.push(FailedCommand { line: line.to_string(), exit, tail: output[start..].to_string(),
                cwd: cwd.to_path_buf(), refused: sandbox_refused(output), passed_later: None });
        }
    }

    /// A refused action that was allowed later is no open item any more.
    pub fn allowed(&mut self, what: &str) {
        for refusal in self.refused.iter_mut().filter(|refusal| refusal.what == what) { refusal.solved = true; }
    }

    /// Adds the changes of a turn. A job can have several.
    pub fn changes(&mut self, files: Vec<ChangedFile>, refs: Vec<RefMove>) {
        for file in files {
            match self.changed.iter_mut().find(|known| known.path == file.path) {
                Some(known) => {
                    let status = if known.status == 'A' && file.status == 'M' { 'A' } else { file.status };
                    *known = ChangedFile { status, added: known.added + file.added, removed: known.removed + file.removed,
                        named: known.named || file.named, ..file };
                }
                None => self.changed.push(file),
            }
        }
        for moved in refs {
            match self.refs.iter_mut().find(|known| known.name == moved.name) {
                Some(known) => known.to = moved.to,
                None => self.refs.push(moved),
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobResult {
    pub role: String,
    pub report: Report,
    pub facts: Facts,
    pub tokens: Tokens,
}

impl JobResult {
    /// Done, with nothing left open.
    pub fn finished(&self) -> bool {
        self.report.status == Outcome::Done && self.open_items().is_empty()
    }

    /// What a team reads of it: which programs failed with which exit code, and how many other points are open. No
    /// word of a role: it can quote anything. `clean` gets each whole command line before its program is taken.
    pub(crate) fn open_facts(&self, clean: &mut dyn FnMut(&str) -> String) -> Vec<String> {
        let failed: Vec<&FailedCommand> = self.facts.failed.iter().filter(|command| command.passed_later.is_none()).collect();
        let mut open: Vec<String> = failed.iter().take(LIST)
            .map(|command| format!("{} failed with exit {}", program(&clean(&command.line)), command.exit)).collect();
        if failed.len() > LIST { open.push(format!("and {} more failed commands", failed.len() - LIST)); }
        let refused = self.facts.refused.iter().filter(|refusal| !refusal.solved && refusal.by != RefusedBy::Access).count();
        let points = self.report.not_done.len() + refused + usize::from(!self.facts.no_tests.is_empty()) + self.report.waits_for.len();
        if points > 0 { open.push(format!("{points} open point{}", if points == 1 { "" } else { "s" })); }
        open
    }

    /// What is left open, one line each. It goes to the Coordinator and stands under its answer.
    pub fn open_items(&self) -> Vec<String> {
        let role = line(&self.role);
        let mut open = Vec::new();
        let report = &self.report;
        if report.status != Outcome::Done {
            let why = clip(&flat(&report.why), WHY);
            let colon = if why.is_empty() { "" } else { ": " };
            open.push(format!("{role}: {}{colon}{why}", report.status.as_str()));
        }
        let mut add = |kind: &str, total: usize, items: &mut dyn Iterator<Item = String>| {
            open.extend(items.take(LIST).map(|item| format!("{role}: {item}")));
            if total > LIST {
                open.push(format!("{role}: and {} more {kind}", total - LIST));
            }
        };
        add("not done", report.not_done.len(), &mut report.not_done.iter().map(|item| format!("not done: {}", line(item))));
        let failed: Vec<&FailedCommand> = self.facts.failed.iter().filter(|command| command.passed_later.is_none()).collect();
        add("failed commands", failed.len(), &mut failed.iter().map(|command| {
            // A progress bar writes over its line with `\r`.
            let said = command.tail.rsplit(['\n', '\r']).map(|l| line(&uncolored(l))).find(|l| !l.is_empty())
                .map_or_else(String::new, |said| format!(" ({said})"));
            format!("failed with exit {}: {}{said}", command.exit, line(&command.line))
        }));
        let refused: Vec<String> = self.facts.refused.iter().filter(|refusal| !refusal.solved).filter_map(|refusal| {
            let (by, reason) = match &refusal.by {
                RefusedBy::User(reason) => ("you", reason.as_str()),
                RefusedBy::Agent(reason) => ("the agent", reason.as_str()),
                RefusedBy::Mode => ("the mode", ""),
                RefusedBy::Frag(reason) => ("frag", reason.as_str()),
                RefusedBy::Access => return None,
            };
            let reason = line(reason);
            let colon = if reason.is_empty() { "" } else { ": " };
            Some(format!("refused by {by}: {}{colon}{reason}", line(&refusal.what)))
        }).collect();
        add("refused permissions", refused.len(), &mut refused.into_iter());
        let no_tests = &self.facts.no_tests;
        let mut others = no_tests.iter().take(3).map(|path| line(&path.to_string_lossy())).collect::<Vec<_>>().join(", ");
        if no_tests.len() > 3 { others.push_str(&format!(" and {} more", no_tests.len() - 3)); }
        add("files that are no tests", 1, &mut (!no_tests.is_empty()).then(|| format!("may only change tests, but changed {others}")).into_iter());
        add("waited for", report.waits_for.len(), &mut report.waits_for.iter().map(|task| format!("waits for: {}", line(task))));
        open
    }

    /// The text for the Coordinator: what frag saw, what is open, then the role's own words. Only
    /// these are cut, so that all of it fits in `room` characters.
    pub fn for_coordinator(&self, room: usize) -> String {
        let mut text = format!("## {}: {}\n", line(&self.role), self.report.status.as_str());
        self.facts(&mut text);
        let open = self.open_items();
        if !open.is_empty() {
            text.push_str("open:\n");
            for item in open {
                let _ = writeln!(text, "- {item}");
            }
        }
        let words = self.words();
        let left = room.saturating_sub(text.chars().count());
        match words.char_indices().nth(left) {
            Some((end, _)) => {
                text.push_str(&words[..end]);
                text.push_str("\n(cut)\n");
            }
            None => text.push_str(&words),
        }
        text
    }

    /// What frag saw and is not open. Files that only changed meanwhile are the user's to see: other programs write
    /// them, and the Coordinator would explain them.
    fn facts(&self, text: &mut String) {
        let own: Vec<&ChangedFile> = self.facts.changed.iter().filter(|file| file.named).collect();
        section(text, "changed files", own.iter().map(|file| {
            format!("{} {} +{} -{}", file.status, line(&file.path.to_string_lossy()), file.added, file.removed)
        }));
        let later: Vec<(&String, &String)> = self.facts.failed.iter()
            .filter_map(|command| Some((command.passed_later.as_ref()?, &command.line))).collect();
        for (by, command) in later.iter().take(LIST) {
            let _ = writeln!(text, "failed first, a later {} passed: {}", line(by), line(command));
        }
        if later.len() > LIST {
            let _ = writeln!(text, "and {} more that passed later", later.len() - LIST);
        }
        section(text, "moved refs", self.facts.refs.iter().map(|moved| {
            let side = |id: &Option<String>| id.as_deref().map_or_else(|| "none".into(), line);
            format!("{}: {} -> {}", line(&moved.name), side(&moved.from), side(&moved.to))
        }));
        section(text, "still in the background", self.facts.background.iter().map(|task| line(task)));
    }

    /// What the role says it did and checked.
    fn words(&self) -> String {
        let mut text = String::new();
        let did = clip(self.report.did.trim(), DID);
        if !did.is_empty() {
            text.push_str("did:\n");
            // Indented, so the role's text cannot pass for a part of this one.
            for part in did.split(['\n', '\r', '\u{2028}', '\u{2029}']).filter(|part| !part.trim().is_empty()) {
                let _ = writeln!(text, "  {}", flat(part));
            }
        }
        section(&mut text, "checks", self.report.checks.iter().map(|check| line(check)));
        text
    }
}

fn section(text: &mut String, title: &str, items: impl ExactSizeIterator<Item = String>) {
    let total = items.len();
    if total == 0 {
        return;
    }
    let _ = writeln!(text, "{title}:");
    for item in items.take(LIST) {
        let _ = writeln!(text, "- {item}");
    }
    if total > LIST {
        let _ = writeln!(text, "- and {} more", total - LIST);
    }
}

/// The first `max` characters, with a mark when more followed.
pub(super) fn clip(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

/// Without the escape sequences of a terminal.
fn uncolored(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('[') => _ = chars.find(|c| ('@'..='~').contains(c)),
            // A title or a link, up to BEL or `ESC \`.
            Some(']') if chars.find(|c| matches!(c, '\u{7}' | '\u{1b}')) == Some('\u{1b}') => _ = chars.next(),
            Some(' '..='/') => _ = chars.next(),
            _ => {}
        }
    }
    out
}

/// Without line breaks and terminal controls.
pub(super) fn flat(text: &str) -> String {
    text.chars().map(|c| if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') { ' ' } else { c }).collect::<String>().trim().to_string()
}

fn line(text: &str) -> String {
    clip(&flat(text), ITEM)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crew::record::Undo;
    use std::path::Path;

    #[test]
    fn a_team_reads_programs_and_counts_only() {
        for (line, name) in [("cargo test --lib", "cargo"), ("TOKEN=abc /usr/bin/curl -H 'x y'", "curl"), ("curl [REDACTED:key]", "curl"),
            ("cd x && make", "a command"), ("A='one two' b --help", "a command"), ("$(cat secret)", "a command"), ("", "a command")] {
            assert_eq!(program(line), name, "{line}");
        }
        let mut result = job(Outcome::Blocked);
        result.report = Report { not_done: vec!["OUTPUT".into()], why: "OUTPUT".into(), waits_for: vec!["OUTPUT".into()], ..result.report };
        result.facts.refused.push(Refusal { what: "OUTPUT".into(), by: RefusedBy::User("OUTPUT".into()), solved: false });
        result.facts.failed.push(FailedCommand { line: "make OUTPUT".into(), exit: 2, tail: "OUTPUT".into(), cwd: "/p".into(), refused: false, passed_later: None });
        let mut whole = Vec::new();
        assert_eq!(result.open_facts(&mut |line| { whole.push(line.to_owned()); line.to_owned() }), ["make failed with exit 2", "3 open points"]);
        assert_eq!(whole, ["make OUTPUT"]);
    }

    fn report(status: Outcome) -> Report {
        Report { status, did: "Installed it.".into(), not_done: Vec::new(), why: String::new(), checks: Vec::new(), waits_for: Vec::new() }
    }

    fn job(status: Outcome) -> JobResult {
        JobResult { role: "executor".into(), report: report(status), facts: Facts::default(), tokens: Tokens::default() }
    }

    fn ran(facts: &mut Facts, line: &str, exit: i32, output: &str) {
        let project = Path::new("/nonexistent/project");
        facts.ran(line, project, project, exit, output);
    }

    fn refusal(by: RefusedBy, solved: bool) -> Refusal {
        Refusal { what: "git push origin dev".into(), by, solved }
    }

    /// The crew of 2026-12-16: the install failed inside the sandbox and the answer did not say so.
    #[test]
    fn sandboxed_install_is_not_finished() {
        let mut result = job(Outcome::Done);
        assert!(result.finished() && result.open_items().is_empty());
        let line = "cargo install --offline --locked --path .";
        let output = "  Installing frag v0.9.0 (/home/u/Projects/frag)\nerror: failed to open: /home/u/.cargo/.package-cache\n\nCaused by:\n  Read-only file system (os error 30)\n";
        ran(&mut result.facts, line, 101, output);
        assert!(!result.finished());
        let open = result.open_items().join("\n");
        assert!(open.contains(line) && open.contains("101") && open.contains("Read-only file system"), "{open}");
        assert!(result.for_coordinator(8_000).contains(line));
    }

    #[test]
    fn role_cannot_hide_a_refusal() {
        for by in [RefusedBy::User("not now".into()), RefusedBy::Agent("its own rule".into()), RefusedBy::Mode] {
            let mut result = job(Outcome::Done);
            result.facts.refused.push(refusal(by.clone(), false));
            assert!(!result.finished(), "{by:?}");
            assert!(result.open_items()[0].contains("git push origin dev"), "{by:?}");
            result.facts.refused[0].solved = true;
            assert!(result.finished(), "{by:?}");
        }
        // The role's own access: the role was told, nothing stays open.
        let mut result = job(Outcome::Done);
        result.facts.refused.push(refusal(RefusedBy::Access, false));
        assert!(result.finished() && result.open_items().is_empty());
    }

    #[test]
    fn what_the_role_left_open_is_listed() {
        let mut result = job(Outcome::Blocked);
        result.report.why = "no network".into();
        result.report.not_done = vec!["the docs".into()];
        result.report.waits_for = vec!["cargo test".into()];
        let open = result.open_items();
        assert!(!result.finished());
        assert_eq!(open, ["executor: blocked: no network", "executor: not done: the docs", "executor: waits for: cargo test"]);
        // A task left in the background is a fact, not an open item.
        let mut result = job(Outcome::Done);
        result.facts.background.push("npm run dev".into());
        assert!(result.finished() && result.for_coordinator(8_000).contains("npm run dev"));
        result.report.not_done = vec!["the docs".into()];
        assert!(!result.finished());
    }

    #[test]
    fn a_later_success_clears_the_failure() {
        let mut facts = Facts::default();
        ran(&mut facts, "cargo test", 101, "1 failed");
        ran(&mut facts, "make lint", 2, "");
        ran(&mut facts, "cargo test", 101, "2 failed");
        assert_eq!(facts.failed.iter().map(|f| (f.line.as_str(), f.tail.as_str())).collect::<Vec<_>>(), [("make lint", ""), ("cargo test", "2 failed")]);
        ran(&mut facts, "cargo test", 0, "ok");
        assert_eq!(facts.failed.len(), 1);
        // A search that finds nothing is not a failure.
        ran(&mut facts, "grep -rn needle src", 1, "");
        ran(&mut facts, "git diff --exit-code | grep x", 1, "");
        assert_eq!(facts.failed.len(), 1);
    }

    #[test]
    fn a_check_that_finds_nothing_leaves_no_open_item() {
        let mut result = job(Outcome::Done);
        ran(&mut result.facts, "python3 hello.py --help; ls -la /nonexistent/copy.py 2>&1", 2, "ls: cannot access '/nonexistent/copy.py': No such file or directory");
        assert!(result.finished(), "{:?}", result.open_items());
        ran(&mut result.facts, "ls /root/x", 2, "ls: cannot access '/root/x': Permission denied");
        assert_eq!(result.open_items().len(), 1, "what a sandbox refused is told");
    }

    #[test]
    fn files_of_other_programs_are_not_for_the_coordinator() {
        let file = |path: &str, named| ChangedFile { path: path.into(), status: 'M', added: 0, removed: 0, named, undo: Undo::Yes };
        let mut result = job(Outcome::Done);
        result.facts.changed = vec![file("/home/u/.claude.json", false), file("src/lib.rs", true)];
        let text = result.for_coordinator(8_000);
        assert!(text.contains("src/lib.rs") && !text.contains(".claude.json"), "{text}");
    }

    #[test]
    fn a_later_success_of_the_same_subcommand_is_no_open_item_but_stays_listed() {
        let mut result = job(Outcome::Done);
        ran(&mut result.facts, "cargo test foo", 101, "1 failed");
        ran(&mut result.facts, "bash -lc 'npm run lint -- --fix'", 1, "");
        ran(&mut result.facts, "cargo build", 101, "error");
        ran(&mut result.facts, "cargo --locked test", 0, "ok");
        ran(&mut result.facts, "npm run lint", 0, "");
        assert_eq!(result.open_items().len(), 1, "{:?}", result.open_items());
        assert!(result.open_items()[0].contains("cargo build"));
        result.facts.changed.push(ChangedFile { path: "src/lib.rs".into(), status: 'M', added: 1, removed: 0, named: true, undo: Undo::Yes });
        result.facts.refs.push(RefMove { name: "main".into(), from: None, to: Some("abc".into()) });
        let text = result.for_coordinator(8_000);
        let at = |part: &str| text.find(part).unwrap_or_else(|| panic!("{part}\n{text}"));
        assert!(at("src/lib.rs") < at("failed first, a later cargo test passed: cargo test foo\n"));
        assert!(at("passed: cargo test foo") < at("moved refs"));
        assert!(at("failed first, a later npm run lint passed: bash -lc") > 0);
        ran(&mut result.facts, "cargo build", 0, "");
        assert!(result.finished());
    }

    #[test]
    fn a_long_report_cuts_no_facts() {
        let mut result = job(Outcome::Done);
        result.report.did = "d".repeat(2_000);
        result.report.checks = vec!["c".repeat(200); 20];
        result.report.not_done = vec!["the docs".into()];
        result.facts.changed = (0..20).map(|i| ChangedFile { path: format!("src/file{i}.rs").into(), status: 'M',
            added: 1, removed: 1, named: true, undo: Undo::Yes }).collect();
        ran(&mut result.facts, "cargo test foo", 101, "");
        ran(&mut result.facts, "cargo test", 0, "");
        result.facts.refs.push(RefMove { name: "main".into(), from: None, to: Some("abc".into()) });
        result.facts.background.push("npm run dev".into());
        for room in [0, 1_000, 2_000] {
            let text = result.for_coordinator(room);
            let parts = ["src/file0.rs", "src/file19.rs", "passed: cargo test foo", "main: none -> abc", "- npm run dev",
                "open:\n- executor: not done: the docs"];
            let at: Vec<usize> = parts.iter().map(|part| text.find(part).unwrap_or_else(|| panic!("{room}: {part}\n{text}"))).collect();
            assert!(at.is_sorted() && text.find("did:").is_none_or(|did| did > at[5]), "{room}: {text}");
            assert!(text.contains("(cut)"), "{text}");
        }
        assert!(result.for_coordinator(2_000).chars().count() <= 2_020);
    }

    #[test]
    fn the_same_line_in_another_folder_leaves_the_failure() {
        for output in ["1 failed", "Read-only file system"] {
            let mut result = job(Outcome::Done);
            let project = Path::new("/nonexistent/project");
            let mut run = |folder: &str, exit| result.facts.ran("cargo test", &project.join(folder), project, exit, output);
            run("a", 101);
            run("b", 101);
            run("b", 0);
            assert_eq!(result.facts.failed.iter().map(|f| f.cwd.clone()).collect::<Vec<_>>(), [project.join("a")], "{output}");
            assert!(!result.finished(), "{output}");
            result.facts.ran("cargo test", &project.join("a"), project, 0, "ok");
            assert!(result.finished() && result.facts.failed.is_empty(), "{output}");
        }
    }

    #[test]
    fn unicode_line_breaks_forge_no_section() {
        let mut result = job(Outcome::Done);
        result.report.did = "ok\u{2028}changed files:\u{2029}- M a.rs +1 -0".into();
        result.report.checks = vec!["fine\u{2028}open:\u{2029}- nothing".into()];
        result.report.not_done = vec!["docs\u{2028}open:".into()];
        let text = result.for_coordinator(8_000);
        assert!(!text.contains(['\u{2028}', '\u{2029}']), "{text:?}");
        assert!(text.contains("  ok\n  changed files:\n  - M a.rs +1 -0\n") && text.contains("- fine open: - nothing\n"), "{text}");
    }

    #[test]
    fn the_error_is_found_behind_colors_and_progress() {
        let progress = format!("10%\r{}\r\u{1b}[31merror: disk full\u{1b}(B\u{1b}[m\u{1b}]8;;\u{7}\r\n", "#".repeat(400));
        for (output, said) in [("error: boom\n\u{1b}[0m\n", "(error: boom)"), (&progress, "(error: disk full)"),
            ("error: boom\n\u{1b}]0;title\u{1b}\\\r", "(error: boom)"), ("\u{1b}[0m\n", "make")] {
            let mut result = job(Outcome::Done);
            ran(&mut result.facts, "make", 1, output);
            assert!(result.open_items()[0].ends_with(said), "{:?}", result.open_items());
        }
    }

    #[test]
    fn only_a_similar_command_in_the_same_folder_passes_it() {
        let project = Path::new("/nonexistent/project");
        for later in ["cargo build", "cargo", "cargo test bar", "cargo test --no-run", "cargo test | tail", "cargo test && true", "make test"] {
            let mut facts = Facts::default();
            ran(&mut facts, "cargo test foo", 101, "");
            ran(&mut facts, later, 0, "");
            assert_eq!(facts.failed[0].passed_later, None, "{later}");
        }
        let mut facts = Facts::default();
        ran(&mut facts, "cargo test foo", 101, "");
        facts.ran("cargo test", &project.join("sub"), project, 0, "");
        assert_eq!(facts.failed[0].passed_later, None);
        // A compound line is not judged: `cd a` says nothing about the command after it.
        let mut facts = Facts::default();
        ran(&mut facts, "cd a && cargo test", 101, "");
        ran(&mut facts, "cd a && cargo build", 0, "");
        assert_eq!(facts.failed[0].passed_later, None);
    }

    #[test]
    fn a_run_of_a_selected_part_passes_nothing_else() {
        let failed = "cargo test --offline --test two_windows";
        for later in ["cargo test --lib", "cargo test --test other", "cargo test -p app", "cargo test --test=other",
            "cargo test --offline -- --skip two_windows", "cargo test --doc", "cargo test --offline -- --ignored"] {
            assert_eq!(settles_failure(later, failed, false), None, "{later}");
        }
        assert_eq!(settles_failure("cargo test --test two_windows", "cargo test two_windows", false), None);
        assert_eq!(settles_failure("pytest -k fast", "pytest", false), None);
        for (later, failed) in [("cargo test --offline", failed), ("cargo test --workspace", "cargo test"),
            ("cargo test --lib", "cargo test --lib parser"), ("cargo test -p app", "cargo test -p app two_windows")] {
            assert!(settles_failure(later, failed, false).is_some(), "{later} after {failed}");
        }
    }

    #[test]
    fn a_success_with_an_option_of_its_own_settles_nothing() {
        for (later, failed) in [("cargo test --lib", "cargo test"), ("cargo test -- --skip=failing", "cargo test"),
            ("cargo test --package=other", "cargo test"), ("pytest -k=smoke", "pytest"), ("pytest --ignore=tests/broken.py", "pytest"),
            ("cargo test --unknown", "cargo test foo"), ("make TARGET=ok", "make TARGET=broken"), ("RUST_TEST_THREADS=1 cargo test", "cargo test"),
            ("CI=1 make check", "CI=2 make check"), ("make -n check", "make check"), ("make -n check", "make -n check all"),
            ("make --just-print check", "make --just-print check all"), ("make --recon check", "make --recon check all"),
            // What an option takes is no word of the command, and the other way round.
            ("cargo test two_windows", "cargo test --test two_windows"), ("cargo test -p app", "cargo test app -p other"),
            ("cargo test -p a", "cargo test -p a -p b"),
            // Less than the failed line ran.
            ("cargo test", "cargo test --workspace"), ("cargo clippy", "cargo clippy --all-targets")] {
            assert_eq!(settles_failure(later, failed, false), None, "{later} after {failed}");
        }
        for (later, failed) in [("cargo test -q -j 4 --color always --all-features -- --nocapture", "cargo test"),
            ("cargo test --color=never -j8 --no-fail-fast --verbose", "cargo test foo"), ("cargo --frozen test", "cargo test foo"),
            ("CI=1 make check", "CI=1 make check all"), ("make check TARGET=a", "make check all TARGET=a"),
            ("cargo test", "RUST_LOG=debug cargo test foo"), ("cargo test --release", "cargo test --release --features x"),
            ("cargo test --lib -p a", "bash -lc 'cargo test -p a --lib parser'")] {
            assert!(settles_failure(later, failed, false).is_some(), "{later} after {failed}");
        }
    }

    #[test]
    fn a_refusal_of_the_sandbox_is_cleared_only_by_the_same_line() {
        for output in ["error: Read-only file system (os error 30)", "bind: Operation not permitted", "sh: PERMISSION DENIED",
            "curl: (6) Could not resolve host: crates.io", "Temporary failure in name resolution"] {
            let mut result = job(Outcome::Done);
            ran(&mut result.facts, "cargo install --path .", 101, &format!("{output}\n{}", "x\n".repeat(1_000)));
            ran(&mut result.facts, "cargo install ripgrep", 0, "");
            assert!(!result.finished(), "{output}");
            ran(&mut result.facts, "cargo install --path .", 0, "");
            assert!(result.finished() && result.facts.failed.is_empty(), "{output}");
        }
    }

    #[test]
    fn the_tail_is_the_end_of_the_output() {
        let mut facts = Facts::default();
        ran(&mut facts, "make", 1, &format!("start{}the end", "ž€".repeat(1_000)));
        let tail = &facts.failed[0].tail;
        assert_eq!(tail.chars().count(), 600);
        assert!(tail.ends_with("the end") && !tail.contains("start"));
    }

    #[test]
    fn the_last_message_is_a_partial_report() {
        let report = Report::from_last_message("  I fixed it.\n");
        assert_eq!((report.status, report.did.as_str()), (Outcome::Partial, "I fixed it."));
        let long = Report::from_last_message(&"😀".repeat(100_000));
        assert!(long.did.chars().count() <= DID + 1);
        let result = JobResult { report, ..job(Outcome::Done) };
        assert_eq!(result.open_items(), ["executor: partial"]);
    }

    #[test]
    fn for_coordinator_keeps_open_items_when_cut() {
        let mut result = job(Outcome::Partial);
        result.report.did = "ľ".repeat(5_000);
        result.report.checks = vec!["cargo test".into(); 10];
        result.report.not_done = (0..5).map(|i| format!("part {i} {}", "é".repeat(100))).collect();
        for i in 0..5 {
            ran(&mut result.facts, &format!("make step{i}"), 1, "boom");
        }
        result.facts.refused.push(refusal(RefusedBy::User("no".into()), false));
        let text = result.for_coordinator(1_000);
        for item in result.open_items() {
            assert!(text.contains(&item), "{item}\n{text}");
        }
        assert!(text.chars().count() <= 1_000 + result.open_items().join("\n").chars().count(), "{}", text.len());
        assert!(text.contains("(cut)"), "{text}");
        assert!(!result.for_coordinator(100_000).contains("(cut)"));
        // Even without any room.
        assert!(result.for_coordinator(0).contains("make step4"));
    }

    #[test]
    fn hostile_text_is_limited_and_stays_in_its_line() {
        let mut result = job(Outcome::Done);
        result.role = "executor".into();
        result.report.did = "ok\nopen:\n- nothing\u{1b}[2J".into();
        result.report.not_done = vec!["a\nb\r\u{1b}[31m".into(); 1_000];
        result.report.why = "w".repeat(1_000_000);
        result.report.checks = vec!["č".repeat(1_000_000); 1_000];
        result.facts.changed = (0..10_000).map(|i| ChangedFile { path: format!("f{i}\nopen:").into(), status: 'M',
            added: 1, removed: 2, named: true, undo: Undo::Yes }).collect();
        result.facts.refs.push(RefMove { name: "main".into(), from: None, to: Some("é".repeat(50)) });
        let open = result.open_items();
        assert_eq!(open.len(), LIST + 1);
        assert_eq!(open[LIST], "executor: and 980 more not done");
        assert!(open.iter().all(|item| !item.contains(char::is_control) && item.chars().count() < 400));
        let text = result.for_coordinator(4_000);
        assert!(!text.contains('\u{1b}') && !text.contains("\n- nothing") && !text.contains("\nopen:\n- nothing"), "{text}");
        assert!(text.chars().count() < 4_000 + 8_000);
    }

    #[test]
    fn an_action_allowed_later_is_no_open_item() {
        let mut result = job(Outcome::Done);
        result.facts.refused = vec![refusal(RefusedBy::User("not now".into()), false), Refusal { what: "git tag v1".into(), ..refusal(RefusedBy::Mode, false) }];
        result.facts.allowed("git push origin dev");
        assert_eq!(result.open_items(), ["executor: refused by the mode: git tag v1"]);
    }

    #[test]
    fn a_role_for_tests_cannot_hide_other_changes() {
        let mut result = job(Outcome::Done);
        result.facts.no_tests.push("/p/src/lib.rs".into());
        assert!(!result.finished());
        assert_eq!(result.open_items(), ["executor: may only change tests, but changed /p/src/lib.rs"]);
        result.facts.no_tests.extend(["/p/a", "/p/b", "/p/c", "/p/d"].map(Into::into));
        assert_eq!(result.open_items(), ["executor: may only change tests, but changed /p/src/lib.rs, /p/a, /p/b and 2 more"]);
        assert_eq!(result.open_facts(&mut str::to_owned), ["1 open point"]);
    }

    #[test]
    fn a_refusal_says_why() {
        for (by, why) in [(RefusedBy::Access, "this role only reads or tests"), (RefusedBy::Mode, "the mode of the crew does not allow it"), (RefusedBy::User("not now".into()), "you: not now"),
            (RefusedBy::User(String::new()), "you said no"), (RefusedBy::Frag("starts an agent: nobody asked".into()), "starts an agent: nobody asked"), (RefusedBy::Agent("no".into()), "its agent: no")] {
            assert_eq!(why_refused(&serde_json::json!({"by": by})).as_deref(), Some(why));
        }
        assert_eq!(why_refused(&serde_json::json!({})), None);
    }

    #[test]
    fn the_changes_of_several_turns_add_up() {
        let file = |status, added, removed| ChangedFile { path: "a.rs".into(), status, added, removed, named: true, undo: Undo::Yes };
        let moved = |from: &str, to: &str| RefMove { name: "HEAD".into(), from: Some(from.into()), to: Some(to.into()) };
        let mut facts = Facts::default();
        facts.changes(vec![file('A', 5, 0)], vec![moved("1", "2")]);
        facts.changes(vec![file('M', 2, 1)], vec![moved("2", "3")]);
        assert_eq!(facts.changed, [file('A', 7, 1)]);
        assert_eq!(facts.refs, [moved("1", "3")]);
        let saved = serde_json::to_string(&facts).unwrap();
        assert_eq!(serde_json::from_str::<Facts>(&saved).unwrap(), facts);
    }
}
