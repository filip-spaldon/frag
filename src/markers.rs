//! One-line tool call markers (max 120 chars, no newlines).

use serde_json::Value;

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
            .and_then(|o| o.iter().filter(|(key, _)| !frag_privacy::is_credential_key(key)).find_map(|(_, v)| v.as_str().filter(|x| !x.is_empty())))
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

/// `cmd` / `command` string literals found in `exec_command(...)` calls of a JavaScript snippet.
pub fn extract_cmds(js: &str) -> Vec<String> {
    scan(js)
        .0
        .into_iter()
        .filter_map(|a| match a {
            Asked::Command(c, _) => Some(c),
            Asked::Rest(_) => None,
        })
        .collect()
}

/// What a script of Codex asks for, in order.
#[derive(Clone, Debug, PartialEq)]
pub enum Asked {
    Command(String, Folder),
    /// The rest of a command that still runs, by its session id.
    Rest(i64),
}

/// Where a command of a script runs, as far as the script's text tells.
#[derive(Clone, Debug, PartialEq)]
pub enum Folder {
    /// No `workdir`: the folder of the session.
    Session,
    At(String),
    Unknown,
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

/// The index after the closing quote of the string or template literal at `i`. None when it is not
/// closed: then the quote is something else, such as a part of a regular expression.
fn skip_js_string(bytes: &[u8], mut i: usize) -> Option<usize> {
    let quote = bytes[i];
    i += 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return Some(i + 1);
        }
        if bytes[i] == b'\n' && quote != b'`' {
            break;
        }
        i += 1;
    }
    None
}

/// The value of the string literal at `i` and the index after it, when the literal is the whole
/// value of a property: nothing is added to it and nothing is put into it.
fn literal_value(js: &str, i: usize) -> Option<(String, usize)> {
    let bytes = js.as_bytes();
    if !matches!(bytes[i], b'"' | b'\'' | b'`') {
        return None;
    }
    let end = skip_js_string(bytes, i)?;
    let literal = &js[i..end];
    let next = skip_ws_and_comments(bytes, end);
    let whole = bytes.get(next).is_none_or(|b| matches!(b, b',' | b'}'));
    (whole && !(bytes[i] == b'`' && literal.contains("${"))).then(|| (unescape_literal(literal), end))
}

/// Advances past whitespace and JS `//` or `/* */` comments.
fn skip_ws_and_comments(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            break;
        }
    }
    i
}

/// Parses a top-level JS object literal `{ ... }` starting at `i` (where `bytes[i] == b'{'`),
/// extracting either a `cmd`/`command` string literal or a numeric `session_id`.
/// Returns `(extracted, index_after_closing_brace)`.
fn parse_call_object(js: &str, mut i: usize, want_cmd: bool) -> (Option<Asked>, usize) {
    let bytes = js.as_bytes();
    i += 1; // skip '{'
    let (mut command, mut rest) = (None, None);
    let mut folder = Folder::Session;
    let mut depth = 1usize;
    while i < bytes.len() && depth > 0 {
        i = skip_ws_and_comments(bytes, i);
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b'}' {
            i += 1;
            break;
        }
        if bytes[i] == b',' {
            i += 1;
            continue;
        }
        // Read property key at depth == 1.
        let key = if matches!(bytes[i], b'"' | b'\'' | b'`')
            && let Some(end) = skip_js_string(bytes, i)
        {
            let k = unescape_literal(&js[i..end]);
            i = end;
            Some(k)
        } else if is_ident_byte(bytes[i]) {
            let start = i;
            while i < bytes.len() && is_ident_byte(bytes[i]) {
                i += 1;
            }
            Some(js[start..i].to_string())
        } else {
            i += 1;
            None
        };
        i = skip_ws_and_comments(bytes, i);
        if i >= bytes.len() || bytes[i] != b':' {
            continue;
        }
        i = skip_ws_and_comments(bytes, i + 1);
        if i >= bytes.len() {
            break;
        }
        if want_cmd && matches!(key.as_deref(), Some("cmd" | "command"))
            && let Some((cmd, end)) = literal_value(js, i)
        {
            if !cmd.trim().is_empty() && command.is_none() {
                command = Some(cmd.trim().to_string());
            }
            i = end;
            continue;
        }
        if want_cmd && key.as_deref() == Some("workdir") {
            match literal_value(js, i) {
                Some((dir, end)) => {
                    folder = Folder::At(dir);
                    i = end;
                    continue;
                }
                None => folder = Folder::Unknown,
            }
        }
        if !want_cmd && key.as_deref() == Some("session_id") && bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if (i == bytes.len() || !is_ident_byte(bytes[i]) && bytes[i] != b'.')
                && let Ok(n) = js[start..i].parse::<i64>()
                && rest.is_none()
            {
                rest = Some(Asked::Rest(n));
            }
            continue;
        }
        // Skip arbitrary JS value expression up to next `,` or `}` at depth 1.
        while i < bytes.len() {
            match bytes[i] {
                b'"' | b'\'' | b'`' => i = skip_js_string(bytes, i).unwrap_or(i + 1),
                b'/' if i + 1 < bytes.len() && (bytes[i + 1] == b'/' || bytes[i + 1] == b'*') => {
                    i = skip_ws_and_comments(bytes, i);
                }
                b'{' | b'[' | b'(' => {
                    depth += 1;
                    i += 1;
                }
                b'}' | b']' | b')' => {
                    if depth == 1 && bytes[i] == b'}' {
                        return (command.map(|c| Asked::Command(c, folder)).or(rest), i + 1);
                    }
                    depth = depth.saturating_sub(1).max(1);
                    i += 1;
                }
                b',' if depth == 1 => {
                    i += 1;
                    break;
                }
                _ => i += 1,
            }
        }
    }
    (command.map(|c| Asked::Command(c, folder)).or(rest), i)
}

