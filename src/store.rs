//! SQLite store: the source of truth for frag sessions, segments and transcript items.

use crate::model::{AgentKind, ItemKind, ParsedItem, SegmentMeta, ToolOutput, now_ms};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;
use std::path::Path;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS sessions (
  id          TEXT PRIMARY KEY,
  title       TEXT NOT NULL,
  cwd         TEXT NOT NULL,
  origin      TEXT NOT NULL DEFAULT 'external' CHECK (origin IN ('frag','external')),
  status      TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active','archived','trashed')),
  created_at  INTEGER NOT NULL,
  updated_at  INTEGER NOT NULL,
  trashed_at  INTEGER
);
CREATE TABLE IF NOT EXISTS segments (
  id               TEXT PRIMARY KEY,
  session_id       TEXT REFERENCES sessions(id) ON DELETE SET NULL,
  position         INTEGER,
  agent            TEXT NOT NULL,
  native_id        TEXT NOT NULL,
  transcript_path  TEXT NOT NULL,
  cwd              TEXT NOT NULL,
  origin           TEXT NOT NULL DEFAULT 'native' CHECK (origin IN ('native','transferred')),
  transferred_from TEXT,
  import_bytes     INTEGER NOT NULL DEFAULT 0,
  title            TEXT,
  model            TEXT,
  effort           TEXT,
  git_branch       TEXT,
  started_at       INTEGER,
  last_activity_at INTEGER,
  context_tokens   INTEGER,
  dialog_chars     INTEGER NOT NULL DEFAULT 0,
  marker_chars     INTEGER NOT NULL DEFAULT 0,
  io_chars         INTEGER NOT NULL DEFAULT 0,
  items_count      INTEGER NOT NULL DEFAULT 0,
  turns            INTEGER NOT NULL DEFAULT 0,
  UNIQUE (agent, native_id)
);
CREATE INDEX IF NOT EXISTS segments_session ON segments(session_id, position);
CREATE TABLE IF NOT EXISTS items (
  id           INTEGER PRIMARY KEY,
  segment_id   TEXT NOT NULL REFERENCES segments(id) ON DELETE CASCADE,
  ord          INTEGER NOT NULL,
  turn         INTEGER NOT NULL,
  kind         TEXT NOT NULL,
  text         TEXT,
  tool_name    TEXT,
  tool_call_id TEXT,
  marker       TEXT,
  tool_input   TEXT,
  tool_output  TEXT,
  tool_error   INTEGER,
  chars        INTEGER NOT NULL,
  io_chars     INTEGER NOT NULL DEFAULT 0,
  ts           INTEGER,
  source_ref   TEXT NOT NULL,
  UNIQUE (segment_id, source_ref)
);
CREATE INDEX IF NOT EXISTS items_seg_ord ON items(segment_id, ord);
CREATE INDEX IF NOT EXISTS items_seg_call ON items(segment_id, tool_call_id);
CREATE TABLE IF NOT EXISTS summaries (
  id          INTEGER PRIMARY KEY,
  session_id  TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  upto_item   INTEGER NOT NULL,
  method      TEXT NOT NULL CHECK (method IN ('claude_compact','llm','digest')),
  model       TEXT,
  text        TEXT NOT NULL,
  chars       INTEGER NOT NULL,
  created_at  INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS launches (
  id          INTEGER PRIMARY KEY,
  session_id  TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  agent       TEXT NOT NULL,
  cwd         TEXT NOT NULL,
  started_at  INTEGER NOT NULL,
  native_id   TEXT
);
CREATE TABLE IF NOT EXISTS ingest_state (
  path    TEXT PRIMARY KEY,
  agent   TEXT NOT NULL,
  inode   INTEGER NOT NULL,
  size    INTEGER NOT NULL,
  offset  INTEGER NOT NULL,
  mtime   INTEGER NOT NULL
);
CREATE VIRTUAL TABLE IF NOT EXISTS items_fts USING fts5(
  text, marker, tool_output, content='items', content_rowid='id'
);
CREATE TRIGGER IF NOT EXISTS items_ai AFTER INSERT ON items BEGIN
  INSERT INTO items_fts(rowid, text, marker, tool_output)
  VALUES (new.id, new.text, new.marker, substr(new.tool_output, 1, 4000));
END;
CREATE TRIGGER IF NOT EXISTS items_ad AFTER DELETE ON items BEGIN
  INSERT INTO items_fts(items_fts, rowid, text, marker, tool_output)
  VALUES ('delete', old.id, old.text, old.marker, substr(old.tool_output, 1, 4000));
END;
CREATE TRIGGER IF NOT EXISTS items_au AFTER UPDATE OF text, marker, tool_output ON items BEGIN
  INSERT INTO items_fts(items_fts, rowid, text, marker, tool_output)
  VALUES ('delete', old.id, old.text, old.marker, substr(old.tool_output, 1, 4000));
  INSERT INTO items_fts(rowid, text, marker, tool_output)
  VALUES (new.id, new.text, new.marker, substr(new.tool_output, 1, 4000));
END;
"#;

pub struct Store {
    pub conn: Connection,
}

#[derive(Clone, Debug)]
pub struct IngestState {
    pub path: String,
    pub agent: AgentKind,
    pub inode: i64,
    pub size: i64,
    pub offset: i64,
    pub mtime: i64,
}

pub struct SegmentUpsert<'a> {
    pub agent: AgentKind,
    pub native_id: &'a str,
    pub transcript_path: &'a str,
    pub cwd: &'a str,
    pub meta: &'a SegmentMeta,
}

