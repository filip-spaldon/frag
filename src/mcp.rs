//! MCP server over stdio (SPEC §11): read-only history tools for agents launched by frag.
//! Newline-delimited JSON-RPC 2.0. Every output is hard-capped.

use crate::config::Paths;
use crate::store::{SessionFilter, Store};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::io::{BufRead, Write};

/// Conservative chars-per-token for mixed output (code, logs, prose).
const CHARS_PER_TOKEN: usize = 3;
const DEFAULT_MAX_TOKENS: u64 = 4000;
const MAX_TOKENS_CAP: u64 = 20000;
const MAX_TURN_SPAN: i64 = 50;

pub fn serve(session: Option<String>) -> Result<()> {
    let session = if std::env::var_os("FRAG_AGY_MCP").is_some() && session.is_none() {
        // `frag agy <args>` runs Agy untracked: serve the history unscoped.
        std::env::var("FRAG_SESSION_ID").ok().filter(|v| !v.is_empty())
    } else {
        session
    };
    let paths = Paths::from_env()?;
    paths.ensure()?;
    let store = Store::open(&paths.db)?;
    let agy_seed = if std::env::var_os("FRAG_AGY_MCP").is_some() {
        std::env::var("FRAG_AGY_SEED").ok().and_then(|id| uuid::Uuid::try_parse(&id).ok())
    } else {
        None
    };
    let server = Server { store, paths, session, agy_seed };
    let stdin = std::io::stdin();
    let mut out = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
        if let Some(resp) = server.handle(&msg) {
            writeln!(out, "{resp}")?;
            out.flush()?;
        }
    }
    Ok(())
}

pub struct Server {
    pub store: Store,
    pub paths: Paths,
    /// Current frag session (from `frag mcp --session <id>`).
    pub session: Option<String>,
    agy_seed: Option<uuid::Uuid>,
}

fn tools() -> Value {
    json!([
        {
            "name": "history_sessions",
            "description": "List frag sessions (all agents). Filter by cwd prefix or a full-text query.",
            "inputSchema": {"type": "object", "properties": {
                "cwd": {"type": "string", "description": "Only sessions whose cwd starts with this path"},
                "query": {"type": "string", "description": "Only sessions containing these words"},
                "limit": {"type": "integer", "default": 10}
            }}
        },
        {
            "name": "history_search",
            "description": "Full-text search in session history (dialog, tool markers, start of tool outputs). Defaults to the current session; set all_sessions=true to search everything.",
            "inputSchema": {"type": "object", "required": ["query"], "properties": {
                "query": {"type": "string"},
                "session": {"type": "string", "description": "Session id or unique prefix"},
                "all_sessions": {"type": "boolean", "default": false},
                "limit": {"type": "integer", "default": 10}
            }}
        },
        {
            "name": "history_show",
            "description": "Show turns of a session with tool calls and (truncated) outputs. Turn numbers count the session's prompts (tN is the N-th user message); tool calls show as [t58#1 Bash] refs for history_tool_output. At most 50 turns per call.",
            "inputSchema": {"type": "object", "required": ["turns"], "properties": {
                "turns": {"type": "string", "description": "A turn (\"58\") or a range (\"120-140\")"},
                "session": {"type": "string"},
                "include_tools": {"type": "boolean", "default": true},
                "max_tokens": {"type": "integer", "default": 4000, "description": "Output cap, at most 20000"}
            }}
        },
        {
            "name": "history_tool_output",
            "description": "Full output of one tool call, paginated. ref is t<turn>#<n> as printed by history_show.",
            "inputSchema": {"type": "object", "required": ["ref"], "properties": {
                "ref": {"type": "string"},
                "session": {"type": "string"},
                "offset": {"type": "integer", "default": 0},
                "max_tokens": {"type": "integer", "default": 4000}
            }}
        },
        {
            "name": "history_transfer",
            "description": "Pages of the transferred conversation for this session (seeded transfers). Call with page=0, then the next page until done.",
            "inputSchema": {"type": "object", "properties": {
                "page": {"type": "integer", "default": 0}
            }}
        }
    ])
}

