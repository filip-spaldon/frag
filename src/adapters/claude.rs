//! Claude Code adapter: reads `~/.claude/projects/<slug>/<uuid>.jsonl` (SPEC §8.1).

use super::{Adapter, read_lines_from};
use crate::curation;
use crate::markers;
use crate::model::{AgentKind, ItemKind, ParseOutput, ParsedItem, SideQa, ToolCall, ToolOutput, parse_ts};
use crate::noise::{self, Class};
use anyhow::Result;
use serde_json::Value;
use std::path::{Path, PathBuf};

use crate::config::Paths;
use crate::crew::{def::{Access, Mode}, driver::{RoleServers, RoleStart}};
use crate::launch::{PrivateFile, write_private_file};
use serde_json::json;
use std::process::Command;

pub(crate) fn role_command(command: &mut Command, role: &RoleStart<'_>) -> Result<()> {
    command.args(["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose",
        "--permission-prompts", "host", "--permission-prompt-tool", "stdio",
        // It says so when it has read a message that came in the middle of a turn.
        "--replay-user-messages",
        // Without it the thinking comes empty. The window of the crew shows it.
        "--thinking-display", "summarized"]);
    let mode = role_mode(role.mode, role.def.access);
    command.args(["--permission-mode", mode]);
    if mode == "bypassPermissions" { command.arg("--allow-dangerously-skip-permissions"); }
    if let Some(id) = role.resume { command.args(["--resume", id]); }
    if !role.def.model.is_empty() { command.args(["--model", &role.def.model]); }
    if !role.def.effort.is_empty() { command.args(["--effort", &role.def.effort]); }
    if role.def.is_lean() { command.arg("--strict-mcp-config"); }
    let mut disabled = Vec::new();
    if role.def.access == Access::Read || role.mode == Mode::Plan { disabled.extend(["Edit", "Write", "MultiEdit", "NotebookEdit"]); }
    if !role.def.subagents { disabled.extend(["Task", "Agent"]); }
    if !disabled.is_empty() { command.arg("--disallowedTools").arg(disabled.join(",")); }
    Ok(())
}

/// Claude's permission mode. frag's hook decides before every tool in each of them; `auto` adds
/// Claude's own check for what frag cannot judge.
pub(crate) fn role_mode(mode: Mode, access: Access) -> &'static str {
    match mode {
        _ if access == Access::Read => "manual",
        Mode::Ask | Mode::Edits | Mode::Plan => "manual",
        Mode::Auto => "auto",
        Mode::Bypass => "bypassPermissions",
    }
}

/// Files for the role's process. Every user can read the arguments of a process, so nothing private
/// stands there. The files live as long as the returned guards.
pub(crate) fn role_files(command: &mut Command, role: &RoleStart<'_>, servers: &RoleServers, paths: &Paths)
    -> Result<Vec<PrivateFile>>
{
    let mut mcp = servers.stdio(role);
    if !role.def.is_lean() {
        // In the usual case setup's user-scope frag server loads alongside the crew server.
        mcp.as_object_mut().expect("role servers are an object").remove("frag");
    }
    let mut contents = vec![("--mcp-config", "mcp.json", json!({"mcpServers":mcp}).to_string())];
    if role.def.is_lean() {
        contents.push(("--settings", "settings.json", lean_settings(paths.agent_root(AgentKind::Claude), role.cwd).to_string()));
    }
    // Claude keeps the text of the first start. A resumed session gets it with its next message.
    if role.resume.is_none() && !role.prompt.is_empty() {
        contents.push(("--append-system-prompt-file", "prompt.md", role.prompt.to_owned()));
    }
    let id = uuid::Uuid::new_v4();
    contents.into_iter().map(|(flag, name, content)| {
        let file = write_private_file(&paths.generated, &format!("role-{id}-{name}"), &content)?;
        command.arg(flag).arg(&file.path);
        Ok(file)
    }).collect()
}

/// Claude merges settings from all places, so each plugin has to be switched off by its name.
fn lean_settings(root: &Path, cwd: &Path) -> Value {
    let plugins: serde_json::Map<_, _> = [root.join("settings.json"), cwd.join(".claude/settings.json"),
        cwd.join(".claude/settings.local.json")].iter()
        .filter_map(|path| serde_json::from_slice::<Value>(&std::fs::read(path).ok()?).ok())
        .flat_map(|settings| settings["enabledPlugins"].as_object().into_iter().flat_map(|plugins| plugins.keys())
            .map(|name| (name.clone(), json!(false))).collect::<Vec<_>>())
        .collect();
    json!({"enabledPlugins":plugins,"disableAllHooks":true})
}

/// `/btw` side questions from Claude Code's prompt history (`history.jsonl` in its home), read
/// from byte offset `from`: (native session id, question) and the offset after the last complete
/// line. Claude Code never writes the answer to disk.
pub fn btw_questions(history: &Path, from: u64) -> Result<(Vec<(String, SideQa)>, u64)> {
    let (lines, new_offset) = read_lines_from(history, from)?;
    let mut out = Vec::new();
    for (off, line) in &lines {
        if !line.contains("/btw") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let Some(rest) = v.get("display").and_then(Value::as_str).and_then(|d| d.trim_start().strip_prefix("/btw")) else { continue };
        // The question follows a space; `/btwx` would be another command.
        let question = rest.trim();
        if !rest.starts_with(char::is_whitespace) || question.is_empty() {
            continue;
        }
        let Some(sid) = v.get("sessionId").and_then(Value::as_str).filter(|s| super::valid_native_id(s)) else { continue };
        let ts = v.get("timestamp").and_then(Value::as_i64);
        let at = ts.map_or_else(|| format!("b{off}"), |t| t.to_string());
        out.push((sid.to_string(), SideQa { key: format!("{sid}@{at}"), asked_at: ts, question: question.to_string(), answer: None }));
    }
    Ok((out, new_offset))
}

pub struct ClaudeAdapter {
    root: PathBuf,
}

impl ClaudeAdapter {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }
}

