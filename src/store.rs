//! SQLite store: the source of truth for frag sessions, segments and transcript items.

use crate::curation;
use crate::model::{AgentKind, ItemKind, ParsedItem, SegmentMeta, SideQa, ToolOutput, now_ms};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::Path;

/// (segment id, segment-local turn) -> (session-global turn, block order): `Store::turn_numbers`.
pub type TurnNumbers = HashMap<(String, i64), (i64, usize)>;

/// Every session not named in frag takes the title of its most recently active titled segment.
const SYNC_ALL_TITLES: &str = "UPDATE sessions SET title = (SELECT g.title FROM segments g
     WHERE g.session_id = sessions.id AND g.title IS NOT NULL AND trim(g.title) != ''
       AND g.title NOT LIKE 'This is a continuation of frag session%'
     ORDER BY COALESCE(g.last_activity_at, g.started_at, 0) DESC, g.position DESC LIMIT 1)
   WHERE named = 0 AND EXISTS (SELECT 1 FROM segments g WHERE g.session_id = sessions.id
     AND g.title IS NOT NULL AND trim(g.title) != ''
       AND g.title NOT LIKE 'This is a continuation of frag session%');";

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS sessions (
  id          TEXT PRIMARY KEY,
  title       TEXT NOT NULL,
  cwd         TEXT NOT NULL,
  origin      TEXT NOT NULL DEFAULT 'external' CHECK (origin IN ('frag','external')),
  status      TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active','archived','trashed')),
  created_at  INTEGER NOT NULL,
  updated_at  INTEGER NOT NULL,
  trashed_at  INTEGER,
  hidden              TEXT,
  keep                INTEGER NOT NULL DEFAULT 0,
  named               INTEGER NOT NULL DEFAULT 0,
  workspace           TEXT NOT NULL DEFAULT 'personal',
  share_mode          TEXT NOT NULL DEFAULT 'private',
  remote_snap_id      TEXT,
  remote_version      INTEGER NOT NULL DEFAULT 0,
  last_synced_item_id INTEGER NOT NULL DEFAULT 0,
  sync_status         TEXT NOT NULL DEFAULT '',
  redact_on_push      INTEGER NOT NULL DEFAULT 0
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
  source           TEXT,
  covers           TEXT,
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

const MEMORY_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS memory_pages (
  path             TEXT PRIMARY KEY,
  id               TEXT NOT NULL,
  tier             TEXT NOT NULL CHECK (tier IN ('curated','episode')),
  title            TEXT NOT NULL,
  description      TEXT NOT NULL DEFAULT '',
  kind             TEXT NOT NULL DEFAULT 'fact',
  scope            TEXT NOT NULL DEFAULT 'global',
  agent            TEXT NOT NULL DEFAULT 'any',
  status           TEXT NOT NULL DEFAULT 'active',
  pinned           INTEGER NOT NULL DEFAULT 1,
  is_index         INTEGER NOT NULL DEFAULT 0,
  salience         REAL NOT NULL DEFAULT 1.0,
  access_count     INTEGER NOT NULL DEFAULT 0,
  last_accessed_at INTEGER,
  created_at       INTEGER NOT NULL,
  modified_at      INTEGER NOT NULL,
  expires_at       INTEGER,
  mtime            INTEGER NOT NULL,
  size             INTEGER NOT NULL,
  content_hash     TEXT NOT NULL,
  origin_session   TEXT,
  tags_text        TEXT NOT NULL DEFAULT '',
  body             TEXT NOT NULL,
  folded_text      TEXT NOT NULL,
  embedding        BLOB,
  embedding_model  TEXT,
  workspace        TEXT NOT NULL DEFAULT 'personal',
  author           TEXT NOT NULL DEFAULT '',
  confirmations    INTEGER NOT NULL DEFAULT 1,
  remote_version   INTEGER NOT NULL DEFAULT 0,
  verified_at      INTEGER
);
CREATE INDEX IF NOT EXISTS memory_pages_id ON memory_pages(id);
CREATE INDEX IF NOT EXISTS memory_pages_scope ON memory_pages(scope, status);
CREATE TABLE IF NOT EXISTS memory_file_hashes (
  page_path TEXT PRIMARY KEY REFERENCES memory_pages(path) ON DELETE CASCADE,
  file_hash TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS memory_tags (
  page_path TEXT NOT NULL REFERENCES memory_pages(path) ON DELETE CASCADE,
  tag       TEXT NOT NULL,
  PRIMARY KEY (page_path, tag)
);
CREATE INDEX IF NOT EXISTS memory_tags_tag ON memory_tags(tag);
CREATE TABLE IF NOT EXISTS memory_projects (
  page_path   TEXT NOT NULL REFERENCES memory_pages(path) ON DELETE CASCADE,
  project_key TEXT NOT NULL,
  PRIMARY KEY (page_path, project_key)
);
CREATE INDEX IF NOT EXISTS memory_projects_key ON memory_projects(project_key);
CREATE TABLE IF NOT EXISTS memory_links (
  from_path TEXT NOT NULL REFERENCES memory_pages(path) ON DELETE CASCADE,
  to_target TEXT NOT NULL,
  to_path   TEXT,
  PRIMARY KEY (from_path, to_target)
);
CREATE INDEX IF NOT EXISTS memory_links_to ON memory_links(to_path);
CREATE TABLE IF NOT EXISTS memory_access_log (
  id        INTEGER PRIMARY KEY,
  page_path TEXT NOT NULL REFERENCES memory_pages(path) ON DELETE CASCADE,
  ts        INTEGER NOT NULL,
  signal    TEXT NOT NULL CHECK (signal IN ('query_hit','read','helpful','not_helpful','link_hop'))
);
CREATE INDEX IF NOT EXISTS memory_access_log_page_ts ON memory_access_log(page_path, ts);
CREATE TABLE IF NOT EXISTS memory_capture (
  session_id       TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
  last_item_id     INTEGER NOT NULL DEFAULT 0,
  last_turns       INTEGER NOT NULL DEFAULT 0,
  llm_last_item_id INTEGER NOT NULL DEFAULT 0,
  llm_last_turns   INTEGER NOT NULL DEFAULT 0,
  captured_at      INTEGER NOT NULL,
  method           TEXT NOT NULL CHECK (method IN ('zero_llm','llm')),
  episode_path     TEXT
);
CREATE VIRTUAL TABLE IF NOT EXISTS memory_fts USING fts5(
  title, description, tags_text, folded_text,
  content='memory_pages', content_rowid='rowid',
  tokenize='porter unicode61'
);
CREATE TRIGGER IF NOT EXISTS memory_ai AFTER INSERT ON memory_pages BEGIN
  INSERT INTO memory_fts(rowid, title, description, tags_text, folded_text)
  VALUES (new.rowid, new.title, new.description, new.tags_text, new.folded_text);
END;
CREATE TRIGGER IF NOT EXISTS memory_ad AFTER DELETE ON memory_pages BEGIN
  INSERT INTO memory_fts(memory_fts, rowid, title, description, tags_text, folded_text)
  VALUES ('delete', old.rowid, old.title, old.description, old.tags_text, old.folded_text);
END;
CREATE TRIGGER IF NOT EXISTS memory_au AFTER UPDATE OF title, description, tags_text, folded_text ON memory_pages BEGIN
  INSERT INTO memory_fts(memory_fts, rowid, title, description, tags_text, folded_text)
  VALUES ('delete', old.rowid, old.title, old.description, old.tags_text, old.folded_text);
  INSERT INTO memory_fts(rowid, title, description, tags_text, folded_text)
  VALUES (new.rowid, new.title, new.description, new.tags_text, new.folded_text);
END;
"#;

const WORKSPACE_SCHEMA: &str = r#"
CREATE INDEX IF NOT EXISTS idx_sessions_workspace ON sessions(workspace, updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_memory_pages_workspace ON memory_pages(workspace, status);
CREATE TABLE IF NOT EXISTS memory_topics (
  page_path TEXT NOT NULL REFERENCES memory_pages(path) ON DELETE CASCADE,
  topic     TEXT NOT NULL,
  PRIMARY KEY (page_path, topic)
);
CREATE INDEX IF NOT EXISTS idx_memory_topics_topic ON memory_topics(topic);
CREATE TABLE IF NOT EXISTS shared_sessions_cache (
  id              TEXT PRIMARY KEY,
  workspace       TEXT NOT NULL,
  title           TEXT NOT NULL,
  summary         TEXT NOT NULL DEFAULT '',
  topics_json     TEXT NOT NULL DEFAULT '[]',
  shared_by       TEXT NOT NULL DEFAULT '',
  access_mode     TEXT NOT NULL DEFAULT 'ro' CHECK (access_mode IN ('ro','rw')),
  locked_by       TEXT,
  lock_expires_at INTEGER,
  version         INTEGER NOT NULL DEFAULT 1,
  turns_json      TEXT NOT NULL DEFAULT '[]',
  tools_included  INTEGER NOT NULL DEFAULT 0,
  updated_at      INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_shared_sessions_cache_ws ON shared_sessions_cache(workspace, updated_at DESC);
"#;

/// Side questions (`/btw`, `/side`) asked inside a session, outside its main dialog. `segment_id`
/// is the parent segment, without a foreign key: a side thread can be read before its parent.
/// Rows stay when the native file is gone (Agy deletes its side databases).
const SIDE_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS side_questions (
  id         TEXT PRIMARY KEY,
  segment_id TEXT NOT NULL,
  agent      TEXT NOT NULL,
  asked_at   INTEGER,
  question   TEXT NOT NULL,
  answer     TEXT,
  source     TEXT NOT NULL,
  source_mtime INTEGER
);
CREATE TABLE IF NOT EXISTS purged_side_parents (segment_id TEXT PRIMARY KEY);
CREATE INDEX IF NOT EXISTS side_questions_segment ON side_questions(segment_id, asked_at);
CREATE VIRTUAL TABLE IF NOT EXISTS side_fts USING fts5(
  question, answer, content='side_questions', content_rowid='rowid'
);
CREATE TRIGGER IF NOT EXISTS side_ai AFTER INSERT ON side_questions BEGIN
  INSERT INTO side_fts(rowid, question, answer) VALUES (new.rowid, new.question, new.answer);
END;
CREATE TRIGGER IF NOT EXISTS side_ad AFTER DELETE ON side_questions BEGIN
  INSERT INTO side_fts(side_fts, rowid, question, answer) VALUES ('delete', old.rowid, old.question, old.answer);
END;
CREATE TRIGGER IF NOT EXISTS side_au AFTER UPDATE OF question, answer ON side_questions BEGIN
  INSERT INTO side_fts(side_fts, rowid, question, answer) VALUES ('delete', old.rowid, old.question, old.answer);
  INSERT INTO side_fts(rowid, question, answer) VALUES (new.rowid, new.question, new.answer);
END;
CREATE TRIGGER IF NOT EXISTS segment_side_ad AFTER DELETE ON segments BEGIN
  INSERT OR IGNORE INTO purged_side_parents(segment_id) VALUES (old.id);
  DELETE FROM side_questions WHERE segment_id=old.id;
END;
"#;

/// `PRAGMA user_version` of the current schema. 0 = a store created before versioning (v1).
const SCHEMA_VERSION: i64 = 9;

fn migrate_v9(conn: &Connection) -> Result<()> {
    add_column(conn, "sessions", "kind", "TEXT NOT NULL DEFAULT 'chat' CHECK(kind IN ('chat','crew','role'))")?;
    add_column(conn, "sessions", "parent_id", "TEXT REFERENCES sessions(id) ON DELETE CASCADE")?;
    add_column(conn, "sessions", "role", "TEXT")?;
    conn.execute_batch(include_str!("crew/schema.sql"))?;
    Ok(())
}

/// v1 -> v2: session visibility (`hidden`, `keep`), segment `source`, and the fixed user/injected
/// classification. Items of segments whose transcript still exists are dropped, so the next
/// ingest rebuilds them from offset 0. Segments whose transcript is gone keep their items: the
/// store may hold the only copy. Summaries of rebuilt sessions refer to old item ids and are
/// dropped. The caller holds the transaction.
fn migrate_v2(conn: &Connection) -> Result<()> {
    add_column(conn, "sessions", "hidden", "TEXT")?;
    add_column(conn, "sessions", "keep", "INTEGER NOT NULL DEFAULT 0")?;
    add_column(conn, "segments", "source", "TEXT")?;
    let segs: Vec<(String, String)> = {
        let mut st = conn.prepare("SELECT id, transcript_path FROM segments")?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?
    };
    for (id, path) in segs.iter().filter(|(_, p)| Path::new(p).exists()) {
        conn.execute("DELETE FROM summaries WHERE session_id = (SELECT session_id FROM segments WHERE id=?1)", [id])?;
        conn.execute("DELETE FROM items WHERE segment_id=?1", [id])?;
        conn.execute(
            "UPDATE segments SET dialog_chars=0, marker_chars=0, io_chars=0, items_count=0, turns=0 WHERE id=?1",
            [id],
        )?;
        conn.execute("DELETE FROM ingest_state WHERE path=?1", [path])?;
    }
    Ok(())
}

/// v2 -> v3: `segments.covers`, what a frag transfer gave its segment (the last item of each
/// segment it held). Transfers made before v3 recorded nothing; they are taken to have held what
/// the other segments of their session wrote up to the transfer. Coming from v1 (`backfill`
/// false), the items are gone until the next ingest rebuilds them: those transfers keep no record
/// of coverage. The caller holds the transaction.
fn migrate_v3(conn: &Connection, backfill: bool) -> Result<()> {
    add_column(conn, "segments", "covers", "TEXT")?;
    if !backfill {
        return Ok(());
    }
    let transfers: Vec<(String, String, i64)> = {
        let mut st = conn.prepare(
            "SELECT id, session_id, started_at FROM segments
             WHERE origin='transferred' AND covers IS NULL AND session_id IS NOT NULL AND started_at IS NOT NULL",
        )?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?
    };
    let mut marks = conn.prepare(
        "SELECT g.id, MAX(i.ord) FROM segments g JOIN items i ON i.segment_id = g.id
         WHERE g.session_id=?1 AND g.id != ?2 AND i.ts <= ?3 GROUP BY g.id",
    )?;
    for (id, sid, at) in transfers {
        let covers: HashMap<String, i64> =
            marks.query_map(params![sid, id, at], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
        conn.execute("UPDATE segments SET covers=?2 WHERE id=?1", params![id, serde_json::to_string(&covers)?])?;
    }
    Ok(())
}

/// Upgrades an existing store to `SCHEMA_VERSION`, once even when several frag processes start
/// together: the version is read again under an IMMEDIATE transaction.
fn upgrade(conn: &Connection, path: Option<&Path>, version: i64) -> Result<()> {
    // VACUUM INTO cannot run inside a transaction, so the copy is taken first and dropped again
    // when another process has migrated meanwhile.
    let bak = match path {
        Some(p) => Some(backup(conn, p, version)?),
        None => None,
    };
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let now: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if now >= SCHEMA_VERSION {
        drop(tx);
        if let Some(b) = bak {
            let _ = std::fs::remove_file(b);
        }
        return Ok(());
    }
    if now < 2 {
        migrate_v2(&tx)?;
    }
    if now < 3 {
        migrate_v3(&tx, now >= 2)?;
    }
    if now < 4 {
        // v4: `sessions.named`, a title the user gave in frag (`frag new --title`, the New
        // dialog). Earlier sessions follow their segments' titles.
        add_column(&tx, "sessions", "named", "INTEGER NOT NULL DEFAULT 0")?;
        tx.execute_batch(SYNC_ALL_TITLES)?;
    }
    if now < 5 {
        // Read Claude folder changes already present in cached transcripts. Keep the
        // indexed items and each transfer's import offset.
        tx.execute("DELETE FROM ingest_state WHERE agent='claude'", [])?;
    }
    if now < 6 {
        // v6: purely additive memory index, links, access log, capture state, and FTS5.
        tx.execute_batch(MEMORY_SCHEMA)?;
    }
    // A pre-consolidation v7 store (`consolidate_v7`) gets the missing v7 columns too.
    if now < 7 || !v7_complete(&tx)? {
        migrate_v7(&tx)?;
    }
    if now < 8 {
        // Re-read Codex headers so a side rollout indexed by v7 can be reclassified.
        tx.execute_batch(SIDE_SCHEMA)?;
        tx.execute("UPDATE ingest_state SET offset=0, mtime=-1 WHERE agent='codex'", [])?;
    }
    if now < 9 {
        migrate_v9(&tx)?;
    }
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    tx.commit()?;
    Ok(())
}

/// v6 -> v7: workspace attribution columns on `sessions` and `memory_pages`, `memory_topics`,
/// and local `shared_sessions_cache`.
fn migrate_v7(conn: &Connection) -> Result<()> {
    add_column(conn, "sessions", "workspace", "TEXT NOT NULL DEFAULT 'personal'")?;
    add_column(conn, "sessions", "share_mode", "TEXT NOT NULL DEFAULT 'private'")?;
    add_column(conn, "sessions", "remote_snap_id", "TEXT")?;
    add_column(conn, "sessions", "remote_version", "INTEGER NOT NULL DEFAULT 0")?;
    add_column(conn, "sessions", "last_synced_item_id", "INTEGER NOT NULL DEFAULT 0")?;
    add_column(conn, "sessions", "sync_status", "TEXT NOT NULL DEFAULT ''")?;
    add_column(conn, "sessions", "redact_on_push", "INTEGER NOT NULL DEFAULT 0")?;
    add_column(conn, "memory_pages", "workspace", "TEXT NOT NULL DEFAULT 'personal'")?;
    add_column(conn, "memory_pages", "author", "TEXT NOT NULL DEFAULT ''")?;
    add_column(conn, "memory_pages", "confirmations", "INTEGER NOT NULL DEFAULT 1")?;
    add_column(conn, "memory_pages", "remote_version", "INTEGER NOT NULL DEFAULT 0")?;
    add_column(conn, "memory_pages", "verified_at", "INTEGER")?;
    add_column(conn, "memory_capture", "llm_last_item_id", "INTEGER NOT NULL DEFAULT 0")?;
    add_column(conn, "memory_capture", "llm_last_turns", "INTEGER NOT NULL DEFAULT 0")?;
    conn.execute(
        "UPDATE memory_capture
         SET llm_last_item_id = last_item_id, llm_last_turns = last_turns
         WHERE method = 'llm' AND llm_last_item_id = 0 AND llm_last_turns = 0",
        [],
    )?;
    conn.execute_batch(WORKSPACE_SCHEMA)?;
    Ok(())
}

/// Consolidates pre-consolidation `v7` stores that already bumped `user_version = 7` before the
/// 7 workspace/sync columns on `sessions` or `memory_capture.llm_last_*` watermarks were added.
fn consolidate_v7(conn: &Connection, path: Option<&Path>, version: i64) -> Result<()> {
    if v7_complete(conn)? {
        return Ok(());
    }
    let bak = match path {
        Some(p) => Some(backup(conn, p, version)?),
        None => None,
    };
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let still_missing: bool = tx.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM pragma_table_info('sessions') WHERE name='workspace')
             OR NOT EXISTS(SELECT 1 FROM pragma_table_info('memory_capture') WHERE name='llm_last_turns')",
        [],
        |r| r.get(0),
    )?;
    if !still_missing {
        drop(tx);
        if let Some(b) = bak {
            let _ = std::fs::remove_file(b);
        }
        return Ok(());
    }
    migrate_v7(&tx)?;
    tx.commit()?;
    Ok(())
}

/// Whether the store has the consolidated v7 columns (`sessions.workspace`,
/// `memory_capture.llm_last_turns`).
fn v7_complete(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('sessions') WHERE name='workspace')
            AND EXISTS(SELECT 1 FROM pragma_table_info('memory_capture') WHERE name='llm_last_turns')",
        [],
        |r| r.get(0),
    )?)
}

