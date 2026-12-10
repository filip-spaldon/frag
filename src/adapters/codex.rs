//! Codex adapter: reads `~/.codex/sessions/**/rollout-*.jsonl` (SPEC §8.2).

use super::{Adapter, LaunchRequest, ModelInfo, NativeWrite, read_lines_from, toml_string};
use crate::config::AgentCfg;
use crate::curation;
use crate::markers;
use crate::model::{AgentKind, ItemKind, ParseOutput, ParsedItem, Role, ToolCall, ToolOutput, TransferDoc, parse_ts};
use crate::noise::{self, Class};
use anyhow::{Result, bail};
use serde_json::Value;
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};

pub struct CodexAdapter {
    root: PathBuf,
    workspace_envs: Option<PathBuf>,
}

impl CodexAdapter {
    pub fn new(root: PathBuf) -> Self {
        Self { root, workspace_envs: None }
    }

    pub fn with_workspace_envs(mut self, root: PathBuf) -> Self {
        self.workspace_envs = Some(root);
        self
    }

    fn models_cache(&self) -> Option<Value> {
        let text = std::fs::read_to_string(self.root.join("models_cache.json")).ok()?;
        serde_json::from_str(&text).ok()
    }
}

/// A `models_cache.json` entry; the flag is true for models Codex hides from its own picker.
fn model_info(v: &Value) -> Option<(ModelInfo, bool)> {
    let id = v.get("slug")?.as_str()?;
    let text = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let about = text("description");
    let low = about.to_lowercase();
    let pct = v.get("effective_context_window_percent").and_then(Value::as_u64).unwrap_or(100);
    let efforts = v
        .get("supported_reasoning_levels")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|l| l.get("effort").and_then(Value::as_str)).map(str::to_string).collect())
        .unwrap_or_default();
    let m = ModelInfo {
        id: id.to_string(),
        label: Some(text("display_name")).filter(|l| !l.is_empty()).unwrap_or_else(|| id.to_string()),
        strength: strength(&low),
        version: super::version_of(id),
        legacy: low.starts_with("previous generation") || low.starts_with("legacy") || v.get("upgrade").is_some_and(|u| !u.is_null()),
        window: v.get("context_window").and_then(Value::as_u64).map(|cw| cw * pct / 100),
        efforts,
        default_effort: Some(text("default_reasoning_level")).filter(|e| !e.is_empty()),
        about,
    };
    Some((m, text("visibility") == "hide"))
}

