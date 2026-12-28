//! Codex adapter: reads `~/.codex/sessions/**/rollout-*.jsonl` (SPEC §8.2).

use super::{Adapter, read_lines_from};
use crate::curation;
use crate::markers;
use crate::model::{AgentKind, ItemKind, ParseOutput, ParsedItem, ToolCall, ToolOutput, parse_ts};
use crate::noise::{self, Class};
use anyhow::Result;
use serde_json::Value;
use std::collections::HashMap;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::crew::{def::{Access, Mode}, driver::RoleStart};
use anyhow::ensure;
use serde_json::json;
use std::process::Command;

pub(crate) fn role_command(command: &mut Command, role: &RoleStart<'_>) -> Result<()> {
    for value in [&role.def.model, &role.def.effort] {
        ensure!(value.is_empty() || super::valid_model(value), "invalid Codex model or effort");
    }
    command.arg("app-server");
    if !role.def.subagents {
        command.args(["-c", "agents.enabled=false"]);
    }
    Ok(())
}

/// What runs without a request in every folder: the user's allow rules and approved MCP tools.
pub(super) fn own_allow_rules(root: &Path) -> Vec<String> {
    let mut out = allow_rules(root);
    let file = root.join("config.toml");
    match std::fs::read_to_string(&file).map(|text| toml::from_str::<Value>(&text)) {
        Ok(Ok(config)) => out.extend(approved_tools(&config)),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        _ => out.push(unknown(&file)),
    }
    out
}

/// The same for one folder, with the `config` Codex has there. `project`: the folder, if the user trusts it.
pub(crate) fn unasked(root: &Path, project: Option<&Path>, config: &Value) -> Vec<String> {
    let mut out = allow_rules(root);
    if let Some(cwd) = project {
        let top = crate::memory::find_git_root(cwd).map_or_else(|| cwd.to_owned(), |(top, _)| top);
        let folders: Vec<_> = cwd.ancestors().take_while(|folder| folder.starts_with(&top)).map(|folder| folder.join(".codex")).collect();
        out.extend(folders.iter().rev().filter(|folder| *folder != root).flat_map(|folder| allow_rules(folder)));
    }
    out.extend(approved_tools(config));
    out
}

/// A source that is there and cannot be read may allow anything.
fn unknown(path: &Path) -> String { format!("unreadable, so unknown: {}", path.display()) }

/// The MCP tools that Codex calls without a request, but not frag's own that only read.
fn approved_tools(config: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for (server, entry) in config["mcp_servers"].as_object().into_iter().flatten().filter(|(_, entry)| entry["enabled"] != false) {
        if entry["default_tools_approval_mode"] == "approve" { out.push(format!("mcp({server}/*)")); }
        for (tool, settings) in entry["tools"].as_object().into_iter().flatten() {
            let reads = server == "frag" && crate::setup::READ_TOOLS.contains(&tool.as_str());
            if settings["approval_mode"] == "approve" && !reads { out.push(format!("mcp({server}/{tool})")); }
        }
    }
    out.sort();
    out
}

/// The allow rules in `rules/*.rules`. What they match runs without a request and outside the sandbox.
fn allow_rules(root: &Path) -> Vec<String> {
    let folder = root.join("rules");
    let entries = std::fs::read_dir(&folder).and_then(|entries| entries.map(|entry| Ok(entry?.path())).collect::<std::io::Result<Vec<_>>>());
    let mut files = match entries {
        Ok(files) => files,
        Err(error) if error.kind() == ErrorKind::NotFound => return Vec::new(),
        Err(_) => return vec![unknown(&folder)],
    };
    files.retain(|path| path.extension().is_some_and(|e| e == "rules"));
    files.sort();
    let mut out = Vec::new();
    for file in files {
        let Ok(text) = std::fs::read_to_string(&file) else {
            out.push(unknown(&file));
            continue;
        };
        let Some(tokens) = rule_tokens(&text) else {
            out.push(unknown(&file));
            continue;
        };
        let (calls, complete) = rule_calls(&tokens);
        for call in calls {
            if call.iter().any(|argument| !matches!(argument, [Token::Word(_), Token::Sign('='), _, ..])) {
                out.push(super::unreadable_rule(&file));
                continue;
            }
            let argument = |name: &str| call.iter().find_map(|argument| match argument {
                [Token::Word(word), Token::Sign('='), value @ ..] if word == name => Some(value),
                _ => None,
            });
            let decisions = call.iter().filter(|argument| matches!(argument, [Token::Word(word), ..] if word == "decision")).count();
            if decisions > 1 {
                out.push(super::unreadable_rule(&file));
                continue;
            }
            // Without a decision a rule allows.
            if let Some([Token::Text(decision)]) = argument("decision") && decision != "allow" { continue; }
            match argument("pattern").and_then(rule_commands) {
                Some(commands) => out.extend(commands.iter().map(|command| format!("command({command})"))),
                None => out.push(super::unreadable_rule(&file)),
            }
        }
        if !complete { out.push(unknown(&file)); }
    }
    out
}

/// The rule files are Starlark: strings, names and signs, with comments after `#`.
#[derive(PartialEq)]
enum Token { Text(String), Word(String), Sign(char) }