/// What the script asks for. Empty when it runs a command that its text does not give: then no
/// printed result can be told apart from another.
pub fn asked(js: &str) -> Vec<Asked> {
    match scan(js) {
        (found, true) => found,
        (_, false) => Vec::new(),
    }
}

/// The calls that can be read, and whether these are all the calls of `exec_command`.
fn scan(js: &str) -> (Vec<Asked>, bool) {
    let bytes = js.as_bytes();
    let mut out = Vec::new();
    let mut complete = true;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' | b'`' => i = skip_js_string(bytes, i).unwrap_or(i + 1),
            b'/' if i + 1 < bytes.len() && (bytes[i + 1] == b'/' || bytes[i + 1] == b'*') => {
                i = skip_ws_and_comments(bytes, i);
            }
            b if is_ident_byte(b) => {
                let start = i;
                while i < bytes.len() && is_ident_byte(bytes[i]) {
                    i += 1;
                }
                let ident = &js[start..i];
                if ident == "exec_command" || ident == "write_stdin" {
                    let mut found = None;
                    let after_ident = skip_ws_and_comments(bytes, i);
                    if after_ident < bytes.len() && bytes[after_ident] == b'(' {
                        let after_paren = skip_ws_and_comments(bytes, after_ident + 1);
                        if after_paren < bytes.len() && bytes[after_paren] == b'{' {
                            (found, i) = parse_call_object(js, after_paren, ident == "exec_command");
                        }
                    }
                    complete &= found.is_some() || ident == "write_stdin";
                    out.extend(found);
                }
            }
            _ => i += 1,
        }
    }
    (out, complete)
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

/// `input`: the call's arguments, a string for a custom tool.
pub fn copilot_marker(name: &str, input: &Value) -> String {
    if let Some(text) = input.as_str() {
        return codex_marker(name, text);
    }
    let arg = ["command", "path", "pattern", "query", "url", "description"].iter().find_map(|key| s(input, key))
        .or_else(|| input.as_object()?.iter().filter(|(key, _)| !frag_privacy::is_credential_key(key))
            .find_map(|(_, v)| v.as_str().filter(|v| !v.is_empty())));
    match arg {
        Some(arg) => finish(&format!("{name} {}", first_line(arg))),
        None => finish(name),
    }
}

/// `input` is the raw call input: JSON text for function calls, plain text for custom tools.
pub fn codex_marker(name: &str, input: &str) -> String {
    match name {
        "exec" => {
            let cmds = extract_cmds(input);
            if !cmds.is_empty() {
                finish(&format!("exec {}", cmds.iter().map(|c| first_line(c)).collect::<Vec<_>>().join("; ")))
            } else if input.contains("tools.apply_patch") {
                let files = patch_files(&input.replace("\\n", "\n"));
                if files.is_empty() {
                    finish(&format!("exec {}", input.trim().chars().take(80).collect::<String>()))
                } else {
                    finish(&format!("exec apply_patch {}", files.join(" ")))
                }
            } else {
                finish(&format!("exec {}", input.trim().chars().take(80).collect::<String>()))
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
        // Without its key nobody could tell that this is a secret.
        assert_eq!(claude_marker("mcp__vault__login", &json!({"password":"hunter2","user":"ann"})), "mcp__vault__login ann");
        assert_eq!(claude_marker("mcp__vault__login", &json!({"password":"hunter2"})), "mcp__vault__login");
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
        let one = Asked::Command("make one".into(), Folder::At("/w".into()));
        assert_eq!(asked(js), [one, Asked::Rest(4711), Asked::Command("make two".into(), Folder::Session)]);
    }

    #[test]
    fn asked_ignores_cmd_inside_apply_patch_strings() {
        let js = r#"const patch = "*** Begin Patch\n*** Update File: src/a.rs\n@@\n+const x = { command: \"fake\", cmd: 'also fake' };\n+await tools.exec_command({cmd: \"nested\"});\n*** End Patch\n";
await tools.apply_patch(patch);
const r = await tools.exec_command({workdir: "/p/app", cmd: "cargo test --offline"});
text(JSON.stringify(r));"#;
        assert_eq!(asked(js), [Asked::Command("cargo test --offline".into(), Folder::At("/p/app".into()))]);
        assert_eq!(extract_cmds(js), vec!["cargo test --offline".to_string()]);
    }

    #[test]
    fn only_whole_literals_are_commands() {
        for js in [
            "tools.exec_command({cmd: \"cargo test -p \" + p})",
            "tools.exec_command({cmd: `cargo test -p ${p}`})",
            "tools.exec_command({cmd: c})",
            "jobs.map(j => tools.exec_command(j))",
            "tools.exec_command({cmd: \"a\"}); tools.exec_command(j)",
        ] {
            assert_eq!(asked(js), [], "{js}");
        }
        // A quote in a regex literal opens no string that hides the rest.
        let js = "const c = s.replace(/'/g,''); await tools.exec_command({cmd: \"make one\"});";
        assert_eq!(extract_cmds(js), ["make one"]);
        let js = "const c = s.replace(/\"/g,'');\nawait tools.exec_command({cmd: 'make two'});";
        assert_eq!(extract_cmds(js), ["make two"]);
    }

    #[test]
    fn no_input_makes_the_scanner_panic() {
        for js in ["tools.exec_command({cmd: \"", "{cmd: \"echo é", "tools.exec_command({cmd: \"echo é", "exec_command({\"é", "exec_command({cmd: '\\"] {
            asked(js);
            codex_marker("exec", js);
        }
        let parts = ["exec_command", "write_stdin", "tools.", "(", ")", "{", "}", "[", "]", "cmd", "command", "workdir", "session_id",
            ":", ",", " ", "\n", "\"", "'", "`", "\\", "/", "*", "${", "é", "🎉", "7", "a", "+"];
        let mut seed = 0x2545f4914f6cdd1d_u64;
        let mut next = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for _ in 0..20_000 {
            let mut js = String::from(if next(2) == 0 { "exec_command({cmd:" } else { "" });
            for _ in 0..next(24) {
                js.push_str(parts[next(parts.len())]);
            }
            asked(&js);
            codex_marker("exec", &js);
        }
    }

    #[test]
    fn codex_exec_apply_patch_marker_lists_files() {
        let js = "const patch = \"*** Begin Patch\\n*** Update File: src/lease.rs\\n@@\\n-a\\n+b\\n*** Add File: src/new.rs\\n*** End Patch\\n\";\ntext(await tools.apply_patch(patch));\n";
        assert_eq!(codex_marker("exec", js), "exec apply_patch src/lease.rs src/new.rs");
    }
}
