//! Claude Code adapter: reads `~/.claude/projects/<slug>/<uuid>.jsonl` (SPEC §8.1).

use super::{Adapter, read_lines_from};
use crate::config::AgentCfg;
use crate::curation;
use crate::markers;
use crate::model::{AgentKind, ItemKind, ParseOutput, ParsedItem, SideQa, ToolCall, ToolOutput, parse_ts};
use crate::noise::{self, Class};
use crate::crew::model::Access;
use anyhow::{Context, Result};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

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

impl ClaudeAdapter {
    /// `claude -p` over stream-json for one crew role in frag's home. Read-only roles have a
    /// restricted native tool list.
    pub fn headless_command(&self, req: &super::HeadlessRequest, cfg: &AgentCfg) -> Result<Command> {
        req.validate()?;
        req.frag_mcp()?;
        let inj = &req.injection;
        let mut c = Command::new(&cfg.binary);
        c.args(["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose"]);
        if let Some(id) = &req.resume { c.args(["--resume", id]); }
        if !req.model.is_empty() { c.args(["--model", &req.model]); }
        if !req.effort.is_empty() { c.args(["--effort", &req.effort]); }
        c.arg("--strict-mcp-config");
        // Secrets (server headers, env tokens) and instructions never go through argv.
        let mcp_file = inj.mcp_config_file.as_ref().context("headless Claude needs a private MCP config file")?;
        c.arg("--mcp-config").arg(mcp_file);
        if !headless_system_prompt(req)?.is_empty() {
            let file = inj.system_prompt_file.as_ref().context("headless Claude needs a private system prompt file")?;
            c.arg("--append-system-prompt-file").arg(file);
        }
        // Keep the login home, but load only the role settings. Merging over user
        // settings would still run hooks, including those of installed plugins.
        c.args(["--setting-sources", "", "--settings"])
            .arg(inj.settings_file.as_ref().context("headless Claude needs private settings")?);
        if req.access == Access::ToolsOnly {
            c.arg("--disable-slash-commands");
        } else {
            for dir in &inj.plugin_dirs {
                c.arg("--plugin-dir").arg(dir);
            }
        }
        let grant = req.grant();
        c.arg("--permission-mode").arg(match grant {
            super::Grant::ReadOnly => "manual",
            super::Grant::Write { ask: true } => "manual",
            super::Grant::Write { ask: false } => "auto",
            super::Grant::Bypass => "bypassPermissions",
        });
        c.args(["--permission-prompts", "host"]);
        if grant == (super::Grant::Write { ask: true }) {
            c.args(["--permission-prompt-tool", "stdio"]);
        }
        if !matches!(grant, super::Grant::ReadOnly) {
            // Lets `set_permission_mode` move a running write role to bypass.
            c.arg("--allow-dangerously-skip-permissions");
        }
        // Claude plan mode blocks external MCP calls, including the crew's handoffs.
        match req.access {
            Access::ToolsOnly => { c.args(["--tools", ""]); }
            Access::ReadOnly => { c.args(["--tools", "Read,Glob,Grep,Skill"]); }
            Access::Tests | Access::Write => {}
        }
        c.args(["--allowedTools", "mcp__frag"]);
        // LIVE-CHECK: `Task(name)` / `Agent(name)` deny rules (both spellings) remove the
        // subagent from the Task/Agent tool; verify with a real role that a denied subagent,
        // built-ins included, is refused and the plugin's allowed one still runs.
        let deny = subagent_deny_rules(&inj.denied_subagents);
        if !deny.is_empty() {
            c.arg("--disallowedTools").arg(deny.join(","));
        }
        req.apply_env(&mut c, AgentKind::Claude);
        c.env("CLAUDE_CONFIG_DIR", &self.root);
        Ok(c)
    }
}

/// Deny rules for the subagents a crew role may not use. `*` denies the whole tool; Claude calls
/// it `Task` in older versions and `Agent` in newer ones, so both are denied.
pub fn subagent_deny_rules(denied: &[String]) -> Vec<String> {
    let mut rules = Vec::new();
    if denied.iter().any(|n| n == "*") {
        return vec!["Task".into(), "Agent".into()];
    }
    for name in denied {
        rules.push(format!("Task({name})"));
        rules.push(format!("Agent({name})"));
    }
    rules
}

/// The system prompt of a crew role: shared instructions, then the role prompt. The caller
/// writes it to a private file and passes the path in `Injection::system_prompt_file`.
pub fn headless_system_prompt(req: &super::HeadlessRequest) -> Result<String> {
    let mut text = match &req.injection.instructions_file {
        Some(f) => std::fs::read_to_string(f).with_context(|| format!("reading {}", f.display()))?,
        None => String::new(),
    };
    if !text.is_empty() && !req.role_prompt.is_empty() {
        text.push_str("\n\n");
    }
    text.push_str(&req.role_prompt);
    Ok(text)
}

/// The `--mcp-config` JSON of a crew role: shared servers plus `frag mcp` with the crew
/// environment. The caller writes it to a private file (`launch::write_private_mcp`) and passes
/// the path in `Injection::mcp_config_file` (secrets stay out of argv).
pub fn headless_mcp_json(req: &super::HeadlessRequest) -> Result<String> {
    req.frag_mcp()?;
    let json = mcp_config_json(&req.injection, Some(&req.frag_session)).context("no MCP servers")?;
    let mut v: serde_json::Value = serde_json::from_str(&json)?;
    let env: serde_json::Map<String, serde_json::Value> =
        req.mcp_env(AgentKind::Claude).into_iter().map(|(k, val)| (k.to_string(), val.into())).collect();
    v["mcpServers"]["frag"]["env"] = env.into();
    Ok(v.to_string())
}

pub fn mcp_config_json(inj: &super::Injection, frag_session: Option<&str>) -> Option<String> {
    let mut servers = serde_json::Map::new();
    for (name, m) in &inj.mcp {
        let v = if let Some(url) = &m.url {
            let mut h: serde_json::Map<String, serde_json::Value> = m.headers.iter().map(|(k, v)| (k.clone(), v.clone().into())).collect();
            for (k, var) in &m.env_headers {
                h.insert(k.clone(), format!("${{{var}}}").into());
            }
            serde_json::json!({"type": m.transport.as_deref().unwrap_or("http"), "url": url, "headers": h})
        } else {
            serde_json::json!({"command": m.command, "args": m.args, "env": m.env})
        };
        servers.insert(name.clone(), v);
    }
    if let Some(bin) = &inj.frag_bin {
        let mut args = vec!["mcp".to_string()];
        if let Some(id) = frag_session {
            args.extend(["--session".to_string(), id.to_string()]);
        }
        servers.insert("frag".into(), serde_json::json!({"command": bin.to_string_lossy(), "args": args}));
    }
    (!servers.is_empty()).then(|| serde_json::json!({ "mcpServers": servers }).to_string())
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
    "derived-from",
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
    "continued-in",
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
        let Ok(projects) = std::fs::read_dir(self.root.join("projects")) else {
            return Ok(out);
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
                Some("user" | "assistant" | "system" | "ai-title" | "custom-title") => {}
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