fn rule_tokens(mut rest: &str) -> Option<Vec<Token>> {
    let mut out = Vec::new();
    while let Some(first) = rest.chars().next() {
        match first {
            '#' => rest = rest.find('\n').map_or("", |end| &rest[end..]),
            '"' | '\'' => {
                let long = first.to_string().repeat(3);
                let quote = if rest.starts_with(&long) { long } else { first.to_string() };
                rest = &rest[quote.len()..];
                let mut text = String::new();
                while !rest.is_empty() && !rest.starts_with(&quote) {
                    let mut chars = rest.chars();
                    let ch = chars.next()?;
                    let next = if ch == '\\' { chars.next()? } else { ch };
                    text.push(next);
                    rest = chars.as_str();
                }
                rest = rest.strip_prefix(&quote)?;
                out.push(Token::Text(text));
            }
            c if c.is_alphanumeric() || c == '_' => {
                let end = rest.find(|c: char| !c.is_alphanumeric() && c != '_').unwrap_or(rest.len());
                out.push(Token::Word(rest[..end].into()));
                rest = &rest[end..];
            }
            c => {
                if !c.is_whitespace() { out.push(Token::Sign(c)); }
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    Some(out)
}

/// Top-level `prefix_rule(…)` calls with stack-checked brackets. `false` when anything else appears.
fn rule_calls(tokens: &[Token]) -> (Vec<Vec<&[Token]>>, bool) {
    let (mut calls, mut i, mut complete) = (Vec::new(), 0, true);
    while i < tokens.len() {
        if !matches!(&tokens[i], Token::Word(word) if word == "prefix_rule")
            || tokens.get(i + 1) != Some(&Token::Sign('('))
        {
            complete = false;
            break;
        }
        let (mut arguments, mut stack, mut start) = (Vec::new(), vec![')'], i + 2);
        let mut j = i + 2;
        let mut closed = false;
        while j < tokens.len() {
            match &tokens[j] {
                Token::Sign('(') => stack.push(')'),
                Token::Sign('[') => stack.push(']'),
                Token::Sign('{') => stack.push('}'),
                Token::Sign(c @ (')' | ']' | '}')) => {
                    if stack.pop() != Some(*c) {
                        complete = false;
                        break;
                    }
                    if stack.is_empty() {
                        if start < j { arguments.push(&tokens[start..j]); }
                        closed = true;
                        j += 1;
                        break;
                    }
                }
                Token::Sign(',') if stack.len() == 1 => {
                    arguments.push(&tokens[start..j]);
                    start = j + 1;
                }
                _ => {}
            }
            j += 1;
        }
        if !closed {
            complete = false;
            break;
        }
        calls.push(arguments);
        i = j;
    }
    (calls, complete)
}

/// The commands of a pattern: a list of words, or of lists of words to choose from.
fn rule_commands(pattern: &[Token]) -> Option<Vec<String>> {
    let [Token::Sign('['), words @ .., Token::Sign(']')] = pattern else { return None };
    let mut commands = vec![String::new()];
    let mut choice: Option<Vec<&str>> = None;
    for token in words {
        let found = match token {
            Token::Sign('[') if choice.is_none() => { choice = Some(Vec::new()); continue }
            Token::Sign(']') => choice.take()?,
            Token::Sign(',') => continue,
            Token::Text(word) => match &mut choice {
                Some(choice) => { choice.push(word); continue }
                None => vec![word.as_str()],
            },
            _ => return None,
        };
        commands = commands.iter().flat_map(|command| found.iter().map(move |word| {
            let plain = !word.is_empty() && word.chars().all(|c| c.is_alphanumeric() || "_-./:=+,@%".contains(c));
            let word = if plain { word.to_string() } else { format!("'{}'", word.replace('\'', r"'\''")) };
            if command.is_empty() { word } else { format!("{command} {word}") }
        })).collect();
        if commands.len() > 64 { return None; }
    }
    (!words.is_empty() && !commands.is_empty()).then_some(commands)
}

fn role_sandbox(mode: Mode, access: Access) -> &'static str {
    match mode {
        _ if access == Access::Read => "read-only",
        Mode::Plan => "read-only",
        Mode::Ask | Mode::Edits | Mode::Auto => "workspace-write",
        Mode::Bypass => "danger-full-access",
    }
}

fn approvals(mode: Mode, access: Access) -> (&'static str, &'static str) {
    if mode == Mode::Auto && access != Access::Read { ("on-request", "auto_review") } else { ("untrusted", "user") }
}

/// The limits of a role when its thread starts. With
/// `never` nothing reaches frag, so only a role without limits gets it: not `tests` in Bypass.
pub(crate) fn role_mode(mode: Mode, access: Access) -> Value {
    let sandbox = role_sandbox(mode, access);
    let (policy, reviewer) = approvals(mode, access);
    let never = mode == Mode::Bypass && access == Access::Write;
    let config = if sandbox == "danger-full-access" { json!({}) } else { json!({"sandbox_workspace_write.network_access":false}) };
    json!({"sandbox":sandbox,"approvalPolicy":if never { "never" } else { policy },"approvalsReviewer":reviewer,"config":config})
}

/// The same limits for the next turns of a running thread. Its MCP servers keep their settings, and
/// `never` would refuse their tools, so here Codex asks also in Bypass, where frag allows all.
/// `writable`: more folders where the sandbox of a role that writes lets it write.
pub(crate) fn turn_mode(mode: Mode, access: Access, writable: &[PathBuf]) -> Value {
    let sandbox = match role_sandbox(mode, access) {
        "read-only" => json!({"type":"readOnly","networkAccess":false}),
        "workspace-write" if !writable.is_empty() => json!({"type":"workspaceWrite","networkAccess":false,"writableRoots":writable}),
        "workspace-write" => json!({"type":"workspaceWrite","networkAccess":false}),
        _ => json!({"type":"dangerFullAccess"}),
    };
    let (policy, reviewer) = approvals(mode, access);
    json!({"sandboxPolicy":sandbox,"approvalPolicy":policy,"approvalsReviewer":reviewer})
}

pub struct CodexAdapter {
    root: PathBuf,
}

impl CodexAdapter {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }
}

/// Top-level record types that are known and carry nothing frag uses.
const IGNORED_TYPES: &[&str] = &["token_usage_record", "world_state", "compacted", "retained_context", "realtime_item"];
/// `response_item` payload types that produce no item.
const SKIPPED_PAYLOADS: &[&str] = &["reasoning", "compaction", "additional_tools", "configuration_update"];

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            walk(&p, out);
        } else if ft.is_file() {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with("rollout-") && name.ends_with(".jsonl") {
                out.push(p);
            }
        }
    }
}