#[derive(Clone, Debug)]
#[allow(dead_code)] // row mirror; not every field is read yet
pub struct SegmentRow {
    pub id: String,
    pub session_id: Option<String>,
    pub position: Option<i64>,
    pub agent: AgentKind,
    pub native_id: String,
    pub transcript_path: String,
    pub cwd: String,
    pub origin: String,
    pub transferred_from: Option<String>,
    pub import_bytes: i64,
    pub title: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub git_branch: Option<String>,
    pub started_at: Option<i64>,
    pub last_activity_at: Option<i64>,
    pub context_tokens: Option<i64>,
    pub dialog_chars: i64,
    pub marker_chars: i64,
    pub io_chars: i64,
    pub items_count: i64,
    pub turns: i64,
}

#[derive(Clone, Debug)]
#[allow(dead_code)] // row mirror; not every field is read yet
pub struct SessionRow {
    pub id: String,
    pub title: String,
    pub cwd: String,
    pub origin: String,
    pub status: String,
    pub created_at: i64,
    pub updated_at: i64,
    /// Agents of the segments in position order.
    pub chain: Vec<AgentKind>,
    pub last_activity_at: Option<i64>,
    pub dialog_chars: i64,
    pub marker_chars: i64,
    pub io_chars: i64,
    pub turns: i64,
}

#[derive(Clone, Debug)]
#[allow(dead_code)] // row mirror; not every field is read yet
pub struct ItemRow {
    pub id: i64,
    pub segment_id: String,
    pub agent: AgentKind,
    /// Session-global turn number (segments in position order).
    pub turn: i64,
    pub kind: ItemKind,
    pub text: Option<String>,
    pub tool_name: Option<String>,
    pub tool_call_id: Option<String>,
    pub marker: Option<String>,
    /// Only loaded when requested (`with_io`).
    pub tool_input: Option<String>,
    pub tool_output: Option<String>,
    pub tool_error: Option<bool>,
    pub chars: i64,
    pub io_chars: i64,
    pub ts: Option<i64>,
}

#[derive(Clone, Debug)]
#[allow(dead_code)] // row mirror; not every field is read yet
pub struct SearchHit {
    pub item_id: i64,
    pub session_id: String,
    pub session_title: String,
    pub segment_id: String,
    pub turn: i64,
    pub kind: ItemKind,
    pub snippet: String,
}

#[derive(Clone, Debug, Default)]
pub struct SessionFilter {
    pub agent: Option<AgentKind>,
    pub cwd_prefix: Option<String>,
    /// Statuses to include; empty = active only.
    pub statuses: Vec<String>,
    pub limit: Option<usize>,
}

pub fn segment_id(agent: AgentKind, native_id: &str) -> String {
    format!("{}:{}", agent.as_str(), native_id)
}

pub fn new_session_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

