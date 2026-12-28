//! Which external sessions the default views hide: subagent runs, one-shot runs, smoke tests,
//! sessions without a task or a reply, and shorter copies of longer sessions (SPEC §13, Hidden
//! sessions).
//! The rules follow the curation of the OpenCode import
//! (`~/opencode-work/session-import-pilot/revise_imports.py`). Hidden sessions stay in the
//! store: `frag ls --all` and the TUI "hidden" view list them, and `reopen` shows one again.

use crate::model::{ItemKind, ParsedItem};
use regex::Regex;
use std::sync::LazyLock;

/// Start of the first user message of a subagent session that OpenCode runs on Claude.
const SUBAGENT_PREFIX: &str = "You are a subagent spawned by another session";

/// Slash commands that change settings or navigate. Their arguments are not a task.
const SETTINGS_COMMANDS: &[&str] = &[
    "clear", "compact", "config", "context", "cost", "effort", "exit", "fast", "help", "login", "logout", "model",
    "output-style", "permissions", "quit", "recap", "rename", "resume", "status", "theme", "usage",
];

/// Tools that only plan or load instructions. Calling them is not work.
const PLANNING_TOOLS: &[&str] = &["Skill", "skill", "ToolSearch", "TaskCreate", "TaskUpdate", "ExitPlanMode", "update_plan", "report_intent", "tool_search_tool"];

static SMOKE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(reply|respond|answer)\s+with\s+(exactly|just)\b").expect("valid regex"));
static GREETING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(ahoj|hello|hi|hey|cau|čau)[!?.\s]*$").expect("valid regex"));

/// What the items of one session say about it.
#[derive(Default)]
pub struct Facts<'a> {
    /// How the first segment was started (`SegmentMeta::source`).
    pub source: Option<&'a str>,
    /// Texts of the user items, in order.
    pub users: Vec<&'a str>,
    /// Names of the tool calls.
    pub tools: Vec<&'a str>,
    /// Texts of the assistant replies.
    pub replies: Vec<&'a str>,
}

/// The task in a user message, or `None` for a settings command or a greeting.
/// For other slash commands the arguments are the task.
pub fn request(text: &str) -> Option<&str> {
    let mut t = text.trim();
    if let Some(cmd) = t.strip_prefix('/') {
        let (name, args) = cmd.split_once(char::is_whitespace).unwrap_or((cmd, ""));
        // `/etc/fstab ...` is a path, not a command.
        if !name.contains(['/', '.']) || name.starts_with('/') {
            if SETTINGS_COMMANDS.contains(&name.trim_start_matches('/')) {
                return None;
            }
            t = args.trim();
        }
    }
    (!t.is_empty() && !GREETING.is_match(t)).then_some(t)
}

/// The text of a fallback title: the first user message with a task, else the first one.
pub fn title_source(items: &[ParsedItem]) -> Option<&str> {
    let users: Vec<&str> = items.iter().filter(|i| i.kind == ItemKind::User).filter_map(|i| i.text.as_deref()).collect();
    title_from(&users)
}

/// The first prompt that asks for something, else the first prompt.
pub fn title_from<'a>(users: &[&'a str]) -> Option<&'a str> {
    users.iter().copied().find(|t| request(t).is_some()).or_else(|| users.first().copied())
}

/// Why the default views hide a session, or `None` to show it.
pub fn reason(f: &Facts) -> Option<&'static str> {
    if f.users.first().is_some_and(|u| u.trim_start().starts_with(SUBAGENT_PREFIX)) {
        return Some("subagent");
    }
    let requests: Vec<&str> = f.users.iter().filter_map(|u| request(u)).collect();
    // `codex exec`, `agy -p`, and `claude -p` with one prompt. IDE plugins also start Claude as `sdk-cli`,
    // but their sessions have many prompts.
    if matches!(f.source, Some("exec" | "print")) || (f.source == Some("sdk-cli") && requests.len() <= 1) {
        return Some("one-shot");
    }
    if requests.is_empty() {
        return Some("no-task");
    }
    if requests.iter().all(|r| SMOKE.is_match(r)) {
        return Some("smoke-test");
    }
    let worked = f.tools.iter().any(|t| !PLANNING_TOOLS.contains(t));
    let answered = f
        .replies
        .iter()
        .map(|r| r.trim())
        .any(|r| r.chars().count() > 60 && r != "No response requested.");
    if !worked && !answered {
        return Some("no-reply");
    }
    None
}

/// The user messages of one session, for the copy rule.
pub struct Seq {
    /// Sessions are compared only when the key matches (first agent and cwd).
    pub key: String,
    pub users: Vec<String>,
    /// Whether the rule may hide this session.
    pub candidate: bool,
    /// Whether this session may be the longer side: its own rules do not hide it.
    pub shown: bool,
}