/// Text of a tool output value: string, `{output|text|content}` object, or list of blocks.
pub fn output_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(output_text).filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n"),
        Value::Object(o) => {
            if o.get("type").and_then(Value::as_str) == Some("input_image") {
                return "[image]".into();
            }
            for k in ["text", "output", "content"] {
                if let Some(x) = o.get(k) {
                    let t = output_text(x);
                    if !t.is_empty() {
                        return t;
                    }
                }
            }
            v.to_string()
        }
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// What Codex's `exec` and `wait` gave back: it runs its commands from a script.
#[derive(Debug)]
pub struct Script {
    /// The script ended with an error.
    pub threw: bool,
    /// The script goes on under this id, and `wait` asks for the rest.
    pub cell: Option<String>,
    /// The results of commands it printed. Many scripts print only the text of a result: then no
    /// code is known.
    pub results: Vec<Printed>,
}

#[derive(Debug)]
pub struct Printed {
    pub code: Option<i64>,
    /// The command goes on under this id, and `write_stdin` asks for the rest.
    pub session: Option<i64>,
    pub output: String,
}

impl Script {
    pub fn failed(&self) -> bool {
        self.threw || self.results.iter().any(|r| r.code.is_some_and(|code| markers::failed(code, &r.output)))
    }
}

/// Reads the output of `exec` or `wait`, as `output_text` joins it; `None` for another tool. A
/// result is a JSON object at the start of a line. Other text is never searched for a code: printed
/// files and logs speak of codes too.
pub fn script(output: &str) -> Option<Script> {
    let (state, printed) = output.split_once('\n').unwrap_or((output, ""));
    let threw = state.starts_with("Script failed");
    let cell = state.strip_prefix("Script running with cell ID ").map(|id| id.trim().to_string());
    if !threw && cell.is_none() && !state.starts_with("Script completed") {
        return None;
    }
    let mut results = Vec::new();
    let mut rest = printed;
    while !rest.is_empty() {
        if rest.starts_with('{') {
            let mut values = serde_json::Deserializer::from_str(rest).into_iter::<Value>();
            if let Some(Ok(value)) = values.next() {
                results.extend(command_result(&value));
                // Past the whole object: it may have more lines.
                rest = &rest[values.byte_offset()..];
            }
        }
        rest = rest.split_once('\n').map_or("", |(_, next)| next);
    }
    Some(Script { threw, cell, results })
}

fn command_result(v: &Value) -> Option<Printed> {
    v.get("chunk_id")?;
    let (code, session) = (v["exit_code"].as_i64(), v["session_id"].as_i64());
    (code.is_some() || session.is_some()).then(|| Printed { code, session, output: v["output"].as_str().unwrap_or_default().into() })
}

fn tool_item(sref: String, ts: Option<i64>, name: &str, call_id: &str, input: String) -> ParsedItem {
    let tool = ToolCall {
        call_id: call_id.to_string(),
        name: name.to_string(),
        marker: markers::codex_marker(name, &input),
        input,
        output: None,
        is_error: None,
    };
    ParsedItem { source_ref: sref, kind: ItemKind::Tool, text: None, tool: Some(tool), ts, starts_turn: false }
}