/// Copies the store to `<db>.v<version>-<epoch>-<pid>[-n].bak`, readable by the owner only (it
/// holds full transcripts, like the store).
fn backup(conn: &Connection, db: &Path, version: i64) -> Result<String> {
    let stem = format!("{}.v{}-{}-{}", db.display(), version.max(1), now_ms() / 1000, std::process::id());
    let bak = (0..)
        .map(|n| if n == 0 { format!("{stem}.bak") } else { format!("{stem}-{n}.bak") })
        .find(|b| !Path::new(b).exists())
        .expect("unbounded range");
    conn.execute("VACUUM INTO ?1", [&bak]).with_context(|| format!("backing up the store to {bak}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bak, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(bak)
}

fn add_column(conn: &Connection, table: &str, column: &str, decl: &str) -> Result<()> {
    let has: bool = conn.query_row(
        &format!("SELECT EXISTS(SELECT 1 FROM pragma_table_info('{table}') WHERE name=?1)"),
        [column],
        |r| r.get(0),
    )?;
    if !has {
        conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"), [])?;
    }
    Ok(())
}

/// Model, effort and when it was last in use (ms).
pub type LastChoice = (Option<String>, Option<String>, i64);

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
    /// Legacy transfers with coverage metadata keep the logical session's title.
    pub legacy_coverage: bool,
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
    /// Why the default views hide the session (`curation::reason`), `None` when shown.
    pub hidden: Option<String>,
    pub workspace: String,
    pub share_mode: String,
    pub remote_snap_id: Option<String>,
    pub remote_version: i64,
    pub last_synced_item_id: i64,
    pub sync_status: String,
    pub redact_on_push: bool,
}

#[derive(Clone, Debug)]
#[allow(dead_code)] // row mirror; not every field is read yet
pub struct ItemRow {
    pub id: i64,
    pub segment_id: String,
    pub agent: AgentKind,
    /// Session-global turn number (the turns of all segments by the time they began).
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
    /// Agent of the segment the item belongs to.
    pub agent: AgentKind,
    pub tool_name: Option<String>,
    pub ts: Option<i64>,
}

/// A side question (`side_questions`) placed in its session.
#[derive(Clone, Debug, PartialEq)]
pub struct SideRow {
    pub id: String,
    /// The parent segment it was asked in.
    pub segment_id: String,
    pub agent: AgentKind,
    pub asked_at: Option<i64>,
    pub question: String,
    /// `None` while unanswered, or when the agent keeps no answer (Claude `/btw`).
    pub answer: Option<String>,
    /// Session-global turn it follows: the last turn that began at or before `asked_at`
    /// (0 before the first turn; the last turn when the time is unknown).
    pub turn: i64,
}

/// A side question matching a search.
#[derive(Clone, Debug)]
#[allow(dead_code)] // row mirror; not every field is read yet
pub struct SideHit {
    pub id: String,
    pub session_id: String,
    pub segment_id: String,
    /// Session-global turn it follows (`SideRow::turn`).
    pub turn: i64,
    pub snippet: String,
    pub agent: AgentKind,
    pub asked_at: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedSessionCacheRow {
    pub id: String,
    pub workspace: String,
    pub title: String,
    pub summary: String,
    pub topics_json: String,
    pub shared_by: String,
    pub access_mode: String,
    pub locked_by: Option<String>,
    pub lock_expires_at: Option<i64>,
    pub version: i64,
    pub turns_json: String,
    pub tools_included: bool,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Default)]
pub struct SessionFilter {
    pub agent: Option<AgentKind>,
    pub cwd_prefix: Option<String>,
    /// Statuses to include; empty = active only.
    pub statuses: Vec<String>,
    pub visibility: Visibility,
    pub exclude_crew_roles: bool,
    pub workspace: Option<String>,
    pub limit: Option<usize>,
}

/// Which sessions a listing includes with respect to the curation rules (`curation`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Visibility {
    /// Sessions the rules do not hide.
    #[default]
    Shown,
    /// Only the hidden sessions.
    Hidden,
    /// Both.
    Any,
}

pub fn segment_id(agent: AgentKind, native_id: &str) -> String {
    format!("{}:{}", agent.as_str(), native_id)
}

fn hide_crew_native_row(conn: &Connection, agent: AgentKind, native_id: &str, crew_sid: &str, role: &str) -> Result<()> {
    let seg = segment_id(agent, native_id);
    conn.execute(
        "UPDATE sessions
         SET kind='role',
             parent_id=CASE WHEN EXISTS(SELECT 1 FROM sessions p WHERE p.id=?2) THEN ?2 ELSE NULL END,
             role=?3,
             hidden='crew-role'
         WHERE origin='external' AND kind='chat' AND named=0 AND keep=0
           AND id=(SELECT session_id FROM segments WHERE id=?1)
           AND (SELECT COUNT(*) FROM segments WHERE session_id=sessions.id)=1",
        params![seg, crew_sid, role],
    )?;
    Ok(())
}

/// Records a native session started by a crew role and hides any standalone copy already indexed.
pub(crate) fn record_crew_native(conn: &Connection, agent: AgentKind, native_id: &str, crew_sid: &str, role: &str) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO crew_native_sessions(agent, native_id, crew_session_id, role)
         VALUES(?1, ?2, ?3, ?4)",
        params![agent.as_str(), native_id, crew_sid, role],
    )?;
    hide_crew_native_row(conn, agent, native_id, crew_sid, role)
}