/// Pairs `(a, b)`, grouped by `a`: candidate `a` whose user messages are a strict prefix of the
/// user messages of the shown session `b` with the same key. This is only a cheap filter: the
/// caller confirms a pair with `work_prefix`, because the OpenCode curation compared the whole
/// work, and two unrelated sessions can start with the same prompt.
pub fn copy_pairs(seqs: &[Seq]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for (i, a) in seqs.iter().enumerate() {
        if !a.candidate || a.users.is_empty() {
            continue;
        }
        for (j, b) in seqs.iter().enumerate() {
            if j != i && b.shown && b.key == a.key && b.users.len() > a.users.len() && b.users.starts_with(&a.users) {
                out.push((i, j));
            }
        }
    }
    out
}

/// Whether the work of one session (prompts, replies, tool calls) is a strict prefix of the
/// work of another: a fork or a resumed copy.
pub fn work_prefix<T: PartialEq>(short: &[T], long: &[T]) -> bool {
    long.len() > short.len() && long.starts_with(short)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts<'a>(source: Option<&'a str>, users: &[&'a str], tools: &[&'a str], replies: &[&'a str]) -> Facts<'a> {
        Facts { source, users: users.to_vec(), tools: tools.to_vec(), replies: replies.to_vec() }
    }

    const LONG: &str = "Here is a reply that is clearly longer than sixty characters in total.";

    #[test]
    fn requests_skip_settings_commands_and_greetings() {
        assert_eq!(request("/model opus"), None);
        assert_eq!(request("//help"), None);
        assert_eq!(request("/effort"), None);
        assert_eq!(request("Ahoj!"), None);
        assert_eq!(request("/review PR 12"), Some("PR 12"));
        assert_eq!(request("/caveman"), None);
        assert_eq!(request("/etc/fstab je zle"), Some("/etc/fstab je zle"));
        assert_eq!(request("  fix the build "), Some("fix the build"));
    }

    #[test]
    fn reasons() {
        let sub = "You are a subagent spawned by another session.\nImplement X.";
        assert_eq!(reason(&facts(Some("sdk-ts"), &[sub], &["Bash"], &[LONG])), Some("subagent"));
        assert_eq!(reason(&facts(Some("exec"), &["do it"], &["exec_command"], &[LONG])), Some("one-shot"));
        assert_eq!(reason(&facts(Some("print"), &["review it", "again"], &[], &[LONG])), Some("one-shot"));
        assert_eq!(reason(&facts(Some("sdk-cli"), &["What is the capital?"], &[], &["Bratislava"])), Some("one-shot"));
        // IDE plugin session: sdk-cli with several prompts stays visible.
        assert_eq!(reason(&facts(Some("sdk-cli"), &["fix a", "now b"], &["Edit"], &[LONG])), None);
        assert_eq!(reason(&facts(Some("cli"), &[], &[], &[])), Some("no-task"));
        assert_eq!(reason(&facts(Some("cli"), &["/login", "ahoj"], &[], &["Hi"])), Some("no-task"));
        assert_eq!(reason(&facts(Some("cli"), &["Reply with exactly: PONG"], &[], &["PONG"])), Some("smoke-test"));
        assert_eq!(reason(&facts(Some("cli"), &["What is the capital?"], &[], &["Bratislava"])), Some("no-reply"));
        assert_eq!(reason(&facts(Some("cli"), &["What is the capital?"], &["Skill"], &["Bratislava"])), Some("no-reply"));
        assert_eq!(reason(&facts(Some("cli"), &["list files"], &["Bash"], &["done"])), None);
        assert_eq!(reason(&facts(None, &["explain X"], &[], &[LONG])), None);
    }

    #[test]
    fn title_skips_settings_commands() {
        let it = |kind, text: &str| ParsedItem {
            source_ref: String::new(),
            kind,
            text: Some(text.into()),
            tool: None,
            ts: None,
            starts_turn: kind == ItemKind::User,
        };
        let items = [it(ItemKind::Injected, "<x>"), it(ItemKind::User, "/model sonnet"), it(ItemKind::User, "fix zsh")];
        assert_eq!(title_source(&items), Some("fix zsh"));
        assert_eq!(title_source(&items[..2]), Some("/model sonnet"));
        assert_eq!(title_source(&items[..1]), None);
    }

    #[test]
    fn copy_rule() {
        let s = |key: &str, users: &[&str], candidate: bool, shown: bool| Seq {
            key: key.into(),
            users: users.iter().map(|u| u.to_string()).collect(),
            candidate,
            shown,
        };
        let seqs = [
            s("claude /w", &["a", "b"], true, true),
            s("claude /w", &["a", "b", "c"], true, true),
            s("claude /x", &["a"], true, true),
            s("claude /w", &["a"], false, true),
            s("claude /w", &["a", "b"], true, true),
            s("claude /w", &["a", "b", "c", "d"], true, false),
        ];
        // 0 and 4 are equal to each other and a prefix of 1; 2 has another key; 3 is no
        // candidate; 5 is hidden by its own rules, so it hides nothing.
        assert_eq!(copy_pairs(&seqs), vec![(0, 1), (4, 1)]);
        assert!(work_prefix(&["a", "r1"], &["a", "r1", "b"]));
        assert!(!work_prefix(&["a", "r1"], &["a", "r2", "b"]), "same prompt, different reply");
        assert!(!work_prefix(&["a"], &["a"]));
    }
}
