//! MCP server over stdio (SPEC §11): session history and shared memory tools for agents launched
//! by frag. Newline-delimited JSON-RPC 2.0. Every output is hard-capped.

use crate::config::{self, AccessRole, AutoPublishMode, Config, Paths};
use crate::memory::{QueryOpts, WriteNoteReq, index as memory_index, resolve_project};
use crate::model::AgentKind;
use crate::store::{SessionFilter, SharedSessionCacheRow, Store};
use crate::workspace::{
    self, PublishNoteInput, RemoteNoteRecord, RemoteSessionRecord, RemoteSessionSummary,
    RemoteSessionTurn, RemoteTopicBrief,
};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::PathBuf;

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
    let cfg = Config::load(&paths)?;
    let store = Store::open(&paths.db)?;
    let agent = std::env::var("FRAG_AGENT")
        .ok()
        .and_then(|v| AgentKind::parse(&v.trim().to_ascii_lowercase()))
        .or_else(|| std::env::var_os("FRAG_AGY_MCP").map(|_| AgentKind::Agy));
    let cwd = std::env::var_os("FRAG_CWD")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let agy_seed = if std::env::var_os("FRAG_AGY_MCP").is_some() {
        std::env::var("FRAG_AGY_SEED").ok().and_then(|id| uuid::Uuid::try_parse(&id).ok())
    } else {
        None
    };
    let server = Server { store, paths, cfg, session, agent, cwd, agy_seed };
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
    pub cfg: Config,
    /// Current frag session (from `frag mcp --session <id>`).
    pub session: Option<String>,
    pub agent: Option<AgentKind>,
    pub cwd: Option<PathBuf>,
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
        },
        {
            "name": "memory_query",
            "description": "Search shared curated and episodic memory notes (project-aware, workspace-aware, retention-ranked, diacritic-insensitive). Returns compact hits; use memory_read for full body.",
            "inputSchema": {"type": "object", "required": ["query"], "properties": {
                "query": {"type": "string"},
                "scope": {"type": "string", "enum": ["auto", "project", "global", "all"], "default": "auto"},
                "workspace": {"type": "string", "default": "auto", "description": "auto (personal + bound team workspaces), personal, all, or workspace name"},
                "topic": {"type": "string", "description": "Optional topic slug filter"},
                "kind": {"type": "string", "enum": ["fact", "decision", "gotcha", "procedure", "rule", "episode"]},
                "limit": {"type": "integer", "default": 8, "description": "Max hits (1..20)"},
                "include_stale": {"type": "boolean", "default": false},
                "include_archive": {"type": "boolean", "default": false},
                "max_tokens": {"type": "integer", "default": 4000, "description": "Output cap, at most 20000"}
            }}
        },
        {
            "name": "memory_read",
            "description": "Read full content and metadata of a memory note by id, relative path, or unique stem.",
            "inputSchema": {"type": "object", "required": ["id"], "properties": {
                "id": {"type": "string", "description": "Note id, relative path, or unique stem"},
                "max_tokens": {"type": "integer", "default": 4000, "description": "Output cap, at most 20000"}
            }}
        },
        {
            "name": "memory_write",
            "description": "Write a durable curated memory note (personal local file or remote team workspace via Gate 1 privacy firewall). Defaults to kind=fact, scope=project, workspace=personal, pinned=true.",
            "inputSchema": {"type": "object", "required": ["title", "body"], "properties": {
                "title": {"type": "string"},
                "body": {"type": "string"},
                "kind": {"type": "string", "enum": ["fact", "decision", "gotcha", "procedure", "rule"], "default": "fact"},
                "scope": {"type": "string", "default": "project", "description": "project (default), global, or project:<slug>"},
                "workspace": {"type": "string", "default": "personal", "description": "personal (default), auto (bound writable workspace for cwd), or remote workspace name"},
                "topics": {"type": "array", "items": {"type": "string"}, "description": "Topic slugs (used for topic briefs and remote workspace notes)"},
                "description": {"type": "string"},
                "tags": {"type": "array", "items": {"type": "string"}},
                "agent": {"type": "string", "enum": ["any", "claude", "codex", "agy"]},
                "pinned": {"type": "boolean", "default": true},
                "supersedes": {"type": "array", "items": {"type": "string"}}
            }}
        },
        {
            "name": "memory_feedback",
            "description": "Record feedback or update lifecycle state of a memory note (helpful, not_helpful, pin, unpin, archive, restore).",
            "inputSchema": {"type": "object", "required": ["id", "signal"], "properties": {
                "id": {"type": "string", "description": "Note id, relative path, or unique stem"},
                "signal": {"type": "string", "enum": ["helpful", "not_helpful", "pin", "unpin", "archive", "restore"]}
            }}
        },
        {
            "name": "memory_topic",
            "description": "Return a structured topic brief (team rules/invariants, decisions, gotchas, procedures, facts).",
            "inputSchema": {"type": "object", "required": ["topic"], "properties": {
                "topic": {"type": "string", "description": "Topic slug"},
                "workspace": {"type": "string", "description": "Optional workspace name (defaults to bound workspace or local cache)"},
                "max_tokens": {"type": "integer", "default": 4000, "description": "Output cap, at most 20000"}
            }}
        },
        {
            "name": "workspace_sessions",
            "description": "List shared session snapshots in a remote team workspace (read-only view; never modifies private chats).",
            "inputSchema": {"type": "object", "required": ["workspace"], "properties": {
                "workspace": {"type": "string", "description": "Remote workspace name"},
                "topic": {"type": "string", "description": "Optional topic slug filter"},
                "max_tokens": {"type": "integer", "default": 4000, "description": "Output cap, at most 20000"}
            }}
        },
        {
            "name": "workspace_session_read",
            "description": "Read a shared session snapshot (turns, summary, lock status) from a remote team workspace or local cache.",
            "inputSchema": {"type": "object", "required": ["workspace", "id"], "properties": {
                "workspace": {"type": "string", "description": "Remote workspace name"},
                "id": {"type": "string", "description": "Shared session snapshot id"},
                "max_tokens": {"type": "integer", "default": 4000, "description": "Output cap, at most 20000"}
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
                "instructions": "Session history (history_*), shared/team memory (memory_query, memory_read, memory_write, memory_feedback, memory_topic), and read-only team shared sessions (workspace_sessions, workspace_session_read) across frag agents. Turn numbers count a session's prompts (tN is the N-th user message); the transferred dialog leaves tool calls out, history_show lists them."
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
            "memory_query" => self.memory_query(args),
            "memory_read" => self.memory_read(args),
            "memory_write" => self.memory_write(args),
            "memory_feedback" => self.memory_feedback(args),
            "memory_topic" => self.memory_topic(args),
            "workspace_sessions" => self.workspace_sessions(args),
            "workspace_session_read" => self.workspace_session_read(args),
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

    fn effective_cwd(&self) -> Option<PathBuf> {
        if let Some(cwd) = self.cwd.as_ref().filter(|p| !p.as_os_str().is_empty()) {
            return Some(cwd.clone());
        }
        if let Some(sid) = self.session.as_deref()
            && let Ok(resolved) = self.store.resolve_session(sid)
            && let Ok(sess) = self.store.session(&resolved)
            && !sess.cwd.trim().is_empty()
        {
            return Some(PathBuf::from(sess.cwd));
        }
        std::env::current_dir().ok()
    }

    fn memory_query(&self, args: &Value) -> Result<String> {
        let q = args["query"].as_str().map(str::trim).filter(|s| !s.is_empty()).context("query is required")?;
        let scope = args["scope"].as_str().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("auto").to_ascii_lowercase();
        if !matches!(scope.as_str(), "auto" | "project" | "global" | "all") {
            bail!("invalid scope '{scope}' (expected auto, project, global, or all)");
        }
        let workspace = args["workspace"].as_str().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("auto").to_string();
        let topic = args["topic"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let kind = args["kind"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let limit = args["limit"].as_u64().unwrap_or(8).clamp(1, 20) as usize;
        let include_stale = args["include_stale"].as_bool().unwrap_or(false);
        let include_archive = args["include_archive"].as_bool().unwrap_or(false);

        memory_index::sync(&self.store, &self.paths, &self.cfg)?;
        let hits = memory_index::query(
            &self.store,
            &self.paths,
            &self.cfg,
            &QueryOpts {
                query: q.to_string(),
                cwd: self.effective_cwd(),
                scope,
                agent: self.agent,
                kind,
                topic,
                workspace,
                limit,
                include_stale,
                include_archive,
                log_access: true,
            },
        )?;
        if hits.is_empty() {
            return Ok("no matches".into());
        }
        let mut out = Vec::with_capacity(hits.len());
        for h in hits {
            let desc = one_line(&h.description);
            let rule_badge = if h.kind.eq_ignore_ascii_case("rule") {
                "[TEAM RULE / INVARIANT] "
            } else {
                ""
            };
            let ws_badge = if !h.workspace.eq_ignore_ascii_case("personal") {
                let author = if h.author.trim().is_empty() { "member" } else { h.author.trim() };
                format!(" [ws:{} · @{author}]", h.workspace)
            } else {
                String::new()
            };
            let mut line = if desc.is_empty() {
                format!("{rule_badge}[{}]{ws_badge} ({}, {}, score {:.2}) {}", h.id, h.kind, h.scope, h.score, one_line(&h.title))
            } else {
                format!("{rule_badge}[{}]{ws_badge} ({}, {}, score {:.2}) {} — {}", h.id, h.kind, h.scope, h.score, one_line(&h.title), desc)
            };
            line.push_str(&format!("\n  path: {}  snippet: {}", h.path, snippet(&h.snippet)));
            if let Some(parent) = &h.linked_from {
                line.push_str(&format!("\n  linked from: {}", one_line(parent)));
            }
            if !h.links.is_empty() {
                line.push_str(&format!("\n  links: {}", h.links.join(", ")));
            }
            out.push(line);
        }
        Ok(out.join("\n"))
    }

    fn memory_read(&self, args: &Value) -> Result<String> {
        let id = args["id"].as_str().map(str::trim).filter(|s| !s.is_empty()).context("id is required")?;
        memory_index::sync(&self.store, &self.paths, &self.cfg)?;
        let d = memory_index::read_note(&self.store, &self.paths, &self.cfg, id, true)?;
        let mut out = format!(
            "id: {}\npath: {}\ntitle: {}\nkind: {} | scope: {} | agent: {} | pinned: {} | status: {}\n",
            d.hit.id,
            d.hit.path,
            one_line(&d.hit.title),
            d.hit.kind,
            d.hit.scope,
            d.hit.agent,
            d.hit.pinned,
            d.hit.status,
        );
        if !d.hit.workspace.eq_ignore_ascii_case("personal") || !d.hit.author.trim().is_empty() {
            let author = if d.hit.author.trim().is_empty() { "member" } else { d.hit.author.trim() };
            out.push_str(&format!(
                "workspace: {} | author: @{} | confirmations: {}\n",
                d.hit.workspace, author, d.hit.confirmations
            ));
        }
        if !d.topics.is_empty() {
            out.push_str(&format!("topics: {}\n", d.topics.join(", ")));
        }
        if !d.tags.is_empty() {
            out.push_str(&format!("tags: {}\n", d.tags.join(", ")));
        }
        if !d.outgoing.is_empty() {
            out.push_str(&format!("links: {}\n", d.outgoing.join(", ")));
        }
        if !d.backlinks.is_empty() {
            out.push_str(&format!("backlinks: {}\n", d.backlinks.join(", ")));
        }
        out.push('\n');
        out.push_str(d.body.trim_end());
        Ok(out)
    }

    fn memory_write(&self, args: &Value) -> Result<String> {
        let title = args["title"].as_str().map(str::trim).filter(|s| !s.is_empty()).context("title is required")?;
        let body = args["body"].as_str().context("body is required")?;
        if body.trim().is_empty() {
            bail!("body is required");
        }
        let kind = args["kind"].as_str().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("fact").to_ascii_lowercase();
        if !matches!(kind.as_str(), "fact" | "decision" | "gotcha" | "procedure" | "rule") {
            bail!("invalid kind '{kind}' (expected fact, decision, gotcha, procedure, or rule)");
        }
        let scope = args["scope"].as_str().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("project").to_string();
        let workspace_arg = args["workspace"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("personal");
        let topics = string_list(&args["topics"], "topics")?;
        let description = args["description"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let tags = string_list(&args["tags"], "tags")?;
        let agent = match args["agent"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => {
                let lower = raw.to_ascii_lowercase();
                if !matches!(lower.as_str(), "any" | "claude" | "codex" | "agy") {
                    bail!("invalid agent '{raw}' (expected any, claude, codex, or agy)");
                }
                Some(lower)
            }
            None => None,
        };
        let pinned = args["pinned"].as_bool().unwrap_or(true);
        let supersedes = string_list(&args["supersedes"], "supersedes")?;

        let remote_ws: Option<String> = if workspace_arg.eq_ignore_ascii_case("personal") {
            None
        } else if workspace_arg.eq_ignore_ascii_case("auto") {
            self.effective_cwd().and_then(|dir| {
                let proj = resolve_project(&dir, &self.paths.home);
                self.cfg
                    .workspaces_for_project(&proj.keys)
                    .into_iter()
                    .find(|w| {
                        w.auto_publish != AutoPublishMode::Manual
                            && matches!(AccessRole::parse(&w.role), Some(AccessRole::Rw | AccessRole::Admin))
                    })
                    .map(|w| w.name.clone())
            })
        } else {
            Some(workspace_arg.to_string())
        };

        if let Some(ws_name) = remote_ws {
            let projects = if let Some(proj) = scope.strip_prefix("project:") {
                vec![proj.to_string()]
            } else if scope.eq_ignore_ascii_case("project") {
                self.effective_cwd()
                    .map(|d| resolve_project(&d, &self.paths.home).slug)
                    .filter(|s| !s.is_empty())
                    .into_iter()
                    .collect()
            } else {
                Vec::new()
            };
            let outcome = workspace::publish_note(
                &self.store,
                &self.paths,
                &self.cfg,
                &ws_name,
                PublishNoteInput {
                    title: title.to_string(),
                    description: description.unwrap_or_default(),
                    body: body.to_string(),
                    kind,
                    topics,
                    tags,
                    projects,
                    supersedes,
                    redact: false,
                },
                false,
            )?;
            let note = outcome.note.context("missing published remote note record")?;
            let mut out = format!(
                "published note to workspace '{}'\nid: {}\nstatus: {}\nauthor: @{}",
                ws_name, note.id, note.status, note.author
            );
            if !note.topics.is_empty() {
                out.push_str(&format!("\ntopics: {}", note.topics.join(", ")));
            }
            if outcome.stripped_count > 0 {
                out.push_str(&format!("\nstripped: {} local path/session item(s)", outcome.stripped_count));
            }
            return Ok(out);
        }

        if !supersedes.is_empty() {
            memory_index::sync(&self.store, &self.paths, &self.cfg)?;
        }
        let req = WriteNoteReq {
            title: title.to_string(),
            body: body.to_string(),
            kind,
            scope,
            cwd: self.effective_cwd(),
            description,
            topics,
            tags,
            agent,
            pinned,
            supersedes,
            origin_session: self.session.clone(),
        };
        let res = memory_index::write_note(&self.store, &self.paths, &self.cfg, &req)?;
        let mut out = format!("saved memory note\nid: {}\npath: {}", res.id, res.rel_path);
        if !res.superseded.is_empty() {
            out.push_str(&format!("\nsuperseded: {}", res.superseded.join(", ")));
        }
        if res.redacted > 0 {
            out.push_str(&format!("\nwarning: redacted {} secret(s)", res.redacted));
        }
        Ok(out)
    }

    fn memory_feedback(&self, args: &Value) -> Result<String> {
        let id = args["id"].as_str().map(str::trim).filter(|s| !s.is_empty()).context("id is required")?;
        let signal = args["signal"].as_str().map(str::trim).filter(|s| !s.is_empty()).context("signal is required")?;
        memory_index::sync(&self.store, &self.paths, &self.cfg)?;
        memory_index::apply_feedback(&self.store, &self.paths, &self.cfg, id, signal)
    }

    fn memory_topic(&self, args: &Value) -> Result<String> {
        let topic = args["topic"].as_str().map(str::trim).filter(|s| !s.is_empty()).context("topic is required")?;
        let ws_opt = args["workspace"].as_str().map(str::trim).filter(|s| !s.is_empty());

        let remote_cfg = ws_opt.and_then(|name| {
            if name.eq_ignore_ascii_case("personal") {
                None
            } else {
                self.cfg
                    .workspaces
                    .remote
                    .iter()
                    .find(|w| w.name.eq_ignore_ascii_case(name))
            }
        }).or_else(|| {
            if ws_opt.is_some() {
                None
            } else {
                self.effective_cwd()
                    .and_then(|d| {
                        let proj = resolve_project(&d, &self.paths.home);
                        self.cfg.workspaces_for_project(&proj.keys).into_iter().next()
                    })
                    .or_else(|| self.cfg.workspaces.remote.first())
            }
        });

        let brief = if let Some(ws) = remote_cfg {
            let tokens = config::load_workspace_tokens(&self.paths);
            if let Some(tok) = tokens.get(&ws.name) {
                match workspace::fetch_topic_brief(&self.store, ws, tok, topic) {
                    Ok(b) => b,
                    Err(err) => {
                        let cached = workspace::local_topic_brief(&self.store, Some(&ws.name), topic)?;
                        if cached.is_empty() {
                            return Err(err);
                        }
                        cached
                    }
                }
            } else {
                workspace::local_topic_brief(&self.store, Some(&ws.name), topic)?
            }
        } else {
            workspace::local_topic_brief(&self.store, ws_opt, topic)?
        };

        if brief.is_empty() {
            return Ok(format!("no notes found for topic '{topic}'"));
        }
        Ok(format_topic_brief(&brief, ws_opt))
    }

    fn workspace_sessions(&self, args: &Value) -> Result<String> {
        let ws_name = args["workspace"].as_str().map(str::trim).filter(|s| !s.is_empty()).context("workspace is required")?;
        let topic = args["topic"].as_str().map(str::trim).filter(|s| !s.is_empty());

        let has_remote_token = self
            .cfg
            .workspaces
            .remote
            .iter()
            .any(|w| w.name.eq_ignore_ascii_case(ws_name))
            && config::load_workspace_tokens(&self.paths).contains_key(ws_name);

        let rows: Vec<RemoteSessionSummary> = if has_remote_token {
            match workspace::list_remote_sessions(&self.store, &self.paths, &self.cfg, ws_name, topic) {
                Ok(list) => list,
                Err(err) => {
                    let cached = cached_session_summaries(&self.store, ws_name, topic)?;
                    if cached.is_empty() {
                        return Err(err);
                    }
                    cached
                }
            }
        } else {
            cached_session_summaries(&self.store, ws_name, topic)?
        };

        if rows.is_empty() {
            return Ok(format!("no shared sessions in workspace '{ws_name}'"));
        }
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let lock_str = match r.locked_by.as_deref() {
                Some(by) if !by.is_empty() => format!("locked:@{by}"),
                _ => "unlocked".to_string(),
            };
            let author = if r.shared_by.is_empty() { "member" } else { &r.shared_by };
            let topics_str = if r.topics.is_empty() {
                "-".to_string()
            } else {
                r.topics.join(",")
            };
            let mut line = format!(
                "{} | {} | {} | @{author} | v{} | {} turns | {} | topics: {}",
                r.id, r.access_mode, one_line(&r.title), r.version, r.turn_count, lock_str, topics_str
            );
            let sum = one_line(&r.summary);
            if !sum.is_empty() {
                line.push_str(&format!("\n  summary: {}", snippet(&sum)));
            }
            out.push(line);
        }
        Ok(out.join("\n"))
    }

    fn workspace_session_read(&self, args: &Value) -> Result<String> {
        let ws_name = args["workspace"].as_str().map(str::trim).filter(|s| !s.is_empty()).context("workspace is required")?;
        let id = args["id"].as_str().map(str::trim).filter(|s| !s.is_empty()).context("id is required")?;

        let has_remote_token = self
            .cfg
            .workspaces
            .remote
            .iter()
            .any(|w| w.name.eq_ignore_ascii_case(ws_name))
            && config::load_workspace_tokens(&self.paths).contains_key(ws_name);

        let rec: RemoteSessionRecord = if has_remote_token {
            match workspace::fetch_remote_session(&self.store, &self.paths, &self.cfg, ws_name, id) {
                Ok(r) => r,
                Err(err) => {
                    if let Some(row) = self
                        .store
                        .get_shared_session_cache(id)?
                        .filter(|r| r.workspace.eq_ignore_ascii_case(ws_name))
                    {
                        cache_row_to_record(&row)?
                    } else {
                        return Err(err);
                    }
                }
            }
        } else {
            let row = self
                .store
                .get_shared_session_cache(id)?
                .filter(|r| r.workspace.eq_ignore_ascii_case(ws_name))
                .with_context(|| format!("shared session '{id}' not found in workspace '{ws_name}'"))?;
            cache_row_to_record(&row)?
        };

        let author = if rec.shared_by.is_empty() { "member" } else { &rec.shared_by };
        let lock_line = match rec.locked_by.as_deref() {
            Some(by) if !by.is_empty() => format!("locked by @{by}"),
            _ => "unlocked".to_string(),
        };
        let mut out = format!(
            "id: {}\nworkspace: {}\ntitle: {}\nmode: {} | shared_by: @{} | version: {} | lock: {} | tools_included: {}\n",
            rec.id,
            ws_name,
            one_line(&rec.title),
            rec.access_mode,
            author,
            rec.version,
            lock_line,
            rec.tools_included
        );
        if !rec.topics.is_empty() {
            out.push_str(&format!("topics: {}\n", rec.topics.join(", ")));
        }
        if !rec.summary.trim().is_empty() {
            out.push_str(&format!("summary: {}\n", one_line(&rec.summary)));
        }
        out.push('\n');
        let mut turn_num = 0usize;
        for t in &rec.turns {
            if t.role.eq_ignore_ascii_case("user") || turn_num == 0 {
                turn_num += 1;
            }
            out.push_str(&format!("--- t{turn_num} {} ---\n{}\n", t.role, t.text.trim_end()));
        }
        Ok(out)
    }
}

fn format_topic_brief(brief: &RemoteTopicBrief, workspace: Option<&str>) -> String {
    let mut out = match workspace {
        Some(ws) if !ws.trim().is_empty() => format!("Topic: {} (workspace: {})\n", brief.topic, ws.trim()),
        _ => format!("Topic: {}\n", brief.topic),
    };
    let append_section = |out: &mut String, heading: &str, notes: &[RemoteNoteRecord]| {
        if notes.is_empty() {
            return;
        }
        out.push_str(&format!("\n{heading}\n"));
        for n in notes {
            let author = if n.author.trim().is_empty() { "member" } else { n.author.trim() };
            let verified = if n.verified_at.is_some() { " [verified]" } else { "" };
            let conf = if n.confirmations > 1 {
                format!(" ({} confirmations)", n.confirmations)
            } else {
                String::new()
            };
            let desc = one_line(&n.description);
            let detail = if desc.is_empty() {
                snippet(&one_line(&n.body))
            } else {
                desc
            };
            out.push_str(&format!(
                "- [{}] @{author}{verified}{conf}: {} — {}\n",
                n.id,
                one_line(&n.title),
                detail
            ));
        }
    };
    append_section(&mut out, "[TEAM RULES / INVARIANTS]", &brief.rules);
    append_section(&mut out, "[DECISIONS]", &brief.decisions);
    append_section(&mut out, "[GOTCHAS / PITFALLS]", &brief.gotchas);
    append_section(&mut out, "[PROCEDURES]", &brief.procedures);
    append_section(&mut out, "[FACTS]", &brief.facts);
    out.trim_end().to_string()
}

fn cached_session_summaries(
    store: &Store,
    ws_name: &str,
    topic: Option<&str>,
) -> Result<Vec<RemoteSessionSummary>> {
    let rows = store.list_shared_sessions_cache(Some(ws_name))?;
    let wanted_topic = topic.map(|t| t.trim().to_ascii_lowercase()).filter(|t| !t.is_empty());
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let topics: Vec<String> = serde_json::from_str(&row.topics_json).unwrap_or_default();
        if let Some(ref wt) = wanted_topic
            && !topics.iter().any(|t| t.eq_ignore_ascii_case(wt))
        {
            continue;
        }
        let turns: Vec<RemoteSessionTurn> = serde_json::from_str(&row.turns_json).unwrap_or_default();
        out.push(RemoteSessionSummary {
            id: row.id,
            workspace_id: row.workspace,
            title: row.title,
            summary: row.summary,
            topics,
            shared_by: row.shared_by,
            access_mode: row.access_mode,
            locked_by: row.locked_by,
            lock_expires_at: row.lock_expires_at.map(|ms| ms.to_string()),
            version: row.version,
            turn_count: turns.len(),
            tools_included: row.tools_included,
            created_at: row.updated_at.to_string(),
            updated_at: row.updated_at.to_string(),
        });
    }
    Ok(out)
}

fn cache_row_to_record(row: &SharedSessionCacheRow) -> Result<RemoteSessionRecord> {
    let topics: Vec<String> = serde_json::from_str(&row.topics_json).unwrap_or_default();
    let turns: Vec<RemoteSessionTurn> = serde_json::from_str(&row.turns_json)
        .context("decoding cached shared session turns")?;
    Ok(RemoteSessionRecord {
        id: row.id.clone(),
        workspace_id: row.workspace.clone(),
        title: row.title.clone(),
        summary: row.summary.clone(),
        topics,
        shared_by: row.shared_by.clone(),
        access_mode: row.access_mode.clone(),
        locked_by: row.locked_by.clone(),
        lock_expires_at: row.lock_expires_at.map(|ms| ms.to_string()),
        version: row.version,
        turns,
        tools_included: row.tools_included,
        created_at: row.updated_at.to_string(),
        updated_at: row.updated_at.to_string(),
    })
}

fn string_list(v: &Value, field: &str) -> Result<Vec<String>> {
    if v.is_null() {
        return Ok(Vec::new());
    }
    let arr = v.as_array().with_context(|| format!("{field} must be an array of strings"))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item.as_str().with_context(|| format!("{field} entries must be strings"))?.trim();
        if !s.is_empty() {
            out.push(s.to_string());
        }
    }
    Ok(out)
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
        (Server { store, paths, cfg: Config::default(), session: Some(sid.clone()), agent: None, cwd: None, agy_seed: None }, sid, dir)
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
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 12);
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
        let s = Server { store, paths, cfg: Config::default(), session: Some(sid), agent: None, cwd: None, agy_seed: None };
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
        let unbound = Server { store: Store::open_in_memory().unwrap(), paths: s.paths.clone(), cfg: Config::default(), session: None, agent: None, cwd: None, agy_seed: None };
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

    fn rpc_call(s: &Server, name: &str, arguments: Value) -> Value {
        let resp = s
            .handle(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {"name": name, "arguments": arguments}
            }))
            .unwrap();
        resp["result"].clone()
    }

    fn extract_field(reply: &str, key: &str) -> String {
        let prefix = format!("{key}: ");
        reply
            .lines()
            .find_map(|l| l.strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("missing '{prefix}' in:\n{reply}"))
            .trim()
            .to_string()
    }

    #[test]
    fn memory_write_redacts_secrets_and_supersedes() {
        let (mut s, sid, dir) = server();
        let proj = dir.path().join("Projects/alpha");
        std::fs::create_dir_all(&proj).unwrap();
        s.cwd = Some(proj);

        let first = rpc_call(
            &s,
            "memory_write",
            json!({
                "title": "Old deploy token",
                "body": "Temporary note before rotation.",
                "kind": "fact",
                "scope": "project",
                "pinned": false
            }),
        );
        assert_ne!(first["isError"], true, "{}", text(&first));
        let first_id = extract_field(&text(&first), "id");
        let first_path = extract_field(&text(&first), "path");

        let secret = "ghp_1234567890abcdefghijklmnopqrstuvwxyz";
        let written = rpc_call(
            &s,
            "memory_write",
            json!({
                "title": "Deploy token handling",
                "body": format!("Never commit {secret}; load from env instead."),
                "kind": "gotcha",
                "scope": "project",
                "description": "Token hygiene for alpha",
                "tags": ["deploy", "security"],
                "pinned": true,
                "supersedes": [first_id]
            }),
        );
        assert_ne!(written["isError"], true, "{}", text(&written));
        let reply = text(&written);
        assert!(reply.contains("warning: redacted 1 secret(s)"), "{reply}");
        assert!(reply.contains(&format!("superseded: {first_path}")), "{reply}");

        let new_path = extract_field(&reply, "path");
        let on_disk = std::fs::read_to_string(s.paths.memory_dir().join(&new_path)).unwrap();
        assert!(!on_disk.contains(secret), "secret leaked to disk: {on_disk}");
        assert!(on_disk.contains("[REDACTED]"), "expected redaction marker: {on_disk}");
        assert!(on_disk.contains(&sid), "origin_session missing: {on_disk}");
    }

    #[test]
    fn memory_query_scopes_agent_filter_and_diacritics() {
        let (mut s, _, dir) = server();
        let proj_a = dir.path().join("Projects/alpha");
        let proj_b = dir.path().join("Projects/beta");
        std::fs::create_dir_all(&proj_a).unwrap();
        std::fs::create_dir_all(&proj_b).unwrap();

        s.cwd = Some(proj_a.clone());
        let a_res = rpc_call(
            &s,
            "memory_write",
            json!({
                "title": "Prehľad úložiska alpha",
                "body": "Používa zdieľané úložisko pre rýchly štart. See [[global-note]].",
                "kind": "decision",
                "scope": "project",
                "description": "Nastavenie úložiska",
                "tags": ["storage"]
            }),
        );
        assert_ne!(a_res["isError"], true, "{}", text(&a_res));

        let claude_only = rpc_call(
            &s,
            "memory_write",
            json!({
                "title": "Claude specific úložisko hint",
                "body": "Only Claude needs this úložisko flag.",
                "kind": "fact",
                "scope": "project",
                "agent": "claude"
            }),
        );
        assert_ne!(claude_only["isError"], true, "{}", text(&claude_only));

        s.cwd = Some(proj_b);
        let b_res = rpc_call(
            &s,
            "memory_write",
            json!({
                "title": "Beta úložisko note",
                "body": "Beta uses a separate úložisko backend.",
                "kind": "fact",
                "scope": "project"
            }),
        );
        assert_ne!(b_res["isError"], true, "{}", text(&b_res));

        let g_res = rpc_call(
            &s,
            "memory_write",
            json!({
                "title": "Global note",
                "body": "Global reference for úložisko conventions.",
                "kind": "rule",
                "scope": "global"
            }),
        );
        assert_ne!(g_res["isError"], true, "{}", text(&g_res));

        // Query in project alpha as Codex: diacritic-insensitive match, project-scoped, excludes Claude-only and beta.
        s.cwd = Some(proj_a);
        s.agent = Some(AgentKind::Codex);
        let proj_hits = text(&rpc_call(
            &s,
            "memory_query",
            json!({"query": "prehlad uloziska", "scope": "project"}),
        ));
        assert!(proj_hits.contains("Prehľad úložiska alpha"), "{proj_hits}");
        assert!(proj_hits.contains("path: projects/alpha/"), "{proj_hits}");
        assert!(proj_hits.contains("snippet:"), "{proj_hits}");
        assert!(proj_hits.contains("links: notes/global-note.md"), "{proj_hits}");
        assert!(!proj_hits.contains("Claude specific"), "agent filter failed: {proj_hits}");
        assert!(!proj_hits.contains("Beta úložisko"), "project scope failed: {proj_hits}");

        // Global scope returns only global notes.
        let global_hits = text(&rpc_call(
            &s,
            "memory_query",
            json!({"query": "ulozisko", "scope": "global"}),
        ));
        assert!(global_hits.contains("Global note"), "{global_hits}");
        assert!(!global_hits.contains("Prehľad úložiska alpha"), "{global_hits}");

        // Switching agent to Claude surfaces the Claude-only note.
        s.agent = Some(AgentKind::Claude);
        let claude_hits = text(&rpc_call(
            &s,
            "memory_query",
            json!({"query": "ulozisko", "scope": "project"}),
        ));
        assert!(claude_hits.contains("Claude specific úložisko hint"), "{claude_hits}");
    }

    #[test]
    fn memory_read_and_feedback_lifecycle() {
        let (mut s, _, dir) = server();
        let proj = dir.path().join("Projects/gamma");
        std::fs::create_dir_all(&proj).unwrap();
        s.cwd = Some(proj);

        let target = rpc_call(
            &s,
            "memory_write",
            json!({
                "title": "Build checklist",
                "body": "Run cargo test --offline before install.",
                "kind": "procedure",
                "scope": "project",
                "tags": ["rust", "ci"],
                "pinned": true
            }),
        );
        let target_id = extract_field(&text(&target), "id");
        let target_path = extract_field(&text(&target), "path");

        let linker = rpc_call(
            &s,
            "memory_write",
            json!({
                "title": "Release steps",
                "body": "Follow [[build-checklist]] before tagging.",
                "kind": "procedure",
                "scope": "project"
            }),
        );
        let linker_path = extract_field(&text(&linker), "path");

        // memory_read shows compact header including tags, backlinks, and body.
        let read_out = text(&rpc_call(&s, "memory_read", json!({"id": target_id})));
        assert!(read_out.contains(&format!("id: {target_id}")), "{read_out}");
        assert!(read_out.contains(&format!("path: {target_path}")), "{read_out}");
        assert!(read_out.contains("kind: procedure | scope: project:gamma | agent: any | pinned: true | status: active"), "{read_out}");
        assert!(read_out.contains("tags: ci, rust"), "{read_out}");
        assert!(read_out.contains(&format!("backlinks: {linker_path}")), "{read_out}");
        assert!(read_out.contains("Run cargo test --offline before install."), "{read_out}");

        // memory_feedback: helpful, unpin, archive, restore.
        let helpful = rpc_call(&s, "memory_feedback", json!({"id": target_id, "signal": "helpful"}));
        assert_ne!(helpful["isError"], true, "{}", text(&helpful));
        assert!(text(&helpful).contains("salience 1.25"), "{}", text(&helpful));

        let unpin = rpc_call(&s, "memory_feedback", json!({"id": target_id, "signal": "unpin"}));
        assert_ne!(unpin["isError"], true, "{}", text(&unpin));
        assert!(text(&rpc_call(&s, "memory_read", json!({"id": target_id}))).contains("pinned: false"));

        let arch = rpc_call(&s, "memory_feedback", json!({"id": target_id, "signal": "archive"}));
        assert_ne!(arch["isError"], true, "{}", text(&arch));
        let hidden = text(&rpc_call(&s, "memory_query", json!({"query": "checklist"})));
        assert!(!hidden.contains(&target_id), "archived note leaked: {hidden}");
        let shown = text(&rpc_call(&s, "memory_query", json!({"query": "checklist", "include_archive": true})));
        assert!(shown.contains(&target_id), "include_archive missed note: {shown}");

        let restored = rpc_call(&s, "memory_feedback", json!({"id": target_id, "signal": "restore"}));
        assert_ne!(restored["isError"], true, "{}", text(&restored));
        let back = text(&rpc_call(&s, "memory_query", json!({"query": "checklist"})));
        assert!(back.contains(&target_id), "restored note missing: {back}");

        let bad = rpc_call(&s, "memory_feedback", json!({"id": target_id, "signal": "bogus"}));
        assert_eq!(bad["isError"], true);
    }

    #[test]
    fn mcp_workspace_query_topic_write_and_shared_sessions() {
        let (mut s, _, dir) = server();
        let proj = dir.path().join("Projects/cars");
        std::fs::create_dir_all(&proj).unwrap();
        s.cwd = Some(proj);

        s.cfg.workspaces.remote.push(crate::config::RemoteWorkspaceCfg {
            name: "auto-team".into(),
            url: "https://team.example.com".into(),
            topics: vec!["vehicle".into()],
            projects: vec!["cars".into()],
            auto_sync_mins: 5,
            role: "ro".into(),
            auto_publish: AutoPublishMode::Live,
            ca_cert: None,
            allow_insecure_http: false,
        });
        config::save_workspace_token(&s.paths, "auto-team", "frag_ws_readonly").unwrap();

        // Cache a remote rule note so memory_query and memory_topic work in-memory.
        workspace::cache_remote_note(
            &s.store,
            "auto-team",
            &RemoteNoteRecord {
                id: "rule-4-wheels".into(),
                workspace_id: "auto-team".into(),
                title: "Wheels Count Invariant".into(),
                description: "Car always has 4 wheels".into(),
                body: "Never design a 3-wheel car unless explicitly exempted.".into(),
                kind: "rule".into(),
                topics: vec!["vehicle".into()],
                tags: vec!["safety".into()],
                projects: vec!["cars".into()],
                status: "active".into(),
                author: "alice".into(),
                confirmations: 3,
                version: 2,
                supersedes: vec![],
                verified_at: Some("2026-02-01T00:00:00Z".into()),
                created_at: "2026-02-01T00:00:00Z".into(),
                updated_at: "2026-02-01T00:00:00Z".into(),
            },
        )
        .unwrap();

        // memory_query emphasizes kind=rule + remote workspace attribution.
        let q_out = text(&rpc_call(
            &s,
            "memory_query",
            json!({"query": "wheels", "workspace": "auto", "topic": "vehicle"}),
        ));
        assert!(q_out.contains("[TEAM RULE / INVARIANT]"), "{q_out}");
        assert!(q_out.contains("[ws:auto-team · @alice]"), "{q_out}");

        // memory_topic returns structured topic brief from cached remote workspace.
        let topic_out = text(&rpc_call(
            &s,
            "memory_topic",
            json!({"topic": "vehicle", "workspace": "auto-team"}),
        ));
        assert!(topic_out.contains("Topic: vehicle (workspace: auto-team)"), "{topic_out}");
        assert!(topic_out.contains("[TEAM RULES / INVARIANTS]"), "{topic_out}");
        assert!(topic_out.contains("@alice [verified] (3 confirmations)"), "{topic_out}");
        assert!(topic_out.contains("Wheels Count Invariant"), "{topic_out}");

        // memory_write to ro workspace rejects clearly before network I/O.
        let ro_err = rpc_call(
            &s,
            "memory_write",
            json!({
                "title": "Should Fail",
                "body": "Cannot publish with ro role.",
                "workspace": "auto-team",
                "topics": ["vehicle"]
            }),
        );
        assert_eq!(ro_err["isError"], true);
        assert!(text(&ro_err).contains("read-only (ro)"), "{}", text(&ro_err));

        // memory_write Gate 1 rejects secret on rw workspace before any HTTP request.
        s.cfg.workspaces.remote.push(crate::config::RemoteWorkspaceCfg {
            name: "rw-team".into(),
            url: "https://team.example.com".into(),
            topics: vec!["vehicle".into()],
            projects: vec!["cars".into()],
            auto_sync_mins: 5,
            role: "rw".into(),
            auto_publish: AutoPublishMode::Live,
            ca_cert: None,
            allow_insecure_http: false,
        });
        config::save_workspace_token(&s.paths, "rw-team", "frag_ws_rwtoken").unwrap();
        let sec_err = rpc_call(
            &s,
            "memory_write",
            json!({
                "title": "Secret Leak",
                "body": "token ghp_1234567890abcdefghijklmnopqrstuvwxyz",
                "workspace": "rw-team",
                "topics": ["vehicle"]
            }),
        );
        assert_eq!(sec_err["isError"], true);
        assert!(!text(&sec_err).contains("ghp_1234567890"), "{}", text(&sec_err));

        // Cache a shared session snapshot directly in Store::open_in_memory() for an unconfigured workspace name.
        workspace::cache_remote_session_record(
            &s.store,
            "cache-team",
            &RemoteSessionRecord {
                id: "snap-101".into(),
                workspace_id: "cache-team".into(),
                title: "Suspension Tuning".into(),
                summary: "Agreed on 4 wheels and coilovers.".into(),
                topics: vec!["vehicle".into()],
                shared_by: "bob".into(),
                access_mode: "rw".into(),
                locked_by: Some("alice".into()),
                lock_expires_at: Some("2026-02-01T01:00:00Z".into()),
                version: 3,
                turns: vec![
                    RemoteSessionTurn {
                        role: "user".into(),
                        text: "Check wheel rule".into(),
                        ts: None,
                    },
                    RemoteSessionTurn {
                        role: "assistant".into(),
                        text: "Verified 4 wheels invariant.".into(),
                        ts: None,
                    },
                ],
                tools_included: false,
                created_at: "2026-02-01T00:00:00Z".into(),
                updated_at: "2026-02-01T00:00:00Z".into(),
            },
        )
        .unwrap();

        let ls_out = text(&rpc_call(
            &s,
            "workspace_sessions",
            json!({"workspace": "cache-team", "topic": "vehicle"}),
        ));
        assert!(ls_out.contains("snap-101 | rw | Suspension Tuning | @bob | v3 | 2 turns | locked:@alice"), "{ls_out}");

        let read_out = text(&rpc_call(
            &s,
            "workspace_session_read",
            json!({"workspace": "cache-team", "id": "snap-101"}),
        ));
        assert!(read_out.contains("id: snap-101"), "{read_out}");
        assert!(read_out.contains("mode: rw | shared_by: @bob | version: 3 | lock: locked by @alice"), "{read_out}");
        assert!(read_out.contains("Check wheel rule"), "{read_out}");
        assert!(read_out.contains("Verified 4 wheels invariant."), "{read_out}");
    }
}