pub(crate) fn rename_session(db: &Connection, session_id: &str, title: &str) -> Result<String> {
    let clean = title
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if clean.is_empty() {
        bail!("title cannot be empty");
    }
    let n = db.execute(
        "UPDATE sessions SET title=?2, named=1, updated_at=?3 WHERE id=?1",
        params![session_id, clean, now_ms()],
    )?;
    if n == 0 {
        bail!("session not found: {session_id}");
    }
    Ok(clean)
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

/// What a full-text search looks at.
#[derive(Clone, Copy)]
enum Within {
    /// User messages and agent replies only: what people read (TUI, `frag search`).
    Dialog,
    /// Everything but injected context and stored reasoning (launched agents, MCP).
    ForAgent,
}

/// A resolved directory and a dedicated database file, shared by the store and
/// the two callers that must open an existing database without initializing it.
pub(crate) struct DatabaseFile {
    path: std::path::PathBuf,
    meta: std::fs::Metadata,
}

impl DatabaseFile {
    pub(crate) fn existing(path: &Path) -> Result<Self> {
        Self::resolve(path, false)
    }

    fn resolve(path: &Path, create: bool) -> Result<Self> {
        use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
        let name = path.file_name().context("missing database file name")?;
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        if create && !parent.exists() { std::fs::create_dir_all(parent)?; }
        // SQLite's NOFOLLOW applies to every component. Resolve only the directory.
        let path = parent.canonicalize().with_context(|| format!("resolving {}", parent.display()))?.join(name);
        // Closing a separate descriptor here would release the process's SQLite locks.
        let meta = match std::fs::symlink_metadata(&path) {
            Err(e) if create && e.kind() == std::io::ErrorKind::NotFound => {
                match crate::adapters::create_private(&path) {
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
                }
                std::fs::symlink_metadata(&path)?
            }
            result => result?,
        };
        ensure!(!meta.is_symlink(), "database file must not be a symlink: {}", path.display());
        ensure!(meta.is_file(), "expected a regular database file at {}", path.display());
        ensure!(meta.nlink() == 1, "database file must have no other hard links: {}", path.display());
        if create && meta.mode() & 0o7777 != 0o600 {
            let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
            if unsafe { libc::fchmodat(libc::AT_FDCWD, name.as_ptr(), 0o600, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
                return Err(std::io::Error::last_os_error()).with_context(|| format!("setting permissions on {}", path.display()));
            }
        }
        Ok(Self { path, meta })
    }

    pub(crate) fn path(&self) -> &Path { &self.path }

    pub(crate) fn connect(&self, flags: rusqlite::OpenFlags) -> Result<Connection> {
        use std::os::unix::fs::MetadataExt;
        let conn = Connection::open_with_flags(&self.path, flags | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW)
            .with_context(|| format!("opening {}", self.path.display()))?;
        let opened = std::fs::symlink_metadata(&self.path)?;
        ensure!((opened.dev(), opened.ino(), opened.nlink()) == (self.meta.dev(), self.meta.ino(), 1),
            "database changed while opening {}", self.path.display());
        Ok(conn)
    }
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let db = DatabaseFile::resolve(path, true)?;
        let conn = db.connect(rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        Self::init(conn, Some(db.path()))
    }

    pub fn immediate_tx(&self) -> Result<Transaction<'_>> {
        Ok(Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?)
    }

    #[allow(dead_code)] // used by tests
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?, None)
    }

    fn init(conn: Connection, path: Option<&Path>) -> Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        let existed: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='sessions')",
            [],
            |r| r.get(0),
        )?;
        if !existed {
            conn.execute_batch(SCHEMA)?;
            conn.execute_batch(MEMORY_SCHEMA)?;
            conn.execute_batch(WORKSPACE_SCHEMA)?;
            conn.execute_batch(SIDE_SCHEMA)?;
            migrate_v9(&conn)?;
            conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        } else {
            conn.execute_batch(SCHEMA)?;
            if version < SCHEMA_VERSION {
                upgrade(&conn, path, version)?;
            } else {
                consolidate_v7(&conn, path, version)?;
                conn.execute_batch(WORKSPACE_SCHEMA)?;
                conn.execute_batch(SIDE_SCHEMA)?;
            }
            // Also install additive memory and crew tables on the first open after an upgrade.
            conn.execute_batch(MEMORY_SCHEMA)?;
            conn.execute_batch(include_str!("crew/schema.sql"))?;
        }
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
               last_activity_at = MAX(COALESCE(last_activity_at, ?8), COALESCE(?8, last_activity_at)),
               context_tokens = COALESCE(?9, context_tokens),
               source = COALESCE(source, ?10)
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
                m.context_tokens,
                m.source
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

    /// Marks an imported prefix (test fixtures only).
    #[cfg(test)]
    pub fn mark_imported_prefix(&self, segment_id: &str, import_bytes: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE segments SET import_bytes=?2 WHERE id=?1",
            params![segment_id, import_bytes],
        )?;
        Ok(())
    }

    /// Recomputes the cached size aggregates of a segment.
    pub fn refresh_segment_stats(&self, segment_id: &str) -> Result<()> {
        Self::refresh_segment_stats_on(&self.conn, segment_id)
    }

    /// `refresh_segment_stats` on a given connection or transaction (crew transcripts).
    pub fn refresh_segment_stats_on(conn: &Connection, segment_id: &str) -> Result<()> {
        conn.execute(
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
        self.write_items(segment_id, items, false)
    }

    /// SQLite conversations expose a snapshot. A rewind can replace or remove their tail.
    pub fn sync_chat_snapshot(&self, segment_id: &str, items: &[ParsedItem]) -> Result<usize> {
        self.write_items(segment_id, items, true)
    }

    fn write_items(&self, segment_id: &str, items: &[ParsedItem], snapshot: bool) -> Result<usize> {
        let tx = self.immediate_tx()?;
        if snapshot {
            let mut truncate = None;
            {
                let mut stmt = tx.prepare_cached("SELECT id, ord, source_ref, kind, text, ts FROM items WHERE segment_id=?1 ORDER BY ord")?;
                let mut current = stmt.query([segment_id])?;
                let mut incoming = items.iter();
                while let Some(row) = current.next()? {
                    if !incoming.next().is_some_and(|item| {
                        row.get_ref(2).ok().and_then(|v| v.as_str().ok()) == Some(item.source_ref.as_str())
                            && row.get_ref(3).ok().and_then(|v| v.as_str().ok()) == Some(item.kind.as_str())
                            && row.get_ref(4).ok().and_then(|v| v.as_str_or_null().ok()).flatten() == item.text.as_deref()
                            && row.get::<_, Option<i64>>(5).ok() == Some(item.ts)
                    }) {
                        truncate = Some(row.get::<_, i64>(1)?);
                        break;
                    }
                }
            }
            if let Some(ord) = truncate {
                tx.execute("DELETE FROM items WHERE segment_id=?1 AND ord>=?2", params![segment_id, ord])?;
            }
        }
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
        let tx = self.immediate_tx()?;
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

    /// Items of a session in order, with session-global turn numbers: the turns of all its
    /// segments by the time they began (`layout`). Items inside the transferred prefix of a
    /// segment are never stored (ingest skips `import_bytes`).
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
        let mut per_seg: Vec<Vec<ItemRow>> = Vec::new();
        for seg in &segments {
            let rows = st.query_map([&seg.id], |r| {
                Ok(ItemRow {
                    id: r.get(0)?,
                    segment_id: r.get(1)?,
                    agent: seg.agent,
                    // Segment-local here; made session-global below.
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
                })
            })?;
            per_seg.push(rows.collect::<rusqlite::Result<_>>()?);
        }
        let marks: Vec<Vec<(i64, Option<i64>)>> = per_seg.iter().map(|v| v.iter().map(|i| (i.turn, i.ts)).collect()).collect();
        let lay = layout(&segments, &marks);
        let mut out: Vec<(usize, ItemRow)> = Vec::new();
        for (si, items) in per_seg.into_iter().enumerate() {
            for mut it in items {
                let (turn, block) = lay[&(si, it.turn)];
                it.turn = turn;
                out.push((block, it));
            }
        }
        // Stable: a block keeps its items in order.
        out.sort_by_key(|(block, _)| *block);
        Ok(out.into_iter().map(|(_, it)| it).collect())
    }

    /// Session-global turn and block order (`layout`) of each (segment id, segment-local turn).
    pub fn turn_numbers(&self, segments: &[SegmentRow]) -> Result<TurnNumbers> {
        let mut st = self.conn.prepare_cached("SELECT turn, ts FROM items WHERE segment_id=?1 ORDER BY ord")?;
        let mut marks = Vec::new();
        for seg in segments {
            let rows = st.query_map([&seg.id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            marks.push(rows.collect::<rusqlite::Result<Vec<(i64, Option<i64>)>>>()?);
        }
        Ok(layout(segments, &marks).into_iter().map(|((si, t), v)| ((segments[si].id.clone(), t), v)).collect())
    }

    // ---------- side questions ----------

    /// Hide a side copy indexed by an older reader, preserving its original data.
    pub fn hide_side_copy(&self, segment: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE sessions SET hidden='side-question'
             WHERE origin='external' AND named=0 AND keep=0 AND status='active'
               AND id=(SELECT session_id FROM segments WHERE id=?1)
               AND (SELECT COUNT(*) FROM segments WHERE session_id=sessions.id)=1",
            [segment],
        )?;
        Ok(())
    }

    /// True when `(agent, native_id)` was started as a crew role session.
    pub fn is_crew_native(&self, agent: AgentKind, native_id: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM crew_native_sessions WHERE agent=?1 AND native_id=?2)
                 OR EXISTS(SELECT 1 FROM crew_roles WHERE agent=?1 AND native_id=?2)",
            params![agent.as_str(), native_id],
            |r| r.get(0),
        )?)
    }

    /// Hides an already-indexed standalone external session that belongs to a crew role.
    pub fn hide_crew_native_copy(&self, agent: AgentKind, native_id: &str) -> Result<()> {
        let owner: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT crew_session_id, role FROM crew_native_sessions WHERE agent=?1 AND native_id=?2
                 UNION ALL
                 SELECT session_id, role FROM crew_roles WHERE agent=?1 AND native_id=?2
                 LIMIT 1",
                params![agent.as_str(), native_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((crew_sid, role)) = owner else { return Ok(()) };
        hide_crew_native_row(&self.conn, agent, native_id, &crew_sid, &role)
    }

    /// Backfills `crew_native_sessions` from `crew_roles` and hides any previously indexed
    /// standalone copies of crew-role native sessions.
    pub fn hide_all_crew_native_copies(&self) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO crew_native_sessions(agent, native_id, crew_session_id, role)
             SELECT agent, native_id, session_id, role
             FROM crew_roles
             WHERE agent IS NOT NULL AND native_id IS NOT NULL AND native_id != ''",
            [],
        )?;
        let rows: Vec<(String, String, String, String)> = {
            let mut st = self.conn.prepare(
                "SELECT agent, native_id, crew_session_id, role FROM crew_native_sessions",
            )?;
            let mapped = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
            mapped.collect::<rusqlite::Result<_>>()?
        };
        for (agent_s, native_id, crew_sid, role) in rows {
            if let Some(agent) = AgentKind::parse(&agent_s) {
                hide_crew_native_row(&self.conn, agent, &native_id, &crew_sid, &role)?;
            }
        }
        Ok(())
    }

    /// Stores the side questions asked in the conversation `parent_native_id` of `agent`, read
    /// from `source`. Re-reading a question updates it; a known answer is never cleared.
    pub fn upsert_side_questions(&self, agent: AgentKind, parent_native_id: &str, source: &str, source_mtime: Option<i64>, qas: &[SideQa]) -> Result<usize> {
        if qas.is_empty() {
            return Ok(0);
        }
        let seg = segment_id(agent, parent_native_id);
        let tx = self.immediate_tx()?;
        let mut written = 0;
        {
            let mut st = tx.prepare_cached(
                "INSERT INTO side_questions (id, segment_id, agent, asked_at, question, answer, source, source_mtime)
                 SELECT ?1,?2,?3,?4,?5,?6,?7,?8
                 WHERE NOT EXISTS (SELECT 1 FROM purged_side_parents WHERE segment_id=?2)
                 ON CONFLICT(id) DO UPDATE SET segment_id=excluded.segment_id,
                   asked_at=COALESCE(excluded.asked_at, asked_at), question=excluded.question,
                   answer=COALESCE(excluded.answer, answer), source=excluded.source,
                   source_mtime=COALESCE(excluded.source_mtime, source_mtime)
                 WHERE source_mtime IS NULL OR excluded.source_mtime >= source_mtime",
            )?;
            for qa in qas {
                let id = format!("{}:{}", agent.as_str(), qa.key);
                written += st.execute(params![id, seg, agent.as_str(), qa.asked_at, qa.question, qa.answer, source, source_mtime])?;
            }
        }
        tx.commit()?;
        Ok(written)
    }

    /// Start time of each session-global turn that has one: (turn, ms).
    fn turn_starts(&self, segments: &[SegmentRow]) -> Result<Vec<(i64, i64)>> {
        let numbers = self.turn_numbers(segments)?;
        let mut st = self
            .conn
            .prepare_cached("SELECT turn, MIN(ts) FROM items WHERE segment_id=?1 AND turn > 0 AND ts IS NOT NULL GROUP BY turn")?;
        let mut out = Vec::new();
        for seg in segments {
            let rows = st.query_map([&seg.id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
            for r in rows {
                let (local, ts) = r?;
                if let Some(&(global, _)) = numbers.get(&(seg.id.clone(), local)) {
                    out.push((global, ts));
                }
            }
        }
        Ok(out)
    }

    /// Side questions asked in the session, each after the turn it was asked in (`SideRow::turn`),
    /// in order. They are stored separately from `session_items`.
    pub fn side_questions(&self, session_id: &str) -> Result<Vec<SideRow>> {
        let segments = self.session_segments(session_id)?;
        let mut st = self.conn.prepare_cached(
            "SELECT id, segment_id, agent, asked_at, question, answer FROM side_questions
             WHERE segment_id=?1 ORDER BY asked_at, id",
        )?;
        let mut rows: Vec<SideRow> = Vec::new();
        for seg in &segments {
            let found = st.query_map([&seg.id], |r| {
                Ok(SideRow {
                    id: r.get(0)?,
                    segment_id: r.get(1)?,
                    agent: AgentKind::parse(&r.get::<_, String>(2)?).unwrap_or(seg.agent),
                    asked_at: r.get(3)?,
                    question: r.get(4)?,
                    answer: r.get(5)?,
                    turn: 0,
                })
            })?;
            rows.extend(found.collect::<rusqlite::Result<Vec<_>>>()?);
        }
        if rows.is_empty() {
            return Ok(rows);
        }
        let starts = self.turn_starts(&segments)?;
        let last = segments.iter().map(|g| g.turns).sum::<i64>();
        for r in &mut rows {
            r.turn = side_turn(&starts, r.asked_at, last);
        }
        rows.sort_by_key(|r| (r.turn, r.asked_at, r.id.clone()));
        Ok(rows)
    }

    /// Full-text search over side questions and their answers, best matches first. Scoped like
    /// `search_for_agent_in_workspace`: trashed sessions never, hidden ones only when asked.
    pub fn search_side(&self, query: &str, session: Option<&str>, workspace: Option<&str>, limit: usize, include_hidden: bool) -> Result<Vec<SideHit>> {
        let q = fts_query(query);
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let mut params_vec: Vec<&dyn rusqlite::ToSql> = vec![&q];
        let mut extra_where = String::new();
        if let Some(ref s) = session {
            params_vec.push(s);
            extra_where.push_str(&format!(" AND g.session_id = ?{}", params_vec.len()));
        }
        if let Some(ref ws) = workspace {
            params_vec.push(ws);
            extra_where.push_str(&format!(" AND s.workspace = ?{}", params_vec.len()));
        }
        let sql = format!(
            "SELECT q.id, g.session_id, q.segment_id, snippet(side_fts, -1, '«', '»', '…', 16), q.agent, q.asked_at
             FROM side_fts
             JOIN side_questions q ON q.rowid = side_fts.rowid
             JOIN segments g ON g.id = q.segment_id
             JOIN sessions s ON s.id = g.session_id
             WHERE side_fts MATCH ?1 AND s.status != 'trashed'{extra_where} {}
             ORDER BY rank LIMIT {limit}",
            if include_hidden { "" } else { "AND s.hidden IS NULL" },
        );
        let mut st = self.conn.prepare(&sql)?;
        let mut hits: Vec<SideHit> = st
            .query_map(rusqlite::params_from_iter(params_vec), |r| {
                Ok(SideHit {
                    id: r.get(0)?,
                    session_id: r.get(1)?,
                    segment_id: r.get(2)?,
                    turn: 0,
                    snippet: r.get(3)?,
                    agent: AgentKind::parse(&r.get::<_, String>(4)?).unwrap_or(AgentKind::Claude),
                    asked_at: r.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut starts: HashMap<String, (Vec<(i64, i64)>, i64)> = HashMap::new();
        for h in &mut hits {
            let (s, last) = match starts.entry(h.session_id.clone()) {
                Entry::Occupied(e) => e.into_mut(),
                Entry::Vacant(e) => {
                    let segs = self.session_segments(&h.session_id)?;
                    let last = segs.iter().map(|g| g.turns).sum::<i64>();
                    e.insert((self.turn_starts(&segs)?, last))
                }
            };
            h.turn = side_turn(s, h.asked_at, *last);
        }
        Ok(hits)
    }

    /// Model ids the segments of an agent recorded.
    /// Model, effort and activity time (ms) of the agent's most recently active segment that recorded a model.
    pub fn last_choice(&self, agent: AgentKind) -> Result<Option<LastChoice>> {
        Ok(self
            .conn
            .query_row(
                "SELECT model, effort, COALESCE(last_activity_at,0) FROM segments WHERE agent=?1 AND model IS NOT NULL
                   AND model<>'' AND model NOT LIKE '<%' ORDER BY COALESCE(last_activity_at,0) DESC LIMIT 1",
                [agent.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?)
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
        self.create_session_in(title, cwd, origin, "personal", "private")
    }

    pub fn create_session_in(&self, title: &str, cwd: &str, origin: &str, workspace: &str, share_mode: &str) -> Result<String> {
        let id = new_session_id();
        let now = now_ms();
        let ws = normalize_workspace_col(workspace);
        let sm = normalize_share_mode(share_mode)?;
        self.conn.execute(
            "INSERT INTO sessions (id, title, cwd, origin, created_at, updated_at, workspace, share_mode)
             VALUES (?1,?2,?3,?4,?5,?5,?6,?7)",
            params![id, title, cwd, origin, now, ws, sm],
        )?;
        Ok(id)
    }

    pub fn set_session_workspace(&self, sid: &str, workspace: &str, share_mode: &str) -> Result<()> {
        let ws = normalize_workspace_col(workspace);
        let sm = normalize_share_mode(share_mode)?;
        let n = self.conn.execute(
            "UPDATE sessions SET workspace=?2, share_mode=?3, updated_at=?4 WHERE id=?1",
            params![sid, ws, sm, now_ms()],
        )?;
        if n == 0 {
            bail!("session not found: {sid}");
        }
        Ok(())
    }

    pub fn set_session_workspace_sync(&self, sid: &str, share_mode: &str, remote_snap_id: Option<&str>, remote_version: i64, last_synced_item_id: i64) -> Result<()> {
        let sm = normalize_share_mode(share_mode)?;
        let n = self.conn.execute(
            "UPDATE sessions SET share_mode=?2, remote_snap_id=?3, remote_version=?4, last_synced_item_id=?5, updated_at=?6 WHERE id=?1",
            params![sid, sm, remote_snap_id, remote_version, last_synced_item_id, now_ms()],
        )?;
        if n == 0 {
            bail!("session not found: {sid}");
        }
        Ok(())
    }

    pub fn set_session_sync_status(&self, sid: &str, status: &str) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE sessions SET sync_status=?2 WHERE id=?1",
            params![sid, status],
        )?;
        if n == 0 {
            bail!("session not found: {sid}");
        }
        Ok(())
    }

    pub fn set_session_redact_on_push(&self, sid: &str, redact: bool) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE sessions SET redact_on_push=?2 WHERE id=?1",
            params![sid, i64::from(redact)],
        )?;
        if n == 0 {
            bail!("session not found: {sid}");
        }
        Ok(())
    }

    pub fn session_by_remote_snap(&self, workspace: &str, snap_id: &str) -> Result<Option<SessionRow>> {
        let mut rows = self.query_sessions(
            "WHERE s.workspace = ?1 AND s.remote_snap_id = ?2 AND s.status != 'trashed'",
            &[&workspace, &snap_id],
            Some(1),
        )?;
        Ok(rows.pop())
    }

    pub fn session_max_item_id(&self, sid: &str) -> Result<i64> {
        let max_id: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(i.id), 0) FROM items i JOIN segments g ON g.id = i.segment_id WHERE g.session_id = ?1",
            [sid],
            |r| r.get(0),
        )?;
        Ok(max_id)
    }

    pub fn view_counts_for_workspace(&self, workspace: Option<&str>) -> Result<[usize; 4]> {
        let mut counts = [0usize; 4];
        let mut st = self.conn.prepare(
            "SELECT status, hidden IS NOT NULL, COUNT(*) FROM sessions
             WHERE (?1 IS NULL OR workspace = ?1) AND kind<>'role'
             GROUP BY status, hidden IS NOT NULL",
        )?;
        let rows = st.query_map([workspace], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?, r.get::<_, i64>(2)?)))?;
        for row in rows {
            let (status, is_hidden, count) = row?;
            let n = count.max(0) as usize;
            match status.as_str() {
                "active" if !is_hidden => counts[0] += n,
                "archived" => counts[1] += n,
                "active" if is_hidden => counts[2] += n,
                "trashed" => counts[3] += n,
                _ => {}
            }
        }
        Ok(counts)
    }

    pub fn has_crew(&self, sid: &str) -> Result<bool> {
        Ok(self.conn.query_row("SELECT EXISTS(SELECT 1 FROM crews WHERE session_id=?1)",
            [sid], |r| r.get(0))?)
    }

    /// True for a crew or one of its role sessions.
    pub fn is_crew_session(&self, sid: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1 AND kind IN ('crew','role'))",
            [sid], |r| r.get(0))?)
    }

    /// Moves a segment to the end of a session. An external session left empty is deleted.
    pub fn attach_segment(&self, segment_id: &str, session_id: &str) -> Result<()> {
        // A crew role session holds only the frag-owned transcript the crew engine writes;
        // native files never attach to it (SPEC: Review 4).
        let owned: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?2 AND hidden='crew-role')
               AND NOT EXISTS(SELECT 1 FROM segments WHERE id=?1 AND source='crew')",
            params![segment_id, session_id], |r| r.get(0))?;
        ensure!(!owned, "native transcripts never attach to a crew role session");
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

    /// Apply a newly discovered title, unless the user named the session in frag.
    pub fn sync_title(&self, session_id: &str, title: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE sessions SET title = ?2
             WHERE id=?1 AND named=0 AND title != ?2 AND trim(?2) != ''
               AND ?2 NOT LIKE 'This is a continuation of frag session%'",
            [session_id, title],
        )?;
        Ok(())
    }

    /// The session takes the title of its most recently active titled segment (unless named).
    pub fn sync_session_title(&self, session_id: &str) -> Result<()> {
        let sql = SYNC_ALL_TITLES.trim_end_matches(';').replacen("WHERE named = 0", "WHERE id = ?1 AND named = 0", 1);
        self.conn.execute(&sql, [session_id])?;
        Ok(())
    }

    /// User prompt texts of a segment, oldest first.
    pub fn segment_user_texts(&self, seg_id: &str, limit: usize) -> Result<Vec<String>> {
        let mut st = self.conn.prepare("SELECT text FROM items WHERE segment_id=?1 AND kind='user' AND text IS NOT NULL ORDER BY ord LIMIT ?2")?;
        let rows = st.query_map(params![seg_id, limit as i64], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Sets a segment's own title (the name its agent shows).
    pub fn set_segment_title(&self, seg_id: &str, title: &str) -> Result<()> {
        self.conn.execute("UPDATE segments SET title=?2 WHERE id=?1", [seg_id, title])?;
        Ok(())
    }

    /// Native segments in a session that never got a title (`(segment, session)`). Imported
    /// and legacy transferred segments already have a logical session title.
    pub fn untitled_segments(&self) -> Result<Vec<(String, String)>> {
        let mut st = self.conn.prepare(
            "SELECT g.id, g.session_id FROM segments g
             WHERE g.session_id IS NOT NULL AND (g.title IS NULL OR trim(g.title) = '')
               AND g.origin = 'native' AND g.import_bytes = 0 AND g.transferred_from IS NULL AND g.covers IS NULL
               AND EXISTS (SELECT 1 FROM items i WHERE i.segment_id = g.id AND i.kind = 'user')",
        )?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Marks a session title as given by the user in frag: segments no longer change it.
    pub fn set_named(&self, session_id: &str) -> Result<()> {
        self.conn.execute("UPDATE sessions SET named=1 WHERE id=?1", [session_id])?;
        Ok(())
    }

    /// Sets a user-given title on `session_id` and marks it named so transcript sync keeps it.
    pub fn rename_session(&self, session_id: &str, title: &str) -> Result<String> {
        rename_session(&self.conn, session_id, title)
    }

    /// Recomputes why the default views hide a session, from its own items (`curation::reason`).
    /// Only external sessions that frag never launched and the user did not reopen can be
    /// hidden. The copy rule compares sessions with each other: `refresh_copies`.
    pub fn refresh_hidden(&self, session_id: &str) -> Result<()> {
        let eligible: bool = self.conn.query_row(
            "SELECT s.origin='external' AND s.keep=0
                    AND NOT EXISTS (SELECT 1 FROM launches l WHERE l.session_id=s.id)
             FROM sessions s WHERE s.id=?1",
            [session_id],
            |r| r.get(0),
        )?;
        let reason = if eligible {
            let source: Option<String> = self
                .conn
                .query_row(
                    "SELECT source FROM segments WHERE session_id=?1 ORDER BY position LIMIT 1",
                    [session_id],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten();
            let mut st = self.conn.prepare_cached(
                "SELECT i.kind, COALESCE(i.text, ''), COALESCE(i.tool_name, '')
                 FROM items i JOIN segments g ON g.id = i.segment_id
                 WHERE g.session_id=?1 AND i.kind IN ('user','assistant','tool')
                 ORDER BY g.position, i.ord",
            )?;
            let rows: Vec<(String, String, String)> = st
                .query_map([session_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?;
            let mut f = curation::Facts { source: source.as_deref(), ..Default::default() };
            for (kind, text, tool) in &rows {
                match kind.as_str() {
                    "user" => f.users.push(text),
                    "assistant" => f.replies.push(text),
                    _ => f.tools.push(tool),
                }
            }
            curation::reason(&f)
        } else {
            None
        };
        // A copy verdict stays while the session's own rules find nothing; refresh_copies owns it.
        self.conn.execute(
            "UPDATE sessions SET hidden = CASE WHEN ?2 IS NULL AND ?3 AND hidden='copy' THEN 'copy' ELSE ?2 END
             WHERE id=?1 AND kind='chat'",
            params![session_id, reason, eligible],
        )?;
        Ok(())
    }

    /// Applies the copy rule to all sessions that are not trashed: `curation::copy_pairs` on the
    /// user messages, then `curation::work_prefix` on the whole work of each pair.
    pub fn refresh_copies(&self) -> Result<()> {
        let sessions: Vec<(String, String, bool, bool)> = {
            let mut st = self.conn.prepare(
                "SELECT s.id,
                        COALESCE((SELECT agent FROM segments WHERE session_id=s.id ORDER BY position LIMIT 1), '')
                          || ' ' || s.cwd,
                        s.origin='external' AND s.keep=0 AND (s.hidden IS NULL OR s.hidden='copy')
                          AND NOT EXISTS (SELECT 1 FROM launches l WHERE l.session_id=s.id),
                        s.hidden IS NULL OR s.hidden='copy'
                 FROM sessions s WHERE s.status != 'trashed'",
            )?;
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        let mut users: HashMap<String, Vec<String>> = HashMap::new();
        {
            let mut st = self.conn.prepare(
                "SELECT g.session_id, i.text FROM items i JOIN segments g ON g.id = i.segment_id
                 WHERE i.kind='user' AND g.session_id IS NOT NULL
                 ORDER BY g.session_id, g.position, i.ord",
            )?;
            let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))?;
            for row in rows {
                let (sid, text) = row?;
                users.entry(sid).or_default().push(text.unwrap_or_default().trim().to_string());
            }
        }
        let seqs: Vec<curation::Seq> = sessions
            .iter()
            .map(|(id, key, candidate, shown)| curation::Seq {
                key: key.clone(),
                users: users.remove(id).unwrap_or_default(),
                candidate: *candidate,
                shown: *shown,
            })
            .collect();
        let mut work: HashMap<usize, Vec<(String, String)>> = HashMap::new();
        let mut found: Vec<usize> = Vec::new();
        for (a, b) in curation::copy_pairs(&seqs) {
            if found.last() == Some(&a) {
                continue;
            }
            for k in [a, b] {
                if let std::collections::hash_map::Entry::Vacant(e) = work.entry(k) {
                    e.insert(self.work_seq(&sessions[k].0)?);
                }
            }
            if curation::work_prefix(&work[&a], &work[&b]) {
                found.push(a);
            }
        }
        let tx = self.immediate_tx()?;
        tx.execute("UPDATE sessions SET hidden=NULL WHERE hidden='copy'", [])?;
        for i in found {
            tx.execute("UPDATE sessions SET hidden='copy' WHERE id=?1", [&sessions[i].0])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The work of a session for the copy rule: prompts, replies, and tool calls (name and input).
    fn work_seq(&self, session_id: &str) -> Result<Vec<(String, String)>> {
        let mut st = self.conn.prepare_cached(
            "SELECT i.kind,
                    CASE WHEN i.kind='tool' THEN COALESCE(i.tool_name, '') || char(10) || COALESCE(i.tool_input, '')
                         ELSE COALESCE(i.text, '') END
             FROM items i JOIN segments g ON g.id = i.segment_id
             WHERE g.session_id=?1 AND i.kind IN ('user','assistant','tool')
             ORDER BY g.position, i.ord",
        )?;
        let rows = st.query_map([session_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Shows a hidden session for good: the curation rules skip it from now on.
    pub fn set_keep(&self, session_id: &str) -> Result<()> {
        self.conn.execute("UPDATE sessions SET keep=1, hidden=NULL WHERE id=?1 AND kind<>'role'", [session_id])?;
        Ok(())
    }

    pub fn touch_session(&self, session_id: &str) -> Result<()> {
        self.conn.execute("UPDATE sessions SET updated_at=?2 WHERE id=?1", params![session_id, now_ms()])?;
        Ok(())
    }


    /// `active` | `archived` | `trashed`
    pub fn set_status(&self, session_id: &str, status: &str) -> Result<()> {
        let trashed_at = (status == "trashed").then(now_ms);
        // Crew role sessions follow their crew only when they were in the crew's old state,
        // so a role session trashed on its own stays in the trash when the crew comes back.
        let old: Option<(String, Option<i64>)> = self.conn.query_row(
            "SELECT status, trashed_at FROM sessions WHERE id=?1", [session_id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        self.conn.execute(
            "UPDATE sessions SET status=?2, trashed_at=?3, updated_at=?4 WHERE id=?1",
            params![session_id, status, trashed_at, now_ms()],
        )?;
        if let Some((old_status, old_trashed_at)) = old {
            self.conn.execute(
                "UPDATE sessions SET status=?2, trashed_at=?3, updated_at=?4
                 WHERE parent_id=?1 AND status=?5 AND trashed_at IS ?6",
                params![session_id, status, trashed_at, now_ms(), old_status, old_trashed_at],
            )?;
        }
        Ok(())
    }

    /// Deletes a session and all its segments and items from the store (not native files).
    /// Points the index at a copy of a transcript (`frag setup`); returns the segments moved.
    pub fn relocate_transcript(&self, old: &str, new: &str, inode: i64, mtime: i64) -> Result<usize> {
        let n = self.conn.execute("UPDATE segments SET transcript_path=?2 WHERE transcript_path=?1", rusqlite::params![old, new])?;
        self.conn.execute("UPDATE OR REPLACE ingest_state SET path=?2, inode=?3, mtime=?4 WHERE path=?1", rusqlite::params![old, new, inode, mtime])?;
        Ok(n)
    }

    pub fn purge_session(&self, session_id: &str) -> Result<()> {
        let tx = self.immediate_tx()?;
        tx.execute(
            "DELETE FROM ingest_state WHERE path IN (SELECT transcript_path FROM segments WHERE session_id=?1 OR session_id IN (SELECT id FROM sessions WHERE parent_id=?1))",
            [session_id],
        )?;
        tx.execute("DELETE FROM segments WHERE session_id=?1 OR session_id IN (SELECT id FROM sessions WHERE parent_id=?1)", [session_id])?;
        tx.execute("DELETE FROM sessions WHERE id=?1", [session_id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn session_children(&self, id: &str) -> Result<Vec<String>> {
        let mut st = self.conn.prepare("SELECT id FROM sessions WHERE parent_id=?1 ORDER BY id")?;
        Ok(st.query_map([id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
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
        let (where_, params) = filter_sql(f);
        let args: Vec<&dyn rusqlite::ToSql> = params.iter().map(|p| p as &dyn rusqlite::ToSql).collect();
        self.query_sessions(&where_, &args, f.limit)
    }

    /// Number of sessions `list_sessions` would return (ignoring `limit`).
    pub fn count_sessions(&self, f: &SessionFilter) -> Result<usize> {
        let (where_, params) = filter_sql(f);
        let n: i64 = self.conn.query_row(
            &format!("SELECT COUNT(*) FROM sessions s {where_}"),
            rusqlite::params_from_iter(params.iter()),
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }

    fn query_sessions(&self, where_: &str, args: &[&dyn rusqlite::ToSql], limit: Option<usize>) -> Result<Vec<SessionRow>> {
        let limit = limit.map(|l| format!(" LIMIT {l}")).unwrap_or_default();
        // A crew has no segments of its own: its size and turns are those of its Chat. The role
        // transcripts would count every prompt and crew card again.
        let chat = |kinds: &str| format!(
            "(SELECT COALESCE(SUM(length(text)),0) FROM crew_events WHERE session_id=s.id AND kind IN ({kinds}))");
        let sql = format!(
            "SELECT s.id, s.title, {SESSION_CWD}, s.origin, s.status, s.created_at, s.updated_at,
                    (SELECT group_concat(agent, ',') FROM (SELECT agent FROM segments WHERE session_id=s.id ORDER BY position)),
                    (SELECT MAX(last_activity_at) FROM segments WHERE session_id=s.id),
                    CASE s.kind WHEN 'crew' THEN {} ELSE (SELECT COALESCE(SUM(dialog_chars),0) FROM segments WHERE session_id=s.id) END,
                    CASE s.kind WHEN 'crew' THEN {} ELSE (SELECT COALESCE(SUM(marker_chars),0) FROM segments WHERE session_id=s.id) END,
                    (SELECT COALESCE(SUM(io_chars),0) FROM segments WHERE session_id=s.id
                        OR (s.kind='crew' AND session_id IN (SELECT id FROM sessions WHERE parent_id=s.id))),
                    CASE s.kind WHEN 'crew' THEN (SELECT COUNT(*) FROM crew_events WHERE session_id=s.id AND kind='user')
                        ELSE (SELECT COALESCE(SUM(turns),0) FROM segments WHERE session_id=s.id) END,
                    s.hidden,
                    s.workspace,
                    s.share_mode,
                    s.remote_snap_id,
                    s.remote_version,
                    s.last_synced_item_id,
                    s.sync_status,
                    s.redact_on_push
             FROM sessions s {where_}
             ORDER BY COALESCE((SELECT MAX(last_activity_at) FROM segments WHERE session_id=s.id), s.updated_at) DESC{limit}",
            chat("'user','message'"), chat("'tool_start','subagent_start','snapshot_tool'"),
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
                hidden: r.get(13)?,
                workspace: r.get(14)?,
                share_mode: r.get(15)?,
                remote_snap_id: r.get(16)?,
                remote_version: r.get(17)?,
                last_synced_item_id: r.get(18)?,
                sync_status: r.get(19)?,
                redact_on_push: r.get::<_, i64>(20)? != 0,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Full-text search over dialog text, markers and (the start of) tool outputs.
    /// `include_hidden`: also search sessions hidden by the curation rules.
    /// The best `limit` matches by relevance.
    pub fn search(&self, query: &str, session: Option<&str>, limit: usize, include_hidden: bool) -> Result<Vec<SearchHit>> {
        self.search_in_workspace(query, session, None, limit, include_hidden)
    }

    pub fn search_in_workspace(&self, query: &str, session: Option<&str>, workspace: Option<&str>, limit: usize, include_hidden: bool) -> Result<Vec<SearchHit>> {
        self.search_by(query, session, workspace, limit, include_hidden, "rank", Within::Dialog)
    }

    /// `search` for a launched agent (MCP): tool calls and outputs too, but stored reasoning is
    /// never handed out.
    #[allow(dead_code)] // used by tests
    pub fn search_for_agent(&self, query: &str, session: Option<&str>, limit: usize, include_hidden: bool) -> Result<Vec<SearchHit>> {
        self.search_for_agent_in_workspace(query, session, None, limit, include_hidden)
    }

    pub fn search_for_agent_in_workspace(&self, query: &str, session: Option<&str>, workspace: Option<&str>, limit: usize, include_hidden: bool) -> Result<Vec<SearchHit>> {
        self.search_by(query, session, workspace, limit, include_hidden, "rank", Within::ForAgent)
    }

    /// The newest `limit` matches.
    #[allow(dead_code)] // used by tests
    pub fn search_newest(&self, query: &str, limit: usize, include_hidden: bool) -> Result<Vec<SearchHit>> {
        self.search_newest_in_workspace(query, None, limit, include_hidden)
    }

    pub fn search_newest_in_workspace(&self, query: &str, workspace: Option<&str>, limit: usize, include_hidden: bool) -> Result<Vec<SearchHit>> {
        self.search_by(query, None, workspace, limit, include_hidden, "i.ts DESC, i.id DESC", Within::Dialog)
    }

    #[allow(clippy::too_many_arguments)]
    fn search_by(
        &self,
        query: &str,
        session: Option<&str>,
        workspace: Option<&str>,
        limit: usize,
        include_hidden: bool,
        order: &str,
        within: Within,
    ) -> Result<Vec<SearchHit>> {
        let q = fts_query(query);
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let mut params_vec: Vec<&dyn rusqlite::ToSql> = vec![&q];
        let mut extra_where = String::new();
        if let Some(ref s) = session {
            params_vec.push(s);
            extra_where.push_str(&format!(" AND g.session_id = ?{}", params_vec.len()));
        }
        if let Some(ref ws) = workspace {
            params_vec.push(ws);
            extra_where.push_str(&format!(" AND s.workspace = ?{}", params_vec.len()));
        }
        let sql = format!(
            "SELECT i.id, g.session_id, s.title, i.segment_id, i.turn, i.kind,
                    snippet(items_fts, -1, '«', '»', '…', 16), g.agent, i.tool_name, i.ts
             FROM items_fts
             JOIN items i ON i.id = items_fts.rowid
             JOIN segments g ON g.id = i.segment_id
             JOIN sessions s ON s.id = g.session_id
             WHERE items_fts MATCH ?1 AND s.status != 'trashed' AND i.kind != 'injected'{extra_where} {} {}
             ORDER BY {order} LIMIT {limit}",
            if include_hidden { "" } else { "AND s.hidden IS NULL" },
            match within {
                Within::Dialog => "AND i.kind IN ('user', 'assistant')",
                Within::ForAgent => "AND i.kind != 'reasoning'",
            }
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
                agent: AgentKind::parse(&r.get::<_, String>(7)?).unwrap_or(AgentKind::Claude),
                tool_name: r.get(8)?,
                ts: r.get(9)?,
            })
        };
        let mut hits: Vec<SearchHit> = st
            .query_map(rusqlite::params_from_iter(params_vec), map)?
            .collect::<rusqlite::Result<_>>()?;
        // Convert segment-local turns to session-global turns.
        let mut numbers: HashMap<String, TurnNumbers> = HashMap::new();
        for h in &mut hits {
            let n = match numbers.entry(h.session_id.clone()) {
                Entry::Occupied(e) => e.into_mut(),
                Entry::Vacant(e) => {
                    let segs = self.session_segments(&h.session_id)?;
                    e.insert(self.turn_numbers(&segs)?)
                }
            };
            if let Some((t, _)) = n.get(&(h.segment_id.clone(), h.turn)) {
                h.turn = *t;
            }
        }
        Ok(hits)
    }
}

/// The turn a side question asked at `at` follows: the last turn that began at or before it, 0
/// before the first turn, `last` when the time is unknown. `starts`: (turn, start ms).
fn side_turn(starts: &[(i64, i64)], at: Option<i64>, last: i64) -> i64 {
    match at {
        Some(at) => starts.iter().filter(|(_, ts)| *ts <= at).map(|(t, _)| *t).max().unwrap_or(0),
        None => last,
    }
}

/// Where each turn of a session's segments falls: (segment index, segment-local turn) ->
/// (session-global turn, order of its block). `items`: per segment, (local turn, ts) of its
/// items in order. Segments get continued out of order (a copy brought up to date, agents taking
/// turns), so their turns interleave by the time they began. A segment keeps the order of its
/// own turns; equal times keep the segment order. Items before a segment's first prompt (turn 0)
/// join the turn before them.
fn layout(segments: &[SegmentRow], items: &[Vec<(i64, Option<i64>)>]) -> HashMap<(usize, i64), (i64, usize)> {
    // (start, segment index, local turn)
    let mut blocks: Vec<(i64, usize, i64)> = Vec::new();
    for (si, rows) in items.iter().enumerate() {
        let mut prev = segments.get(si).and_then(|s| s.started_at).unwrap_or(0);
        let mut i = 0;
        while i < rows.len() {
            let turn = rows[i].0;
            let mut j = i;
            let mut start = None;
            while j < rows.len() && rows[j].0 == turn {
                start = start.or(rows[j].1);
                j += 1;
            }
            // Never before the segment's previous turn: its own order stands.
            prev = start.unwrap_or(prev).max(prev);
            blocks.push((prev, si, turn));
            i = j;
        }
    }
    blocks.sort_unstable();
    let mut out = HashMap::new();
    let mut global = 0;
    for (k, &(_, si, turn)) in blocks.iter().enumerate() {
        if turn > 0 {
            global += 1;
        }
        out.insert((si, turn), (global, k));
    }
    out
}

// The session's original folder is also used to group copies during curation.
// For display and filtering, use the most recently active segment with a folder.
const SESSION_CWD: &str = "COALESCE(
    (SELECT g.cwd FROM segments g WHERE g.session_id=s.id AND g.cwd != ''
     ORDER BY COALESCE(g.last_activity_at, g.started_at, 0) DESC, g.position DESC LIMIT 1), s.cwd)";

/// WHERE clause and its parameters for a `SessionFilter` over `sessions s`.
fn filter_sql(f: &SessionFilter) -> (String, Vec<String>) {
    let statuses = if f.statuses.is_empty() { vec!["active".to_string()] } else { f.statuses.clone() };
    let list = statuses.iter().map(|s| format!("'{}'", s.replace('\'', ""))).collect::<Vec<_>>().join(",");
    let mut where_ = format!("WHERE s.status IN ({list})");
    if f.exclude_crew_roles {
        where_.push_str(" AND s.kind<>'role'");
    }
    match f.visibility {
        Visibility::Shown => where_.push_str(" AND s.hidden IS NULL"),
        Visibility::Hidden => where_.push_str(" AND s.hidden IS NOT NULL"),
        Visibility::Any => {}
    }
    let mut params = Vec::new();
    if let Some(a) = f.agent {
        params.push(a.as_str().to_string());
        where_.push_str(&format!(" AND EXISTS (SELECT 1 FROM segments g WHERE g.session_id=s.id AND g.agent=?{})", params.len()));
    }
    if let Some(c) = &f.cwd_prefix {
        params.push(c.clone());
        where_.push_str(&format!(" AND {SESSION_CWD} LIKE ?{} || '%'", params.len()));
    }
    if let Some(ws) = &f.workspace {
        params.push(ws.clone());
        where_.push_str(&format!(" AND s.workspace = ?{}", params.len()));
    }
    (where_, params)
}

fn normalize_workspace_col(ws: &str) -> &str {
    let trimmed = ws.trim();
    if trimmed.is_empty() { "personal" } else { trimmed }
}

fn normalize_share_mode(mode: &str) -> Result<&'static str> {
    match mode.trim().to_ascii_lowercase().as_str() {
        "" | "private" => Ok("private"),
        "ro" => Ok("ro"),
        "rw" => Ok("rw"),
        other => bail!("invalid share_mode '{other}' (expected 'private', 'ro', or 'rw')"),
    }
}

const SEGMENT_SELECT: &str = "SELECT id, session_id, position, agent, native_id, transcript_path, cwd, origin,
    transferred_from, import_bytes, title, model, effort, git_branch, started_at, last_activity_at,
    context_tokens, dialog_chars, marker_chars, io_chars, items_count, turns, covers IS NOT NULL FROM segments";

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
        legacy_coverage: r.get(22)?,
    })
}

impl Store {
    /// Local usage statistics for one agent, aggregated from `segments` (excluding trashed sessions).
    pub fn agent_usage_stats(&self, agent: AgentKind, chars_per_token: f64, now: i64) -> Result<crate::usage::LocalStats> {
        use chrono::{Duration, Local, TimeZone, Utc};
        use std::collections::HashMap;

        let now_local = Utc
            .timestamp_millis_opt(now)
            .single()
            .map(|t| t.with_timezone(&Local))
            .unwrap_or_else(Local::now);
        let today = now_local.date_naive();
        let today_str = today.format("%Y-%m-%d").to_string();
        let dates: Vec<String> = (0..7)
            .rev()
            .map(|d| (today - Duration::days(d)).format("%Y-%m-%d").to_string())
            .collect();
        let mut day_map: HashMap<String, (i64, usize)> = dates.iter().map(|d| (d.clone(), (0, 0))).collect();
        let mut model_map: HashMap<String, (usize, i64)> = HashMap::new();

        let mut stmt = self.conn.prepare(
            "SELECT g.model, COALESCE(g.last_activity_at, g.started_at), g.dialog_chars + g.marker_chars, g.turns
             FROM segments g
             LEFT JOIN sessions s ON s.id = g.session_id
             WHERE g.agent = ?1 AND COALESCE(s.status, 'active') != 'trashed'",
        )?;
        let rows = stmt.query_map([agent.as_str()], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;

        let mut total_sessions = 0usize;
        let mut total_prompts = 0usize;
        let mut total_tokens = 0i64;
        for row in rows {
            let (model, ts, chars, turns) = row?;
            let toks = crate::model::est_tokens(chars, chars_per_token);
            total_sessions += 1;
            total_prompts += turns.max(0) as usize;
            total_tokens += toks;

            if let Some(ms) = ts
                && let Some(dt) = Utc.timestamp_millis_opt(ms).single()
            {
                let key = dt.with_timezone(&Local).date_naive().format("%Y-%m-%d").to_string();
                if let Some(entry) = day_map.get_mut(&key) {
                    entry.0 += toks;
                    entry.1 += 1;
                }
            }

            if let Some(m) = model.filter(|m| !m.trim().is_empty()) {
                let entry = model_map.entry(m).or_insert((0, 0));
                entry.0 += 1;
                entry.1 += toks;
            }
        }

        let (today_tokens, today_sessions) = day_map.get(&today_str).copied().unwrap_or((0, 0));
        let mut week_tokens = 0i64;
        let mut week_sessions = 0usize;
        let mut recent_days = Vec::with_capacity(7);
        for d in dates {
            let (t, s) = day_map.get(&d).copied().unwrap_or((0, 0));
            week_tokens += t;
            week_sessions += s;
            recent_days.push(crate::usage::DayBucket { date: d, tokens: t, sessions: s });
        }

        let mut top_models: Vec<crate::usage::ModelStat> = model_map
            .into_iter()
            .map(|(model, (sessions, tokens))| crate::usage::ModelStat { model, sessions, tokens })
            .collect();
        top_models.sort_by(|a, b| b.tokens.cmp(&a.tokens).then_with(|| b.sessions.cmp(&a.sessions)).then_with(|| a.model.cmp(&b.model)));
        top_models.truncate(6);

        Ok(crate::usage::LocalStats {
            today_tokens,
            today_sessions,
            week_tokens,
            week_sessions,
            total_sessions,
            total_prompts,
            total_tokens,
            recent_days,
            top_models,
        })
    }

    #[allow(dead_code)] // Phase 1; wired in Phase 2
    pub fn upsert_shared_session_cache(&self, row: &SharedSessionCacheRow) -> Result<()> {
        self.conn.execute(
            "INSERT INTO shared_sessions_cache (
               id, workspace, title, summary, topics_json, shared_by, access_mode,
               locked_by, lock_expires_at, version, turns_json, tools_included, updated_at
             ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)
             ON CONFLICT(id) DO UPDATE SET
               workspace = excluded.workspace,
               title = excluded.title,
               summary = excluded.summary,
               topics_json = excluded.topics_json,
               shared_by = excluded.shared_by,
               access_mode = excluded.access_mode,
               locked_by = excluded.locked_by,
               lock_expires_at = excluded.lock_expires_at,
               version = excluded.version,
               turns_json = excluded.turns_json,
               tools_included = excluded.tools_included,
               updated_at = excluded.updated_at",
            params![
                row.id,
                row.workspace,
                row.title,
                row.summary,
                row.topics_json,
                row.shared_by,
                row.access_mode,
                row.locked_by,
                row.lock_expires_at,
                row.version,
                row.turns_json,
                i64::from(row.tools_included),
                row.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn list_shared_sessions_cache(&self, workspace: Option<&str>) -> Result<Vec<SharedSessionCacheRow>> {
        if let Some(ws) = workspace {
            let mut st = self.conn.prepare(&format!(
                "{SHARED_SESSION_SELECT} WHERE workspace = ?1 ORDER BY updated_at DESC, id ASC"
            ))?;
            let rows = st.query_map([ws], shared_session_from_row)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        } else {
            let mut st = self.conn.prepare(&format!(
                "{SHARED_SESSION_SELECT} ORDER BY updated_at DESC, id ASC"
            ))?;
            let rows = st.query_map([], shared_session_from_row)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        }
    }

    pub fn get_shared_session_cache(&self, id: &str) -> Result<Option<SharedSessionCacheRow>> {
        Ok(self
            .conn
            .query_row(
                &format!("{SHARED_SESSION_SELECT} WHERE id = ?1"),
                [id],
                shared_session_from_row,
            )
            .optional()?)
    }

    #[allow(dead_code)] // Phase 1; wired in Phase 2
    pub fn set_memory_topics(&self, page_path: &str, topics: &[String]) -> Result<()> {
        let tx = self.immediate_tx()?;
        tx.execute("DELETE FROM memory_topics WHERE page_path = ?1", [page_path])?;
        for topic in topics {
            let clean = topic.trim();
            if !clean.is_empty() {
                tx.execute(
                    "INSERT OR IGNORE INTO memory_topics (page_path, topic) VALUES (?1, ?2)",
                    params![page_path, clean],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    #[allow(dead_code)] // Phase 1; wired in Phase 2
    pub fn list_memory_topics(&self, page_path: &str) -> Result<Vec<String>> {
        let mut st = self
            .conn
            .prepare("SELECT topic FROM memory_topics WHERE page_path = ?1 ORDER BY topic")?;
        let rows = st.query_map([page_path], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

const SHARED_SESSION_SELECT: &str = "SELECT id, workspace, title, summary, topics_json, shared_by,
    access_mode, locked_by, lock_expires_at, version, turns_json, tools_included, updated_at
    FROM shared_sessions_cache";

fn shared_session_from_row(r: &rusqlite::Row) -> rusqlite::Result<SharedSessionCacheRow> {
    Ok(SharedSessionCacheRow {
        id: r.get(0)?,
        workspace: r.get(1)?,
        title: r.get(2)?,
        summary: r.get(3)?,
        topics_json: r.get(4)?,
        shared_by: r.get(5)?,
        access_mode: r.get(6)?,
        locked_by: r.get(7)?,
        lock_expires_at: r.get(8)?,
        version: r.get(9)?,
        turns_json: r.get(10)?,
        tools_included: r.get::<_, i64>(11)? != 0,
        updated_at: r.get(12)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ToolCall;

    fn item(r: &str, kind: ItemKind, text: &str, starts: bool) -> ParsedItem {
        ParsedItem { source_ref: r.into(), kind, text: Some(text.into()), tool: None, ts: None, starts_turn: starts }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn opening_another_store_preserves_existing_process_locks() -> Result<()> {
        use std::os::fd::AsRawFd;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("frag.db");
        let _first = Store::open(&path)?;
        let file = std::fs::OpenOptions::new().read(true).write(true).open(&path)?;
        // Use an unrelated byte so the test does not depend on SQLite's journal mode.
        let mut lock: libc::flock = unsafe { std::mem::zeroed() };
        lock.l_type = libc::F_WRLCK as _;
        lock.l_len = 1;
        assert_eq!(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) }, 0);
        let _second = Store::open(&path)?;
        assert_eq!(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_GETLK, &mut lock) }, 0);
        assert_eq!(i32::from(lock.l_type), libc::F_WRLCK);
        Ok(())
    }

    #[test]
    fn store_accepts_a_symlinked_data_home_or_ancestor() -> Result<()> {
        let d = tempfile::tempdir()?;
        let root = d.path().join("real");
        std::fs::create_dir(&root)?;
        let link = d.path().join("data");
        std::os::unix::fs::symlink(&root, &link)?;
        let path = link.join("subdir/frag/frag.db");
        let store = Store::open(&path)?;
        let sid = store.create_session("sample", "/work", "frag")?;
        let direct = root.join("subdir/frag/frag.db");
        Store::open(&direct)?.session(&sid)?;
        let parent = d.path().join("frag");
        std::os::unix::fs::symlink(direct.parent().unwrap(), &parent)?;
        Store::open(&parent.join("frag.db"))?.session(&sid)?;
        for flags in [rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE] {
            let conn = DatabaseFile::existing(&path)?.connect(flags)?;
            let n: i64 = conn.query_row("SELECT COUNT(*) FROM sessions WHERE id=?1", [&sid], |r| r.get(0))?;
            assert_eq!(n, 1);
        }
        Ok(())
    }

    #[test]
    fn store_requires_a_dedicated_regular_file() -> Result<()> {
        let d = tempfile::tempdir()?;
        let db = d.path().join("frag.db");
        let alias = d.path().join("other");
        drop(Store::open(&db)?);
        std::os::unix::fs::symlink(&db, &alias)?;
        assert!(Store::open(&alias).err().unwrap().to_string().contains("symlink"));
        let looped = d.path().join("loop");
        std::os::unix::fs::symlink(&looped, &looped)?;
        assert!(Store::open(&looped).err().unwrap().to_string().contains("symlink"));
        std::fs::hard_link(&db, d.path().join("copy"))?;
        assert!(Store::open(&db).err().unwrap().to_string().contains("hard link"));
        Ok(())
    }

    #[test]
    fn search_covers_the_dialog_only() {
        let st = Store::open_in_memory().unwrap();
        let meta = SegmentMeta::default();
        let seg = st.upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "s1", transcript_path: "/s1", cwd: "/w", meta: &meta }).unwrap();
        let call = ToolCall { call_id: "c1".into(), name: "Bash".into(), input: "{}".into(), marker: "Bash kubectl apply walrus.yaml".into(), ..Default::default() };
        let items = vec![
            item("u", ItemKind::User, "deploy the walrus", true),
            ParsedItem { source_ref: "c".into(), kind: ItemKind::Tool, text: None, tool: Some(call), ts: None, starts_turn: false },
            item("r", ItemKind::Reasoning, "walrus reasoning about kubectl", false),
            item("a", ItemKind::Assistant, "done", false),
        ];
        st.insert_items(&seg, &items).unwrap();
        st.apply_outputs(&seg, &[crate::model::ToolOutput { call_id: "c1".into(), output: "walrus created by kubectl".into(), is_error: false }]).unwrap();
        st.refresh_segment_stats(&seg).unwrap();
        st.ensure_session_for_segment(&seg).unwrap();
        // People search what was said: a command, its output and reasoning do not match.
        assert!(st.search("kubectl", None, 10, true).unwrap().is_empty());
        assert!(st.search_newest("kubectl", 10, true).unwrap().is_empty());
        let hits = st.search_newest("walrus", 10, true).unwrap();
        assert_eq!(hits.iter().map(|h| h.kind).collect::<Vec<_>>(), vec![ItemKind::User]);
        // A launched agent still finds the tool call, never the reasoning.
        let a = st.search_for_agent("kubectl", None, 10, true).unwrap();
        assert!(!a.is_empty() && a.iter().all(|h| h.kind == ItemKind::Tool), "{a:?}");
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
        let hits = st.search("pelican", None, 10, false).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].turn, 1);
        assert_eq!(st.resolve_session(&sid[..6]).unwrap(), sid);
    }

    #[test]
    fn agy_rewind_replaces_the_tail() {
        let st = Store::open_in_memory().unwrap();
        let meta = SegmentMeta::default();
        let a = st.upsert_segment(&SegmentUpsert { agent: AgentKind::Agy, native_id: "a", transcript_path: "/a", cwd: "/w", meta: &meta }).unwrap();
        let first = item("0", ItemKind::User, "original prompt", true);
        let dropped = item("1", ItemKind::Assistant, "abandoned reply", false);
        st.sync_chat_snapshot(&a, &[first.clone(), dropped]).unwrap();
        let sid = st.ensure_session_for_segment(&a).unwrap();

        let next = item("1", ItemKind::Assistant, "replacement reply", false);
        assert_eq!(st.sync_chat_snapshot(&a, &[first, next]).unwrap(), 1);
        assert!(st.search("abandoned", None, 10, true).unwrap().is_empty());
        let reply = st.session_items(&sid, false).unwrap().into_iter().find(|row| row.kind == ItemKind::Assistant).unwrap();
        assert_eq!(reply.text.as_deref(), Some("replacement reply"));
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

    fn at(r: &str, kind: ItemKind, text: &str, starts: bool, ts: i64) -> ParsedItem {
        ParsedItem { ts: Some(ts), ..item(r, kind, text, starts) }
    }

    #[test]
    fn turns_interleave_by_the_time_they_began() {
        // The user's own Claude ("a", a copy brought up to date) went on after Codex ("b") took
        // the session over: a's second turn follows b's turn, though a is the first segment.
        let st = Store::open_in_memory().unwrap();
        let meta = SegmentMeta::default();
        let a = st.upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "a", transcript_path: "/a", cwd: "/w", meta: &meta }).unwrap();
        let b = st.upsert_segment(&SegmentUpsert { agent: AgentKind::Codex, native_id: "b", transcript_path: "/b", cwd: "/w", meta: &meta }).unwrap();
        st.insert_items(&a, &[at("1", ItemKind::User, "first", true, 100), at("2", ItemKind::Assistant, "one", false, 110)]).unwrap();
        st.insert_items(&b, &[at("1", ItemKind::User, "in codex walrus", true, 200), at("2", ItemKind::Assistant, "two", false, 210)]).unwrap();
        st.insert_items(&a, &[at("3", ItemKind::User, "later walrus", true, 300), at("4", ItemKind::Assistant, "three", false, 310)]).unwrap();
        st.refresh_segment_stats(&a).unwrap();
        st.refresh_segment_stats(&b).unwrap();
        let sid = st.ensure_session_for_segment(&a).unwrap();
        st.attach_segment(&b, &sid).unwrap();
        let rows = st.session_items(&sid, false).unwrap();
        let got: Vec<(i64, &str)> = rows.iter().map(|r| (r.turn, r.text.as_deref().unwrap())).collect();
        assert_eq!(got, vec![(1, "first"), (1, "one"), (2, "in codex walrus"), (2, "two"), (3, "later walrus"), (3, "three")]);
        let mut hits: Vec<(String, i64)> = st.search("walrus", Some(&sid), 10, true).unwrap().into_iter().map(|h| (h.segment_id, h.turn)).collect();
        hits.sort();
        assert_eq!(hits, vec![(a.clone(), 3), (b.clone(), 2)]);
    }

    #[test]
    fn migrates_a_v2_store_with_what_transfers_held() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("frag.db");
        let (a, t);
        {
            let st = Store::open(&db).unwrap();
            let meta = SegmentMeta::default();
            a = st.upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "a", transcript_path: "/a", cwd: "/w", meta: &meta }).unwrap();
            st.insert_items(&a, &[at("1", ItemKind::User, "q", true, 100), at("2", ItemKind::Assistant, "r", false, 110)]).unwrap();
            let tm = SegmentMeta { started_at: Some(150), ..Default::default() };
            t = st.upsert_segment(&SegmentUpsert { agent: AgentKind::Codex, native_id: "t", transcript_path: "/t", cwd: "/w", meta: &tm }).unwrap();
            st.conn.execute(
                "UPDATE segments SET origin='transferred', transferred_from=?2, import_bytes=10 WHERE id=?1",
                [&t, &a],
            ).unwrap();
            // Brought into the copy after the transfer.
            st.insert_items(&a, &[at("3", ItemKind::Assistant, "late", false, 200)]).unwrap();
            let sid = st.ensure_session_for_segment(&a).unwrap();
            st.attach_segment(&t, &sid).unwrap();
            st.conn.execute_batch("ALTER TABLE segments DROP COLUMN covers; ALTER TABLE sessions DROP COLUMN named; PRAGMA user_version=2;").unwrap();
        }
        let st = Store::open(&db).unwrap();
        let v: i64 = st.conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        let coverage = |id: &str| st.conn.query_row(
            "SELECT covers FROM segments WHERE id=?1", [id], |r| r.get::<_, Option<String>>(0),
        ).unwrap();
        let held: HashMap<String, i64> = serde_json::from_str(&coverage(&t).unwrap()).unwrap();
        assert_eq!(held, HashMap::from([(a.clone(), 1)]));
        assert_eq!(coverage(&a), None);
        assert!(st.segment(&t).unwrap().unwrap().legacy_coverage);
    }

    #[test]
    fn session_title_accepts_updates_unless_named() {
        let st = Store::open_in_memory().unwrap();
        let named = |title: &str| SegmentMeta { title: Some(title.into()), last_activity_at: Some(1), ..Default::default() };
        let m = named("/effort");
        let a = st.upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "a", transcript_path: "/a", cwd: "/w", meta: &m }).unwrap();
        let sid = st.create_session("new session", "/w", "frag").unwrap();
        st.attach_segment(&a, &sid).unwrap();
        st.sync_title(&sid, m.title.as_deref().unwrap()).unwrap();
        assert_eq!(st.session(&sid).unwrap().title, "/effort");
        // Renamed in the agent.
        let m = named("update-agents-language-rule");
        st.upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "a", transcript_path: "/a", cwd: "/w", meta: &m }).unwrap();
        st.sync_title(&sid, m.title.as_deref().unwrap()).unwrap();
        assert_eq!(st.session(&sid).unwrap().title, "update-agents-language-rule");
        // A title given in frag stays.
        st.set_named(&sid).unwrap();
        let m = named("other");
        st.upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "a", transcript_path: "/a", cwd: "/w", meta: &m }).unwrap();
        st.sync_title(&sid, m.title.as_deref().unwrap()).unwrap();
        assert_eq!(st.session(&sid).unwrap().title, "update-agents-language-rule");
    }

    #[test]
    fn migrates_a_v1_store() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("frag.db");
        let live = d.path().join("live.jsonl");
        std::fs::write(&live, "{}\n").unwrap();
        {
            let st = Store::open(&db).unwrap();
            for (native, path) in [("live", live.to_str().unwrap()), ("gone", "/nonexistent/gone.jsonl")] {
                let meta = SegmentMeta::default();
                let up = SegmentUpsert { agent: AgentKind::Claude, native_id: native, transcript_path: path, cwd: "/w", meta: &meta };
                let seg = st.upsert_segment(&up).unwrap();
                let it = ParsedItem {
                    source_ref: "r1".into(),
                    kind: ItemKind::User,
                    text: Some("hi".into()),
                    tool: None,
                    ts: None,
                    starts_turn: true,
                };
                st.insert_items(&seg, &[it]).unwrap();
                st.refresh_segment_stats(&seg).unwrap();
                st.ensure_session_for_segment(&seg).unwrap();
            }
            // Back to the v1 layout.
            st.conn
                .execute_batch(
                    "ALTER TABLE sessions DROP COLUMN hidden; ALTER TABLE sessions DROP COLUMN keep; ALTER TABLE sessions DROP COLUMN named;
                     ALTER TABLE segments DROP COLUMN source; ALTER TABLE segments DROP COLUMN covers;
                     PRAGMA user_version=0;",
                )
                .unwrap();
        }
        let alias = d.path().join("data");
        std::os::unix::fs::symlink(d.path(), &alias).unwrap();
        let st = Store::open(&alias.join("frag.db")).unwrap();
        let v: i64 = st.conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        let count = |seg: &str| -> i64 {
            st.conn.query_row("SELECT COUNT(*) FROM items WHERE segment_id=?1", [seg], |r| r.get(0)).unwrap()
        };
        assert_eq!(count("claude:live"), 0, "rebuilt from the transcript by the next ingest");
        assert_eq!(count("claude:gone"), 1, "the store holds the only copy");
        assert_eq!(st.segment("claude:gone").unwrap().unwrap().turns, 1);
        assert_eq!(st.list_sessions(&Default::default()).unwrap().len(), 2);
        let names: Vec<String> = std::fs::read_dir(d.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        let bak = names.iter().find(|n| n.starts_with("frag.db.v1-") && n.ends_with(".bak")).expect("backup");
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(d.path().join(bak)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "the backup holds transcripts");
        }
        drop(st);
        // A second open does not migrate again, and a process that read the old version before
        // another one migrated skips the migration and drops its backup.
        let st = Store::open(&db).unwrap();
        upgrade(&st.conn, Some(&db), 0).unwrap();
        assert_eq!(st.segment("claude:gone").unwrap().unwrap().turns, 1);
        let baks = std::fs::read_dir(d.path())
            .unwrap()
            .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().ends_with(".bak"))
            .count();
        assert_eq!(baks, 1);
    }

    #[test]
    fn migrates_a_v5_store_to_v6_preserving_sessions_and_creating_memory_tables() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("frag.db");
        let (sid, seg);
        {
            let st = Store::open(&db).unwrap();
            let meta = SegmentMeta { title: Some("v5 session".into()), ..Default::default() };
            seg = st
                .upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "s5", transcript_path: "/s5", cwd: "/w", meta: &meta })
                .unwrap();
            st.insert_items(
                &seg,
                &[
                    at("1", ItemKind::User, "hello v5 world", true, 1000),
                    at("2", ItemKind::Assistant, "v5 reply", false, 1010),
                ],
            )
            .unwrap();
            st.refresh_segment_stats(&seg).unwrap();
            sid = st.ensure_session_for_segment(&seg).unwrap();
            // Simulate a v5 database without memory_* or v7 workspace tables.
            st.conn
                .execute_batch(
                    "DROP INDEX IF EXISTS idx_shared_sessions_cache_ws;
                     DROP TABLE IF EXISTS shared_sessions_cache;
                     DROP INDEX IF EXISTS idx_memory_topics_topic;
                     DROP TABLE IF EXISTS memory_topics;
                     DROP INDEX IF EXISTS idx_memory_pages_workspace;
                     DROP TRIGGER IF EXISTS memory_ai;
                     DROP TRIGGER IF EXISTS memory_ad;
                     DROP TRIGGER IF EXISTS memory_au;
                     DROP TABLE IF EXISTS memory_fts;
                     DROP TABLE IF EXISTS memory_capture;
                     DROP TABLE IF EXISTS memory_access_log;
                     DROP TABLE IF EXISTS memory_links;
                     DROP TABLE IF EXISTS memory_projects;
                     DROP TABLE IF EXISTS memory_tags;
                     DROP TABLE IF EXISTS memory_pages;
                     PRAGMA user_version = 5;",
                )
                .unwrap();
        }
        let st = Store::open(&db).unwrap();
        let v: i64 = st.conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        assert_eq!(st.session(&sid).unwrap().title, "v5 session");
        assert_eq!(st.segment(&seg).unwrap().unwrap().turns, 1);
        assert_eq!(st.session_items(&sid, false).unwrap().len(), 2);

        for table in [
            "memory_pages",
            "memory_tags",
            "memory_projects",
            "memory_links",
            "memory_access_log",
            "memory_capture",
            "memory_fts",
        ] {
            let exists: bool = st
                .conn
                .query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)", [table], |r| r.get(0))
                .unwrap();
            assert!(exists, "missing table {table} after v5 -> v6 migration");
        }
        // Verify FTS5 insert/update/delete triggers work cleanly.
        st.conn
            .execute(
                "INSERT INTO memory_pages (path, id, tier, title, created_at, modified_at, mtime, size, content_hash, body, folded_text)
                 VALUES ('notes/test.md', 'm_1', 'curated', 'Test', 1, 1, 1, 10, 'h1', 'body', 'test body walrus')",
                [],
            )
            .unwrap();
        let fts_hits: i64 = st
            .conn
            .query_row("SELECT COUNT(*) FROM memory_fts WHERE memory_fts MATCH 'walrus'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fts_hits, 1);
        st.conn
            .execute("UPDATE memory_pages SET folded_text = 'test body dolphin' WHERE path = 'notes/test.md'", [])
            .unwrap();
        let old_hits: i64 = st
            .conn
            .query_row("SELECT COUNT(*) FROM memory_fts WHERE memory_fts MATCH 'walrus'", [], |r| r.get(0))
            .unwrap();
        let new_hits: i64 = st
            .conn
            .query_row("SELECT COUNT(*) FROM memory_fts WHERE memory_fts MATCH 'dolphin'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(old_hits, 0);
        assert_eq!(new_hits, 1);
        let bak_exists = std::fs::read_dir(d.path())
            .unwrap()
            .any(|e| {
                let n = e.unwrap().file_name().to_string_lossy().into_owned();
                n.starts_with("frag.db.v5-") && n.ends_with(".bak")
            });
        assert!(bak_exists, "expected v5 backup before migration");
    }

    #[test]
    fn rename_session_cleans_marks_named_and_rejects_empty() {
        let st = Store::open_in_memory().unwrap();
        let sid = st.create_session("Initial title", "/work", "frag").unwrap();

        let clean = st.rename_session(&sid, "  New\n\t title\x1b[31m  here  ").unwrap();
        assert_eq!(clean, "New title [31m here");
        assert_eq!(st.session(&sid).unwrap().title, "New title [31m here");

        // Named sessions are not overwritten by transcript sync.
        st.sync_title(&sid, "Other transcript title").unwrap();
        assert_eq!(st.session(&sid).unwrap().title, "New title [31m here");

        assert!(st.rename_session(&sid, "   \n\t\x00  ").is_err());
        assert!(st.rename_session("missing-sid", "Valid title").is_err());
    }

    #[test]
    fn migrates_a_v6_store_to_v7_preserving_memory_pages() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("frag.db");
        let (sid, seg);
        {
            let st = Store::open(&db).unwrap();
            let meta = SegmentMeta { title: Some("v6 session".into()), ..Default::default() };
            seg = st
                .upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "s6", transcript_path: "/s6", cwd: "/w", meta: &meta })
                .unwrap();
            st.insert_items(&seg, &[at("1", ItemKind::User, "hello v6", true, 1000)]).unwrap();
            st.refresh_segment_stats(&seg).unwrap();
            sid = st.ensure_session_for_segment(&seg).unwrap();
            st.conn
                .execute(
                    "INSERT INTO memory_pages (path, id, tier, title, description, kind, scope, agent, status, pinned, is_index, created_at, modified_at, mtime, size, content_hash, body, folded_text)
                     VALUES ('notes/v6.md', 'm_v6', 'curated', 'V6 Note', 'desc', 'fact', 'global', 'any', 'active', 1, 0, 10, 20, 30, 42, 'h_v6', 'body v6', 'body v6')",
                    [],
                )
                .unwrap();

            // Simulate a v6 database by dropping v7 columns, indexes, and tables.
            st.conn
                .execute_batch(
                    "DROP INDEX IF EXISTS idx_shared_sessions_cache_ws;
                     DROP TABLE IF EXISTS shared_sessions_cache;
                     DROP INDEX IF EXISTS idx_memory_topics_topic;
                     DROP TABLE IF EXISTS memory_topics;
                     DROP INDEX IF EXISTS idx_memory_pages_workspace;
                     ALTER TABLE memory_pages DROP COLUMN verified_at;
                     ALTER TABLE memory_pages DROP COLUMN remote_version;
                     ALTER TABLE memory_pages DROP COLUMN confirmations;
                     ALTER TABLE memory_pages DROP COLUMN author;
                     ALTER TABLE memory_pages DROP COLUMN workspace;
                     PRAGMA user_version = 6;",
                )
                .unwrap();
        }

        let st = Store::open(&db).unwrap();
        let v: i64 = st.conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        assert_eq!(st.session(&sid).unwrap().title, "v6 session");
        assert_eq!(st.segment(&seg).unwrap().unwrap().turns, 1);

        let (title, workspace, author, confirmations, remote_version, verified_at): (String, String, String, i64, i64, Option<i64>) = st
            .conn
            .query_row(
                "SELECT title, workspace, author, confirmations, remote_version, verified_at
                 FROM memory_pages WHERE path = 'notes/v6.md'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .unwrap();
        assert_eq!(title, "V6 Note");
        assert_eq!(workspace, "personal");
        assert_eq!(author, "");
        assert_eq!(confirmations, 1);
        assert_eq!(remote_version, 0);
        assert_eq!(verified_at, None);

        // memory_topics is usable and cascades when memory_pages row is deleted.
        st.set_memory_topics("notes/v6.md", &["sqlite".into(), "rust".into(), " ".into(), "rust".into()]).unwrap();
        assert_eq!(st.list_memory_topics("notes/v6.md").unwrap(), vec!["rust", "sqlite"]);

        // shared_sessions_cache is usable for upsert/get/list.
        let cached = SharedSessionCacheRow {
            id: "sh_1".into(),
            workspace: "team-ws".into(),
            title: "Shared debug".into(),
            summary: "Found WAL bug".into(),
            topics_json: "[\"sqlite\"]".into(),
            shared_by: "alice".into(),
            access_mode: "rw".into(),
            locked_by: Some("bob".into()),
            lock_expires_at: Some(9_999),
            version: 2,
            turns_json: "[{\"turn\":1}]".into(),
            tools_included: true,
            updated_at: 5_000,
        };
        st.upsert_shared_session_cache(&cached).unwrap();
        assert_eq!(st.get_shared_session_cache("sh_1").unwrap(), Some(cached.clone()));
        assert_eq!(st.list_shared_sessions_cache(Some("team-ws")).unwrap(), vec![cached]);
        assert!(st.list_shared_sessions_cache(Some("other-ws")).unwrap().is_empty());

        st.conn.execute("DELETE FROM memory_pages WHERE path = 'notes/v6.md'", []).unwrap();
        assert!(st.list_memory_topics("notes/v6.md").unwrap().is_empty());

        let bak_exists = std::fs::read_dir(d.path()).unwrap().any(|e| {
            let n = e.unwrap().file_name().to_string_lossy().into_owned();
            n.starts_with("frag.db.v6-") && n.ends_with(".bak")
        });
        assert!(bak_exists, "expected v6 backup before migration");
    }

    #[test]
    fn v6_to_v7_migration_adds_session_workspace_columns() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("frag.db");
        let (sid, seg);
        {
            let st = Store::open(&db).unwrap();
            let meta = SegmentMeta { title: Some("v6 ws session".into()), ..Default::default() };
            seg = st
                .upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "s6w", transcript_path: "/s6w", cwd: "/w", meta: &meta })
                .unwrap();
            st.insert_items(&seg, &[at("1", ItemKind::User, "hello v6", true, 1000)]).unwrap();
            st.refresh_segment_stats(&seg).unwrap();
            sid = st.ensure_session_for_segment(&seg).unwrap();

            // Simulate a true v6 database without the v7 session columns or workspace tables/indexes.
            st.conn
                .execute_batch(
                    "DROP INDEX IF EXISTS idx_sessions_workspace;
                     DROP INDEX IF EXISTS idx_shared_sessions_cache_ws;
                     DROP TABLE IF EXISTS shared_sessions_cache;
                     DROP INDEX IF EXISTS idx_memory_topics_topic;
                     DROP TABLE IF EXISTS memory_topics;
                     DROP INDEX IF EXISTS idx_memory_pages_workspace;
                     ALTER TABLE sessions DROP COLUMN redact_on_push;
                     ALTER TABLE sessions DROP COLUMN sync_status;
                     ALTER TABLE sessions DROP COLUMN last_synced_item_id;
                     ALTER TABLE sessions DROP COLUMN remote_version;
                     ALTER TABLE sessions DROP COLUMN remote_snap_id;
                     ALTER TABLE sessions DROP COLUMN share_mode;
                     ALTER TABLE sessions DROP COLUMN workspace;
                     ALTER TABLE memory_pages DROP COLUMN verified_at;
                     ALTER TABLE memory_pages DROP COLUMN remote_version;
                     ALTER TABLE memory_pages DROP COLUMN confirmations;
                     ALTER TABLE memory_pages DROP COLUMN author;
                     ALTER TABLE memory_pages DROP COLUMN workspace;
                     PRAGMA user_version = 6;",
                )
                .unwrap();
        }

        let st = Store::open(&db).unwrap();
        let v: i64 = st.conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(v, SCHEMA_VERSION);

        let row = st.session(&sid).unwrap();
        assert_eq!(row.workspace, "personal");
        assert_eq!(row.share_mode, "private");
        assert_eq!(row.remote_snap_id, None);
        assert_eq!(row.remote_version, 0);
        assert_eq!(row.last_synced_item_id, 0);
        assert_eq!(row.sync_status, "");
        assert!(!row.redact_on_push);

        let idx_exists: bool = st
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name='idx_sessions_workspace')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(idx_exists, "missing idx_sessions_workspace");

        // Verify workspace session lifecycle methods on the migrated store.
        let ws_sid = st.create_session_in("Team sess", "/w", "frag", "frag-team", "rw").unwrap();
        let ws_row = st.session(&ws_sid).unwrap();
        assert_eq!(ws_row.workspace, "frag-team");
        assert_eq!(ws_row.share_mode, "rw");

        st.set_session_workspace_sync(&ws_sid, "rw", Some("snap-42"), 3, 99).unwrap();
        st.set_session_sync_status(&ws_sid, "secret_blocked").unwrap();
        st.set_session_redact_on_push(&ws_sid, true).unwrap();

        let by_snap = st.session_by_remote_snap("frag-team", "snap-42").unwrap().unwrap();
        assert_eq!(by_snap.id, ws_sid);
        assert_eq!(by_snap.remote_version, 3);
        assert_eq!(by_snap.last_synced_item_id, 99);
        assert_eq!(by_snap.sync_status, "secret_blocked");
        assert!(by_snap.redact_on_push);
        assert!(st.session_by_remote_snap("other-ws", "snap-42").unwrap().is_none());

        assert_eq!(st.session_max_item_id(&sid).unwrap(), 1);
        assert_eq!(st.session_max_item_id(&ws_sid).unwrap(), 0);
        assert_eq!(st.view_counts_for_workspace(Some("personal")).unwrap(), [1, 0, 0, 0]);
        assert_eq!(st.view_counts_for_workspace(Some("frag-team")).unwrap(), [1, 0, 0, 0]);
        assert_eq!(st.view_counts_for_workspace(None).unwrap(), [2, 0, 0, 0]);
    }

    #[test]
    fn search_in_workspace_isolates_results() {
        let st = Store::open_in_memory().unwrap();
        let meta = SegmentMeta::default();

        let s_pers = st.create_session_in("Personal work", "/w", "frag", "personal", "private").unwrap();
        let g_pers = st.upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "p1", transcript_path: "/p1", cwd: "/w", meta: &meta }).unwrap();
        st.insert_items(&g_pers, &[item("u1", ItemKind::User, "albatross personal prompt", true)]).unwrap();
        st.attach_segment(&g_pers, &s_pers).unwrap();

        let s_a = st.create_session_in("Team A work", "/w", "frag", "team-a", "rw").unwrap();
        let g_a = st.upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "a1", transcript_path: "/a1", cwd: "/w", meta: &meta }).unwrap();
        let call = ToolCall { call_id: "c1".into(), name: "Bash".into(), input: "{}".into(), marker: "Bash pelican-tool".into(), ..Default::default() };
        st.insert_items(&g_a, &[
            item("u2", ItemKind::User, "albatross team-a prompt", true),
            ParsedItem { source_ref: "t2".into(), kind: ItemKind::Tool, text: None, tool: Some(call), ts: None, starts_turn: false },
        ]).unwrap();
        st.attach_segment(&g_a, &s_a).unwrap();

        let s_b = st.create_session_in("Team B work", "/w", "frag", "team-b", "ro").unwrap();
        let g_b = st.upsert_segment(&SegmentUpsert { agent: AgentKind::Codex, native_id: "b1", transcript_path: "/b1", cwd: "/w", meta: &meta }).unwrap();
        st.insert_items(&g_b, &[item("u3", ItemKind::User, "albatross team-b prompt", true)]).unwrap();
        st.attach_segment(&g_b, &s_b).unwrap();

        let hit_a = st.search_in_workspace("albatross", None, Some("team-a"), 10, false).unwrap();
        assert_eq!(hit_a.len(), 1);
        assert_eq!(hit_a[0].session_id, s_a);

        let hit_p = st.search_in_workspace("albatross", None, Some("personal"), 10, false).unwrap();
        assert_eq!(hit_p.len(), 1);
        assert_eq!(hit_p[0].session_id, s_pers);

        let hit_all = st.search("albatross", None, 10, false).unwrap();
        assert_eq!(hit_all.len(), 3);

        let agent_a = st.search_for_agent_in_workspace("pelican-tool", None, Some("team-a"), 10, false).unwrap();
        assert_eq!(agent_a.len(), 1);
        assert_eq!(agent_a[0].session_id, s_a);
        assert!(st.search_for_agent_in_workspace("pelican-tool", None, Some("team-b"), 10, false).unwrap().is_empty());

        let newest_b = st.search_newest_in_workspace("albatross", Some("team-b"), 10, false).unwrap();
        assert_eq!(newest_b.len(), 1);
        assert_eq!(newest_b[0].session_id, s_b);

        let filtered = st.list_sessions(&SessionFilter { workspace: Some("team-a".into()), ..Default::default() }).unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id, s_a);
    }

    fn side(key: &str, at: Option<i64>, q: &str, a: Option<&str>) -> SideQa {
        SideQa { key: key.into(), asked_at: at, question: q.into(), answer: a.map(str::to_string) }
    }

    #[test]
    fn migrates_a_v7_store_to_v8_with_side_questions() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("frag.db");
        let sid;
        {
            let st = Store::open(&db).unwrap();
            let meta = SegmentMeta { title: Some("v7 session".into()), ..Default::default() };
            let seg = st
                .upsert_segment(&SegmentUpsert { agent: AgentKind::Codex, native_id: "s7", transcript_path: "/s7", cwd: "/w", meta: &meta })
                .unwrap();
            st.insert_items(&seg, &[at("1", ItemKind::User, "hello v7", true, 1000)]).unwrap();
            st.refresh_segment_stats(&seg).unwrap();
            sid = st.ensure_session_for_segment(&seg).unwrap();
            st.conn
                .execute_batch(
                    "DROP TRIGGER side_ai; DROP TRIGGER side_ad; DROP TRIGGER side_au; DROP TRIGGER segment_side_ad;
                     DROP TABLE side_fts; DROP INDEX side_questions_segment; DROP TABLE side_questions;
                     PRAGMA user_version = 7;",
                )
                .unwrap();
        }
        let st = Store::open(&db).unwrap();
        let v: i64 = st.conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        assert_eq!(st.session(&sid).unwrap().title, "v7 session");
        assert_eq!(st.session_items(&sid, false).unwrap().len(), 1);
        let bak = std::fs::read_dir(d.path()).unwrap().any(|e| {
            let n = e.unwrap().file_name().to_string_lossy().into_owned();
            n.starts_with("frag.db.v7-") && n.ends_with(".bak")
        });
        assert!(bak, "a backup before the migration");
        st.upsert_side_questions(AgentKind::Codex, "s7", "/side", None, &[side("x#1", Some(2000), "what is 2+2?", Some("4"))]).unwrap();
        assert_eq!(st.side_questions(&sid).unwrap().len(), 1);
        assert_eq!(st.search_side("2+2", None, None, 5, false).unwrap().len(), 1);
        drop(st);
        // Opening again changes nothing.
        let st = Store::open(&db).unwrap();
        assert_eq!(st.side_questions(&sid).unwrap().len(), 1);
    }

    #[test]
    fn side_questions_follow_their_turn_update_and_go_with_the_session() {
        let st = Store::open_in_memory().unwrap();
        let meta = SegmentMeta::default();
        let a = st.upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "a", transcript_path: "/a", cwd: "/w", meta: &meta }).unwrap();
        let b = st.upsert_segment(&SegmentUpsert { agent: AgentKind::Codex, native_id: "b", transcript_path: "/b", cwd: "/w", meta: &meta }).unwrap();
        st.insert_items(&a, &[at("1", ItemKind::User, "first", true, 100), at("2", ItemKind::User, "third", true, 300)]).unwrap();
        st.insert_items(&b, &[at("1", ItemKind::User, "second", true, 200)]).unwrap();
        st.refresh_segment_stats(&a).unwrap();
        st.refresh_segment_stats(&b).unwrap();
        let sid = st.ensure_session_for_segment(&a).unwrap();
        st.attach_segment(&b, &sid).unwrap();
        // Asked in Codex while turn 2 ran, in Claude after turn 3, before anything, and unknown.
        st.upsert_side_questions(AgentKind::Codex, "b", "/side", None, &[side("s#1", Some(250), "codex side", None)]).unwrap();
        st.upsert_side_questions(AgentKind::Claude, "a", "/history", None, &[side("a@350", Some(350), "claude side", None)]).unwrap();
        st.upsert_side_questions(AgentKind::Claude, "a", "/history", None, &[side("a@50", Some(50), "early side", None)]).unwrap();
        st.upsert_side_questions(AgentKind::Claude, "a", "/history", None, &[side("a@x", None, "untimed side", None)]).unwrap();
        let rows = st.side_questions(&sid).unwrap();
        let got: Vec<(i64, &str)> = rows.iter().map(|r| (r.turn, r.question.as_str())).collect();
        assert_eq!(got, [(0, "early side"), (2, "codex side"), (3, "untimed side"), (3, "claude side")]);
        // Re-reading fills the answer; a later read without one keeps it.
        st.upsert_side_questions(AgentKind::Codex, "b", "/archived", Some(2), &[side("s#1", Some(250), "codex side", Some("pelican answer"))]).unwrap();
        st.upsert_side_questions(AgentKind::Codex, "b", "/archived", Some(2), &[side("s#1", Some(250), "codex side", None)]).unwrap();
        assert_eq!(st.upsert_side_questions(AgentKind::Codex, "b", "/side", Some(1), &[side("s#1", Some(250), "codex side", Some("old answer"))]).unwrap(), 0);
        let row = st.side_questions(&sid).unwrap().into_iter().find(|r| r.id == "codex:s#1").unwrap();
        assert_eq!(row.answer.as_deref(), Some("pelican answer"));
        let hits = st.search_side("pelican", None, None, 5, false).unwrap();
        assert_eq!((hits.len(), hits[0].turn, hits[0].session_id.as_str()), (1, 2, sid.as_str()));
        // A trashed session is never searched; purging it removes its side questions.
        st.set_status(&sid, "trashed").unwrap();
        assert!(st.search_side("pelican", None, None, 5, true).unwrap().is_empty());
        st.purge_session(&sid).unwrap();
        assert_eq!(st.upsert_side_questions(AgentKind::Codex, "b", "/archived", Some(3), &[side("s#1", Some(250), "codex side", Some("pelican answer"))]).unwrap(), 0);
        let n: i64 = st.conn.query_row("SELECT COUNT(*) FROM side_questions", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn side_search_is_scoped_like_history_search() {
        let st = Store::open_in_memory().unwrap();
        let meta = SegmentMeta::default();
        let mut sessions = Vec::new();
        for (n, ws) in [("p1", "personal"), ("t1", "team-a")] {
            let sid = st.create_session_in(n, "/w", "frag", ws, "private").unwrap();
            let g = st.upsert_segment(&SegmentUpsert { agent: AgentKind::Agy, native_id: n, transcript_path: n, cwd: "/w", meta: &meta }).unwrap();
            st.insert_items(&g, &[at("1", ItemKind::User, "prompt", true, 10)]).unwrap();
            st.attach_segment(&g, &sid).unwrap();
            st.upsert_side_questions(AgentKind::Agy, n, "/db", None, &[side(&format!("{n}#1"), Some(20), "albatross side", Some("ok"))]).unwrap();
            sessions.push(sid);
        }
        assert_eq!(st.search_side("albatross", None, None, 10, false).unwrap().len(), 2);
        let team = st.search_side("albatross", None, Some("team-a"), 10, false).unwrap();
        assert_eq!((team.len(), team[0].session_id.as_str()), (1, sessions[1].as_str()));
        let one = st.search_side("albatross", Some(&sessions[0]), None, 10, false).unwrap();
        assert_eq!((one.len(), one[0].turn), (1, 1));
        st.conn.execute("UPDATE sessions SET hidden='copy' WHERE id=?1", [&sessions[0]]).unwrap();
        assert_eq!(st.search_side("albatross", None, None, 10, false).unwrap().len(), 1);
        assert_eq!(st.search_side("albatross", None, None, 10, true).unwrap().len(), 2);
        assert!(st.search_side("  ", None, None, 10, true).unwrap().is_empty());
    }

    #[test]
    fn pre_consolidation_v7_db_upgrades_idempotently_on_open() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("frag.db");
        let sid;
        {
            let st = Store::open(&db).unwrap();
            let meta = SegmentMeta { title: Some("pre-consolidation v7".into()), ..Default::default() };
            let seg = st
                .upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "pc7", transcript_path: "/pc7", cwd: "/w", meta: &meta })
                .unwrap();
            st.insert_items(&seg, &[at("1", ItemKind::User, "hello pre-v7", true, 1000)]).unwrap();
            st.refresh_segment_stats(&seg).unwrap();
            sid = st.ensure_session_for_segment(&seg).unwrap();

            // Simulate an earlier v7 DB on feat/team-workspaces that already has user_version = 7
            // and memory/workspace tables, but lacks the 7 consolidated session columns and index.
            st.conn
                .execute_batch(
                    "DROP INDEX IF EXISTS idx_sessions_workspace;
                     ALTER TABLE sessions DROP COLUMN redact_on_push;
                     ALTER TABLE sessions DROP COLUMN sync_status;
                     ALTER TABLE sessions DROP COLUMN last_synced_item_id;
                     ALTER TABLE sessions DROP COLUMN remote_version;
                     ALTER TABLE sessions DROP COLUMN remote_snap_id;
                     ALTER TABLE sessions DROP COLUMN share_mode;
                     ALTER TABLE sessions DROP COLUMN workspace;
                     PRAGMA user_version = 7;",
                )
                .unwrap();
        }

        let st = Store::open(&db).unwrap();
        let v: i64 = st.conn.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(v, SCHEMA_VERSION);

        let row = st.session(&sid).unwrap();
        assert_eq!(row.title, "pre-consolidation v7");
        assert_eq!(row.workspace, "personal");
        assert_eq!(row.share_mode, "private");
        assert_eq!(row.remote_snap_id, None);
        assert_eq!(row.remote_version, 0);
        assert_eq!(row.last_synced_item_id, 0);
        assert_eq!(row.sync_status, "");
        assert!(!row.redact_on_push);

        let idx_exists: bool = st
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name='idx_sessions_workspace')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(idx_exists, "missing idx_sessions_workspace");

        let bak_exists = std::fs::read_dir(d.path()).unwrap().any(|e| {
            let n = e.unwrap().file_name().to_string_lossy().into_owned();
            n.starts_with("frag.db.v7-") && n.ends_with(".bak")
        });
        assert!(bak_exists, "expected v7 backup before consolidating sessions columns");

        // Re-opening again is a cheap no-op and creates no duplicate backups.
        drop(st);
        let st2 = Store::open(&db).unwrap();
        assert_eq!(st2.session(&sid).unwrap().workspace, "personal");
        let bak_count = std::fs::read_dir(d.path())
            .unwrap()
            .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().ends_with(".bak"))
            .count();
        assert_eq!(bak_count, 1);
    }

    #[test]
    fn consolidate_v7_adds_and_backfills_memory_capture_llm_watermarks() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("frag.db");
        let sid;
        {
            let st = Store::open(&db).unwrap();
            let meta = SegmentMeta { title: Some("v7 capture backfill".into()), ..Default::default() };
            let seg = st
                .upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "mc7", transcript_path: "/mc7", cwd: "/w", meta: &meta })
                .unwrap();
            st.insert_items(&seg, &[at("1", ItemKind::User, "hello", true, 1000)]).unwrap();
            st.refresh_segment_stats(&seg).unwrap();
            sid = st.ensure_session_for_segment(&seg).unwrap();

            st.conn
                .execute_batch(
                    "ALTER TABLE memory_capture DROP COLUMN llm_last_turns;
                     ALTER TABLE memory_capture DROP COLUMN llm_last_item_id;
                     PRAGMA user_version = 7;",
                )
                .unwrap();
            st.conn
                .execute(
                    "INSERT INTO memory_capture (session_id, last_item_id, last_turns, captured_at, method, episode_path)
                     VALUES (?1, 42, 4, 1000, 'llm', NULL)",
                    [&sid],
                )
                .unwrap();
        }

        let st = Store::open(&db).unwrap();
        let (llm_item, llm_turns): (i64, i64) = st
            .conn
            .query_row(
                "SELECT llm_last_item_id, llm_last_turns FROM memory_capture WHERE session_id = ?1",
                [&sid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((llm_item, llm_turns), (42, 4));
    }
}