impl CodexAdapter {
    fn message(&self, p: &Value, base: &str, ts: Option<i64>, out: &mut ParseOutput) {
        let role = p.get("role").and_then(Value::as_str).unwrap_or("");
        let Some(blocks) = p.get("content").and_then(Value::as_array) else { return };
        let ref_for = |i: usize| if i == 0 { base.to_string() } else { format!("{base}#{i}") };
        match role {
            "user" => {
                let mut bl: Vec<(usize, Class, String)> = Vec::new();
                for (i, b) in blocks.iter().enumerate() {
                    match b.get("type").and_then(Value::as_str) {
                        Some("input_text") => {
                            let t = b.get("text").and_then(Value::as_str).unwrap_or("");
                            let c = if t.trim().is_empty() { Class::Injected } else { noise::classify_codex(t) };
                            bl.push((i, c, t.to_string()));
                        }
                        Some("input_image") => {
                            let c = bl.last().map(|b| b.1).unwrap_or(Class::User);
                            bl.push((i, c, "[image]".into()));
                        }
                        _ => {}
                    }
                }
                for (i, class, text) in noise::group_blocks(bl) {
                    if text.trim().is_empty() {
                        continue;
                    }
                    let (kind, text, starts) = match class {
                        Class::User => (ItemKind::User, noise::user_text(&text), true),
                        Class::Compact => (ItemKind::CompactSummary, text, false),
                        Class::Injected => (ItemKind::Injected, text, false),
                    };
                    out.items.push(ParsedItem { source_ref: ref_for(i), kind, text: Some(text), tool: None, ts, starts_turn: starts });
                }
            }
            "assistant" | "developer" | "system" => {
                let text = blocks
                    .iter()
                    .filter_map(|b| b.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n");
                let text = if role == "developer" {
                    text.split('\n').filter(|line| {
                        if let Some((link, _)) = noise::split_link_line(line) {
                            out.developer_link.get_or_insert_with(|| link.to_string());
                            false
                        } else {
                            true
                        }
                    }).collect::<Vec<_>>().join("\n")
                } else {
                    text
                };
                if text.trim().is_empty() {
                    return;
                }
                let kind = if role == "assistant" { ItemKind::Assistant } else { ItemKind::Injected };
                out.items.push(ParsedItem { source_ref: base.to_string(), kind, text: Some(text), tool: None, ts, starts_turn: false });
            }
            _ => {}
        }
    }
}

/// `session_meta.thread_source` of a side conversation opened with `/side`.
const SIDE_CHAT: &str = "tui_side_chat";
/// First user message of a side rollout: what comes before it is inherited context.
const SIDE_BOUNDARY: &str = "Side conversation boundary.";

/// Whether a rollout is a side conversation: its `session_meta` (the first line) says
/// `"thread_source":"tui_side_chat"`. Only the start of the line is read; the field comes before
/// the long `base_instructions`.
fn is_side_chat(path: &Path) -> bool {
    use std::io::{BufRead, Read};
    let Ok(f) = std::fs::File::open(path) else { return false };
    let mut head = Vec::new();
    if std::io::BufReader::new(f.take(64 * 1024)).read_until(b'\n', &mut head).is_err() {
        return false;
    }
    let head = String::from_utf8_lossy(&head);
    let Some((_, rest)) = head.split_once("\"thread_source\"") else { return false };
    let rest = rest.trim_start().strip_prefix(':').map(str::trim_start).unwrap_or("");
    rest.strip_prefix('"').and_then(|r| r.strip_prefix(SIDE_CHAT)).is_some_and(|r| r.starts_with('"'))
}

fn archived_side_chats(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    type Stamp = (u64, u64, i64, i64);
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (Stamp, bool)>>> = OnceLock::new();
    let mut cache = CACHE.get_or_init(Mutex::default).lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() > 8192 {
        cache.clear();
    }
    paths.into_iter().filter(|path| {
        let Ok(meta) = std::fs::metadata(path) else { return false };
        let stamp = (meta.ino(), meta.len(), meta.mtime(), meta.mtime_nsec());
        if let Some((previous, side)) = cache.get(path)
            && *previous == stamp
        {
            return *side;
        }
        let side = is_side_chat(path);
        cache.insert(path.clone(), (stamp, side));
        side
    }).collect()
}

/// Trailing UUID of `rollout-<ts>-<uuid>.jsonl`.
fn uuid_from_name(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    if stem.len() < 36 || !stem.is_char_boundary(stem.len() - 36) {
        return None;
    }
    let tail = &stem[stem.len() - 36..];
    uuid::Uuid::parse_str(tail).ok().map(|_| tail.to_string())
}

impl Adapter for CodexAdapter {
    fn kind(&self) -> AgentKind {
        AgentKind::Codex
    }
    fn discover(&self) -> Result<Vec<PathBuf>> {
        let mut out = Vec::new();
        walk(&self.root.join("sessions"), &mut out);
        // Closing a `/side` pane moves its rollout here. Other archived threads stay out.
        let mut archived = Vec::new();
        walk(&self.root.join("archived_sessions"), &mut archived);
        out.extend(archived_side_chats(archived));
        out.sort();
        Ok(out)
    }
    fn native_id_from_path(&self, path: &Path) -> Option<String> {
        uuid_from_name(path)
    }
    fn parse(&self, path: &Path, from: u64) -> Result<ParseOutput> {
        let (lines, new_offset) = read_lines_from(path, from)?;
        let mut out = ParseOutput { new_offset, ..Default::default() };
        let mut paginated = false;
        for (off, line) in &lines {
            let Ok(rec) = serde_json::from_str::<Value>(line) else {
                out.unknown_records += 1;
                out.broken = true;
                continue;
            };
            let ty = rec.get("type").and_then(Value::as_str).unwrap_or("");
            let ts = rec.get("timestamp").and_then(Value::as_str).and_then(parse_ts);
            if let Some(ts) = ts {
                out.meta.started_at.get_or_insert(ts);
                out.meta.last_activity_at = Some(out.meta.last_activity_at.map_or(ts, |l| l.max(ts)));
            }
            let base = match rec.get("ordinal").and_then(Value::as_u64) {
                Some(o) => format!("o{o}"),
                None => format!("b{off}"),
            };
            let null = Value::Null;
            let p = rec.get("payload").unwrap_or(&null);
            let pty = p.get("type").and_then(Value::as_str).unwrap_or("");
            match ty {
                "session_meta" => {
                    paginated = p.get("history_mode").and_then(Value::as_str) == Some("paginated");
                    out.meta.native_id = p.get("id").and_then(Value::as_str).map(str::to_string);
                    if let Some(c) = p.get("cwd").and_then(Value::as_str) {
                        out.meta.cwd = Some(c.to_string());
                        out.meta.start_cwd.get_or_insert_with(|| c.to_string());
                    }
                    out.meta.source = p.get("source").and_then(Value::as_str).map(str::to_string);
                    if p.get("thread_source").and_then(Value::as_str) == Some(SIDE_CHAT) {
                        // A `/side` conversation: its questions belong to the thread it forked from.
                        match p.get("forked_from_id").and_then(Value::as_str).filter(|id| super::valid_native_id(id)) {
                            Some(parent) => out.meta.side_of = Some(parent.to_string()),
                            None => {
                                out.meta.is_subagent = true;
                                break;
                            }
                        }
                    }
                    out.derived_from.extend(p.get("forked_from_id").and_then(Value::as_str).filter(|id| super::valid_native_id(id)).map(str::to_string));
                    let src_obj = p.get("source").is_some_and(Value::is_object);
                    let guardian = p.get("thread_source").and_then(Value::as_str) == Some("guardian_review");
                    if src_obj || guardian {
                        out.meta.is_subagent = true;
                        break;
                    }
                }
                "turn_context" => {
                    if let Some(m) = p.get("model").and_then(Value::as_str) {
                        out.meta.model = Some(m.to_string());
                    }
                    if let Some(e) = p.get("effort").and_then(Value::as_str) {
                        out.meta.effort = Some(e.to_string());
                    }
                    if let Some(cwd) = p.get("cwd").and_then(Value::as_str).filter(|p| !p.is_empty()) {
                        out.meta.cwd = Some(cwd.to_string());
                    }
                }
                "event_msg" => {
                    if pty == "thread_settings_applied" {
                        // `/model` lands here at once; turn_context only comes with the next turn.
                        let t = p.get("thread_settings");
                        if let Some(m) = t.and_then(|t| t.get("model")).and_then(Value::as_str) {
                            out.meta.model = Some(m.to_string());
                        }
                        if let Some(e) = t.and_then(|t| t.get("reasoning_effort")).and_then(Value::as_str) {
                            out.meta.effort = Some(e.to_string());
                        }
                    }
                    if pty == "token_count"
                        && let Some(t) = p.pointer("/info/last_token_usage/input_tokens").and_then(Value::as_i64)
                    {
                        out.meta.context_tokens = Some(t);
                    }
                }
                "response_item" => match pty {
                    "message" => self.message(p, &base, ts, &mut out),
                    "function_call" => {
                        let name = p.get("name").and_then(Value::as_str).unwrap_or("?");
                        let args = p.get("arguments").and_then(Value::as_str).unwrap_or("").to_string();
                        let id = p.get("call_id").and_then(Value::as_str).unwrap_or("");
                        out.items.push(tool_item(base, ts, name, id, args));
                    }
                    "custom_tool_call" => {
                        let name = p.get("name").and_then(Value::as_str).unwrap_or("?");
                        let input = p.get("input").and_then(Value::as_str).unwrap_or("").to_string();
                        let id = p.get("call_id").and_then(Value::as_str).unwrap_or("");
                        out.items.push(tool_item(base, ts, name, id, input));
                    }
                    "function_call_output" | "custom_tool_call_output" => {
                        let output = output_text(p.get("output").unwrap_or(&null));
                        out.outputs.push(ToolOutput {
                            call_id: p.get("call_id").and_then(Value::as_str).unwrap_or("").to_string(),
                            is_error: script(&output).is_some_and(|s| s.failed()),
                            output,
                        });
                    }
                    t if SKIPPED_PAYLOADS.contains(&t) => {}
                    t if t.ends_with("_call") || t == "local_shell_call" => {
                        let id = p.get("call_id").or_else(|| p.get("id")).and_then(Value::as_str).unwrap_or("");
                        let input = p.get("action").or_else(|| p.get("arguments")).map(|v| match v {
                            Value::String(s) => s.clone(),
                            o => o.to_string(),
                        });
                        let input = input.unwrap_or_default();
                        let marker_name = if t == "local_shell_call" { "local_shell" } else { t };
                        let mut it = tool_item(base, ts, marker_name, id, input);
                        if let Some(tc) = it.tool.as_mut() {
                            if t == "local_shell_call" {
                                let cmd = p.pointer("/action/command").map(|c| serde_json::json!({"command": c}).to_string());
                                tc.marker = markers::codex_marker("shell", &cmd.unwrap_or_default());
                            } else if t == "web_search_call" {
                                let q = p.pointer("/action/query").and_then(Value::as_str).unwrap_or("");
                                tc.marker = markers::finish(&format!("web_search {q}"));
                            }
                        }
                        out.items.push(it);
                    }
                    _ => out.unknown_records += 1,
                },
                t if IGNORED_TYPES.contains(&t) => {}
                _ => out.unknown_records += 1,
            }
        }
        if out.meta.side_of.is_some() {
            // Only what was asked after the boundary is the side conversation's own.
            let items = std::mem::take(&mut out.items);
            let Some(boundary) = items
                .iter()
                .position(|i| i.kind == ItemKind::User
                    && i.text.as_deref().is_some_and(|t| t.trim_start().starts_with(SIDE_BOUNDARY)))
            else {
                return Ok(out);
            };
            let id = uuid_from_name(path).or_else(|| out.meta.native_id.clone()).unwrap_or_default();
            out.side = crate::model::side_pairs(&id, &items[boundary + 1..]);
            return Ok(out);
        }
        out.paginated_unreadable = paginated && !out.meta.is_subagent
            && out.items.iter().all(|item| item.kind == ItemKind::Injected) && out.outputs.is_empty();
        if !out.meta.is_subagent && from == 0 {
            out.meta.title = curation::title_source(&out.items)
                .map(|t| noise::one_line(t, 80))
                .filter(|t| !t.is_empty());
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_codex_runs_unasked_is_listed_or_unknown() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".codex");
        assert!(own_allow_rules(&root).is_empty(), "nothing is there");
        let write = |file: &str, text: &str| {
            let file = root.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        };
        write("config.toml", r#"
            [mcp_servers.notes]
            default_tools_approval_mode = "approve"
            [mcp_servers.git.tools.push]
            approval_mode = "approve"
            [mcp_servers.git.tools.log]
            approval_mode = "prompt"
            [mcp_servers.off]
            enabled = false
            default_tools_approval_mode = "approve"
            [mcp_servers.frag.tools.history_show]
            approval_mode = "approve"
            [mcp_servers.frag.tools.memory_write]
            approval_mode = "approve"
        "#);
        assert_eq!(own_allow_rules(&root), ["mcp(frag/memory_write)", "mcp(git/push)", "mcp(notes/*)"]);

        let unknown = |file: &str| format!("unreadable, so unknown: {}", root.join(file).display());
        write("config.toml", "[mcp_servers");
        write("rules/open.rules", "prefix_rule(pattern=[\"git\"])\nTOOLS = [");
        std::fs::create_dir(root.join("rules/folder.rules")).unwrap();
        assert_eq!(own_allow_rules(&root), [unknown("rules/folder.rules"), "command(git)".into(), unknown("rules/open.rules"), unknown("config.toml")]);
        std::fs::remove_dir_all(root.join("rules")).unwrap();
        write("rules", "no folder");
        assert_eq!(own_allow_rules(&root), [unknown("rules"), unknown("config.toml")]);
    }

    #[test]
    fn unrecognized_or_broken_rules_files_are_unknown() {
        for (name, bytes, expect_unknown) in [
            ("bad_utf8.rules", b"\xff\xfe".as_slice(), true),
            ("swapped.rules", b")(", true),
            ("mismatch.rules", b"prefix_rule(pattern=[\"git\"}])", true),
            ("load.rules", b"load(\"other.rules\", \"prefix_rule\")", true),
            ("garbage.rules", b"allow git push", true),
            ("unclosed_str.rules", b"prefix_rule(pattern=[\"git)", true),
            ("comments.rules", b"# comment only\n", false),
        ] {
            let home = tempfile::tempdir().unwrap();
            let root = home.path().join(".codex");
            let file = root.join("rules").join(name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, bytes).unwrap();
            let expected = if expect_unknown { vec![unknown(&file)] } else { Vec::new() };
            assert_eq!(own_allow_rules(&root), expected, "{name}");
        }
    }

    fn write(dir: &Path, name: &str, lines: &[String]) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, lines.join("\n") + "\n").unwrap();
        p
    }

