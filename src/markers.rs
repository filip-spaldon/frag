//! One-line tool call markers (max 120 chars, no newlines).

use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;

const MAX: usize = 120;

pub fn finish(s: &str) -> String {
    let flat: String = s.chars().map(|c| if c == '\n' || c == '\r' || c == '\t' { ' ' } else { c }).collect();
    let flat = flat.trim();
    if flat.chars().count() > MAX {
        let mut t: String = flat.chars().take(MAX - 1).collect();
        t.push('…');
        t
    } else {
        flat.to_string()
    }
}

fn s<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input.get(key).and_then(Value::as_str).filter(|v| !v.is_empty())
}

fn first_line(t: &str) -> &str {
    t.lines().next().unwrap_or("")
}

pub fn claude_marker(name: &str, input: &Value) -> String {
    let arg = match name {
        "Bash" => s(input, "command").map(first_line).map(str::to_string),
        "Read" | "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => s(input, "file_path")
            .or_else(|| s(input, "notebook_path"))
            .or_else(|| s(input, "path"))
            .map(str::to_string),
        "Grep" => s(input, "pattern").map(|p| match s(input, "path") {
            Some(path) => format!("{p} {path}"),
            None => p.to_string(),
        }),
        "Glob" => s(input, "pattern").map(str::to_string),
        "WebFetch" => s(input, "url").map(str::to_string),
        "WebSearch" => s(input, "query").map(str::to_string),
        "Agent" | "Task" => s(input, "description").or_else(|| s(input, "subagent_type")).map(str::to_string),
        "Skill" => s(input, "skill").map(str::to_string),
        "TodoWrite" => None,
        n if n.starts_with("mcp__") => input
            .as_object()
            .and_then(|o| o.values().find_map(|v| v.as_str().filter(|x| !x.is_empty())))
            .map(first_line)
            .map(str::to_string),
        _ => {
            let compact = if input.is_null() || input.as_object().is_some_and(|o| o.is_empty()) {
                String::new()
            } else {
                input.to_string()
            };
            Some(compact)
        }
    };
    match arg {
        Some(a) if !a.is_empty() => finish(&format!("{name} {a}")),
        _ => finish(name),
    }
}

fn literal_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"["']?\b(?:cmd|command)["']?\s*:\s*("(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*'|`(?:[^`\\]|\\.)*`)"#).unwrap()
    })
}

fn unescape_literal(lit: &str) -> String {
    let quote = lit.chars().next().unwrap_or('"');
    let inner = &lit[1..lit.len() - 1];
    if quote == '"'
        && let Ok(v) = serde_json::from_str::<String>(lit)
    {
        return v;
    }
    let mut out = String::new();
    let mut it = inner.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(o) => out.push(o),
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// `cmd` / `command` string literals found in a JavaScript snippet.
pub fn extract_cmds(js: &str) -> Vec<String> {
    literal_re()
        .captures_iter(js)
        .map(|c| unescape_literal(&c[1]))
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty())
        .collect()
}

/// What a script of Codex asks for, in order.
#[derive(Clone, Debug, PartialEq)]
pub enum Asked {
    Command(String),
    /// The rest of a command that still runs, by its session id.
    Rest(i64),
}

