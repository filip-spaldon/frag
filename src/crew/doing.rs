//! What an agent does right now, in a few words, from the events frag has anyway. No model is asked.

use super::db::{Event, Kind};

/// After this long without a tool the agent is thinking.
const THINKS_AFTER: i64 = 3_000;

pub struct Doing {
    pub words: String,
    /// When the tool began that still runs.
    pub since: Option<i64>,
    /// The last thing it said on the way.
    pub said: Option<String>,
}

/// `events`: those of one role's job, or of the Coordinator itself, oldest first.
pub fn doing<'a>(events: impl DoubleEndedIterator<Item = &'a Event> + Clone, cwd: &str, now: i64) -> Doing {
    let said = events.clone().rev().find(|event| event.kind == Kind::Said).map(|event| event.text.split_whitespace().collect::<Vec<_>>().join(" "));
    let tool = events.clone().rev().find(|event| event.kind == Kind::Tool && !event.payload["name"].as_str().is_some_and(|name| name.starts_with("mcp__frag-crew__")));
    let Some(tool) = tool else { return Doing { words: "thinks".into(), since: None, said } };
    let end = events.rev().find(|event| event.kind == Kind::ToolEnd && event.payload["id"] == tool.payload["id"] && event.id > tool.id);
    if end.is_some_and(|end| now - end.at > THINKS_AFTER) { return Doing { words: "thinks".into(), since: None, said }; }
    Doing { words: words(tool.payload["name"].as_str().unwrap_or_default(), &tool.text, cwd), since: end.is_none().then_some(tool.at), said }
}

/// The agents name their tools differently.
fn words(name: &str, about: &str, cwd: &str) -> String {
    let about = about.split_whitespace().collect::<Vec<_>>().join(" ");
    let about = if about == name { "" } else { about.as_str() };
    let short = |path: &str| path.strip_prefix(cwd).and_then(|rest| rest.strip_prefix('/')).unwrap_or(path).to_owned();
    let with = |verb: &str, what: String, alone: &str| if what.is_empty() { alone.to_owned() } else { format!("{verb} {what}") };
    if let Some((server, tool)) = name.strip_prefix("mcp__").and_then(|name| name.split_once("__")) { return format!("uses {server} · {tool}"); }
    match name {
        "Bash" | "commandExecution" | "execute" | "shell" => with("runs", command(about).to_owned(), "runs a command"),
        "Write" | "Edit" | "MultiEdit" | "NotebookEdit" | "fileChange" | "edit" | "delete" | "move" => with("edits", short(about), "edits files"),
        "Read" | "read" => with("reads", short(about), "reads files"),
        "Glob" | "Grep" | "search" => "searches the files".into(),
        "WebFetch" | "WebSearch" | "webSearch" | "fetch" => "looks on the web".into(),
        "Task" | "Agent" | "collabAgentToolCall" => "works with a subagent".into(),
        "Skill" => with("loads the skill", about.split(' ').next().unwrap_or_default().into(), "loads a skill"),
        "TodoWrite" | "TaskCreate" | "TaskUpdate" | "TaskList" | "TaskGet" => "plans its work".into(),
        "TaskStop" => "stops a background task".into(),
        "think" => "thinks".into(),
        _ => with("uses", if about.is_empty() { name.to_owned() } else { about.to_owned() }, "works"),
    }
}

/// Without the shell Codex puts around a command.
pub(super) fn command(line: &str) -> &str {
    let Some((shell, rest)) = line.split_once(" -lc ") else { return line };
    if shell.contains(' ') || !shell.ends_with("sh") { return line; }
    let rest = rest.trim();
    ['\'', '"'].iter().find_map(|quote| rest.strip_prefix(*quote)?.strip_suffix(*quote)).unwrap_or(rest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event(id: i64, at: i64, kind: Kind, text: &str, tool: &str, name: &str) -> Event {
        Event { id, at, kind, role: Some("executor".into()), job: Some(1), parent: None, text: text.into(), payload: json!({"id": tool, "name": name}) }
    }

    #[test]
    fn it_names_the_tool_that_runs_and_then_thinks() {
        let mut events = vec![event(1, 0, Kind::Said, "I start with\n the server.", "", "")];
        let now = |events: &[Event], at| { let doing = doing(events.iter(), "/app", at); (doing.words, doing.since, doing.said) };
        let said = Some("I start with the server.".to_owned());
        assert_eq!(now(&events, 10), ("thinks".into(), None, said.clone()));
        events.push(event(2, 20, Kind::Tool, "/app/public/app.js", "a", "Edit"));
        assert_eq!(now(&events, 90_000), ("edits public/app.js".into(), Some(20), said.clone()));
        events.push(event(3, 100, Kind::ToolEnd, "", "a", ""));
        assert_eq!(now(&events, 200), ("edits public/app.js".into(), None, said.clone()));
        assert_eq!(now(&events, 9_000), ("thinks".into(), None, said));
    }

    #[test]
    fn every_agent_names_its_tools_its_own_way() {
        for (name, about, expected) in [("Bash", "node --test", "runs node --test"), ("commandExecution", "/usr/bin/zsh -lc 'node  --test'", "runs node --test"),
            ("fileChange", "fileChange", "edits files"), ("Read", "/etc/hosts", "reads /etc/hosts"), ("Skill", "frontend-design now", "loads the skill frontend-design"),
            ("mcp__frag__history_search", "", "uses frag · history_search"), ("execute", "echo a -lc b", "runs echo a -lc b"), ("odd", "", "uses odd"),
            ("TaskUpdate", "TaskUpdate", "plans its work")] {
            assert_eq!(words(name, about, "/app"), expected);
        }
    }
}