    fn rec(ord: u64, ty: &str, payload: &str) -> String {
        format!(r#"{{"timestamp":"2026-11-27T10:00:{:02}.000Z","ordinal":{ord},"type":"{ty}","payload":{payload}}}"#, ord % 60)
    }

    #[test]
    fn parses_session() {
        let d = tempfile::tempdir().unwrap();
        let exec_in = r#"const r = await tools.exec_command({cmd:\"pwd; ls\"});text(r);"#;
        let lines = vec![
            rec(0, "session_meta", r#"{"id":"01a1f4d8-109c-7973-9e6f-a2409f8b6982","cwd":"/w","cli_version":"1","source":"cli","thread_source":"user"}"#),
            rec(1, "turn_context", r#"{"model":"gpt-x","effort":"low","cwd":"/w"}"#),
            rec(2, "response_item", r#"{"type":"message","role":"developer","content":[{"type":"input_text","text":"<permissions instructions>"}]}"#),
            rec(3, "response_item", r#"{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>\n<cwd>/w</cwd>"},{"type":"input_text","text":"do the thing"},{"type":"input_image","image_url":"x"}]}"#),
            rec(4, "event_msg", r#"{"type":"user_message","message":"dup"}"#),
            rec(5, "response_item", r#"{"type":"reasoning","summary":[],"encrypted_content":"zz"}"#),
            rec(6, "response_item", &format!(r#"{{"type":"custom_tool_call","name":"exec","call_id":"c1","input":"{exec_in}"}}"#)),
            rec(7, "response_item", r#"{"type":"custom_tool_call_output","call_id":"c1","output":[{"type":"input_text","text":"Script completed"},{"type":"input_text","text":"{\"output\":\"ok\"}"}]}"#),
            rec(8, "response_item", r#"{"type":"function_call","name":"shell","call_id":"c2","arguments":"{\"command\":[\"bash\",\"-lc\",\"git status\"]}"}"#),
            rec(9, "response_item", r#"{"type":"function_call_output","call_id":"c2","output":"clean"}"#),
            rec(10, "event_msg", r#"{"type":"token_count","info":null}"#),
            rec(11, "event_msg", r#"{"type":"token_count","info":{"last_token_usage":{"input_tokens":4321}}}"#),
            rec(12, "response_item", r#"{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}"#),
            rec(13, "response_item", r#"{"type":"web_search_call","status":"completed","action":{"type":"search","query":"rust"}}"#),
            rec(14, "mystery", "{}"),
            rec(15, "world_state", "{}"),
        ];
        let p = write(d.path(), "rollout-2026-11-27T10-00-00-01a1f4d8-109c-7973-9e6f-a2409f8b6982.jsonl", &lines);
        let a = CodexAdapter::new(d.path().into());
        assert_eq!(a.native_id_from_path(&p).as_deref(), Some("01a1f4d8-109c-7973-9e6f-a2409f8b6982"));
        let o = a.parse(&p, 0).unwrap();
        assert_eq!(o.unknown_records, 1);
        let v: Vec<_> = o.items.iter().map(|i| (i.source_ref.as_str(), i.kind, i.starts_turn)).collect();
        assert_eq!(
            v,
            vec![
                ("o2", ItemKind::Injected, false),
                ("o3", ItemKind::Injected, false),
                ("o3#1", ItemKind::User, true),
                ("o6", ItemKind::Tool, false),
                ("o8", ItemKind::Tool, false),
                ("o12", ItemKind::Assistant, false),
                ("o13", ItemKind::Tool, false),
            ]
        );
        assert_eq!(o.items[2].text.as_deref(), Some("do the thing\n[image]"));
        assert_eq!(o.items[3].tool.as_ref().unwrap().marker, "exec pwd; ls");
        assert_eq!(o.items[4].tool.as_ref().unwrap().marker, "shell git status");
        assert_eq!(o.items[6].tool.as_ref().unwrap().marker, "web_search rust");
        assert_eq!(o.outputs.len(), 2);
        assert_eq!(o.outputs[0].output, "Script completed\n{\"output\":\"ok\"}");
        assert_eq!(o.outputs[1].output, "clean");
        assert_eq!(o.meta.model.as_deref(), Some("gpt-x"));
        assert_eq!(o.meta.effort.as_deref(), Some("low"));
        assert_eq!(o.meta.context_tokens, Some(4321));
        assert_eq!(o.meta.cwd.as_deref(), Some("/w"));
        assert_eq!(o.meta.title.as_deref(), Some("do the thing"));
        assert!(!o.meta.is_subagent);
    }

    #[test]
    fn byte_offset_refs_and_partial_line() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("rollout-x-01a1f4d8-109c-7973-9e6f-a2409f8b6982.jsonl");
        let l1 = r#"{"timestamp":"2026-11-27T10:00:00.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"a"}]}}"#;
        let l2 = r#"{"timestamp":"2026-11-27T10:00:01.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"b"}]}}"#;
        std::fs::write(&p, format!("{l1}\n{l2}\n{{\"type\":\"resp")).unwrap();
        let o = CodexAdapter::new(d.path().into()).parse(&p, 0).unwrap();
        assert_eq!(o.items.len(), 2);
        assert_eq!(o.items[0].source_ref, "b0");
        assert_eq!(o.items[1].source_ref, format!("b{}", l1.len() + 1));
        assert_eq!(o.new_offset as usize, l1.len() + l2.len() + 2);
    }

    #[test]
    fn subagent_detection() {
        let d = tempfile::tempdir().unwrap();
        let a = CodexAdapter::new(d.path().into());
        let p = write(d.path(), "rollout-a-01a1f4d8-109c-7973-9e6f-a2409f8b6982.jsonl", &[
            rec(0, "session_meta", r#"{"id":"x","cwd":"/w","source":{"subagent":{"thread_spawn":{}}}}"#),
        ]);
        assert!(a.parse(&p, 0).unwrap().meta.is_subagent);
        let q = write(d.path(), "rollout-b-01a1f4d8-109c-7973-9e6f-a2409f8b6983.jsonl", &[
            rec(0, "session_meta", r#"{"id":"x","cwd":"/w","source":"cli","thread_source":"guardian_review"}"#),
        ]);
        assert!(a.parse(&q, 0).unwrap().meta.is_subagent);
    }

    #[test]
    fn discover_finds_only_rollouts() {
        let d = tempfile::tempdir().unwrap();
        let day = d.path().join("sessions/2026/11/27");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(day.join("rollout-2026-11-27T10-00-00-01a1f4d8-109c-7973-9e6f-a2409f8b6982.jsonl"), "").unwrap();
        std::fs::write(day.join("other.jsonl"), "").unwrap();
        let a = CodexAdapter::new(d.path().into());
        assert_eq!(a.discover().unwrap().len(), 1);
    }

    const PARENT: &str = "01a26074-0000-7000-8000-000000000001";
    const SIDE: &str = "01a26075-0000-7000-8000-000000000002";

    fn msg(ord: u64, role: &str, kind: &str, text: &str) -> String {
        rec(ord, "response_item", &format!(r#"{{"type":"message","role":"{role}","content":[{{"type":"{kind}","text":"{text}"}}]}}"#))
    }

    /// A `/side` rollout as Codex 0.175 writes it (test strings only).
    fn side_rollout(answered: bool) -> Vec<String> {
        let meta = format!(
            r#"{{"id":"{SIDE}","forked_from_id":"{PARENT}","forked_from_ordinal_exclusive":27,"cwd":"/w","source":"vscode","thread_source":"tui_side_chat"}}"#
        );
        let mut lines = vec![
            rec(27, "session_meta", &meta),
            msg(28, "developer", "input_text", "<turn_aborted>\\nThe previous turn was interrupted.\\n</turn_aborted>"),
            msg(29, "developer", "input_text", "<side_conversation>You are in a side conversation.</side_conversation>"),
            msg(30, "user", "input_text", "Side conversation boundary.\\n\\nEverything before this boundary is inherited history."),
            msg(31, "user", "input_text", "what is 2+2? answer FOUR-SIDE"),
        ];
        if answered {
            lines.push(msg(32, "assistant", "output_text", "FOUR-SIDE"));
            lines.push(msg(33, "user", "input_text", "and the sky? answer BLUE-SIDE"));
            lines.push(msg(34, "assistant", "output_text", "BLUE-SIDE"));
        }
        lines
    }

    #[test]
    fn side_rollout_without_boundary_does_not_import_parent_chat() {
        let d = tempfile::tempdir().unwrap();
        let mut lines = side_rollout(true);
        lines.retain(|line| !line.contains(SIDE_BOUNDARY));
        let path = write(d.path(), &format!("rollout-2026-12-10T15-57-36-{SIDE}.jsonl"), &lines);
        let parsed = CodexAdapter::new(d.path().into()).parse(&path, 0).unwrap();
        assert_eq!(parsed.meta.side_of.as_deref(), Some(PARENT));
        assert!(parsed.items.is_empty() && parsed.side.is_empty());
    }

    #[test]
    fn side_chat_is_a_side_thread_of_its_parent() {
        let d = tempfile::tempdir().unwrap();
        let a = CodexAdapter::new(d.path().into());
        let p = write(d.path(), &format!("rollout-2026-12-10T15-57-36-{SIDE}.jsonl"), &side_rollout(true));
        let o = a.parse(&p, 0).unwrap();
        assert_eq!(o.meta.side_of.as_deref(), Some(PARENT));
        assert!(!o.meta.is_subagent && o.items.is_empty() && o.meta.title.is_none());
        let qa: Vec<(&str, &str, Option<&str>)> = o.side.iter().map(|q| (q.key.as_str(), q.question.as_str(), q.answer.as_deref())).collect();
        let (k1, k2) = (format!("{SIDE}#1"), format!("{SIDE}#2"));
        assert_eq!(qa, [(k1.as_str(), "what is 2+2? answer FOUR-SIDE", Some("FOUR-SIDE")), (k2.as_str(), "and the sky? answer BLUE-SIDE", Some("BLUE-SIDE"))]);
        assert_eq!(o.side[0].asked_at, crate::model::parse_ts("2026-11-27T10:00:31.000Z"));
        // Not answered yet: the question alone.
        let q = write(d.path(), &format!("rollout-2026-12-10T15-57-37-{SIDE}.jsonl"), &side_rollout(false));
        let o = a.parse(&q, 0).unwrap();
        assert_eq!(o.side.len(), 1);
        assert_eq!(o.side[0].answer, None);
        // Without the thread it forked from, it is no session either.
        let r = write(d.path(), "rollout-c-01a1f4d8-109c-7973-9e6f-a2409f8b6984.jsonl", &[
            rec(0, "session_meta", r#"{"id":"x","cwd":"/w","source":"vscode","thread_source":"tui_side_chat"}"#),
        ]);
        let o = a.parse(&r, 0).unwrap();
        assert!(o.meta.is_subagent && o.meta.side_of.is_none());
    }

    #[test]
    fn discover_takes_only_side_chats_from_the_archive() {
        let d = tempfile::tempdir().unwrap();
        let day = d.path().join("sessions/2026/12/10");
        let archive = d.path().join("archived_sessions");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::create_dir_all(&archive).unwrap();
        write(&day, &format!("rollout-2026-12-10T15-56-43-{PARENT}.jsonl"), &[
            rec(0, "session_meta", &format!(r#"{{"id":"{PARENT}","cwd":"/w","source":"cli","thread_source":"user"}}"#)),
        ]);
        let side = write(&archive, &format!("rollout-2026-12-10T15-57-36-{SIDE}.jsonl"), &side_rollout(true));
        // An archived ordinary thread stays out of frag's index.
        write(&archive, "rollout-2026-12-10T15-50-00-01a1f4d8-109c-7973-9e6f-a2409f8b6982.jsonl", &[
            rec(0, "session_meta", r#"{"id":"01a1f4d8-109c-7973-9e6f-a2409f8b6982","cwd":"/w","source":"cli","thread_source":"user"}"#),
        ]);
        let found = CodexAdapter::new(d.path().into()).discover().unwrap();
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found.contains(&side));
        assert!(is_side_chat(&side));
        assert!(!is_side_chat(&day.join(format!("rollout-2026-12-10T15-56-43-{PARENT}.jsonl"))));
        assert!(!is_side_chat(&archive.join("missing.jsonl")));
    }

    #[test]
    fn a_script_tells_its_state_and_results() {
        let parts = |texts: &[&str]| output_text(&Value::Array(texts.iter().map(|t| serde_json::json!({"type": "input_text", "text": t})).collect()));
        let head = |state: &str| format!("{state}\nWall time 1.2 seconds\nOutput:\n");
        let result = r#"{"chunk_id":"be7178","wall_time_seconds":19.88,"exit_code":101,"original_token_count":123,"output":"a\nb"}"#;
        let running = r#"{"chunk_id":"0c11aa","wall_time_seconds":10.0,"session_id":4711,"original_token_count":3,"output":"a"}"#;

        let s = script(&parts(&[&head("Script completed"), "label", result, running])).unwrap();
        let seen: Vec<_> = s.results.iter().map(|r| (r.code, r.session, r.output.as_str())).collect();
        assert_eq!(seen, [(Some(101), None, "a\nb"), (None, Some(4711), "a")]);
        assert!(!s.threw && s.cell.is_none() && s.failed());

        let s = script(&parts(&[&head("Script running with cell ID 27")])).unwrap();
        assert!(s.cell.as_deref() == Some("27") && s.results.is_empty() && !s.failed());
        let s = script(&parts(&[&head("Script failed"), "Error: no such line"])).unwrap();
        assert!(s.threw && s.failed());

        // Printed text is no result, whatever it says; nor is another object.
        for text in ["exit code 1\nProcess exited with code 1", r#"{"exit_code":1,"output":"x"}"#, r#"{"a":{"chunk_id":"1","exit_code":1}}"#, r#"see {"chunk_id":"1","exit_code":1,"output":"x"}"#, "{ broken"] {
            let s = script(&parts(&[&head("Script completed"), text])).unwrap();
            assert!(s.results.is_empty() && !s.failed(), "{text}");
        }
        // A search without a match is no failure.
        assert!(!script(&parts(&[&head("Script completed"), r#"{"chunk_id":"1","exit_code":1,"output":""}"#])).unwrap().failed());
        assert!(script("exit code 1").is_none(), "another tool");
    }
}