impl Server {
    pub fn handle(&self, msg: &Value) -> Option<Value> {
        let method = msg.get("method")?.as_str()?;
        let id = msg.get("id")?.clone(); // notifications get no response
        let result: std::result::Result<Value, (i64, String)> = match method {
            "initialize" => Ok(json!({
                "protocolVersion": msg["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "frag", "version": env!("CARGO_PKG_VERSION")},
                "instructions": "Read-only history of frag sessions across agents. Turn numbers count a session's prompts (tN is the N-th user message); the transferred dialog leaves tool calls out, history_show lists them."
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tools() })),
            "tools/call" => Ok(self.call(&msg["params"])),
            _ => Err((-32601, format!("method not found: {method}"))),
        };
        Some(match result {
            Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
            Err((code, m)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": m}}),
        })
    }

    pub fn call(&self, p: &Value) -> Value {
        let name = p["name"].as_str().unwrap_or("");
        let args = &p["arguments"];
        let r = match name {
            "history_sessions" => self.sessions(args),
            "history_search" => self.search(args),
            "history_show" => self.show(args),
            "history_tool_output" => self.tool_output(args),
            "history_transfer" => self.transfer(args),
            _ => Err(anyhow!("unknown tool {name}")),
        };
        match r {
            Ok(text) => {
                // The transfer pages were cut to their size when written; every other reply is
                // capped here, whatever produced it.
                let text = if name == "history_transfer" { text } else { cap(text, Self::max_chars(args)) };
                json!({"content": [{"type": "text", "text": text}]})
            }
            Err(e) => json!({"content": [{"type": "text", "text": format!("error: {e:#}")}], "isError": true}),
        }
    }

    fn session_id(&self, args: &Value) -> Result<String> {
        let sid = match args["session"].as_str().filter(|s| !s.is_empty()).or(self.session.as_deref()) {
            Some(s) => self.store.resolve_session(s)?,
            None => bail!("no session: pass `session`"),
        };
        if self.store.session(&sid)?.status == "trashed" {
            bail!("session {} is in the trash", &sid[..8.min(sid.len())]);
        }
        Ok(sid)
    }

    fn max_chars(args: &Value) -> usize {
        let t = args["max_tokens"].as_u64().unwrap_or(DEFAULT_MAX_TOKENS).clamp(500, MAX_TOKENS_CAP);
        t as usize * CHARS_PER_TOKEN
    }

    fn sessions(&self, args: &Value) -> Result<String> {
        let limit = args["limit"].as_u64().unwrap_or(10).clamp(1, 50) as usize;
        let rows = if let Some(q) = args["query"].as_str().filter(|q| !q.trim().is_empty()) {
            let mut ids: Vec<String> = Vec::new();
            for h in self.store.search_for_agent(q, None, 200, false)? {
                if !ids.contains(&h.session_id) {
                    ids.push(h.session_id);
                }
            }
            ids.into_iter().take(limit).filter_map(|id| self.store.session(&id).ok()).collect()
        } else {
            self.store.list_sessions(&SessionFilter {
                cwd_prefix: args["cwd"].as_str().map(str::to_string),
                statuses: vec!["active".into(), "archived".into()],
                limit: Some(limit),
                ..Default::default()
            })?
        };
        let mut out = String::new();
        for s in rows {
            let chain: String = s.chain.iter().map(|a| a.as_str()).collect::<Vec<_>>().join("→");
            out.push_str(&format!("{} | {} | {} | {} | {} turns\n", &s.id[..8.min(s.id.len())], chain, s.title, s.cwd, s.turns));
        }
        Ok(if out.is_empty() { "no sessions".into() } else { out })
    }

    fn search(&self, args: &Value) -> Result<String> {
        let q = args["query"].as_str().context("query is required")?;
        let limit = args["limit"].as_u64().unwrap_or(10).clamp(1, 50) as usize;
        let scope = if args["all_sessions"].as_bool().unwrap_or(false) {
            None
        } else if args["session"].is_string() || self.session.is_some() {
            Some(self.session_id(args)?)
        } else {
            None
        };
        // Sessions hidden as noise are searched only when named.
        let hits = self.store.search_for_agent(q, scope.as_deref(), limit, scope.is_some())?;
        if hits.is_empty() {
            return Ok("no matches".into());
        }
        Ok(hits
            .iter()
            .map(|h| format!("{} t{} {}: {}", &h.session_id[..8.min(h.session_id.len())], h.turn, h.kind.as_str(), snippet(&h.snippet)))
            .collect::<Vec<_>>()
            .join("\n"))
    }

    /// Items of global turns `a..=b`: (global turn, kind, text, tool name, marker, output, error).
    fn turn_items(&self, sid: &str, a: i64, b: i64) -> Result<Vec<TurnItem>> {
        let segs = self.store.session_segments(sid)?;
        let numbers = self.store.turn_numbers(&segs)?;
        let mut st = self.store.conn.prepare_cached(
            "SELECT turn, kind, text, tool_name, marker, tool_output, tool_error
             FROM items WHERE segment_id=?1 AND turn BETWEEN ?2 AND ?3 ORDER BY ord",
        )?;
        // (block order, item): segments interleave by time (`Store::turn_numbers`).
        let mut out: Vec<(usize, TurnItem)> = Vec::new();
        for seg in &segs {
            // The segment-local turns in a..=b: one run, as a segment keeps its own order.
            let local: Vec<i64> =
                numbers.iter().filter(|((s, _), (g, _))| *s == seg.id && (a..=b).contains(g)).map(|((_, t), _)| *t).collect();
            let (Some(&lo), Some(&hi)) = (local.iter().min(), local.iter().max()) else { continue };
            let rows = st.query_map(rusqlite::params![seg.id, lo, hi], |r| {
                Ok(TurnItem {
                    turn: r.get(0)?,
                    kind: r.get(1)?,
                    text: r.get(2)?,
                    tool: r.get(3)?,
                    marker: r.get(4)?,
                    output: r.get(5)?,
                    error: r.get::<_, Option<i64>>(6)?.unwrap_or(0) != 0,
                })
            })?;
            for r in rows {
                let mut r = r?;
                if let Some(&(g, block)) = numbers.get(&(seg.id.clone(), r.turn)).filter(|(g, _)| (a..=b).contains(g)) {
                    r.turn = g;
                    out.push((block, r));
                }
            }
        }
        // Stable: a block keeps its items in order.
        out.sort_by_key(|(block, _)| *block);
        Ok(out.into_iter().map(|(_, r)| r).collect())
    }

    fn show(&self, args: &Value) -> Result<String> {
        let sid = self.session_id(args)?;
        let (a, b) = parse_range(args["turns"].as_str().context("turns is required")?)?;
        // parse_range gives 0 <= a <= b, so this cannot overflow.
        if b - a >= MAX_TURN_SPAN {
            bail!("range too large: at most {MAX_TURN_SPAN} turns per call");
        }
        let with_tools = args["include_tools"].as_bool().unwrap_or(true);
        let budget = Self::max_chars(args);
        let items = self.turn_items(&sid, a, b)?;
        if items.is_empty() {
            return Ok(format!("no items in t{a}-t{b}"));
        }
        // First pass: dialog and markers; second: share the rest among tool outputs.
        let mut lines: Vec<(String, Option<String>)> = Vec::new();
        let mut used = 0usize;
        let mut tool_n = 0usize;
        let mut last_turn = -1;
        let mut k = 0;
        for it in &items {
            if it.turn != last_turn {
                last_turn = it.turn;
                k = 0;
            }
            match it.kind.as_str() {
                "user" | "assistant" | "compact_summary" => {
                    let who = if it.kind == "assistant" { "agent" } else if it.kind == "user" { "user" } else { "summary" };
                    let line = format!("t{} {who}: {}", it.turn, clip(it.text.as_deref().unwrap_or(""), 6000));
                    used += line.len() + 1;
                    lines.push((line, None));
                }
                "tool" if with_tools => {
                    k += 1;
                    let flag = if it.error { " !" } else { "" };
                    let marker = it.marker.as_deref().unwrap_or("");
                    let rest = marker.split_once(' ').map(|x| x.1).unwrap_or("");
                    let line = format!("[t{}#{k} {}{flag}] {rest}", it.turn, it.tool.as_deref().unwrap_or("tool"));
                    used += line.len() + 1;
                    tool_n += 1;
                    lines.push((line, Some(it.output.clone().unwrap_or_default())));
                }
                _ => {}
            }
        }
        let per_tool = budget.saturating_sub(used).checked_div(tool_n).unwrap_or(0);
        let notice = format!("\n[truncated: true; cut at the {budget}-char cap; request a narrower range]");
        let room = budget.saturating_sub(notice.len());
        let mut out = String::new();
        for (line, output) in lines {
            if out.len() + line.len() + 1 > room {
                out.push_str(&notice);
                break;
            }
            out.push_str(&line);
            out.push('\n');
            if let Some(o) = output.filter(|o| !o.is_empty()) {
                // Its share, but never more than what is left.
                let cap = per_tool.max(200).min(room.saturating_sub(out.len()));
                if cap >= 40 {
                    out.push_str(&indent(&head_tail(&o, cap)));
                    out.push('\n');
                }
            }
        }
        Ok(out)
    }

    fn tool_output(&self, args: &Value) -> Result<String> {
        let sid = self.session_id(args)?;
        let r = args["ref"].as_str().context("ref is required")?;
        let (turn, k) = r
            .trim_start_matches('t')
            .split_once('#')
            .and_then(|(t, k)| Some((i64::from(t.parse::<u32>().ok()?), k.parse::<usize>().ok()?)))
            .context("ref must look like t58#2")?;
        let item = self
            .turn_items(&sid, turn, turn)?
            .into_iter()
            .filter(|i| i.kind == "tool")
            .nth(k.saturating_sub(1))
            .with_context(|| format!("no tool call {r}"))?;
        let text = item.output.unwrap_or_default();
        let chars: Vec<char> = text.chars().collect();
        let offset = args["offset"].as_u64().unwrap_or(0) as usize;
        if offset >= chars.len() {
            return Ok(format!("offset {offset} is past the end ({} chars)", chars.len()));
        }
        let head = format!("{} {}\n", r, item.marker.unwrap_or_default());
        // The page fits the cap with its header and position line (under 80 chars).
        let take = Self::max_chars(args).saturating_sub(head.chars().count() + 80).max(100);
        let end = offset.saturating_add(take).min(chars.len());
        let slice: String = chars[offset..end].iter().collect();
        let tail = if end < chars.len() { format!("\n[chars {offset}-{end} of {}; next offset {end}]", chars.len()) } else { format!("\n[chars {offset}-{end} of {}; end]", chars.len()) };
        Ok(format!("{head}{slice}{tail}"))
    }

    fn transfer(&self, args: &Value) -> Result<String> {
        // Only the handoff of the session this server was launched for: no `session` argument.
        let sid = match self.session.as_deref() {
            Some(s) => self.store.resolve_session(s)?,
            None => bail!("history_transfer works only in a session frag launched"),
        };
        if self.store.session(&sid)?.status == "trashed" {
            bail!("session {} is in the trash", &sid[..8.min(sid.len())]);
        }
        let receipt_dir = self.agy_seed.map(|id| crate::transfer_run::agy_seed_dir(&self.paths, &sid, id));
        let file = match &receipt_dir {
            Some(dir) => dir.join("pages.json"),
            None => self.paths.transfers.join(format!("{sid}.pages.json")),
        };
        let pages: Vec<String> = serde_json::from_str(
            &std::fs::read_to_string(&file).with_context(|| format!("no seeded transfer for session {sid}"))?,
        )?;
        let page = args["page"].as_u64().unwrap_or(0) as usize;
        let text = pages.get(page).with_context(|| format!("page {page} does not exist ({} pages)", pages.len()))?;
        if let Some(dir) = receipt_dir {
            match crate::adapters::create_private(&dir.join(format!("{page}.read"))) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        let status = if page + 1 >= pages.len() {
            format!("[page {}/{}; done]", page + 1, pages.len())
        } else {
            format!("[page {}/{}; call history_transfer with page={}]", page + 1, pages.len(), page + 1)
        };
        Ok(format!("{text}\n\n{status}"))
    }
}

struct TurnItem {
    turn: i64,
    kind: String,
    text: Option<String>,
    tool: Option<String>,
    marker: Option<String>,
    output: Option<String>,
    error: bool,
}

pub fn parse_range(s: &str) -> Result<(i64, i64)> {
    let s = s.trim().trim_start_matches('t');
    let (a, b) = match s.split_once('-') {
        Some((a, b)) => (a.trim().trim_start_matches('t').parse()?, b.trim().trim_start_matches('t').parse()?),
        None => {
            let n: i64 = s.parse()?;
            (n, n)
        }
    };
    if a < 0 || b < a {
        bail!("invalid turn range '{s}'");
    }
    Ok((a, b))
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}… [{} more chars]", s.chars().take(max).collect::<String>(), s.chars().count() - max)
    }
}

/// Keeps the head and tail of a long text.
fn head_tail(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    let h = max * 2 / 3;
    let t = max - h;
    let head: String = s.chars().take(h).collect();
    let tail: String = s.chars().skip(n - t).collect();
    format!("{head}\n… [{} chars omitted; use history_tool_output] …\n{tail}", n - h - t)
}

fn indent(s: &str) -> String {
    s.lines().map(|l| format!("    {l}")).collect::<Vec<_>>().join("\n")
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A search snippet on one line, at most 200 chars.
fn snippet(s: &str) -> String {
    let s = one_line(s);
    if s.chars().count() <= 200 { s } else { format!("{}…", s.chars().take(199).collect::<String>()) }
}

/// Cuts a reply to `max` chars; the end says it was cut.
fn cap(text: String, max: usize) -> String {
    if text.chars().count() <= max {
        return text;
    }
    let note = format!("\n[truncated: true; cut at {max} chars; request a narrower range or a smaller max_tokens]");
    let mut s: String = text.chars().take(max.saturating_sub(note.chars().count())).collect();
    s.push_str(&note);
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AgentKind, ItemKind, ParsedItem, SegmentMeta, ToolCall, ToolOutput};
    use crate::store::SegmentUpsert;

    fn server() -> (Server, String, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();
        let meta = SegmentMeta::default();
        let seg = store
            .upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "n1", transcript_path: "/n1", cwd: "/w", meta: &meta })
            .unwrap();
        let mut items = Vec::new();
        for t in 1..=3 {
            items.push(ParsedItem { source_ref: format!("u{t}"), kind: ItemKind::User, text: Some(format!("question {t} about pelican")), tool: None, ts: None, starts_turn: true });
            items.push(ParsedItem {
                source_ref: format!("c{t}"),
                kind: ItemKind::Tool,
                text: None,
                tool: Some(ToolCall { call_id: format!("call{t}"), name: "Bash".into(), input: "{}".into(), marker: format!("Bash cargo check {t}"), ..Default::default() }),
                ts: None,
                starts_turn: false,
            });
            items.push(ParsedItem { source_ref: format!("a{t}"), kind: ItemKind::Assistant, text: Some(format!("answer {t}")), tool: None, ts: None, starts_turn: false });
        }
        store.insert_items(&seg, &items).unwrap();
        store.apply_outputs(&seg, &[ToolOutput { call_id: "call2".into(), output: "x".repeat(50_000), is_error: true }]).unwrap();
        store.refresh_segment_stats(&seg).unwrap();
        let sid = store.ensure_session_for_segment(&seg).unwrap();
        (Server { store, paths, session: Some(sid.clone()), agy_seed: None }, sid, dir)
    }

    fn text(v: &Value) -> String {
        v["content"][0]["text"].as_str().unwrap().to_string()
    }

    #[test]
    fn protocol_basics() {
        let (s, _, _d) = server();
        let init = s.handle(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}})).unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "frag");
        assert!(s.handle(&json!({"jsonrpc":"2.0","method":"notifications/initialized"})).is_none());
        let list = s.handle(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 5);
        let err = s.handle(&json!({"jsonrpc":"2.0","id":3,"method":"nope"})).unwrap();
        assert_eq!(err["error"]["code"], -32601);
    }

    #[test]
    fn show_caps_output_and_tool_output_paginates() {
        let (s, _, _d) = server();
        let out = text(&s.call(&json!({"name":"history_show","arguments":{"turns":"1-3","max_tokens":1000}})));
        assert!(out.contains("t2 user: question 2"));
        assert!(out.contains("[t2#1 Bash !] cargo check 2"));
        assert!(out.len() < 3500, "capped: {}", out.len());
        let page = text(&s.call(&json!({"name":"history_tool_output","arguments":{"ref":"t2#1","max_tokens":500}})));
        assert!(page.contains("next offset") && page.chars().count() <= 1500, "{}", page.chars().count());
        let hits = text(&s.call(&json!({"name":"history_search","arguments":{"query":"pelican"}})));
        assert_eq!(hits.lines().count(), 3);
        let bad = s.call(&json!({"name":"history_show","arguments":{"turns":"1-100"}}));
        assert_eq!(bad["isError"], true);
    }

    fn said(r: &str, text: &str, ts: i64) -> ParsedItem {
        ParsedItem { source_ref: r.into(), kind: ItemKind::User, text: Some(text.into()), tool: None, ts: Some(ts), starts_turn: true }
    }

    #[test]
    fn show_numbers_turns_by_the_time_they_began() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();
        let meta = SegmentMeta::default();
        let a = store.upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "a", transcript_path: "/a", cwd: "/w", meta: &meta }).unwrap();
        let b = store.upsert_segment(&SegmentUpsert { agent: AgentKind::Codex, native_id: "b", transcript_path: "/b", cwd: "/w", meta: &meta }).unwrap();
        // b's turn came between a's two turns.
        store.insert_items(&a, &[said("1", "first", 100), said("2", "third", 300)]).unwrap();
        store.insert_items(&b, &[said("1", "second", 200)]).unwrap();
        store.refresh_segment_stats(&a).unwrap();
        store.refresh_segment_stats(&b).unwrap();
        let sid = store.ensure_session_for_segment(&a).unwrap();
        store.attach_segment(&b, &sid).unwrap();
        let s = Server { store, paths, session: Some(sid), agy_seed: None };
        let out = text(&s.call(&json!({"name":"history_show","arguments":{"turns":"1-3"}})));
        let at = |w: &str| out.find(w).unwrap_or_else(|| panic!("{w}: {out}"));
        assert!(at("t1 user: first") < at("t2 user: second") && at("t2 user: second") < at("t3 user: third"), "{out}");
        let one = text(&s.call(&json!({"name":"history_show","arguments":{"turns":"2"}})));
        assert!(one.contains("t2 user: second") && !one.contains("first") && !one.contains("third"), "{one}");
    }

    #[test]
    fn transfer_pages() {
        let (s, sid, _d) = server();
        std::fs::write(s.paths.transfers.join(format!("{sid}.pages.json")), r#"["one","two"]"#).unwrap();
        assert!(text(&s.call(&json!({"name":"history_transfer","arguments":{}}))).contains("page=1"));
        assert!(text(&s.call(&json!({"name":"history_transfer","arguments":{"page":1}}))).contains("done"));
        // Another session's handoff is out of reach, even by name.
        let other = s.store.create_session("other", "/w", "frag").unwrap();
        std::fs::write(s.paths.transfers.join(format!("{other}.pages.json")), r#"["secret"]"#).unwrap();
        let r = text(&s.call(&json!({"name":"history_transfer","arguments":{"session":other}})));
        assert!(!r.contains("secret"), "{r}");
        let unbound = Server { store: Store::open_in_memory().unwrap(), paths: s.paths.clone(), session: None, agy_seed: None };
        assert_eq!(unbound.call(&json!({"name":"history_transfer","arguments":{"session":other}}))["isError"], true);
    }

    #[test]
    fn hard_caps_and_bounds() {
        let (s, sid, _d) = server();
        // Reasoning stays local.
        let seg = s.store.session_segments(&sid).unwrap()[0].id.clone();
        let thought = ParsedItem { source_ref: "r1".into(), kind: ItemKind::Reasoning, text: Some("secret pelican plan".into()), tool: None, ts: None, starts_turn: false };
        s.store.insert_items(&seg, &[thought]).unwrap();
        let hits = text(&s.call(&json!({"name":"history_search","arguments":{"query":"secret"}})));
        assert!(!hits.contains("secret pelican plan"), "{hits}");
        assert!(s.store.search("secret", None, 10, true).unwrap().is_empty(), "local search covers the dialog only");
        // Extreme numbers are errors, not panics.
        for args in [json!({"turns":"0-9223372036854775807"}), json!({"turns":"9223372036854775807"})] {
            let r = s.call(&json!({"name":"history_show","arguments":args}));
            assert!(r["content"][0]["text"].is_string());
        }
        let r = s.call(&json!({"name":"history_tool_output","arguments":{"ref":"t-9223372036854775808#1"}}));
        assert_eq!(r["isError"], true);
        let r = text(&s.call(&json!({"name":"history_tool_output","arguments":{"ref":"t2#1","offset":u64::MAX}})));
        assert!(r.contains("past the end"), "{r}");
        // The cap holds for a tool output in a small budget too.
        let out = text(&s.call(&json!({"name":"history_show","arguments":{"turns":"1-3","max_tokens":500}})));
        assert!(out.chars().count() <= 1500, "{}", out.chars().count());
        assert_eq!(cap("x".repeat(5000), 1000).chars().count(), 1000);
    }

    #[test]
    fn trashed_session_is_rejected() {
        let (s, sid, _d) = server();
        s.store.set_status(&sid, "trashed").unwrap();
        let r = s.call(&json!({"name":"history_show","arguments":{"turns":"1"}}));
        assert_eq!(r["isError"], true);
        assert!(text(&r).contains("trash"), "{}", text(&r));
        let r = s.call(&json!({"name":"history_transfer","arguments":{"page":0}}));
        assert_eq!(r["isError"], true);
        assert!(text(&r).contains("trash"), "{}", text(&r));
    }

    #[test]
    fn ranges() {
        assert_eq!(parse_range("58").unwrap(), (58, 58));
        assert_eq!(parse_range("t120-t140").unwrap(), (120, 140));
        assert!(parse_range("9-3").is_err());
    }
}