#[cfg(test)]
mod crew_migration_tests {
    use super::*;

    #[test]
    fn v8_upgrade_preserves_chats_and_cascades_crew_lifecycle() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        conn.execute_batch(MEMORY_SCHEMA)?;
        conn.execute_batch(WORKSPACE_SCHEMA)?;
        conn.execute_batch(SIDE_SCHEMA)?;
        conn.execute("INSERT INTO sessions(id,title,cwd,created_at,updated_at) VALUES('old','Old','/work',1,1)", [])?;
        conn.pragma_update(None, "user_version", 8)?;
        let store = Store::init(conn, None)?;
        assert_eq!(store.conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?, 9);
        let kind: String = store.conn.query_row("SELECT kind FROM sessions WHERE id='old'", [], |r| r.get(0))?;
        assert_eq!(kind, "chat");
        store.conn.execute("UPDATE sessions SET kind='crew' WHERE id='old'", [])?;
        store.conn.execute("INSERT INTO sessions(id,title,cwd,created_at,updated_at,kind,parent_id,role,hidden)
            VALUES('child','Executor','/work',1,1,'role','old','executor','crew-role')", [])?;
        store.set_keep("child")?;
        assert_eq!(store.session("child")?.hidden.as_deref(), Some("crew-role"));
        for status in ["archived", "trashed", "active"] {
            store.set_status("old", status)?;
            assert_eq!(store.session("child")?.status, status);
        }
        store.purge_session("old")?;
        assert!(store.session("child").is_err());
        Ok(())
    }
}