pub fn asked(js: &str) -> Vec<Asked> {
    static REST: OnceLock<Regex> = OnceLock::new();
    let rest = REST.get_or_init(|| Regex::new(r#"\bwrite_stdin\s*\(\s*\{[^}]*?\bsession_id["']?\s*:\s*(\d+)"#).unwrap());
    let mut all: Vec<(usize, Asked)> = literal_re()
        .captures_iter(js)
        .map(|c| (c.get(0).unwrap().start(), Asked::Command(unescape_literal(&c[1]).trim().to_string())))
        .chain(rest.captures_iter(js).filter_map(|c| Some((c.get(0).unwrap().start(), Asked::Rest(c[1].parse().ok()?)))))
        .collect();
    all.sort_by_key(|(at, _)| *at);
    all.into_iter().map(|(_, asked)| asked).collect()
}

/// Whether a command failed. A search without a match also ends with 1, and says nothing.
pub fn failed(code: i64, printed: &str) -> bool {
    code != 0 && !(code == 1 && printed.trim().is_empty())
}

pub fn patch_files(patch: &str) -> Vec<String> {
    patch
        .lines()
        .filter_map(|l| {
            let l = l.trim_start();
            ["*** Update File:", "*** Add File:", "*** Delete File:"]
                .iter()
                .find_map(|p| l.strip_prefix(p))
                .map(|f| f.trim().to_string())
        })
        .collect()
}

fn command_of(args: &Value) -> Option<String> {
    for key in ["cmd", "command"] {
        match args.get(key) {
            Some(Value::String(c)) if !c.is_empty() => return Some(c.clone()),
            Some(Value::Array(a)) => {
                let parts: Vec<&str> = a.iter().filter_map(Value::as_str).collect();
                if parts.is_empty() {
                    continue;
                }
                // ["bash","-lc","ls -la"] -> the script itself
                if parts.len() >= 3 && matches!(parts[0], "bash" | "sh" | "zsh" | "/bin/bash" | "/usr/bin/bash" | "/bin/sh") && parts[1].starts_with('-') {
                    return Some(parts[2..].join(" "));
                }
                return Some(parts.join(" "));
            }
            _ => {}
        }
    }
    None
}

/// `input` is the raw call input: JSON text for function calls, plain text for custom tools.
pub fn codex_marker(name: &str, input: &str) -> String {
    match name {
        "exec" => {
            let cmds = extract_cmds(input);
            if cmds.is_empty() {
                finish(&format!("exec {}", input.trim().chars().take(80).collect::<String>()))
            } else {
                finish(&format!("exec {}", cmds.iter().map(|c| first_line(c)).collect::<Vec<_>>().join("; ")))
            }
        }
        "apply_patch" => {
            let files = patch_files(input);
            if files.is_empty() { "apply_patch".into() } else { finish(&format!("apply_patch {}", files.join(" "))) }
        }
        "update_plan" => "update_plan".into(),
        "shell" | "exec_command" | "local_shell" | "shell_command" => {
            let args: Value = serde_json::from_str(input).unwrap_or(Value::Null);
            match command_of(&args) {
                Some(c) => finish(&format!("shell {}", first_line(&c))),
                None => finish(&format!("shell {}", input.trim())),
            }
        }
        _ => {
            let args = input.split_whitespace().collect::<Vec<_>>().join(" ");
            if args.is_empty() { finish(name) } else { finish(&format!("{name} {args}")) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn claude_markers() {
        assert_eq!(claude_marker("Bash", &json!({"command":"ls -la\necho hi"})), "Bash ls -la");
        assert_eq!(claude_marker("Read", &json!({"file_path":"/a/b.rs"})), "Read /a/b.rs");
        assert_eq!(claude_marker("Edit", &json!({"file_path":"/a/b.rs","old_string":"x"})), "Edit /a/b.rs");
        assert_eq!(claude_marker("Grep", &json!({"pattern":"foo","path":"src"})), "Grep foo src");
        assert_eq!(claude_marker("Glob", &json!({"pattern":"**/*.rs"})), "Glob **/*.rs");
        assert_eq!(claude_marker("Agent", &json!({"description":"find it","prompt":"x"})), "Agent find it");
        assert_eq!(claude_marker("Skill", &json!({"skill":"omarchy"})), "Skill omarchy");
        assert_eq!(claude_marker("TodoWrite", &json!({"todos":[]})), "TodoWrite");
        assert_eq!(claude_marker("mcp__srv__tool", &json!({"n":1,"q":"hello"})), "mcp__srv__tool hello");
        assert_eq!(claude_marker("Weird", &json!({"a":1})), "Weird {\"a\":1}");
        assert!(claude_marker("Bash", &json!({"command":"x".repeat(500)})).chars().count() <= 120);
    }

    #[test]
    fn codex_exec_markers() {
        let js = r#"const r = await tools.exec_command({cmd:"pwd; rg -n 'a b' x","max_output_tokens":2000});text(r);
const r2 = await tools.exec_command({cmd:'echo \'hi\'', yield_time_ms: 5});"#;
        assert_eq!(codex_marker("exec", js), "exec pwd; rg -n 'a b' x; echo 'hi'");
        let esc = r#"tools.exec_command({cmd:"printf \"%s\\n\" x"})"#;
        assert_eq!(extract_cmds(esc), vec!["printf \"%s\\n\" x".to_string()]);
        assert_eq!(codex_marker("exec", "text(1+1)"), "exec text(1+1)");
    }

    #[test]
    fn codex_other_markers() {
        let p = "*** Begin Patch\n*** Update File: src/a.rs\n@@\n*** Add File: b.txt\n*** Delete File: c\n*** End Patch";
        assert_eq!(codex_marker("apply_patch", p), "apply_patch src/a.rs b.txt c");
        assert_eq!(codex_marker("shell", r#"{"command":["bash","-lc","ls -la"]}"#), "shell ls -la");
        assert_eq!(codex_marker("exec_command", r#"{"cmd":"git status"}"#), "shell git status");
        assert_eq!(codex_marker("update_plan", "{}"), "update_plan");
        assert_eq!(codex_marker("sleep", "{\"s\": 1}"), "sleep {\"s\": 1}");
    }

    #[test]
    fn scripts_ask_for_commands_and_for_their_rest() {
        let js = r#"const a = await tools.exec_command({cmd: "make one", workdir: "/w"});
const b = await tools.write_stdin({session_id: 4711, chars: ""});
const c = await tools.exec_command({"cmd": 'make two'});
const d = await tools.write_stdin({chars: "", session_id: c.session_id});"#;
        assert_eq!(asked(js), [Asked::Command("make one".into()), Asked::Rest(4711), Asked::Command("make two".into())]);
    }
}