/// Record types that are known and carry nothing frag uses.
const IGNORED: &[&str] = &[
    "api-request",
    "api-request-blob",
    "api-request-shape",
    "data-flow-records",
    "data-flow-incomplete",
    "atis-latch",
    "session-owner",
    "cost-state",
    "last-prompt",
    "mode",
    "queue-operation",
    "attachment",
    "tools-used",
    "summary",
    "file-history-snapshot",
    "file-history-delta",
    "permission-mode",
    "agent-name",
    "bridge-session",
    "pr-link",
    "dev-mods",
    "relocated",
];

/// Cheap pre-classification of a raw line: `Some(type)` when it can be read from the prefix.
fn prefix_type(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("{\"type\":\"")?;
    let end = rest.find('"')?;
    Some(&rest[..end])
}

fn is_attachment_line(line: &str) -> bool {
    let head: String = line.chars().take(400).collect();
    head.contains("\"type\":\"attachment\"")
}

fn tool_result_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(a) => a
            .iter()
            .filter_map(|b| match b.get("type").and_then(Value::as_str) {
                Some("text") => b.get("text").and_then(Value::as_str).map(str::to_string),
                Some("image") => Some("[image]".to_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn usage_tokens(usage: &Value) -> Option<i64> {
    let sum = |u: &Value| {
        ["input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"]
            .iter()
            .map(|k| u.get(k).and_then(Value::as_i64).unwrap_or(0))
            .sum::<i64>()
    };
    let top = sum(usage);
    if top > 0 {
        return Some(top);
    }
    let last = usage.get("iterations").and_then(Value::as_array).and_then(|a| a.last()).map(sum).unwrap_or(0);
    (last > 0).then_some(last)
}

impl ClaudeAdapter {
    fn parse_record(&self, rec: &Value, out: &mut ParseOutput, st: &mut State) {
        let ty = rec.get("type").and_then(Value::as_str).unwrap_or("");
        match ty {
            "ai-title" => {
                if let Some(t) = rec.get("aiTitle").and_then(Value::as_str).filter(|t| !t.trim().is_empty()) {
                    st.ai_title = Some(t.trim().to_string());
                }
                return;
            }
            "custom-title" => {
                if let Some(t) = rec.get("customTitle").and_then(Value::as_str).filter(|t| !t.trim().is_empty()) {
                    st.custom_title = Some(t.trim().to_string());
                }
                return;
            }
            "continued-in" => {
                if let Some(id) = rec.get("continuedInSessionId").and_then(Value::as_str).filter(|id| super::valid_native_id(id)) {
                    out.continued_in.push(id.to_string());
                }
                return;
            }
            "derived-from" => {
                // What Claude itself started as another program has no part of its history.
                let sources = rec.get("sessions").and_then(Value::as_array).into_iter().flatten()
                    .filter(|source| source.get("via").and_then(Value::as_str) != Some("subprocess"));
                out.derived_from.extend(sources.filter_map(|source| source.get("id")?.as_str())
                    .filter(|id| super::valid_native_id(id)).map(str::to_string));
                return;
            }
            "user" | "assistant" | "system" => {}
            t if IGNORED.contains(&t) => return,
            _ => {
                out.unknown_records += 1;
                return;
            }
        }
        if rec.get("isSidechain").and_then(Value::as_bool).unwrap_or(false) {
            return;
        }
        let ts = rec.get("timestamp").and_then(Value::as_str).and_then(parse_ts);
        let m = &mut out.meta;
        if let Some(ts) = ts {
            m.started_at.get_or_insert(ts);
            m.last_activity_at = Some(m.last_activity_at.map_or(ts, |l| l.max(ts)));
        }
        let cwd = rec.get("cwd").and_then(Value::as_str).filter(|p| !p.is_empty());
        // A successful /cd is recorded even if the user leaves without sending another prompt.
        // Assistant and tool-result records can carry a temporary shell cwd.
        let moved = ty == "system"
            && rec.get("subtype").and_then(Value::as_str) == Some("local_command")
            && rec.get("content").and_then(Value::as_str)
                .is_some_and(|s| s.starts_with("<local-command-stdout>Moved to "));
        if m.start_cwd.is_none() && st.initial_parse {
            m.start_cwd = cwd.map(str::to_string);
        }
        if let Some(cwd) = cwd.filter(|_| moved || (m.cwd.is_none() && st.initial_parse)) {
            m.cwd = Some(cwd.to_string());
        }
        if m.source.is_none() {
            m.source = rec.get("entrypoint").and_then(Value::as_str).map(str::to_string);
        }
        if let Some(b) = rec.get("gitBranch").and_then(Value::as_str).filter(|b| !b.is_empty()) {
            m.git_branch = Some(b.to_string());
        }
        let uuid = rec.get("uuid").and_then(Value::as_str).unwrap_or("");
        let msg = rec.get("message");
        if ty == "user" || ty == "system" {
            // `/model` and `/effort` log their result at once, before any prompt.
            let text = match msg.and_then(|m| m.get("content")).or_else(|| rec.get("content")) {
                Some(Value::String(t)) => t.clone(),
                Some(Value::Array(a)) => a.iter().filter_map(|b| b.get("text").and_then(Value::as_str)).collect(),
                _ => String::new(),
            };
            local_setting(m, &text);
        }
        match ty {
            "system" => {}
            "assistant" => {
                let Some(msg) = msg else { return };
                if let Some(model) = msg.get("model").and_then(Value::as_str).filter(|m| !m.starts_with('<')) {
                    m.model = Some(model.to_string());
                }
                if let Some(e) = rec.get("effort").and_then(Value::as_str) {
                    m.effort = Some(e.to_string());
                }
                if let Some(t) = msg.get("usage").and_then(usage_tokens) {
                    m.context_tokens = Some(t);
                }
                let Some(blocks) = msg.get("content").and_then(Value::as_array) else {
                    if let Some(t) = msg.get("content").and_then(Value::as_str).filter(|t| !t.trim().is_empty()) {
                        out.items.push(item(uuid, 0, ItemKind::Assistant, Some(t.to_string()), None, ts, false));
                    }
                    return;
                };
                for (i, b) in blocks.iter().enumerate() {
                    match b.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(t) = b.get("text").and_then(Value::as_str).filter(|t| !t.trim().is_empty()) {
                                out.items.push(item(uuid, i, ItemKind::Assistant, Some(t.to_string()), None, ts, false));
                            }
                        }
                        Some("thinking") => {
                            if let Some(t) = b.get("thinking").and_then(Value::as_str).filter(|t| !t.trim().is_empty()) {
                                out.items.push(item(uuid, i, ItemKind::Reasoning, Some(t.to_string()), None, ts, false));
                            }
                        }
                        Some("tool_use") => {
                            let name = b.get("name").and_then(Value::as_str).unwrap_or("?").to_string();
                            let input = b.get("input").cloned().unwrap_or(Value::Null);
                            let tool = ToolCall {
                                call_id: b.get("id").and_then(Value::as_str).unwrap_or("").to_string(),
                                marker: markers::claude_marker(&name, &input),
                                name,
                                input: input.to_string(),
                                output: None,
                                is_error: None,
                            };
                            out.items.push(item(uuid, i, ItemKind::Tool, None, Some(tool), ts, false));
                        }
                        _ => {}
                    }
                }
            }
            _ => {
                // user
                let Some(msg) = msg else { return };
                let meta_rec = rec.get("isMeta").and_then(Value::as_bool).unwrap_or(false);
                let compact_rec = rec.get("isCompactSummary").and_then(Value::as_bool).unwrap_or(false);
                let mut blocks: Vec<(usize, Class, String)> = Vec::new();
                match msg.get("content") {
                    Some(Value::String(s)) => blocks.push((0, noise::classify_claude(s), s.clone())),
                    Some(Value::Array(arr)) => {
                        let mut in_checkpoint = false;
                        for (i, b) in arr.iter().enumerate() {
                            match b.get("type").and_then(Value::as_str) {
                                Some("tool_result") => out.outputs.push(ToolOutput {
                                    call_id: b.get("tool_use_id").and_then(Value::as_str).unwrap_or("").to_string(),
                                    output: tool_result_text(b.get("content").unwrap_or(&Value::Null)),
                                    is_error: b.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                                }),
                                Some("text") => {
                                    let t = b.get("text").and_then(Value::as_str).unwrap_or("");
                                    if t.trim_start().starts_with("<conversation-checkpoint>") {
                                        in_checkpoint = true;
                                    }
                                    let mut c = if in_checkpoint { Class::Injected } else { noise::classify_claude(t) };
                                    if t.trim() == "</conversation-checkpoint>" {
                                        in_checkpoint = false;
                                    }
                                    if t.trim().is_empty() {
                                        c = Class::Injected;
                                    }
                                    blocks.push((i, c, t.to_string()));
                                }
                                Some("image") => {
                                    let c = blocks.last().map(|b| b.1).unwrap_or(Class::User);
                                    blocks.push((i, c, "[image]".to_string()));
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
                for (i, class, text) in noise::group_blocks(blocks) {
                    if text.trim().is_empty() {
                        continue;
                    }
                    let (kind, text, starts) = if compact_rec {
                        (ItemKind::CompactSummary, text, false)
                    } else if meta_rec {
                        (ItemKind::Injected, text, false)
                    } else {
                        match class {
                            Class::User => (ItemKind::User, noise::user_text(&text), true),
                            Class::Compact => (ItemKind::CompactSummary, text, false),
                            Class::Injected => (ItemKind::Injected, text, false),
                        }
                    };
                    if starts && let Some(cwd) = cwd {
                        out.meta.cwd = Some(cwd.to_string());
                    }
                    out.items.push(item(uuid, i, kind, Some(text), None, ts, starts));
                }
            }
        }
    }
}

#[derive(Default)]
struct State {
    initial_parse: bool,
    ai_title: Option<String>,
    custom_title: Option<String>,
}

/// Applies `Set model to \`Opus 5.5\` ... with \`low\` effort` / `Set effort level to high`.
fn local_setting(m: &mut crate::model::SegmentMeta, text: &str) {
    let Some(out) = text.split("<local-command-stdout>").nth(1) else { return };
    if let Some(rest) = out.strip_prefix("Set model to `") {
        let label = rest.split('`').next().unwrap_or("");
        let label = label.split('(').next().unwrap_or("").trim();
        if !label.is_empty() && label.chars().all(|c| c.is_ascii_alphanumeric() || c == ' ' || c == '.') {
            m.model = Some(format!("claude-{}", label.to_lowercase().replace([' ', '.'], "-")));
        }
        if let Some(e) = rest.split("with `").nth(1).and_then(|r| r.split('`').next()) {
            m.effort = Some(e.to_string());
        }
    } else if let Some(rest) = out.strip_prefix("Set effort level to ") {
        let e: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
        if !e.is_empty() {
            m.effort = Some(e);
        }
    }
}

fn item(uuid: &str, idx: usize, kind: ItemKind, text: Option<String>, tool: Option<ToolCall>, ts: Option<i64>, starts: bool) -> ParsedItem {
    ParsedItem { source_ref: format!("{uuid}#{idx}"), kind, text, tool, ts, starts_turn: starts }
}

impl Adapter for ClaudeAdapter {
    fn kind(&self) -> AgentKind {
        AgentKind::Claude
    }
    fn discover(&self) -> Result<Vec<PathBuf>> {
        let mut out = Vec::new();
        let projects = match std::fs::read_dir(self.root.join("projects")) {
            Ok(projects) => projects,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e.into()),
        };
        for dir in projects.flatten() {
            if !dir.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let Ok(files) = std::fs::read_dir(dir.path()) else { continue };
            for f in files.flatten() {
                let p = f.path();
                if p.extension().and_then(|e| e.to_str()) == Some("jsonl") && f.file_type().map(|t| t.is_file()).unwrap_or(false) {
                    out.push(p);
                }
            }
        }
        out.sort();
        Ok(out)
    }
    fn native_id_from_path(&self, path: &Path) -> Option<String> {
        path.file_stem().and_then(|s| s.to_str()).map(str::to_string)
    }
    fn parse(&self, path: &Path, from: u64) -> Result<ParseOutput> {
        let (lines, new_offset) = read_lines_from(path, from)?;
        let mut out = ParseOutput { new_offset, ..Default::default() };
        let mut st = State { initial_parse: from == 0, ..Default::default() };
        for (_, line) in &lines {
            match prefix_type(line) {
                Some("user" | "assistant" | "system" | "ai-title" | "custom-title" | "continued-in" | "derived-from") => {}
                Some(t) if IGNORED.contains(&t) => continue,
                Some(_) => {
                    out.unknown_records += 1;
                    continue;
                }
                None => {
                    if is_attachment_line(line) {
                        continue;
                    }
                }
            }
            match serde_json::from_str::<Value>(line) {
                Ok(rec) => self.parse_record(&rec, &mut out, &mut st),
                Err(_) => out.unknown_records += 1,
            }
        }
        out.meta.custom_title = st.custom_title.is_some();
        out.meta.title = st.custom_title.or(st.ai_title).or_else(|| {
            if from > 0 {
                return None;
            }
            curation::title_source(&out.items)
                .map(|t| noise::one_line(t, 80))
                .filter(|t| !t.is_empty())
        });
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, lines: &[&str]) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, lines.join("\n") + "\n").unwrap();
        p
    }

    const U1: &str = r#"{"parentUuid":null,"isSidechain":false,"type":"user","message":{"role":"user","content":"make a thing"},"uuid":"u1","timestamp":"2026-10-02T14:57:31.694Z","cwd":"/w","gitBranch":"main"}"#;
    const A1: &str = r#"{"parentUuid":"u1","isSidechain":false,"type":"assistant","message":{"model":"claude-x","id":"m1","role":"assistant","content":[{"type":"thinking","thinking":"","signature":"abc"}],"usage":{"input_tokens":3,"cache_creation_input_tokens":10,"cache_read_input_tokens":100,"output_tokens":5}},"effort":"high","uuid":"a1","timestamp":"2026-10-02T14:57:33.000Z"}"#;
    const A2: &str = r#"{"parentUuid":"a1","isSidechain":false,"type":"assistant","message":{"model":"claude-x","id":"m1","role":"assistant","content":[{"type":"text","text":"I will run it"},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls -la"}}],"usage":{"input_tokens":4,"cache_creation_input_tokens":10,"cache_read_input_tokens":200,"output_tokens":5}},"effort":"high","uuid":"a2","timestamp":"2026-10-02T14:57:34.000Z"}"#;
    const R1: &str = r#"{"parentUuid":"a2","isSidechain":false,"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":[{"type":"text","text":"file1"},{"type":"image","source":{}}],"is_error":false}]},"uuid":"u2","timestamp":"2026-10-02T14:57:35.000Z"}"#;

    #[test]
    fn btw_questions_come_from_the_prompt_history() {
        let d = tempfile::tempdir().unwrap();
        let sid = "61887c70-0000-4000-8000-000000000001";
        let line = |display: &str, ts: i64, session: &str| {
            format!(r#"{{"display":"{display}","pastedContents":{{}},"timestamp":{ts},"project":"/w","sessionId":"{session}"}}"#)
        };
        let lines = [
            line("Reply with the single word PELICAN.", 1000, sid),
            line("/btw what is 2+2? answer FOUR-SIDE", 2000, sid),
            line("/btwx not a side question", 3000, sid),
            line("/btw   ", 4000, sid),
            line("/btw bad session id", 5000, "--resume"),
            line("/btw what color is the sky? answer BLUE-SIDE", 6000, sid),
        ];
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let p = write(d.path(), "history.jsonl", &refs);
        let (found, offset) = btw_questions(&p, 0).unwrap();
        let got: Vec<(&str, &str, Option<i64>)> = found.iter().map(|(s, q)| (s.as_str(), q.question.as_str(), q.asked_at)).collect();
        assert_eq!(got, [(sid, "what is 2+2? answer FOUR-SIDE", Some(2000)), (sid, "what color is the sky? answer BLUE-SIDE", Some(6000))]);
        assert_eq!(found[0].1.key, format!("{sid}@2000"));
        assert!(found.iter().all(|(_, q)| q.answer.is_none()));
        assert_eq!(offset, std::fs::metadata(&p).unwrap().len());
        // A partial last line waits for its end.
        let mut fh = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        std::io::Write::write_all(&mut fh, br#"{"display":"/btw half"#).unwrap();
        let (found, next) = btw_questions(&p, offset).unwrap();
        assert!(found.is_empty() && next == offset);
    }

    #[test]
    fn model_and_effort_commands_apply_before_any_prompt() {
        let mut m = crate::model::SegmentMeta::default();
        local_setting(&mut m, "<local-command-stdout>Set model to `Fable 5.2` and saved as your default for new sessions with `medium` effort</local-command-stdout>");
        assert_eq!((m.model.as_deref(), m.effort.as_deref()), (Some("claude-fable-5-2"), Some("medium")));
        local_setting(&mut m, "<local-command-stdout>Set effort level to max (this session only): Maximum</local-command-stdout>");
        assert_eq!(m.effort.as_deref(), Some("max"));
        local_setting(&mut m, "<local-command-stdout>Kept model as `Opus 5.5`</local-command-stdout>");
        assert_eq!(m.model.as_deref(), Some("claude-fable-5-2"));
    }

    #[test]
    fn groups_pairs_and_meta() {
        let d = tempfile::tempdir().unwrap();
        let ai = r#"{"type":"ai-title","aiTitle":"Nice title","sessionId":"s"}"#;
        let blob = r#"{"type":"api-request-blob","data":"xxxxxxxx"}"#;
        let unk = r#"{"type":"weird-new-type"}"#;
        let att = r#"{"parentUuid":null,"isSidechain":false,"attachment":{"type":"hook_success"},"type":"attachment","uuid":"x"}"#;
        let p = write(d.path(), "abc.jsonl", &[U1, A1, A2, R1, ai, blob, unk, att]);
        let a = ClaudeAdapter::new(d.path().to_path_buf());
        let o = a.parse(&p, 0).unwrap();
        assert_eq!(o.unknown_records, 1);
        let kinds: Vec<_> = o.items.iter().map(|i| i.kind).collect();
        assert_eq!(kinds, vec![ItemKind::User, ItemKind::Assistant, ItemKind::Tool]);
        assert!(o.items[0].starts_turn);
        assert_eq!(o.items[1].source_ref, "a2#0");
        assert_eq!(o.items[2].source_ref, "a2#1");
        let t = o.items[2].tool.as_ref().unwrap();
        assert_eq!((t.call_id.as_str(), t.marker.as_str()), ("t1", "Bash ls -la"));
        assert_eq!(o.outputs.len(), 1);
        assert_eq!(o.outputs[0].output, "file1\n[image]");
        assert_eq!(o.meta.cwd.as_deref(), Some("/w"));
        assert_eq!(o.meta.git_branch.as_deref(), Some("main"));
        assert_eq!(o.meta.model.as_deref(), Some("claude-x"));
        assert_eq!(o.meta.effort.as_deref(), Some("high"));
        assert_eq!(o.meta.context_tokens, Some(214));
        assert_eq!(o.meta.title.as_deref(), Some("Nice title"));
        assert!(o.meta.started_at < o.meta.last_activity_at);
    }

    #[test]
    fn title_fallback_and_incremental_partial() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("s.jsonl");
        std::fs::write(&p, format!("{U1}\n{A2}\n{{\"type\":\"us")).unwrap();
        let a = ClaudeAdapter::new(d.path().to_path_buf());
        let o = a.parse(&p, 0).unwrap();
        assert_eq!(o.meta.title.as_deref(), Some("make a thing"));
        assert_eq!(o.items.len(), 3);
        let o2 = a.parse(&p, o.new_offset).unwrap();
        assert!(o2.items.is_empty() && o2.meta.title.is_none());
    }

    #[test]
    fn injected_commands_compact_sidechain() {
        let d = tempfile::tempdir().unwrap();
        let rem = r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"<system-reminder>x</system-reminder>"},{"type":"text","text":"real question"}]},"uuid":"r1","timestamp":"2026-10-02T15:00:00.000Z"}"#;
        let meta = r#"{"type":"user","isMeta":true,"message":{"role":"user","content":"hello meta"},"uuid":"r2"}"#;
        let cmd = r#"{"type":"user","message":{"role":"user","content":"<command-name>/model</command-name>\n<command-message>model</command-message>\n<command-args>opus</command-args>"},"uuid":"r3"}"#;
        let skill = r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"Base directory for this skill: /x\nbody"}]},"uuid":"r4"}"#;
        let compact = r#"{"type":"user","isCompactSummary":true,"message":{"role":"user","content":"This session is being continued ... Summary: x"},"uuid":"r5"}"#;
        let boundary = r#"{"type":"system","subtype":"compact_boundary","uuid":"r6","timestamp":"2026-10-02T15:00:01.000Z"}"#;
        let side = r#"{"type":"assistant","isSidechain":true,"message":{"model":"m","content":[{"type":"text","text":"sub"}]},"uuid":"r7"}"#;
        let think = r#"{"type":"assistant","message":{"model":"m","content":[{"type":"thinking","thinking":"hmm","signature":"s"}]},"uuid":"r8"}"#;
        let p = write(d.path(), "s.jsonl", &[rem, meta, cmd, skill, compact, boundary, side, think]);
        let o = ClaudeAdapter::new(d.path().into()).parse(&p, 0).unwrap();
        let v: Vec<_> = o.items.iter().map(|i| (i.kind, i.text.clone().unwrap(), i.starts_turn)).collect();
        assert_eq!(
            v,
            vec![
                (ItemKind::Injected, "<system-reminder>x</system-reminder>".into(), false),
                (ItemKind::User, "real question".into(), true),
                (ItemKind::Injected, "hello meta".into(), false),
                (ItemKind::User, "/model opus".into(), true),
                (ItemKind::Injected, "Base directory for this skill: /x\nbody".into(), false),
                (ItemKind::CompactSummary, "This session is being continued ... Summary: x".into(), false),
                (ItemKind::Reasoning, "hmm".into(), false),
            ]
        );
        assert_eq!(o.items[0].source_ref, "r1#0");
        assert_eq!(o.items[1].source_ref, "r1#1");
    }

    #[test]
    fn discover_depth_two_only() {
        let d = tempfile::tempdir().unwrap();
        let proj = d.path().join("projects/-x");
        std::fs::create_dir_all(proj.join("uuid1/subagents")).unwrap();
        std::fs::write(proj.join("uuid1.jsonl"), "").unwrap();
        std::fs::write(proj.join("uuid1/subagents/agent-1.jsonl"), "").unwrap();
        std::fs::write(proj.join("notes.txt"), "").unwrap();
        let a = ClaudeAdapter::new(d.path().into());
        let found = a.discover().unwrap();
        assert_eq!(found, vec![proj.join("uuid1.jsonl")]);
        assert_eq!(a.native_id_from_path(&found[0]).as_deref(), Some("uuid1"));
    }

    #[test]
    fn is_attachment_line_only_matches_attachment_records() {
        let att = r#"{"parentUuid":null,"isSidechain":false,"attachment":{"type":"hook_success"},"type":"attachment","uuid":"x"}"#;
        // Real user record whose `type` is not first (so `prefix_type` is None) and whose payload
        // contains `"attachment":{` inside the first 400 chars: the old check dropped it.
        let user_with_attachment_field =
            r#"{"parentUuid":null,"type":"user","message":{"role":"user","content":"keep me","attachment":{"type":"file"}},"uuid":"u9"}"#;
        assert!(prefix_type(att).is_none());
        assert!(is_attachment_line(att));
        assert!(prefix_type(user_with_attachment_field).is_none());
        assert!(!is_attachment_line(user_with_attachment_field));
        let d = tempfile::tempdir().unwrap();
        let p = write(d.path(), "att.jsonl", &[att, user_with_attachment_field]);
        let o = ClaudeAdapter::new(d.path().into()).parse(&p, 0).unwrap();
        assert_eq!(o.items.len(), 1);
        assert_eq!(o.items[0].kind, ItemKind::User);
        assert_eq!(o.items[0].text.as_deref(), Some("keep me"));
    }

}