/// Capability from Codex's own (lowercased) model description.
fn strength(about: &str) -> u8 {
    let has = |words: &[&str]| words.iter().any(|w| about.contains(w));
    if about.is_empty() {
        0
    } else if has(&["most capable", "complex coding", "professional work"]) {
        5
    } else if has(&["go-to", "everyday"]) {
        4
    } else if has(&["affordable", "easier", "simpler"]) {
        2
    } else {
        3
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
fn output_text(v: &Value) -> String {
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

/// `(session_meta.payload.cwd, timestamp ms)` from a rollout's first line. `None` for a side
/// conversation (`/side`), which is never the session a launch created.
fn first_line_meta(path: &Path) -> Option<(String, i64)> {
    use std::io::BufRead;
    let f = std::fs::File::open(path).ok()?;
    let mut line = String::new();
    std::io::BufReader::new(f).read_line(&mut line).ok()?;
    let v: Value = serde_json::from_str(line.trim()).ok()?;
    if v.get("type").and_then(Value::as_str) != Some("session_meta") {
        return None;
    }
    let p = v.get("payload")?;
    if p.get("thread_source").and_then(Value::as_str) == Some(SIDE_CHAT) {
        return None;
    }
    let cwd = p.get("cwd")?.as_str()?.to_string();
    let ts = v.get("timestamp").or_else(|| p.get("timestamp")).and_then(Value::as_str).and_then(parse_ts)?;
    Some((cwd, ts))
}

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

/// Version of the installed Codex CLI (`codex --version`), recorded in written rollouts.
fn codex_version() -> String {
    Command::new("codex")
        .arg("--version")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.split_whitespace().last().map(str::to_string))
        .filter(|v| v.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .unwrap_or_else(|| "0.172.0".into())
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
        if let Some(root) = &self.workspace_envs
            && let Ok(workspaces) = std::fs::read_dir(root)
        {
            for entry in workspaces.flatten() {
                let archive = entry.path().join("codex/archived_sessions");
                // A symlink already points to the canonical archive.
                if std::fs::symlink_metadata(&archive).is_ok_and(|meta| meta.is_dir()) {
                    walk(&archive, &mut archived);
                }
            }
        }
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
        for (off, line) in &lines {
            let Ok(rec) = serde_json::from_str::<Value>(line) else {
                out.unknown_records += 1;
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
                    out.meta.native_id = p.get("id").and_then(Value::as_str).map(str::to_string);
                    if let Some(c) = p.get("cwd").and_then(Value::as_str) {
                        out.meta.cwd = Some(c.to_string());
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
                        out.outputs.push(ToolOutput {
                            call_id: p.get("call_id").and_then(Value::as_str).unwrap_or("").to_string(),
                            output: output_text(p.get("output").unwrap_or(&null)),
                            is_error: false,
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
        if !out.meta.is_subagent && from == 0 {
            out.meta.title = curation::title_source(&out.items)
                .map(|t| noise::one_line(t, 80))
                .filter(|t| !t.is_empty());
        }
        Ok(out)
    }
    fn context_window(&self, model: &str, cfg: &AgentCfg) -> u64 {
        if let Some(w) = cfg.context_windows.get(model) {
            return *w;
        }
        if let Some(cache) = self.models_cache() {
            let found = cache.get("models").and_then(Value::as_array).and_then(|a| {
                a.iter().find(|m| m.get("slug").and_then(Value::as_str) == Some(model))
            });
            if let Some(m) = found
                && let Some(cw) = m.get("context_window").and_then(Value::as_u64)
            {
                let pct = m.get("effective_context_window_percent").and_then(Value::as_u64).unwrap_or(100);
                return cw * pct / 100;
            }
        }
        272_000
    }
    fn models(&self, cfg: &AgentCfg) -> Vec<ModelInfo> {
        let cache: Vec<(ModelInfo, bool)> = self
            .models_cache()
            .and_then(|c| c.get("models").and_then(Value::as_array).cloned())
            .unwrap_or_default()
            .iter()
            .filter_map(model_info)
            .collect();
        let mut list: Vec<ModelInfo> = if cfg.models.is_empty() {
            cache.into_iter().filter(|(_, hidden)| !hidden).map(|(m, _)| m).collect()
        } else {
            let known = |id: &String| cache.iter().find(|(m, _)| &m.id == id).map(|(m, _)| m.clone());
            cfg.models.iter().map(|id| known(id).unwrap_or_else(|| ModelInfo::named(id))).collect()
        };
        for m in &mut list {
            if let Some(w) = cfg.context_windows.get(&m.id) {
                m.window = Some(*w);
            }
        }
        super::sort_newest(&mut list);
        list
    }
    fn launch_command(&self, req: &LaunchRequest, cfg: &AgentCfg) -> Result<Command> {
        let mut c = Command::new(&cfg.binary);
        c.current_dir(&req.cwd);
        let mut opts: Vec<String> = Vec::new();
        if let Some(m) = req.model.as_deref().filter(|m| !m.is_empty()) {
            if !super::valid_model(m) {
                anyhow::bail!("invalid model name: {m:?}");
            }
            opts.push("-m".into());
            opts.push(m.to_string());
        }
        if let Some(e) = req.effort.as_deref().filter(|e| !e.is_empty()) {
            if !super::valid_effort(e) {
                anyhow::bail!("invalid effort level: {e:?}");
            }
            opts.push("-c".into());
            opts.push(format!("model_reasoning_effort={}", toml_string(e)));
        }
        let inj = &req.injection;
        if let Some(t) = &inj.instructions_text {
            opts.push("-c".into());
            opts.push(format!("developer_instructions={}", toml_string(t)));
        }
        if inj.memory_dir.is_some() {
            opts.push("-c".into());
            opts.push("features.memories=false".into());
        }
        let table = |m: &std::collections::BTreeMap<String, String>| {
            format!("{{{}}}", m.iter().map(|(k, v)| format!("{} = {}", toml_string(k), toml_string(v))).collect::<Vec<_>>().join(", "))
        };
        for (name, m) in &inj.mcp {
            if !crate::settings::valid_name(name) {
                eprintln!("frag: warning: skipping Codex MCP server {name:?} (name must be ASCII letters, digits, '-' or '_')");
                continue;
            }
            let mut set = |key: &str, value: String| {
                opts.push("-c".into());
                opts.push(format!("mcp_servers.{name}.{key}={value}"));
            };
            if let Some(url) = &m.url {
                set("url", toml_string(url));
                if !m.headers.is_empty() {
                    set("http_headers", table(&m.headers));
                }
                if !m.env_headers.is_empty() {
                    set("env_http_headers", table(&m.env_headers));
                }
            } else if let Some(cmd) = &m.command {
                set("command", toml_string(cmd));
                set("args", format!("[{}]", m.args.iter().map(|a| toml_string(a)).collect::<Vec<_>>().join(", ")));
                if !m.env.is_empty() {
                    set("env", table(&m.env));
                }
            }
        }
        if let Some(bin) = &inj.frag_bin {
            opts.push("-c".into());
            opts.push(format!("mcp_servers.frag.command={}", toml_string(&bin.to_string_lossy())));
            opts.push("-c".into());
            let mut frag_args = vec![
                toml_string("mcp"),
                toml_string("--session"),
                toml_string(&req.frag_session),
            ];
            if let Some(ws) = super::active_workspace(req.workspace.as_deref()) {
                frag_args.push(toml_string("--workspace"));
                frag_args.push(toml_string(ws));
            }
            opts.push(format!("mcp_servers.frag.args=[{}]", frag_args.join(", ")));
        }
        let cwd = req.cwd.to_string_lossy().into_owned();
        if req.print {
            // `exec resume` has no -C: the option goes on `exec`, before the subcommand.
            c.args(["exec", "--skip-git-repo-check", "-C", &cwd]);
            if let Some(id) = &req.resume {
                c.arg("resume").arg(id);
            }
            c.args(&opts);
        } else if let Some(id) = &req.resume {
            c.arg("resume").arg(id).args(["-C", &cwd]).args(&opts);
        } else {
            c.args(["-C", &cwd]).args(&opts);
        }
        if let Some(p) = &req.initial_prompt {
            c.arg(p);
        }
        c.env("FRAG_SESSION_ID", &req.frag_session);
        c.env("FRAG_AGENT", "codex");
        c.env("FRAG_CWD", &req.cwd);
        if let Some(ws) = super::active_workspace(req.workspace.as_deref()) {
            c.env("FRAG_WORKSPACE", ws);
        } else {
            c.env_remove("FRAG_WORKSPACE");
        }
        // frag's own Codex home (or per-workspace overlay): the user's ~/.codex stays out of it.
        c.env("CODEX_HOME", req.home_override.as_deref().unwrap_or(&self.root));
        Ok(c)
    }
    fn identify_new(&self, cwd: &Path, since_ms: i64, claimed: &[String]) -> Result<Option<(String, PathBuf)>> {
        let now = chrono::Utc::now();
        let days = [now, now - chrono::Duration::days(1)];
        let mut best: Option<(i64, String, PathBuf)> = None;
        for d in days {
            let dir = self.root.join("sessions").join(d.format("%Y/%m/%d").to_string());
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().is_none_or(|x| x != "jsonl") {
                    continue;
                }
                let m = e
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                if m < since_ms {
                    continue;
                }
                let Some(id) = uuid_from_name(&p) else { continue };
                if claimed.contains(&id) {
                    continue;
                }
                let Some((meta_cwd, ts)) = first_line_meta(&p) else { continue };
                if Path::new(&meta_cwd) != cwd || ts < since_ms - 2000 {
                    continue;
                }
                if best.as_ref().is_none_or(|b| ts < b.0) {
                    best = Some((ts, id, p));
                }
            }
        }
        Ok(best.map(|(_, id, p)| (id, p)))
    }
    fn write_native(&self, doc: &TransferDoc) -> Result<NativeWrite> {
        use std::io::Write;
        if doc.messages.is_empty() {
            bail!("empty transfer document");
        }
        let now = chrono::Utc::now();
        let id = uuid::Uuid::now_v7().to_string();
        let dir = self.root.join("sessions").join(now.format("%Y/%m/%d").to_string());
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("rollout-{}-{id}.jsonl", now.format("%Y-%m-%dT%H-%M-%S")));
        let mut ord = 0u64;
        let mut buf = String::new();
        let mut emit = |i: i64, ty: &str, payload: Value| {
            let ts = (now + chrono::Duration::milliseconds(i)).format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
            let rec = serde_json::json!({"timestamp": ts, "ordinal": ord, "type": ty, "payload": payload});
            ord += 1;
            buf.push_str(&rec.to_string());
            buf.push('\n');
        };
        let ts0 = now.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
        emit(0, "session_meta", serde_json::json!({
            "id": id, "session_id": id, "timestamp": ts0, "cwd": doc.cwd, "originator": "frag",
            "cli_version": codex_version(), "source": "cli", "model_provider": "openai",
            "history_mode": "paginated",
        }));
        let mut turn = 0usize;
        let mut open = false;
        for (i, (role, text)) in doc.messages.iter().enumerate() {
            let i = i as i64 + 1;
            if *role == Role::User && open {
                emit(i, "event_msg", serde_json::json!({"type": "task_complete", "turn_id": format!("frag-import-turn-{turn}")}));
                open = false;
            }
            if !open {
                turn += 1;
                open = true;
                emit(i, "event_msg", serde_json::json!({"type": "task_started", "turn_id": format!("frag-import-turn-{turn}")}));
            }
            let (r, kind) = match role {
                Role::User => ("user", "input_text"),
                Role::Assistant => ("assistant", "output_text"),
            };
            // The model reads the `response_item`; the Codex UI draws the history only from the
            // `item_completed` events, so a resumed transfer would look empty without them.
            emit(i, "response_item", serde_json::json!({"type": "message", "role": r, "content": [{"type": kind, "text": text}]}));
            let item = match role {
                Role::User => serde_json::json!({"type": "UserMessage", "id": uuid::Uuid::now_v7().to_string(),
                    "content": [{"type": "text", "text": text, "text_elements": []}]}),
                Role::Assistant => serde_json::json!({"type": "AgentMessage", "id": uuid::Uuid::now_v7().to_string(),
                    "content": [{"type": "Text", "text": text}], "phase": "final_answer"}),
            };
            let ms = (now + chrono::Duration::milliseconds(i)).timestamp_millis();
            emit(i, "event_msg", serde_json::json!({"type": "item_completed", "thread_id": id,
                "turn_id": format!("frag-import-turn-{turn}"), "item": item, "started_at_ms": ms, "completed_at_ms": ms}));
            if *role == Role::Assistant {
                emit(i, "event_msg", serde_json::json!({"type": "task_complete", "turn_id": format!("frag-import-turn-{turn}")}));
                open = false;
            }
        }
        if open {
            emit(doc.messages.len() as i64 + 1, "event_msg", serde_json::json!({"type": "task_complete", "turn_id": format!("frag-import-turn-{turn}")}));
        }
        let mut f = super::create_private(&path)?;
        f.write_all(buf.as_bytes())?;
        Ok(NativeWrite { native_id: id, path, bytes: buf.len() as u64, import_offset: buf.len() as u64, staged: None })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, lines: &[String]) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, lines.join("\n") + "\n").unwrap();
        p
    }

    fn rec(ord: u64, ty: &str, payload: &str) -> String {
        format!(r#"{{"timestamp":"2026-11-27T10:00:{:02}.000Z","ordinal":{ord},"type":"{ty}","payload":{payload}}}"#, ord % 60)
    }

    #[test]
    fn write_native_roundtrip() {
        let d = tempfile::tempdir().unwrap();
        let a = CodexAdapter::new(d.path().into());
        let doc = TransferDoc {
            title: "t".into(),
            cwd: "/w".into(),
            messages: vec![(Role::User, "header".into()), (Role::Assistant, "ok".into()), (Role::User, "q?".into()), (Role::Assistant, "a!".into())],
        };
        let w = a.write_native(&doc).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            // Only the owner may read a copied conversation.
            assert_eq!(std::fs::metadata(&w.path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let name = w.path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("rollout-") && name.ends_with(&format!("{}.jsonl", w.native_id)));
        assert_eq!(w.bytes, std::fs::metadata(&w.path).unwrap().len());
        let text = std::fs::read_to_string(&w.path).unwrap();
        for (i, l) in text.lines().enumerate() {
            let v: Value = serde_json::from_str(l).unwrap();
            assert_eq!(v["ordinal"], i as u64);
        }
        assert!(text.contains("\"history_mode\":\"paginated\"") && text.contains("frag-import-turn-2"));
        // What the Codex UI draws on resume: one item per message.
        let shown: Vec<(String, String)> = text
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|v| v["payload"]["type"] == "item_completed")
            .map(|v| (v["payload"]["item"]["type"].as_str().unwrap().to_string(), v["payload"]["item"]["content"][0]["text"].as_str().unwrap().to_string()))
            .collect();
        let want = [("UserMessage", "header"), ("AgentMessage", "ok"), ("UserMessage", "q?"), ("AgentMessage", "a!")];
        assert_eq!(shown, want.map(|(a, b)| (a.to_string(), b.to_string())));
        let out = a.parse(&w.path, 0).unwrap();
        let texts: Vec<_> = out.items.iter().filter_map(|i| i.text.clone()).collect();
        assert_eq!(texts, ["header", "ok", "q?", "a!"]);
        assert_eq!(a.native_id_from_path(&w.path), Some(w.native_id.clone()));
        assert_eq!(a.discover().unwrap().len(), 1);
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
    fn discover_models_and_window() {
        let d = tempfile::tempdir().unwrap();
        let day = d.path().join("sessions/2026/11/27");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(day.join("rollout-2026-11-27T10-00-00-01a1f4d8-109c-7973-9e6f-a2409f8b6982.jsonl"), "").unwrap();
        std::fs::write(day.join("other.jsonl"), "").unwrap();
        std::fs::write(
            d.path().join("models_cache.json"),
            r#"{"models":[{"slug":"gpt-a","context_window":500000,"effective_context_window_percent":95},{"slug":"gpt-b"}]}"#,
        )
        .unwrap();
        let a = CodexAdapter::new(d.path().into());
        assert_eq!(a.discover().unwrap().len(), 1);
        let mut cfg = crate::config::Config::default().agents.codex;
        cfg.models.clear();
        cfg.context_windows.clear();
        let ids: Vec<String> = a.models(&cfg).into_iter().map(|m| m.id).collect();
        assert_eq!(ids, vec!["gpt-a", "gpt-b"]);
        assert_eq!(a.context_window("gpt-a", &cfg), 475_000);
        assert_eq!(a.context_window("gpt-b", &cfg), 272_000);
        cfg.context_windows.insert("gpt-b".into(), 9);
        assert_eq!(a.context_window("gpt-b", &cfg), 9);
    }

    #[test]
    fn model_catalog_newest_first_with_strength() {
        let d = tempfile::tempdir().unwrap();
        let level = |e: &str| format!(r#"{{"effort":"{e}","description":"x"}}"#);
        let levels = |es: &[&str]| es.iter().map(|e| level(e)).collect::<Vec<_>>().join(",");
        let m = |slug: &str, desc: &str, vis: &str, upgrade: &str| {
            format!(
                r#"{{"slug":"{slug}","display_name":"{}","description":"{desc}","visibility":"{vis}","context_window":500000,"effective_context_window_percent":95,"supported_reasoning_levels":[{}],"default_reasoning_level":"low","upgrade":{upgrade}}}"#,
                slug.to_uppercase(),
                levels(&["low", "medium", "high"])
            )
        };
        let models = [
            m("gpt-6.1-sol", "Previous generation model for coding and everyday work.", "list", "null"),
            m("gpt-6.2-astra", "Our most capable model for complex coding and professional work.", "list", "null"),
            m("gpt-reserve", "Fast and affordable agentic coding model.", "hide", "null"),
            m("gpt-6.2-sol", "Fast, go-to model for coding and everyday work.", "list", "null"),
            m("gpt-5.6-luna", "Legacy fast model for simpler tasks.", "list", r#"{"model":"gpt-6-luna"}"#),
            m("gpt-6.1-terra", "Efficient model that excels at visual understanding and computer use.", "list", "null"),
        ];
        std::fs::write(d.path().join("models_cache.json"), format!(r#"{{"models":[{}]}}"#, models.join(","))).unwrap();
        let a = CodexAdapter::new(d.path().into());
        let mut cfg = crate::config::Config::default().agents.codex;
        cfg.models.clear();
        let list = a.models(&cfg);
        let got: Vec<(&str, u8, bool)> = list.iter().map(|m| (m.id.as_str(), m.strength, m.legacy)).collect();
        // Newest first, the strongest first within a version; hidden models are left out.
        assert_eq!(
            got,
            vec![("gpt-6.2-astra", 5, false), ("gpt-6.2-sol", 4, false), ("gpt-6.1-sol", 4, true), ("gpt-6.1-terra", 3, false), ("gpt-5.6-luna", 2, true)]
        );
        assert_eq!(list[0].label, "GPT-6.2-ASTRA");
        assert_eq!(list[0].window, Some(475_000));
        assert_eq!(list[0].efforts, vec!["low", "medium", "high"]);
        assert_eq!(list[0].default_effort.as_deref(), Some("low"));
        // A configured list keeps hidden models and names unknown ones.
        cfg.models = vec!["gpt-reserve".into(), "gpt-x".into()];
        let ids: Vec<String> = a.models(&cfg).into_iter().map(|m| m.id).collect();
        assert_eq!(ids, vec!["gpt-reserve", "gpt-x"]);
    }

    fn req(resume: Option<&str>, print: bool, prompt: Option<&str>) -> LaunchRequest {
        LaunchRequest {
            cwd: "/w".into(),
            model: Some("m1".into()),
            effort: Some("low".into()),
            resume: resume.map(String::from),
            new_native_id: None,
            frag_session: "FS".into(),
            injection: crate::adapters::Injection {
                instructions_text: Some("say \"hi\"\nline2 \\".into()),
                memory_dir: Some("/m".into()),
                frag_bin: Some("/bin/frag".into()),
                mcp: vec![(
                    "tool".into(),
                    crate::settings::McpServer { command: Some("tool-mcp".into()), args: vec!["--x".into()], env: [("K".into(), "v".into())].into(), ..Default::default() },
                )],
                ..Default::default()
            },
            initial_prompt: prompt.map(String::from),
            print,
            workspace: None,
            home_override: None,
        }
    }

    fn args(c: &Command) -> Vec<String> {
        c.get_args().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn launch_variants() {
        let a = CodexAdapter::new("/r".into());
        let cfg = crate::config::Config::default();
        let cmd = a.launch_command(&req(None, false, Some("go")), &cfg.agents.codex).unwrap();
        assert!(cmd.get_envs().any(|(k, v)| k == "FRAG_AGENT" && v == Some(std::ffi::OsStr::new("codex"))));
        assert!(cmd.get_envs().any(|(k, v)| k == "FRAG_CWD" && v == Some(std::ffi::OsStr::new("/w"))));
        let v = args(&cmd);
        assert_eq!(&v[..2], ["-C", "/w"]);
        assert_eq!(v.last().unwrap(), "go");
        assert!(v.windows(2).any(|w| w == ["-m", "m1"]));
        assert!(v.windows(2).any(|w| w == ["-c", "model_reasoning_effort=\"low\""]));
        assert!(v.windows(2).any(|w| w == ["-c", r#"developer_instructions="say \"hi\"\nline2 \\""#]));
        assert!(v.windows(2).any(|w| w == ["-c", "features.memories=false"]));
        assert!(v.windows(2).any(|w| w == ["-c", r#"mcp_servers.frag.args=["mcp", "--session", "FS"]"#]));
        assert!(v.windows(2).any(|w| w == ["-c", r#"mcp_servers.frag.command="/bin/frag""#]));
        assert!(v.windows(2).any(|w| w == ["-c", r#"mcp_servers.tool.command="tool-mcp""#]));
        assert!(v.windows(2).any(|w| w == ["-c", r#"mcp_servers.tool.args=["--x"]"#]));
        assert!(v.windows(2).any(|w| w == ["-c", r#"mcp_servers.tool.env={"K" = "v"}"#]));

        let v = args(&a.launch_command(&req(Some("ID"), false, None), &cfg.agents.codex).unwrap());
        assert_eq!(&v[..4], ["resume", "ID", "-C", "/w"]);

        let v = args(&a.launch_command(&req(None, true, Some("p")), &cfg.agents.codex).unwrap());
        assert_eq!(&v[..4], ["exec", "--skip-git-repo-check", "-C", "/w"]);
        assert_eq!(v.last().unwrap(), "p");

        let v = args(&a.launch_command(&req(Some("ID"), true, Some("p")), &cfg.agents.codex).unwrap());
        assert_eq!(&v[4..7], ["resume", "ID", "-m"]);
        assert_eq!(v.last().unwrap(), "p");

        // Non-bare MCP names are skipped rather than TOML-quoted (Codex splits -c keys on '.').
        let mut r = req(None, false, None);
        r.injection.mcp.push((
            "bad.name".into(),
            crate::settings::McpServer { command: Some("x".into()), ..Default::default() },
        ));
        let v = args(&a.launch_command(&r, &cfg.agents.codex).unwrap());
        assert!(!v.iter().any(|s| s.contains("bad.name")), "{v:?}");
        assert!(v.windows(2).any(|w| w == ["-c", r#"mcp_servers.tool.command="tool-mcp""#]));
    }

    #[test]
    fn identify_new_scans_recent_days() {
        let d = tempfile::tempdir().unwrap();
        let now = chrono::Utc::now();
        let day = d.path().join("sessions").join(now.format("%Y/%m/%d").to_string());
        std::fs::create_dir_all(&day).unwrap();
        let since = crate::model::now_ms();
        let ts = now.format("%Y-%m-%dT%H:%M:%S.000Z").to_string();
        let mk = |uuid: &str, cwd: &str| {
            let line = format!(r#"{{"timestamp":"{ts}","type":"session_meta","payload":{{"id":"{uuid}","cwd":"{cwd}"}}}}"#);
            std::fs::write(day.join(format!("rollout-2026-11-27T10-00-00-{uuid}.jsonl")), line + "\n").unwrap();
        };
        let a = "01a1f4d8-109c-7973-9e6f-a2409f8b6982";
        let b = "01a1f4d8-109c-7973-9e6f-a2409f8b6983";
        mk(a, "/other");
        mk(b, "/w");
        let ad = CodexAdapter::new(d.path().into());
        let (id, _) = ad.identify_new(Path::new("/w"), since - 1000, &[]).unwrap().unwrap();
        assert_eq!(id, b);
        assert!(ad.identify_new(Path::new("/w"), since - 1000, &[b.to_string()]).unwrap().is_none());
        assert!(ad.identify_new(Path::new("/w"), since + 600_000, &[]).unwrap().is_none());
        // A `/side` chat opened in the same folder is never the launch's own session.
        let side = format!(
            r#"{{"timestamp":"{ts}","type":"session_meta","payload":{{"id":"x","cwd":"/w","thread_source":"tui_side_chat","forked_from_id":"{b}"}}}}"#
        );
        std::fs::write(day.join(format!("rollout-2026-11-27T10-00-00-{SIDE}.jsonl")), side + "\n").unwrap();
        assert!(ad.identify_new(Path::new("/w"), since - 1000, &[b.to_string()]).unwrap().is_none());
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
        let overlay = d.path().join("env-ws/team/codex/archived_sessions");
        std::fs::create_dir_all(&overlay).unwrap();
        let workspace_side = write(&overlay, &format!("rollout-2026-12-10T15-57-37-{SIDE}.jsonl"), &side_rollout(true));
        let found = CodexAdapter::new(d.path().into())
            .with_workspace_envs(d.path().join("env-ws"))
            .discover().unwrap();
        assert_eq!(found.len(), 3, "{found:?}");
        assert!(found.contains(&side));
        assert!(found.contains(&workspace_side));
        assert!(is_side_chat(&side));
        assert!(!is_side_chat(&day.join(format!("rollout-2026-12-10T15-56-43-{PARENT}.jsonl"))));
        assert!(!is_side_chat(&archive.join("missing.jsonl")));
    }
}