/// Turns free text into a safe FTS5 query: each word becomes a quoted term (implicit AND).
pub fn fts_query(q: &str) -> String {
    q.split_whitespace()
        .map(|w| format!("\"{}\"", w.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ")
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        Self::init(conn)
    }

    #[allow(dead_code)] // used by tests
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.execute_batch(SCHEMA)?;
        Ok(Store { conn })
    }

    // ---------- ingest state ----------

    pub fn ingest_state(&self, path: &str) -> Result<Option<IngestState>> {
        Ok(self
            .conn
            .query_row(
                "SELECT path, agent, inode, size, offset, mtime FROM ingest_state WHERE path=?1",
                [path],
                |r| {
                    Ok(IngestState {
                        path: r.get(0)?,
                        agent: AgentKind::parse(&r.get::<_, String>(1)?).unwrap_or(AgentKind::Claude),
                        inode: r.get(2)?,
                        size: r.get(3)?,
                        offset: r.get(4)?,
                        mtime: r.get(5)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn put_ingest_state(&self, s: &IngestState) -> Result<()> {
        self.conn.execute(
            "INSERT INTO ingest_state (path, agent, inode, size, offset, mtime) VALUES (?1,?2,?3,?4,?5,?6)
             ON CONFLICT(path) DO UPDATE SET agent=excluded.agent, inode=excluded.inode, size=excluded.size,
             offset=excluded.offset, mtime=excluded.mtime",
            params![s.path, s.agent.as_str(), s.inode, s.size, s.offset, s.mtime],
        )?;
        Ok(())
    }

    pub fn clear_ingest_state(&self) -> Result<()> {
        self.conn.execute("DELETE FROM ingest_state", [])?;
        Ok(())
    }

    // ---------- segments ----------

    /// Inserts the segment if missing, then merges non-null metadata.
    pub fn upsert_segment(&self, s: &SegmentUpsert) -> Result<String> {
        let id = segment_id(s.agent, s.native_id);
        self.conn.execute(
            "INSERT INTO segments (id, agent, native_id, transcript_path, cwd) VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(id) DO UPDATE SET transcript_path=excluded.transcript_path",
            params![id, s.agent.as_str(), s.native_id, s.transcript_path, s.cwd],
        )?;
        let m = s.meta;
        self.conn.execute(
            "UPDATE segments SET
               cwd = COALESCE(?2, cwd),
               title = COALESCE(?3, title),
               model = COALESCE(?4, model),
               effort = COALESCE(?5, effort),
               git_branch = COALESCE(?6, git_branch),
               started_at = COALESCE(started_at, ?7),
               last_activity_at = MAX(COALESCE(last_activity_at, 0), COALESCE(?8, 0)),
               context_tokens = COALESCE(?9, context_tokens)
             WHERE id = ?1",
            params![
                id,
                m.cwd,
                m.title,
                m.model,
                m.effort,
                m.git_branch,
                m.started_at,
                m.last_activity_at,
                m.context_tokens
            ],
        )?;
        Ok(id)
    }

    pub fn segment(&self, id: &str) -> Result<Option<SegmentRow>> {
        Ok(self
            .conn
            .query_row(&format!("{SEGMENT_SELECT} WHERE id=?1"), [id], segment_from_row)
            .optional()?)
    }

    pub fn segment_by_path(&self, path: &str) -> Result<Option<SegmentRow>> {
        Ok(self
            .conn
            .query_row(&format!("{SEGMENT_SELECT} WHERE transcript_path=?1"), [path], segment_from_row)
            .optional()?)
    }

    pub fn session_segments(&self, session_id: &str) -> Result<Vec<SegmentRow>> {
        let mut st = self
            .conn
            .prepare_cached(&format!("{SEGMENT_SELECT} WHERE session_id=?1 ORDER BY position, started_at"))?;
        let rows = st.query_map([session_id], segment_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    // ---------- summaries ----------

    /// Cached summary of the session's turns up to `upto` (session-global turn number).
    pub fn cached_summary(&self, session_id: &str, upto: i64, method: &str) -> Result<Option<(String, Option<String>)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT text, model FROM summaries WHERE session_id=?1 AND upto_item=?2 AND method=?3 ORDER BY id DESC LIMIT 1",
                params![session_id, upto, method],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    pub fn put_summary(&self, session_id: &str, upto: i64, method: &str, model: Option<&str>, text: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO summaries (session_id, upto_item, method, model, text, chars, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![session_id, upto, method, model, text, text.chars().count() as i64, now_ms()],
        )?;
        Ok(())
    }

    /// Marks a segment as written by a frag transfer: ingest skips its first `import_bytes`.
    pub fn mark_transferred(&self, segment_id: &str, from: Option<&str>, import_bytes: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE segments SET origin='transferred', transferred_from=?2, import_bytes=?3 WHERE id=?1",
            params![segment_id, from, import_bytes],
        )?;
        Ok(())
    }

    /// Recomputes the cached size aggregates of a segment.
    pub fn refresh_segment_stats(&self, segment_id: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE segments SET
               dialog_chars = (SELECT COALESCE(SUM(chars),0) FROM items WHERE segment_id=?1 AND kind IN ('user','assistant')),
               marker_chars = (SELECT COALESCE(SUM(chars),0) FROM items WHERE segment_id=?1 AND kind='tool'),
               io_chars     = (SELECT COALESCE(SUM(io_chars),0) FROM items WHERE segment_id=?1),
               items_count  = (SELECT COUNT(*) FROM items WHERE segment_id=?1),
               turns        = (SELECT COALESCE(MAX(turn),0) FROM items WHERE segment_id=?1)
             WHERE id=?1",
            [segment_id],
        )?;
        Ok(())
    }

    // ---------- items ----------

    /// Appends parsed items to a segment, assigning `ord` and segment-local `turn`.
    /// Items already present (same `source_ref`) are skipped. Returns the number inserted.
    pub fn insert_items(&self, segment_id: &str, items: &[ParsedItem]) -> Result<usize> {
        let tx = self.conn.unchecked_transaction()?;
        let (mut ord, mut turn): (i64, i64) = tx.query_row(
            "SELECT COALESCE(MAX(ord), -1) + 1, COALESCE(MAX(turn), 0) FROM items WHERE segment_id=?1",
            [segment_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let mut inserted = 0;
        {
            let mut st = tx.prepare_cached(
                "INSERT OR IGNORE INTO items (segment_id, ord, turn, kind, text, tool_name, tool_call_id, marker,
                   tool_input, tool_output, tool_error, chars, io_chars, ts, source_ref)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
            )?;
            for it in items {
                let next_turn = if it.starts_turn { turn + 1 } else { turn };
                let tool = it.tool.as_ref();
                let chars = match it.kind {
                    ItemKind::Tool => tool.map(|t| t.marker.chars().count()).unwrap_or(0),
                    _ => it.text.as_deref().map(|t| t.chars().count()).unwrap_or(0),
                } as i64;
                let io = tool
                    .map(|t| t.input.len() + t.output.as_deref().map(str::len).unwrap_or(0))
                    .unwrap_or(0) as i64;
                let n = st.execute(params![
                    segment_id,
                    ord,
                    next_turn,
                    it.kind.as_str(),
                    it.text,
                    tool.map(|t| t.name.as_str()),
                    tool.map(|t| t.call_id.as_str()),
                    tool.map(|t| t.marker.as_str()),
                    tool.map(|t| t.input.as_str()),
                    tool.and_then(|t| t.output.as_deref()),
                    tool.and_then(|t| t.is_error),
                    chars,
                    io,
                    it.ts,
                    it.source_ref
                ])?;
                if n > 0 {
                    ord += 1;
                    turn = next_turn;
                    inserted += 1;
                }
            }
        }
        tx.commit()?;
        Ok(inserted)
    }

    /// Attaches outputs to previously inserted tool calls of the segment.
    pub fn apply_outputs(&self, segment_id: &str, outputs: &[ToolOutput]) -> Result<()> {
        if outputs.is_empty() {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut st = tx.prepare_cached(
                "UPDATE items SET tool_output=?3, tool_error=?4,
                   io_chars = length(COALESCE(tool_input,'')) + length(?3)
                 WHERE segment_id=?1 AND tool_call_id=?2 AND kind='tool'",
            )?;
            for o in outputs {
                st.execute(params![segment_id, o.call_id, o.output, o.is_error])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Items of a session in order, with session-global turn numbers. Items inside the
    /// transferred prefix of a segment are never stored (ingest skips `import_bytes`).
    /// `with_io` loads tool inputs and outputs (large); otherwise they are `None`.
    pub fn session_items(&self, session_id: &str, with_io: bool) -> Result<Vec<ItemRow>> {
        let segments = self.session_segments(session_id)?;
        let io_cols = if with_io { "tool_input, tool_output" } else { "NULL, NULL" };
        let sql = format!(
            "SELECT id, segment_id, turn, kind, text, tool_name, tool_call_id, marker, {io_cols},
                    tool_error, chars, io_chars, ts
             FROM items WHERE segment_id=?1 ORDER BY ord"
        );
        let mut st = self.conn.prepare_cached(&sql)?;
        let mut out = Vec::new();
        let mut offset = 0i64;
        for seg in &segments {
            let rows = st.query_map([&seg.id], |r| {
                Ok(ItemRow {
                    id: r.get(0)?,
                    segment_id: r.get(1)?,
                    agent: seg.agent,
                    turn: r.get::<_, i64>(2)? + offset,
                    kind: ItemKind::parse(&r.get::<_, String>(3)?).unwrap_or(ItemKind::Injected),
                    text: r.get(4)?,
                    tool_name: r.get(5)?,
                    tool_call_id: r.get(6)?,
                    marker: r.get(7)?,
                    tool_input: r.get(8)?,
                    tool_output: r.get(9)?,
                    tool_error: r.get::<_, Option<i64>>(10)?.map(|v| v != 0),
                    chars: r.get(11)?,
                    io_chars: r.get(12)?,
                    ts: r.get(13)?,
                })
            })?;
            for row in rows {
                out.push(row?);
            }
            offset += seg.turns;
        }
        Ok(out)
    }

    /// Turn offset of each segment of a session (sum of the turns of earlier segments).
    pub fn turn_offsets(&self, session_id: &str) -> Result<HashMap<String, i64>> {
        let mut map = HashMap::new();
        let mut offset = 0;
        for seg in self.session_segments(session_id)? {
            map.insert(seg.id.clone(), offset);
            offset += seg.turns;
        }
        Ok(map)
    }

    /// One item with full tool I/O.
    #[allow(dead_code)]
    pub fn item(&self, id: i64) -> Result<Option<ItemRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT i.id, i.segment_id, i.turn, i.kind, i.text, i.tool_name, i.tool_call_id, i.marker,
                        i.tool_input, i.tool_output, i.tool_error, i.chars, i.io_chars, i.ts, g.agent
                 FROM items i JOIN segments g ON g.id=i.segment_id WHERE i.id=?1",
                [id],
                |r| {
                    Ok(ItemRow {
                        id: r.get(0)?,
                        segment_id: r.get(1)?,
                        turn: r.get(2)?,
                        kind: ItemKind::parse(&r.get::<_, String>(3)?).unwrap_or(ItemKind::Injected),
                        text: r.get(4)?,
                        tool_name: r.get(5)?,
                        tool_call_id: r.get(6)?,
                        marker: r.get(7)?,
                        tool_input: r.get(8)?,
                        tool_output: r.get(9)?,
                        tool_error: r.get::<_, Option<i64>>(10)?.map(|v| v != 0),
                        chars: r.get(11)?,
                        io_chars: r.get(12)?,
                        ts: r.get(13)?,
                        agent: AgentKind::parse(&r.get::<_, String>(14)?).unwrap_or(AgentKind::Claude),
                    })
                },
            )
            .optional()?)
    }

    // ---------- sessions ----------

    pub fn create_session(&self, title: &str, cwd: &str, origin: &str) -> Result<String> {
        let id = new_session_id();
        let now = now_ms();
        self.conn.execute(
            "INSERT INTO sessions (id, title, cwd, origin, created_at, updated_at) VALUES (?1,?2,?3,?4,?5,?5)",
            params![id, title, cwd, origin, now],
        )?;
        Ok(id)
    }

    /// Moves a segment to the end of a session. An external session left empty is deleted.
    pub fn attach_segment(&self, segment_id: &str, session_id: &str) -> Result<()> {
        let prev: Option<String> = self
            .conn
            .query_row("SELECT session_id FROM segments WHERE id=?1", [segment_id], |r| r.get(0))
            .optional()?
            .flatten();
        let pos: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(position), -1) + 1 FROM segments WHERE session_id=?1",
            [session_id],
            |r| r.get(0),
        )?;
        self.conn.execute(
            "UPDATE segments SET session_id=?2, position=?3 WHERE id=?1",
            params![segment_id, session_id, pos],
        )?;
        self.touch_session(session_id)?;
        if let Some(prev) = prev.filter(|p| p != session_id) {
            self.conn.execute(
                "DELETE FROM sessions WHERE id=?1 AND origin='external'
                   AND NOT EXISTS (SELECT 1 FROM segments WHERE session_id=?1)",
                [prev],
            )?;
        }
        Ok(())
    }

    /// Gives an unassigned segment its own external session. Returns the session id.
    pub fn ensure_session_for_segment(&self, segment_id: &str) -> Result<String> {
        let seg = self.segment(segment_id)?.context("unknown segment")?;
        if let Some(s) = seg.session_id {
            return Ok(s);
        }
        let title = seg.title.clone().unwrap_or_else(|| "untitled".into());
        let id = self.create_session(&title, &seg.cwd, "external")?;
        self.attach_segment(segment_id, &id)?;
        Ok(id)
    }

    /// Keeps the title of a single-segment external session in sync with its segment.
    pub fn sync_external_title(&self, segment_id: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE sessions SET title = (SELECT title FROM segments WHERE id=?1)
             WHERE id = (SELECT session_id FROM segments WHERE id=?1) AND origin='external'
               AND (SELECT title FROM segments WHERE id=?1) IS NOT NULL
               AND (SELECT COUNT(*) FROM segments g WHERE g.session_id = sessions.id) = 1",
            [segment_id],
        )?;
        Ok(())
    }

    pub fn touch_session(&self, session_id: &str) -> Result<()> {
        self.conn.execute("UPDATE sessions SET updated_at=?2 WHERE id=?1", params![session_id, now_ms()])?;
        Ok(())
    }

    pub fn set_title(&self, session_id: &str, title: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE sessions SET title=?2, origin=CASE WHEN origin='external' THEN 'external' ELSE origin END WHERE id=?1",
            params![session_id, title],
        )?;
        Ok(())
    }

    /// `active` | `archived` | `trashed`
    pub fn set_status(&self, session_id: &str, status: &str) -> Result<()> {
        let trashed_at = (status == "trashed").then(now_ms);
        self.conn.execute(
            "UPDATE sessions SET status=?2, trashed_at=?3, updated_at=?4 WHERE id=?1",
            params![session_id, status, trashed_at, now_ms()],
        )?;
        Ok(())
    }

    /// Deletes a session and all its segments and items from the store (not native files).
    pub fn purge_session(&self, session_id: &str) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM ingest_state WHERE path IN (SELECT transcript_path FROM segments WHERE session_id=?1)",
            [session_id],
        )?;
        tx.execute("DELETE FROM segments WHERE session_id=?1", [session_id])?;
        tx.execute("DELETE FROM sessions WHERE id=?1", [session_id])?;
        tx.commit()?;
        Ok(())
    }

    /// Resolves a full id or a unique prefix.
    pub fn resolve_session(&self, id_or_prefix: &str) -> Result<String> {
        let mut st = self.conn.prepare_cached("SELECT id FROM sessions WHERE id LIKE ?1 || '%' LIMIT 2")?;
        let ids: Vec<String> = st
            .query_map([id_or_prefix], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        match ids.len() {
            0 => bail!("no session matches '{id_or_prefix}'"),
            1 => Ok(ids.into_iter().next().unwrap()),
            _ => bail!("'{id_or_prefix}' is ambiguous; use more characters"),
        }
    }

    pub fn session(&self, id: &str) -> Result<SessionRow> {
        let mut rows = self.query_sessions("WHERE s.id = ?1", &[&id], None)?;
        rows.pop().context("session not found")
    }

    pub fn list_sessions(&self, f: &SessionFilter) -> Result<Vec<SessionRow>> {
        let statuses = if f.statuses.is_empty() { vec!["active".to_string()] } else { f.statuses.clone() };
        let list = statuses.iter().map(|s| format!("'{}'", s.replace('\'', ""))).collect::<Vec<_>>().join(",");
        let mut where_ = format!("WHERE s.status IN ({list})");
        let agent = f.agent.map(|a| a.as_str().to_string());
        let cwd = f.cwd_prefix.clone();
        let mut args: Vec<&dyn rusqlite::ToSql> = Vec::new();
        if let Some(a) = &agent {
            where_.push_str(" AND EXISTS (SELECT 1 FROM segments g WHERE g.session_id=s.id AND g.agent=?1)");
            args.push(a);
        }
        if let Some(c) = &cwd {
            where_.push_str(&format!(" AND s.cwd LIKE ?{} || '%'", args.len() + 1));
            args.push(c);
        }
        self.query_sessions(&where_, &args, f.limit)
    }

    fn query_sessions(&self, where_: &str, args: &[&dyn rusqlite::ToSql], limit: Option<usize>) -> Result<Vec<SessionRow>> {
        let limit = limit.map(|l| format!(" LIMIT {l}")).unwrap_or_default();
        let sql = format!(
            "SELECT s.id, s.title, s.cwd, s.origin, s.status, s.created_at, s.updated_at,
                    (SELECT group_concat(agent, ',') FROM (SELECT agent FROM segments WHERE session_id=s.id ORDER BY position)),
                    (SELECT MAX(last_activity_at) FROM segments WHERE session_id=s.id),
                    (SELECT COALESCE(SUM(dialog_chars),0) FROM segments WHERE session_id=s.id),
                    (SELECT COALESCE(SUM(marker_chars),0) FROM segments WHERE session_id=s.id),
                    (SELECT COALESCE(SUM(io_chars),0) FROM segments WHERE session_id=s.id),
                    (SELECT COALESCE(SUM(turns),0) FROM segments WHERE session_id=s.id)
             FROM sessions s {where_}
             ORDER BY COALESCE((SELECT MAX(last_activity_at) FROM segments WHERE session_id=s.id), s.updated_at) DESC{limit}"
        );
        let mut st = self.conn.prepare(&sql)?;
        let rows = st.query_map(args, |r| {
            let chain: Option<String> = r.get(7)?;
            Ok(SessionRow {
                id: r.get(0)?,
                title: r.get(1)?,
                cwd: r.get(2)?,
                origin: r.get(3)?,
                status: r.get(4)?,
                created_at: r.get(5)?,
                updated_at: r.get(6)?,
                chain: chain
                    .unwrap_or_default()
                    .split(',')
                    .filter_map(AgentKind::parse)
                    .collect(),
                last_activity_at: r.get(8)?,
                dialog_chars: r.get(9)?,
                marker_chars: r.get(10)?,
                io_chars: r.get(11)?,
                turns: r.get(12)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Full-text search over dialog text, markers and (the start of) tool outputs.
    pub fn search(&self, query: &str, session: Option<&str>, limit: usize) -> Result<Vec<SearchHit>> {
        let q = fts_query(query);
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let sql = format!(
            "SELECT i.id, g.session_id, s.title, i.segment_id, i.turn, i.kind,
                    snippet(items_fts, -1, '«', '»', '…', 16)
             FROM items_fts
             JOIN items i ON i.id = items_fts.rowid
             JOIN segments g ON g.id = i.segment_id
             JOIN sessions s ON s.id = g.session_id
             WHERE items_fts MATCH ?1 AND s.status != 'trashed' AND i.kind != 'injected' {}
             ORDER BY rank LIMIT {limit}",
            if session.is_some() { "AND g.session_id = ?2" } else { "" }
        );
        let mut st = self.conn.prepare(&sql)?;
        let map = |r: &rusqlite::Row| {
            Ok(SearchHit {
                item_id: r.get(0)?,
                session_id: r.get(1)?,
                session_title: r.get(2)?,
                segment_id: r.get(3)?,
                turn: r.get(4)?,
                kind: ItemKind::parse(&r.get::<_, String>(5)?).unwrap_or(ItemKind::Injected),
                snippet: r.get(6)?,
            })
        };
        let mut hits: Vec<SearchHit> = match session {
            Some(s) => st.query_map(params![q, s], map)?.collect::<rusqlite::Result<_>>()?,
            None => st.query_map(params![q], map)?.collect::<rusqlite::Result<_>>()?,
        };
        // Convert segment-local turns to session-global turns.
        let mut offsets: HashMap<String, HashMap<String, i64>> = HashMap::new();
        for h in &mut hits {
            if !offsets.contains_key(&h.session_id) {
                offsets.insert(h.session_id.clone(), self.turn_offsets(&h.session_id)?);
            }
            h.turn += offsets[&h.session_id].get(&h.segment_id).copied().unwrap_or(0);
        }
        Ok(hits)
    }
}

const SEGMENT_SELECT: &str = "SELECT id, session_id, position, agent, native_id, transcript_path, cwd, origin,
    transferred_from, import_bytes, title, model, effort, git_branch, started_at, last_activity_at,
    context_tokens, dialog_chars, marker_chars, io_chars, items_count, turns FROM segments";

fn segment_from_row(r: &rusqlite::Row) -> rusqlite::Result<SegmentRow> {
    Ok(SegmentRow {
        id: r.get(0)?,
        session_id: r.get(1)?,
        position: r.get(2)?,
        agent: AgentKind::parse(&r.get::<_, String>(3)?).unwrap_or(AgentKind::Claude),
        native_id: r.get(4)?,
        transcript_path: r.get(5)?,
        cwd: r.get(6)?,
        origin: r.get(7)?,
        transferred_from: r.get(8)?,
        import_bytes: r.get(9)?,
        title: r.get(10)?,
        model: r.get(11)?,
        effort: r.get(12)?,
        git_branch: r.get(13)?,
        started_at: r.get(14)?,
        last_activity_at: r.get(15)?,
        context_tokens: r.get(16)?,
        dialog_chars: r.get(17)?,
        marker_chars: r.get(18)?,
        io_chars: r.get(19)?,
        items_count: r.get(20)?,
        turns: r.get(21)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ToolCall;

    fn item(r: &str, kind: ItemKind, text: &str, starts: bool) -> ParsedItem {
        ParsedItem { source_ref: r.into(), kind, text: Some(text.into()), tool: None, ts: None, starts_turn: starts }
    }

    #[test]
    fn ingest_items_turns_and_search() {
        let st = Store::open_in_memory().unwrap();
        let meta = SegmentMeta { title: Some("t".into()), ..Default::default() };
        let seg = st
            .upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "a1", transcript_path: "/x", cwd: "/w", meta: &meta })
            .unwrap();
        let mut tool = item("3", ItemKind::Tool, "", false);
        tool.text = None;
        tool.tool = Some(ToolCall { call_id: "c1".into(), name: "Bash".into(), input: "{}".into(), marker: "Bash ls".into(), ..Default::default() });
        let items = vec![
            item("1", ItemKind::User, "find the pelican bug", true),
            item("2", ItemKind::Assistant, "looking", false),
            tool,
            item("4", ItemKind::User, "next", true),
        ];
        assert_eq!(st.insert_items(&seg, &items).unwrap(), 4);
        assert_eq!(st.insert_items(&seg, &items).unwrap(), 0, "idempotent");
        st.apply_outputs(&seg, &[ToolOutput { call_id: "c1".into(), output: "file.rs".into(), is_error: false }]).unwrap();
        st.refresh_segment_stats(&seg).unwrap();
        let sid = st.ensure_session_for_segment(&seg).unwrap();
        let rows = st.session_items(&sid, true).unwrap();
        assert_eq!(rows.iter().map(|r| r.turn).collect::<Vec<_>>(), vec![1, 1, 1, 2]);
        assert_eq!(rows[2].tool_output.as_deref(), Some("file.rs"));
        let s = st.session(&sid).unwrap();
        assert_eq!(s.turns, 2);
        assert_eq!(s.chain, vec![AgentKind::Claude]);
        let hits = st.search("pelican", None, 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].turn, 1);
        assert_eq!(st.resolve_session(&sid[..6]).unwrap(), sid);
    }

    #[test]
    fn attach_moves_segment_and_drops_empty_external_session() {
        let st = Store::open_in_memory().unwrap();
        let meta = SegmentMeta::default();
        let a = st.upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "a", transcript_path: "/a", cwd: "/w", meta: &meta }).unwrap();
        let b = st.upsert_segment(&SegmentUpsert { agent: AgentKind::Codex, native_id: "b", transcript_path: "/b", cwd: "/w", meta: &meta }).unwrap();
        st.insert_items(&a, &[item("1", ItemKind::User, "one", true)]).unwrap();
        st.insert_items(&b, &[item("1", ItemKind::User, "two", true)]).unwrap();
        st.refresh_segment_stats(&a).unwrap();
        st.refresh_segment_stats(&b).unwrap();
        let sa = st.ensure_session_for_segment(&a).unwrap();
        let sb = st.ensure_session_for_segment(&b).unwrap();
        st.attach_segment(&b, &sa).unwrap();
        assert!(st.session(&sb).is_err(), "empty external session removed");
        let s = st.session(&sa).unwrap();
        assert_eq!(s.chain, vec![AgentKind::Claude, AgentKind::Codex]);
        let turns: Vec<i64> = st.session_items(&sa, false).unwrap().iter().map(|r| r.turn).collect();
        assert_eq!(turns, vec![1, 2]);
    }
}
