//! MCP server over stdio (SPEC §11): session history and shared memory tools for agents launched
//! by frag. Newline-delimited JSON-RPC 2.0. Every output is hard-capped.

use crate::crew::tools as crew_tools;
use crate::config::{self, AccessRole, AutoPublishMode, Config, Paths};
use crate::memory::{QueryOpts, WriteNoteReq, index as memory_index, resolve_project};
use crate::model::AgentKind;
use crate::store::{SessionFilter, SharedSessionCacheRow, SideRow, Store};
use crate::workspace::{
    self, PublishNoteInput, RemoteNoteRecord, RemoteSessionRecord, RemoteSessionSummary,
    RemoteTopicBrief,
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

fn resolve_workspace_override(cli: Option<String>, env: Option<String>) -> Option<String> {
    cli.into_iter()
        .chain(env)
        .map(|w| w.trim().to_string())
        .find(|w| !w.is_empty())
}

pub fn serve(session: Option<String>, workspace: Option<String>) -> Result<()> {
    let session = if std::env::var_os("FRAG_AGY_MCP").is_some() && session.is_none() {
        // Agy started without a frag session (its home config sets FRAG_AGY_MCP): serve the history unscoped.
        std::env::var("FRAG_SESSION_ID").ok().filter(|v| !v.is_empty())
    } else {
        session
    };
    let workspace = resolve_workspace_override(workspace, std::env::var("FRAG_WORKSPACE").ok());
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
    let crew = match std::env::var("FRAG_CREW_DRIVER") {
        Ok(driver) => Some(crew_tools::Scope::bind_driver(&store.conn,
            &std::env::var("FRAG_CREW")?, std::env::var("FRAG_ROLE")?.parse()?,
            session.as_deref().context("missing frag role session")?, &driver)?),
        Err(std::env::VarError::NotPresent) => bind_crew(&store.conn, std::env::var_os("FRAG_CREW"), std::env::var_os("FRAG_ROLE"), session.as_deref())?,
        Err(error) => return Err(error.into()),
    };
    let workspace = if crew.is_some() { Some("personal".into()) } else { workspace };
    let session = crew.as_ref().map(|scope| scope.role_session.clone()).or(session);
    let server = Server { store, paths, cfg, session, agent, cwd, workspace, crew };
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
    /// Active workspace override (from `frag mcp --workspace <ws>`).
    pub workspace: Option<String>,
    pub crew: Option<crew_tools::Scope>,
}

/// Crew tools exist only when both FRAG_CREW and FRAG_ROLE name a running crew and its role.
pub(crate) fn bind_crew(conn: &rusqlite::Connection, crew: Option<std::ffi::OsString>,
                        role: Option<std::ffi::OsString>, session: Option<&str>) -> Result<Option<crew_tools::Scope>> {
    match (crew, role) {
        (None, None) => Ok(None),
        (Some(id), Some(role)) => Ok(Some(crew_tools::Scope::bind(conn,
            id.to_str().context("invalid FRAG_CREW")?,
            role.to_str().context("invalid FRAG_ROLE")?.parse()?, session)?)),
        _ => bail!("FRAG_CREW and FRAG_ROLE must be supplied together"),
    }
}

fn ensure_local_crew_args(args: &Value) -> Result<()> {
    if !matches!(args.get("workspace").and_then(Value::as_str), None | Some("personal")) {
        bail!("crew history and memory are local");
    }
    Ok(())
}

fn tools() -> Value {
    json!([
        {
            "name": "history_sessions",
            "description": "List frag sessions (all agents). Filter by cwd prefix, full-text query, or workspace (defaults to active session workspace).",
            "inputSchema": {"type": "object", "properties": {
                "cwd": {"type": "string", "description": "Only sessions whose cwd starts with this path"},
                "query": {"type": "string", "description": "Only sessions containing these words"},
                "workspace": {"type": "string", "default": "auto", "description": "auto (active workspace), personal, all, or workspace name"},
                "limit": {"type": "integer", "default": 10}
            }}
        },
        {
            "name": "history_search",
            "description": "Full-text search in session history (dialog, tool markers, start of tool outputs, side questions asked with /btw or /side). Defaults to the current session; set all_sessions=true to search within the active workspace (or workspace=\"all\" for everything).",
            "inputSchema": {"type": "object", "required": ["query"], "properties": {
                "query": {"type": "string"},
                "session": {"type": "string", "description": "Session id or unique prefix"},
                "all_sessions": {"type": "boolean", "default": false},
                "workspace": {"type": "string", "default": "auto", "description": "auto (active workspace), personal, all, or workspace name"},
                "limit": {"type": "integer", "default": 10}
            }}
        },
        {
            "name": "history_show",
            "description": "Show turns of a session with tool calls and (truncated) outputs. Turn numbers count the session's prompts (tN is the N-th user message); tool calls show as [t58#1 Bash] refs for history_tool_output; side questions (/btw, /side) show as tN btw lines after the turn they were asked in. At most 50 turns per call.",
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
            "description": "Write a durable curated memory note (personal local file or remote team workspace via Gate 1 privacy firewall). Defaults to active team workspace when launched in one, otherwise personal.",
            "inputSchema": {"type": "object", "required": ["title", "body"], "properties": {
                "title": {"type": "string"},
                "body": {"type": "string"},
                "kind": {"type": "string", "enum": ["fact", "decision", "gotcha", "procedure", "rule"], "default": "fact"},
                "scope": {"type": "string", "default": "project", "description": "project (default), global, or project:<slug>"},
                "workspace": {"type": "string", "default": "auto", "description": "auto (active workspace or personal), personal, or remote workspace name"},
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
            "description": "List shared session snapshots in a remote team workspace, with crew snapshots marked. Defaults to active workspace when omitted.",
            "inputSchema": {"type": "object", "properties": {
                "workspace": {"type": "string", "description": "Remote workspace name (defaults to active workspace)"},
                "topic": {"type": "string", "description": "Optional topic slug filter"},
                "max_tokens": {"type": "integer", "default": 4000, "description": "Output cap, at most 20000"}
            }}
        },
        {
            "name": "workspace_session_read",
            "description": "Read shared turns, summary, lock status, and crew roles and task statuses from a remote workspace or local cache. Defaults to active workspace when omitted.",
            "inputSchema": {"type": "object", "required": ["id"], "properties": {
                "workspace": {"type": "string", "description": "Remote workspace name (defaults to active workspace)"},
                "id": {"type": "string", "description": "Shared session snapshot id"},
                "max_tokens": {"type": "integer", "default": 4000, "description": "Output cap, at most 20000"}
            }}
        }
    ])
}

/// Whether a crew role may call `name` on frag's own MCP server.
pub(crate) fn crew_allows_tool(role: crate::crew::model::Role, name: &str, memory_pass: bool) -> bool {
    // Crew data stays local, so team workspace tools are off. Every role keeps history and
    // memory reads. The Coordinator can write memory during its dedicated pass.
    name.starts_with("history_") || matches!(name, "memory_query" | "memory_read" | "memory_topic")
        || (matches!(name, "memory_write" | "memory_feedback")
            && (memory_pass || role.access() == crate::crew::model::Access::Write))
        || (!memory_pass && crew_tools::names(role).any(|tool| tool == name))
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
                "instructions": "History of all frag sessions and agents: when the user refers to earlier work, history_search (all_sessions=true) then history_show, before searching files. Shared/team memory: memory_query first, memory_write for verified lessons. Team shared sessions: workspace_sessions, workspace_session_read. Turn numbers count a session's prompts (tN is the N-th user message); history_show lists tool calls, history_tool_output their full output."
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": self.tool_list() })),
            "tools/call" => Ok(self.call(&msg["params"])),
            _ => Err((-32601, format!("method not found: {method}"))),
        };
        Some(match result {
            Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
            Err((code, m)) => json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": m}}),
        })
    }

    fn crew_allows(&self, name: &str, memory_pass: bool) -> bool {
        let Some(scope) = &self.crew else { return !name.starts_with("crew_") };
        crew_allows_tool(scope.role, name, memory_pass)
    }

    fn crew_memory_pass(&self) -> bool {
        self.crew.as_ref().is_some_and(|scope| scope.memory_pass(&self.store.conn, &self.paths))
    }

    fn tool_list(&self) -> Vec<Value> {
        // One list for the life of a role's session: the memory pass reuses the Coordinator's session
        // and its prompt cache. `call_tool` refuses what the current turn may not use.
        let coordinator = self.crew.as_ref().is_some_and(|scope| scope.role == crate::crew::model::Role::Coordinator);
        let mut list: Vec<_> = tools().as_array().unwrap().iter().filter(|tool|
            self.crew_allows(tool["name"].as_str().unwrap_or_default(), coordinator)).cloned().collect();
        if let Some(scope) = &self.crew {
            list.extend(crew_tools::definitions(scope.role));
        }
        list
    }

    pub fn call(&self, p: &Value) -> Value {
        let name = p["name"].as_str().unwrap_or("");
        let empty = json!({});
        let args = p.get("arguments").unwrap_or(&empty);
        let r = self.call_tool(name, args);
        // A cut handoff names crew_status for the rest, so its answer is never cut here.
        let max = if name == "crew_status" { usize::MAX } else { Self::max_chars(args) };
        match r {
            Ok(text) => json!({"content": [{"type": "text", "text": cap(text, max)}]}),
            Err(e) => json!({"content": [{"type": "text", "text": format!("error: {e:#}")}], "isError": true}),
        }
    }

    fn call_tool(&self, name: &str, args: &Value) -> Result<String> {
        // Serialize normal pass closure. The memory handlers also recheck the owner
        // immediately before publishing a change in case the engine exits uncleanly.
        let _transition = self.crew.as_ref().filter(|scope| scope.role == crate::crew::model::Role::Coordinator
            && matches!(name, "memory_write" | "memory_feedback"))
            .map(|scope| crate::launch::lock_memory_mutation(&self.paths, &scope.sid)).transpose()?;
        if !self.crew_allows(name, self.crew_memory_pass()) {
            bail!("tool {name} is unavailable in this scope");
        }
        if let Some(scope) = &self.crew {
            if name.starts_with("crew_") {
                let tx = self.store.immediate_tx()?;
                let result = scope.call(&tx, name, args);
                tx.commit()?;
                return result;
            }
            scope.check(&self.store.conn, &self.paths)?;
            ensure_local_crew_args(args)?;
        }
        match name {
            "history_sessions" => self.sessions(args),
            "history_search" => self.search(args),
            "history_show" => self.show(args),
            "history_tool_output" => self.tool_output(args),
            "memory_query" => self.memory_query(args),
            "memory_read" => self.memory_read(args),
            "memory_write" => self.memory_write(args),
            "memory_feedback" => self.memory_feedback(args),
            "memory_topic" => self.memory_topic(args),
            "workspace_sessions" => self.workspace_sessions(args),
            "workspace_session_read" => self.workspace_session_read(args),
            _ => Err(anyhow!("unknown tool {name}")),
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

    pub fn active_workspace(&self) -> String {
        if let Some(ws) = self.workspace.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return ws.to_string();
        }
        if let Some(sid) = self.session.as_deref()
            && let Ok(resolved) = self.store.resolve_session(sid)
            && let Ok(sess) = self.store.session(&resolved)
            && !sess.workspace.trim().is_empty()
        {
            return sess.workspace;
        }
        "personal".to_string()
    }

    fn resolve_history_workspace(&self, args: &Value) -> Option<String> {
        match args["workspace"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            None => Some(self.active_workspace()),
            Some(w) if w.eq_ignore_ascii_case("auto") => Some(self.active_workspace()),
            Some(w) if w.eq_ignore_ascii_case("all") => None,
            Some(w) => Some(w.to_string()),
        }
    }

    fn resolve_remote_workspace_arg(&self, args: &Value) -> Result<String> {
        let raw = args["workspace"].as_str().map(str::trim).filter(|s| !s.is_empty());
        match raw {
            Some(w) if !w.eq_ignore_ascii_case("auto") => Ok(w.to_string()),
            _ => {
                let active = self.active_workspace();
                if !active.eq_ignore_ascii_case("personal") {
                    Ok(active)
                } else {
                    bail!("workspace is required (no active team workspace)")
                }
            }
        }
    }

    fn sessions(&self, args: &Value) -> Result<String> {
        let limit = args["limit"].as_u64().unwrap_or(10).clamp(1, 50) as usize;
        let ws_filter = self.resolve_history_workspace(args);
        let rows = if let Some(q) = args["query"].as_str().filter(|q| !q.trim().is_empty()) {
            let mut ids: Vec<String> = Vec::new();
            for h in self.store.search_for_agent_in_workspace(q, None, ws_filter.as_deref(), 200, false)? {
                if !ids.contains(&h.session_id) {
                    ids.push(h.session_id);
                }
            }
            ids.into_iter().take(limit).filter_map(|id| self.store.session(&id).ok()).collect()
        } else {
            self.store.list_sessions(&SessionFilter {
                cwd_prefix: args["cwd"].as_str().map(str::to_string),
                statuses: vec!["active".into(), "archived".into()],
                workspace: ws_filter,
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
        let ws_filter = self.resolve_history_workspace(args);
        let scope = if args["all_sessions"].as_bool().unwrap_or(false) {
            None
        } else if args["session"].is_string() || self.session.is_some() {
            Some(self.session_id(args)?)
        } else {
            None
        };
        // Sessions hidden as noise are searched only when named.
        let mut hits = self.store.search_for_agent_in_workspace(q, scope.as_deref(), ws_filter.as_deref(), limit, scope.is_some())?;
        let mut side = self.store.search_side(q, scope.as_deref(), ws_filter.as_deref(), limit, scope.is_some())?;
        if hits.is_empty() && side.is_empty() {
            return Ok("no matches".into());
        }
        // Side questions are few: when both fill the limit, they get up to half of it.
        if hits.len() + side.len() > limit {
            side.truncate(side.len().min(limit.div_ceil(2)).max(limit.saturating_sub(hits.len())));
            hits.truncate(limit - side.len());
        }
        let short = |id: &str| id[..8.min(id.len())].to_string();
        Ok(hits
            .iter()
            .map(|h| format!("{} t{} {}: {}", short(&h.session_id), h.turn, h.kind.as_str(), snippet(&h.snippet)))
            .chain(side.iter().map(|h| format!("{} t{} btw: {}", short(&h.session_id), h.turn, snippet(&h.snippet))))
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
        // Side questions sit after the turn they were asked in.
        let sides: Vec<SideRow> = if self.store.session(&sid)?.workspace == self.active_workspace() {
            self.store.side_questions(&sid)?.into_iter().filter(|s| (a..=b).contains(&s.turn)).collect()
        } else {
            Vec::new()
        };
        if items.is_empty() && sides.is_empty() {
            return Ok(format!("no items in t{a}-t{b}"));
        }
        // First pass: dialog and markers; second: share the rest among tool outputs.
        let mut lines: Vec<(String, Option<String>)> = Vec::new();
        let mut used = 0usize;
        let mut tool_n = 0usize;
        let mut last_turn = -1;
        let mut k = 0;
        let mut pending = sides.iter().peekable();
        let mut side_lines = |upto: i64, lines: &mut Vec<(String, Option<String>)>, used: &mut usize| {
            while let Some(s) = pending.next_if(|s| s.turn < upto) {
                let answer = match (&s.answer, s.agent) {
                    (Some(a), _) => clip(a, 6000),
                    (None, AgentKind::Claude) => "[answer not saved by Claude Code]".into(),
                    (None, _) => "[no answer recorded]".into(),
                };
                for line in [format!("t{} btw user: {}", s.turn, clip(&s.question, 6000)), format!("t{} btw agent: {answer}", s.turn)] {
                    *used += line.len() + 1;
                    lines.push((line, None));
                }
            }
        };
        for it in &items {
            side_lines(it.turn, &mut lines, &mut used);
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
        side_lines(i64::MAX, &mut lines, &mut used);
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
        let active_ws = self.active_workspace();
        let (workspace, active_workspace) = match args["workspace"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            None => ("auto".to_string(), Some(active_ws)),
            Some(w) if w.eq_ignore_ascii_case("auto") => ("auto".to_string(), Some(active_ws)),
            Some(w) => (w.to_string(), None),
        };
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
                active_workspace,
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
        let active_ws = self.active_workspace();
        let workspace_raw = args["workspace"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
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

        let remote_ws: Option<String> = match workspace_raw {
            Some(w) if w.eq_ignore_ascii_case("personal") => None,
            None => {
                if !active_ws.eq_ignore_ascii_case("personal") {
                    Some(active_ws.clone())
                } else {
                    None
                }
            }
            Some(w) if w.eq_ignore_ascii_case("auto") => {
                if !active_ws.eq_ignore_ascii_case("personal") {
                    Some(active_ws.clone())
                } else {
                    self.effective_cwd().and_then(|dir| {
                        let proj = resolve_project(&dir, &self.paths.home);
                        self.cfg
                            .workspaces_for_project(&proj.keys)
                            .into_iter()
                            .find(|w| {
                                !w.projects.is_empty()
                                    && w.auto_publish != AutoPublishMode::Manual
                                    && matches!(AccessRole::parse(&w.role), Some(AccessRole::Rw | AccessRole::Admin))
                            })
                            .map(|w| w.name.clone())
                    })
                }
            }
            Some(w) => Some(w.to_string()),
        };

        if let Some(ws_name) = remote_ws {
            if let Some(ws_cfg) = self
                .cfg
                .workspaces
                .remote
                .iter()
                .find(|w| w.name.eq_ignore_ascii_case(&ws_name))
                && AccessRole::parse(&ws_cfg.role) == Some(AccessRole::Ro)
            {
                bail!(
                    "workspace '{}' has read-only (ro) role; cannot publish notes to '{}' (pass workspace: \"personal\" to save a local note)",
                    ws_cfg.name,
                    ws_cfg.name
                );
            }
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
            let redact = workspace::load_workspace_state(&self.paths, &ws_name)
                .secret_policy
                .eq_ignore_ascii_case("redact");
            let outcome = match workspace::publish_note(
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
                    redact,
                },
                false,
            ) {
                Ok(o) => o,
                Err(err) => {
                    if let Some(blocked) = err.downcast_ref::<workspace::SecretBlockedError>() {
                        let qpath = workspace::write_quarantine_note(
                            &self.paths,
                            &ws_name,
                            title,
                            body,
                            &blocked.findings,
                        )?;
                        bail!(
                            "{} privacy firewall blocked publish to workspace '{}'; note was quarantined locally at {} (mode 0600, not written to shared memory): {}",
                            blocked.gate,
                            ws_name,
                            qpath.display(),
                            blocked.findings.join(", ")
                        );
                    }
                    return Err(err);
                }
            };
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
        let res = memory_index::write_note_checked(&self.store, &self.paths, &self.cfg, &req,
            &|| self.check_memory_commit())?;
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
        memory_index::apply_feedback_checked(&self.store, &self.paths, &self.cfg, id, signal,
            &|| self.check_memory_commit())
    }

    fn check_memory_commit(&self) -> Result<()> {
        if let Some(scope) = &self.crew
            && scope.role == crate::crew::model::Role::Coordinator
            && !scope.memory_pass(&self.store.conn, &self.paths)
        {
            bail!("memory pass owner or driver has ended");
        }
        Ok(())
    }

    fn memory_topic(&self, args: &Value) -> Result<String> {
        let topic = args["topic"].as_str().map(str::trim).filter(|s| !s.is_empty()).context("topic is required")?;
        let active_ws = self.active_workspace();
        let effective_ws: Option<String> = match args["workspace"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            None => (!active_ws.eq_ignore_ascii_case("personal")).then_some(active_ws),
            Some(w) if w.eq_ignore_ascii_case("auto") => (!active_ws.eq_ignore_ascii_case("personal")).then_some(active_ws),
            Some(w) => Some(w.to_string()),
        };
        let ws_opt = effective_ws.as_deref();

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
        let ws_name = self.resolve_remote_workspace_arg(args)?;
        let ws_name = ws_name.as_str();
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
                r.id, if r.is_crew { "ro crew" } else { &r.access_mode }, one_line(&r.title), r.version, r.turn_count, lock_str, topics_str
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
        let ws_name = self.resolve_remote_workspace_arg(args)?;
        let ws_name = ws_name.as_str();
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
                Err(err) => match self
                    .store
                    .get_shared_session_cache(id)?
                    .filter(|r| r.workspace.eq_ignore_ascii_case(ws_name))
                {
                    Some(row) if !row.is_list_only() => cache_row_to_record(&row)?,
                    Some(_) => bail!(
                        "shared session '{id}' is not cached locally (only its list entry) and the server read failed: {err:#}"
                    ),
                    None => return Err(err),
                },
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
        if let Some(crew) = rec.crew.as_ref().map(crate::crew::snapshot::Snapshot::from_json) {
            // An unreadable crew object still leaves the shared chat turns readable.
            let crew = match crew {
                Ok(crew) => crew,
                Err(error) => {
                    out.push_str(&format!("crew: not shown ({}); chat turns follow\n", one_line(&format!("{error:#}"))));
                    out.push('\n');
                    return Ok(Self::append_turns(out, &rec));
                }
            };
            out.push_str(&format!("crew: {} | changes: {}\n", crew.status, crew.changes));
            for role in crew.roles {
                let spec = role.agent.map_or_else(|| "off".to_owned(), |agent| {
                    format!("{agent} {} {}", role.model.as_deref().unwrap_or(""), role.effort.as_deref().unwrap_or(""))
                });
                out.push_str(&format!("  {}: {}\n", role.role, one_line(&spec)));
            }
            for task in crew.tasks {
                out.push_str(&format!("  #{} [{}] {}\n", task.number, task.status, one_line(&task.title)));
            }
        }
        out.push('\n');
        Ok(Self::append_turns(out, &rec))
    }

    fn append_turns(mut out: String, rec: &RemoteSessionRecord) -> String {
        let mut turn_num = 0usize;
        for t in &rec.turns {
            if t.role.eq_ignore_ascii_case("user") || turn_num == 0 {
                turn_num += 1;
            }
            out.push_str(&format!("--- t{turn_num} {} ---\n{}\n", t.role, t.text.trim_end()));
        }
        out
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
        let is_crew = row.is_crew();
        let (turns, _) = row.snapshot().unwrap_or_default();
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
            is_crew,
            tools_included: row.tools_included,
            created_at: row.updated_at.to_string(),
            updated_at: row.updated_at.to_string(),
        });
    }
    Ok(out)
}

fn cache_row_to_record(row: &SharedSessionCacheRow) -> Result<RemoteSessionRecord> {
    anyhow::ensure!(
        !row.is_list_only(),
        "shared session '{}' is not cached locally (only its list entry); read it while the workspace server is reachable",
        row.id
    );
    let topics: Vec<String> = serde_json::from_str(&row.topics_json).unwrap_or_default();
    let (turns, crew) = row.snapshot()?;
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
        crew,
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
    use crate::workspace::RemoteSessionTurn;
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
        (Server { store, paths, cfg: Config::default(), session: Some(sid.clone()), agent: None, cwd: None, workspace: None, crew: None }, sid, dir)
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
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 11);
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
        let s = Server { store, paths, cfg: Config::default(), session: Some(sid), agent: None, cwd: None, workspace: None, crew: None };
        let out = text(&s.call(&json!({"name":"history_show","arguments":{"turns":"1-3"}})));
        let at = |w: &str| out.find(w).unwrap_or_else(|| panic!("{w}: {out}"));
        assert!(at("t1 user: first") < at("t2 user: second") && at("t2 user: second") < at("t3 user: third"), "{out}");
        let one = text(&s.call(&json!({"name":"history_show","arguments":{"turns":"2"}})));
        assert!(one.contains("t2 user: second") && !one.contains("first") && !one.contains("third"), "{one}");
    }

    #[test]
    fn show_and_search_place_side_questions_after_their_turn() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();
        let meta = SegmentMeta::default();
        let a = store.upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "a", transcript_path: "/a", cwd: "/w", meta: &meta }).unwrap();
        let b = store.upsert_segment(&SegmentUpsert { agent: AgentKind::Codex, native_id: "b", transcript_path: "/b", cwd: "/w", meta: &meta }).unwrap();
        store.insert_items(&a, &[said("1", "first", 100), said("2", "third", 300)]).unwrap();
        store.insert_items(&b, &[said("1", "second", 200)]).unwrap();
        store.refresh_segment_stats(&a).unwrap();
        store.refresh_segment_stats(&b).unwrap();
        let sid = store.ensure_session_for_segment(&a).unwrap();
        store.attach_segment(&b, &sid).unwrap();
        let qa = |key: &str, at: i64, q: &str, ans: Option<&str>| crate::model::SideQa { key: key.into(), asked_at: Some(at), question: q.into(), answer: ans.map(str::to_string) };
        store.upsert_side_questions(AgentKind::Claude, "a", "/history", None, &[qa("a@150", 150, "claude side question", None)]).unwrap();
        store.upsert_side_questions(AgentKind::Codex, "b", "/side", None, &[qa("s#1", 250, "what is 2+2?", Some("FOUR-SIDE"))]).unwrap();
        let mut s = Server { store, paths, cfg: Config::default(), session: Some(sid.clone()), agent: None, cwd: None, workspace: None, crew: None };
        let out = text(&s.call(&json!({"name":"history_show","arguments":{"turns":"1-3"}})));
        let at = |w: &str| out.find(w).unwrap_or_else(|| panic!("{w}: {out}"));
        let order = [
            "t1 user: first",
            "t1 btw user: claude side question",
            "t1 btw agent: [answer not saved by Claude Code]",
            "t2 user: second",
            "t2 btw user: what is 2+2?",
            "t2 btw agent: FOUR-SIDE",
            "t3 user: third",
        ];
        assert!(order.windows(2).all(|w| at(w[0]) < at(w[1])), "{out}");
        let one = text(&s.call(&json!({"name":"history_show","arguments":{"turns":"2","include_tools":false}})));
        assert!(one.contains("t2 btw agent: FOUR-SIDE") && !one.contains("claude side"), "{one}");
        // The cap covers side questions too.
        let long = "x".repeat(5000);
        s.store.upsert_side_questions(AgentKind::Codex, "b", "/side", None, &[qa("s#2", 260, "a long one", Some(&long))]).unwrap();
        let capped = text(&s.call(&json!({"name":"history_show","arguments":{"turns":"1-3","max_tokens":500}})));
        assert!(capped.contains("t2 btw user: a long one") && capped.contains("truncated: true"), "{capped}");
        assert!(capped.len() <= 500 * CHARS_PER_TOKEN, "{}", capped.len());
        let hits = text(&s.call(&json!({"name":"history_search","arguments":{"query":"FOUR-SIDE"}})));
        assert_eq!(hits, format!("{} t2 btw: «FOUR-SIDE»", &sid[..8]));
        let both = text(&s.call(&json!({"name":"history_search","arguments":{"query":"second", "all_sessions":true}})));
        assert!(both.contains(" t2 user: «second»") && !both.contains("btw"), "{both}");
        let side = text(&s.call(&json!({"name":"history_search","arguments":{"query":"claude side", "limit":1}})));
        assert_eq!(side, format!("{} t1 btw: «claude» «side» question", &sid[..8]));
        s.workspace = Some("team".into());
        let other = text(&s.call(&json!({"name":"history_show","arguments":{"session":sid,"turns":"2"}})));
        assert!(!other.contains("FOUR-SIDE"), "{other}");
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
                crew: None,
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

    #[test]
    fn workspace_session_read_reports_list_only_cache_and_unreadable_crews() {
        let (s, _, _d) = server();
        let row = |version: i64, turns_json: &str| SharedSessionCacheRow {
            id: "snap-c1".into(), workspace: "cache-team".into(), title: "Team crew".into(), summary: String::new(),
            topics_json: "[]".into(), shared_by: "bob".into(), access_mode: "ro".into(), locked_by: None,
            lock_expires_at: None, version, turns_json: turns_json.into(), tools_included: false, updated_at: version,
        };
        let read = || rpc_call(&s, "workspace_session_read", json!({"workspace": "cache-team", "id": "snap-c1"}));
        // A list entry whose record was never fetched is a cache miss, not an empty read.
        for placeholder in [row(0, "{}"), row(0, "[]")] {
            s.store.upsert_shared_session_cache(&placeholder).unwrap();
            let out = read();
            assert_eq!(out["isError"], true, "{}", text(&out));
            assert!(text(&out).contains("not cached locally"), "{}", text(&out));
        }
        // A crew object this frag cannot read still leaves the chat readable.
        let turns = json!([{"role":"user","text":"Plan the release"},{"role":"executor","text":"Release notes drafted"}]);
        s.store.upsert_shared_session_cache(&row(2, &json!({"turns": turns, "crew": {"format": 2}}).to_string())).unwrap();
        let out = read();
        assert_ne!(out["isError"], true, "{}", text(&out));
        let out = text(&out);
        assert!(out.contains("crew: not shown (unsupported crew snapshot format 2"), "{out}");
        assert!(out.contains("Plan the release") && out.contains("--- t1 executor ---\nRelease notes drafted"), "{out}");
        let valid = json!({"format":1,"status":"done","changes":"off","roles":[],"plan":null,
            "tasks":[{"number":1,"title":"Draft notes","description":"","verification":"","status":"accepted","tries":1}]});
        s.store.upsert_shared_session_cache(&row(3, &json!({"turns": turns, "crew": valid}).to_string())).unwrap();
        let out = text(&read());
        assert!(out.contains("#1 [accepted] Draft notes") && out.contains("Release notes drafted"), "{out}");
    }

    #[test]
    fn workspace_session_isolates_history_and_routes_memory_write() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();

        let add_sess = |ws: &str, title: &str, text: &str| -> String {
            let sid = store.create_session_in(title, "/w", "frag", ws, "private").unwrap();
            let meta = SegmentMeta { title: Some(title.into()), ..Default::default() };
            let seg = store
                .upsert_segment(&SegmentUpsert {
                    agent: AgentKind::Claude,
                    native_id: &format!("nat-{ws}"),
                    transcript_path: &format!("/{ws}.jsonl"),
                    cwd: "/w",
                    meta: &meta,
                })
                .unwrap();
            store.attach_segment(&seg, &sid).unwrap();
            store
                .insert_items(
                    &seg,
                    &[ParsedItem {
                        source_ref: "u1".into(),
                        kind: ItemKind::User,
                        text: Some(text.into()),
                        tool: None,
                        ts: Some(100),
                        starts_turn: true,
                    }],
                )
                .unwrap();
            store.refresh_segment_stats(&seg).unwrap();
            sid
        };

        let s_personal = add_sess("personal", "Personal Chat", "zebra personal note");
        let s_team_a = add_sess("team-a", "Team A Chat", "zebra team-a architecture");
        let s_team_b = add_sess("team-b", "Team B Chat", "zebra team-b architecture");

        // Mock frag-server for team-a (handles 200 clean publish and 422 Gate 2 secret rejection).
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_thread = std::thread::spawn(move || {
            for idx in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut buf = vec![0u8; 16384];
                let mut total = 0usize;
                loop {
                    match stream.read(&mut buf[total..]) {
                        Ok(0) => break,
                        Ok(n) => {
                            total += n;
                            let s = String::from_utf8_lossy(&buf[..total]);
                            if let Some((hdr, body)) = s.split_once("\r\n\r\n") {
                                let cl: usize = hdr
                                    .lines()
                                    .find_map(|l| {
                                        let (k, v) = l.split_once(':')?;
                                        k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok()).flatten()
                                    })
                                    .unwrap_or(0);
                                if body.len() >= cl {
                                    break;
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }
                let raw = String::from_utf8_lossy(&buf[..total]);
                let body = raw.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
                let (status, resp) = if body.contains("SERVER_GATE2_SECRET") {
                    (
                        "422 Unprocessable Entity",
                        r#"{"error":"secret_detected","findings":[{"rule":"server_gate2_rule","line":1}]}"#.to_string(),
                    )
                } else {
                    (
                        "200 OK",
                        json!({
                            "id": format!("rn-{idx}"),
                            "workspace_id": "team-a",
                            "title": "Team Arch Rule",
                            "description": "Shared rule",
                            "body": "Always run migrations in transactions.",
                            "kind": "rule",
                            "topics": ["arch"],
                            "tags": ["db"],
                            "projects": [],
                            "status": "active",
                            "author": "alice",
                            "confirmations": 1,
                            "version": 1,
                            "supersedes": [],
                            "created_at": "2026-02-01T00:00:00Z",
                            "updated_at": "2026-02-01T00:00:00Z"
                        })
                        .to_string(),
                    )
                };
                let http = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
                    resp.len()
                );
                let _ = stream.write_all(http.as_bytes());
            }
        });

        let mut cfg = Config::default();
        cfg.workspaces.remote.push(crate::config::RemoteWorkspaceCfg {
            name: "team-a".into(),
            url: format!("http://127.0.0.1:{port}"),
            topics: vec!["arch".into()],
            projects: vec![],
            auto_sync_mins: 5,
            role: "rw".into(),
            auto_publish: AutoPublishMode::Live,
            ca_cert: None,
            allow_insecure_http: true,
        });
        cfg.workspaces.remote.push(crate::config::RemoteWorkspaceCfg {
            name: "team-ro".into(),
            url: format!("http://127.0.0.1:{port}"),
            topics: vec!["arch".into()],
            projects: vec![],
            auto_sync_mins: 5,
            role: "ro".into(),
            auto_publish: AutoPublishMode::Live,
            ca_cert: None,
            allow_insecure_http: true,
        });
        config::save_workspace_token(&paths, "team-a", "frag_ws_rw_tok").unwrap();
        config::save_workspace_token(&paths, "team-ro", "frag_ws_ro_tok").unwrap();

        let mut s = Server {
            store,
            paths: paths.clone(),
            cfg,
            session: Some(s_team_a.clone()),
            agent: Some(AgentKind::Claude),
            cwd: Some(dir.path().join("Projects/misc")),
            workspace: None,
            crew: None,
        };
        // CLI --workspace overrides FRAG_WORKSPACE env fallback; Server::active_workspace itself is env-independent.
        assert_eq!(
            resolve_workspace_override(Some("cli-ws".into()), Some("env-ws".into())).as_deref(),
            Some("cli-ws")
        );
        assert_eq!(
            resolve_workspace_override(None, Some(" env-ws ".into())).as_deref(),
            Some("env-ws")
        );
        assert_eq!(resolve_workspace_override(Some(" ".into()), Some("".into())), None);

        // Derives active workspace from session when self.workspace is None (ignoring ambient FRAG_WORKSPACE).
        assert_eq!(s.active_workspace(), "team-a");
        s.workspace = Some("team-a".into());
        assert_eq!(s.active_workspace(), "team-a");

        // Decision 1A: history_sessions isolates to active workspace by default.
        let list_default = text(&rpc_call(&s, "history_sessions", json!({})));
        assert!(list_default.contains(&s_team_a[..8]), "{list_default}");
        assert!(!list_default.contains(&s_personal[..8]), "personal leaked: {list_default}");
        assert!(!list_default.contains(&s_team_b[..8]), "team-b leaked: {list_default}");

        let list_query = text(&rpc_call(&s, "history_sessions", json!({"query": "zebra"})));
        assert!(list_query.contains(&s_team_a[..8]), "{list_query}");
        assert!(!list_query.contains(&s_personal[..8]), "personal leaked in query: {list_query}");

        let list_all = text(&rpc_call(&s, "history_sessions", json!({"workspace": "all"})));
        assert!(list_all.contains(&s_team_a[..8]) && list_all.contains(&s_personal[..8]) && list_all.contains(&s_team_b[..8]));

        // Decision 1A: history_search with all_sessions=true stays inside active workspace unless workspace="all".
        let srch_default = text(&rpc_call(&s, "history_search", json!({"query": "zebra", "all_sessions": true})));
        assert!(srch_default.contains(&s_team_a[..8]), "{srch_default}");
        assert!(!srch_default.contains(&s_personal[..8]), "personal leaked: {srch_default}");
        assert!(!srch_default.contains(&s_team_b[..8]), "team-b leaked: {srch_default}");

        let srch_all = text(&rpc_call(&s, "history_search", json!({"query": "zebra", "all_sessions": true, "workspace": "all"})));
        assert!(srch_all.contains(&s_team_a[..8]) && srch_all.contains(&s_personal[..8]) && srch_all.contains(&s_team_b[..8]));

        // memory_write without workspace arg routes directly to active workspace team-a (not personal memory/).
        let w_auto = rpc_call(
            &s,
            "memory_write",
            json!({
                "title": "Team Arch Rule",
                "body": "Always run migrations in transactions.",
                "kind": "rule",
                "topics": ["arch"]
            }),
        );
        assert_ne!(w_auto["isError"], true, "{}", text(&w_auto));
        assert!(text(&w_auto).contains("published note to workspace 'team-a'"), "{}", text(&w_auto));
        // Personal memory dir must still have no markdown notes written.
        let mem_files = std::fs::read_dir(paths.memory_dir())
            .map(|rd| rd.flatten().count())
            .unwrap_or(0);
        assert_eq!(mem_files, 0, "team note must not be written to personal memory/");

        // memory_write Gate 1 secret rejection quarantines to quarantine/ (mode 0600), NEVER memory/.
        let g1 = rpc_call(
            &s,
            "memory_write",
            json!({
                "title": "Leaked Key",
                "body": "Use ghp_1234567890abcdefghijklmnopqrstuvwxyz here.",
                "kind": "fact"
            }),
        );
        assert_eq!(g1["isError"], true);
        let g1_text = text(&g1);
        assert!(g1_text.to_lowercase().contains("quarantin"), "{g1_text}");
        assert!(!g1_text.contains("ghp_1234567890"), "{g1_text}");
        let q_entries: Vec<PathBuf> = std::fs::read_dir(paths.quarantine_dir())
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        assert_eq!(q_entries.len(), 1, "expected 1 quarantine file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&q_entries[0]).unwrap().permissions().mode() & 0o777, 0o600);
        }

        // memory_write Gate 2 (HTTP 422) secret rejection also quarantines to quarantine/.
        let g2 = rpc_call(
            &s,
            "memory_write",
            json!({
                "title": "Gate 2 Secret",
                "body": "Contains SERVER_GATE2_SECRET value.",
                "kind": "fact"
            }),
        );
        assert_eq!(g2["isError"], true);
        assert!(text(&g2).to_lowercase().contains("quarantin"), "{}", text(&g2));
        let q_entries2: Vec<PathBuf> = std::fs::read_dir(paths.quarantine_dir())
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        assert_eq!(q_entries2.len(), 2, "expected 2 quarantine files (Gate 1 + Gate 2)");

        // Explicit workspace="personal" still writes locally.
        let w_pers = rpc_call(
            &s,
            "memory_write",
            json!({
                "title": "Personal Local Note",
                "body": "Keep this local to my machine.",
                "workspace": "personal",
                "scope": "global"
            }),
        );
        assert_ne!(w_pers["isError"], true, "{}", text(&w_pers));
        assert!(text(&w_pers).contains("saved memory note"), "{}", text(&w_pers));

        // memory_query, memory_topic, workspace_sessions, workspace_session_read default to active_ws.
        workspace::cache_remote_session_record(
            &s.store,
            "team-a",
            &RemoteSessionRecord {
                id: "snap-a1".into(),
                workspace_id: "team-a".into(),
                title: "Team A Investigation".into(),
                summary: "Checked DB locks.".into(),
                topics: vec!["arch".into()],
                shared_by: "alice".into(),
                access_mode: "ro".into(),
                locked_by: None,
                lock_expires_at: None,
                version: 1,
                turns: vec![RemoteSessionTurn { role: "user".into(), text: "Check DB locks".into(), ts: None }],
                crew: Some(json!({
                    "format": 1, "status": "done", "changes": "off",
                    "roles": [{"role":"executor","agent":"codex","model":"test","effort":"low"}],
                    "tasks": [{"number":1,"title":"Inspect lock","description":"Read logs",
                        "verification":"Confirm exit","status":"accepted","tries":1}]
                })),
                tools_included: false,
                created_at: "2026-02-01T00:00:00Z".into(),
                updated_at: "2026-02-01T00:00:00Z".into(),
            },
        )
        .unwrap();
        // Disconnect team-a from live HTTP so memory_query/memory_topic/workspace_sessions test local cache defaults cleanly.
        s.cfg.workspaces.remote.retain(|w| w.name != "team-a");
        let mq = text(&rpc_call(&s, "memory_query", json!({"query": "migrations"})));
        assert!(mq.contains("Team Arch Rule"), "{mq}");
        let mt = text(&rpc_call(&s, "memory_topic", json!({"topic": "arch"})));
        assert!(mt.contains("Team Arch Rule"), "{mt}");
        let ws_ls = text(&rpc_call(&s, "workspace_sessions", json!({})));
        assert!(ws_ls.contains("snap-a1 | ro crew"), "{ws_ls}");
        let ws_rd = text(&rpc_call(&s, "workspace_session_read", json!({"id": "snap-a1"})));
        assert!(ws_rd.contains("Check DB locks"), "{ws_rd}");
        assert!(ws_rd.contains("executor: codex test low") && ws_rd.contains("#1 [accepted] Inspect lock"), "{ws_rd}");

        // ro workspace returns clear error hinting workspace: "personal".
        s.workspace = Some("team-ro".into());
        let ro_res = rpc_call(
            &s,
            "memory_write",
            json!({
                "title": "Blocked Write",
                "body": "Cannot publish to ro."
            }),
        );
        assert_eq!(ro_res["isError"], true);
        let ro_txt = text(&ro_res);
        assert!(ro_txt.contains("ro") && ro_txt.contains("personal"), "{ro_txt}");

        server_thread.join().unwrap();
    }

    #[test]
    fn memory_query_in_remote_workspace_includes_personal_and_excludes_other_remote() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();
        let cwd = dir.path().join("Projects/misc");
        std::fs::create_dir_all(&cwd).unwrap();

        let mut cfg = Config::default();
        // Configure team-b bound to this project to prove unrelated remote workspace is still excluded when active_ws = team-a.
        cfg.workspaces.remote.push(crate::config::RemoteWorkspaceCfg {
            name: "team-b".into(),
            url: "http://127.0.0.1:1".into(),
            projects: vec!["misc".into()],
            role: "rw".into(),
            allow_insecure_http: true,
            ..Default::default()
        });

        let s = Server {
            store,
            paths: paths.clone(),
            cfg,
            session: None,
            agent: Some(AgentKind::Claude),
            cwd: Some(cwd),
            workspace: Some("team-a".into()),
            crew: None,
        };

        // Write a personal note and cache notes in team-a and team-b sharing a unique token.
        let w_pers = rpc_call(
            &s,
            "memory_write",
            json!({
                "title": "Personal Quasar Note",
                "body": "Personal convention for quasar_protocol handling.",
                "workspace": "personal",
                "scope": "global"
            }),
        );
        assert_ne!(w_pers["isError"], true, "{}", text(&w_pers));

        let now_rfc = chrono::Utc::now().to_rfc3339();
        let make_remote = |ws: &str, id: &str, title: &str| workspace::RemoteNoteRecord {
            id: id.into(),
            workspace_id: ws.into(),
            title: title.into(),
            description: "Shared note".into(),
            body: format!("Note in {ws} covering quasar_protocol rules."),
            kind: "fact".into(),
            topics: vec!["arch".into()],
            tags: vec![],
            projects: vec![],
            status: "active".into(),
            author: "alice".into(),
            confirmations: 1,
            version: 1,
            supersedes: vec![],
            verified_at: None,
            created_at: now_rfc.clone(),
            updated_at: now_rfc.clone(),
        };
        workspace::cache_remote_note(&s.store, "team-a", &make_remote("team-a", "n_a", "Team-A Quasar Note")).unwrap();
        workspace::cache_remote_note(&s.store, "team-b", &make_remote("team-b", "n_b", "Team-B Quasar Note")).unwrap();

        // Omitted workspace inside team-a: MUST include team-a AND personal, exclude team-b.
        let mq_default = text(&rpc_call(&s, "memory_query", json!({"query": "quasar_protocol"})));
        assert!(mq_default.contains("Team-A Quasar Note"), "missing team-a note: {mq_default}");
        assert!(mq_default.contains("Personal Quasar Note"), "missing personal note: {mq_default}");
        assert!(!mq_default.contains("Team-B Quasar Note"), "unrelated team-b leaked: {mq_default}");

        // Explicit workspace="auto" inside team-a: same personal + team-a behavior, excluding team-b.
        let mq_auto = text(&rpc_call(&s, "memory_query", json!({"query": "quasar_protocol", "workspace": "auto"})));
        assert!(mq_auto.contains("Team-A Quasar Note"), "missing team-a note: {mq_auto}");
        assert!(mq_auto.contains("Personal Quasar Note"), "missing personal note: {mq_auto}");
        assert!(!mq_auto.contains("Team-B Quasar Note"), "unrelated team-b leaked: {mq_auto}");

        // Explicit workspace="personal": personal-only.
        let mq_pers = text(&rpc_call(&s, "memory_query", json!({"query": "quasar_protocol", "workspace": "personal"})));
        assert!(mq_pers.contains("Personal Quasar Note"), "{mq_pers}");
        assert!(!mq_pers.contains("Team-A Quasar Note"), "{mq_pers}");
        assert!(!mq_pers.contains("Team-B Quasar Note"), "{mq_pers}");

        // Explicit workspace="team-a": strictly team-a-only.
        let mq_only_a = text(&rpc_call(&s, "memory_query", json!({"query": "quasar_protocol", "workspace": "team-a"})));
        assert!(mq_only_a.contains("Team-A Quasar Note"), "{mq_only_a}");
        assert!(!mq_only_a.contains("Personal Quasar Note"), "{mq_only_a}");
        assert!(!mq_only_a.contains("Team-B Quasar Note"), "{mq_only_a}");
    }

    #[test]
    fn memory_write_honors_workspace_redact_policy() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 16384];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let body_str = req.split("\r\n\r\n").nth(1).unwrap_or("");
            let payload: Value = serde_json::from_str(body_str).unwrap_or(Value::Null);
            assert_eq!(payload["redact"], true, "expected redact=true in POST body: {body_str}");
            let sent_body = payload["body"].as_str().unwrap_or("");
            assert!(
                !sent_body.contains("ghp_1234567890"),
                "raw secret must be redacted before upload: {sent_body}"
            );
            assert!(
                sent_body.contains("[REDACTED:github_token]"),
                "expected redacted marker in upload body: {sent_body}"
            );
            let resp = json!({
                "id": "rn_redacted",
                "workspace_id": "team-redact",
                "title": payload["title"],
                "description": payload["description"],
                "body": sent_body,
                "kind": "fact",
                "topics": [],
                "tags": [],
                "projects": [],
                "status": "active",
                "author": "alice",
                "confirmations": 1,
                "version": 1,
                "supersedes": [],
                "created_at": "2026-02-01T00:00:00Z",
                "updated_at": "2026-02-01T00:00:00Z"
            })
            .to_string();
            let http = format!(
                "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
                resp.len()
            );
            let _ = stream.write_all(http.as_bytes());
        });

        let mut cfg = Config::default();
        cfg.workspaces.remote.push(crate::config::RemoteWorkspaceCfg {
            name: "team-redact".into(),
            url: format!("http://127.0.0.1:{port}"),
            role: "rw".into(),
            auto_publish: AutoPublishMode::Live,
            allow_insecure_http: true,
            ..Default::default()
        });
        config::save_workspace_token(&paths, "team-redact", "frag_ws_redact_tok").unwrap();
        workspace::save_workspace_state(
            &paths,
            "team-redact",
            workspace::WorkspaceRuntimeMeta {
                secret_policy: "redact".into(),
                ..Default::default()
            },
        )
        .unwrap();

        let s = Server {
            store,
            paths: paths.clone(),
            cfg,
            session: None,
            agent: Some(AgentKind::Claude),
            cwd: Some(dir.path().to_path_buf()),
            workspace: Some("team-redact".into()),
            crew: None,
        };

        let res = rpc_call(
            &s,
            "memory_write",
            json!({
                "title": "Token Rotation Note",
                "body": "Old token ghp_1234567890abcdefghijklmnopqrstuvwxyz was rotated.",
                "kind": "fact"
            }),
        );
        assert_ne!(res["isError"], true, "expected clean redact+publish: {}", text(&res));
        assert!(text(&res).contains("published note to workspace 'team-redact'"), "{}", text(&res));
        let q_count = std::fs::read_dir(paths.quarantine_dir())
            .map(|rd| rd.flatten().count())
            .unwrap_or(0);
        assert_eq!(q_count, 0, "redact policy must not quarantine redacted note");

        server_thread.join().unwrap();
    }
}
