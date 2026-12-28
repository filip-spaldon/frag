//! SQLite store: the source of truth for frag sessions, segments and transcript items.

use crate::curation;
use crate::model::{AgentKind, ItemKind, ParsedItem, SegmentMeta, SideQa, ToolOutput, now_ms};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::collections::{HashMap, HashSet};
use std::collections::hash_map::Entry;
use std::path::Path;

/// (segment id, segment-local turn) -> (session-global turn, block order): `Store::turn_numbers`.
pub type TurnNumbers = HashMap<(String, i64), (i64, usize)>;

/// Every session not named in frag takes the title of its most recently active titled segment.
const SYNC_ALL_TITLES: &str = "UPDATE sessions SET title = (SELECT g.title FROM segments g
     WHERE g.session_id = sessions.id AND g.title IS NOT NULL AND trim(g.title) != ''
       AND NOT EXISTS (SELECT 1 FROM agent_links l WHERE l.session_id=sessions.id AND l.agent=g.agent AND l.native_id=g.native_id)
       AND g.title NOT LIKE 'This is a continuation of frag session%'
     ORDER BY COALESCE(g.last_activity_at, g.started_at, 0) DESC, g.position DESC LIMIT 1)
   WHERE named = 0 AND EXISTS (SELECT 1 FROM segments g WHERE g.session_id = sessions.id
     AND g.title IS NOT NULL AND trim(g.title) != ''
     AND NOT EXISTS (SELECT 1 FROM agent_links l WHERE l.session_id=sessions.id AND l.agent=g.agent AND l.native_id=g.native_id)
       AND g.title NOT LIKE 'This is a continuation of frag session%');";

/// Items that the session of segment ?1 has from earlier segments of the same agent.
const EARLIER_REFS: &str = "SELECT i.source_ref FROM segments me JOIN segments g ON g.session_id=me.session_id AND g.agent=me.agent
    AND g.position<me.position JOIN items i ON i.segment_id=g.id WHERE me.id=?1";

/// What a read of a native file does with the items stored before.
#[derive(Clone, Copy, PartialEq)]
enum Stored {
    Stays,
    /// The items are all there is.
    Follows,
    /// Other items replace them, missing ones do not.
    Replaced,
}

pub(crate) const SCHEMA_VERSION: i64 = 10;
const SCHEMA: &str = include_str!("schema.sql");

/// Model, effort and when it was last in use (ms).
pub type LastChoice = (Option<String>, Option<String>, i64);

pub struct Store {
    pub conn: Connection,
}

#[derive(Clone, Debug)]
pub struct IngestState {
    pub path: String,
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
pub struct SegmentRow {
    pub id: String,
    pub session_id: Option<String>,
    pub position: Option<i64>,
    pub agent: AgentKind,
    pub transcript_path: String,
    pub cwd: String,
    pub title: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub git_branch: Option<String>,
    pub started_at: Option<i64>,
    pub last_activity_at: Option<i64>,
    pub turns: i64,
    /// The teammate who wrote it, when it is a copy of their shared session.
    pub author: Option<String>,
}

#[derive(Clone, Debug)]
pub struct SessionRow {
    pub id: String,
    pub title: String,
    pub cwd: String,
    pub origin: String,
    pub status: String,
    pub created_at: i64,
    pub updated_at: i64,
    /// Agents of the segments in position order; several in a row of one agent count once.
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
    /// The user shared it at the server and account its workspace is joined to now.
    pub shared_here: bool,
    /// The id of that copy.
    pub remote_snap_id: Option<String>,
    pub sync_status: String,
    pub redact_on_push: bool,
    /// Private until frag knows whether it came from this private start, or what it continues (`private_start::ORIGIN`).
    pub held: Option<i64>,
}

impl SessionRow {
    /// The team's server is to know nothing of it.
    pub fn stays_here(&self) -> bool {
        self.share_mode == "private" || !self.shared_here
    }
}

#[derive(Clone, Debug)]
pub struct ItemRow {
    pub id: i64,
    pub segment_id: String,
    pub agent: AgentKind,
    /// The teammate whose turn it is; `None` is the user's own.
    pub author: Option<String>,
    /// Session-global turn number (the turns of all segments by the time they began).
    pub turn: i64,
    pub kind: ItemKind,
    pub text: Option<String>,
    pub tool_name: Option<String>,
    pub marker: Option<String>,
    /// Only loaded when requested (`with_io`).
    pub tool_input: Option<String>,
    pub tool_output: Option<String>,
    pub tool_error: Option<bool>,
    pub ts: Option<i64>,
}

#[derive(Clone, Debug)]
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
    /// The teammate whose turn it is; `None` is the user's own.
    pub author: Option<String>,
    pub tool_name: Option<String>,
    pub ts: Option<i64>,
}

impl SearchHit {
    /// The kind for a list; the words of a teammate are not the user's.
    pub fn label(&self) -> &'static str {
        match self.kind {
            ItemKind::User if self.author.is_some() => "teammate",
            kind => kind.as_str(),
        }
    }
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
pub struct SideHit {
    pub session_id: String,
    /// Session-global turn it follows (`SideRow::turn`).
    pub turn: i64,
    pub snippet: String,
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
    pub agent: String,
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

/// SQL: whether the Coordinator of the session's crew made this segment. Such a one is the crew's to go on with, and no agent's
/// own session. Crews of earlier versions did not note that: there it is one that began between the start and the last event of a turn of the Coordinator.
pub fn made_by_crew(segment: &str) -> String {
    format!("EXISTS (SELECT 1 FROM crews c WHERE c.session_id={segment}.session_id AND CASE WHEN json_type(c.runtime_json, '$.natives') IS NOT NULL
        THEN EXISTS (SELECT 1 FROM json_each(c.runtime_json, '$.natives') n WHERE n.value={segment}.id)
        ELSE EXISTS (SELECT 1 FROM crew_events t WHERE t.session_id=c.session_id AND t.kind='turn' AND t.role='coordinator' AND t.ts<={segment}.started_at+2000
            AND {segment}.started_at<=(SELECT MAX(e.ts) FROM crew_events e WHERE e.session_id=c.session_id AND e.parent_id=t.id)) END)")
}

pub fn segment_id(agent: AgentKind, native_id: &str) -> String {
    format!("{}:{}", agent.as_str(), native_id)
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
    #[cfg(test)]
    pub(crate) fn existing(path: &Path) -> Result<Self> {
        Self::resolve(path, false)
    }

    fn resolve(path: &Path, create: bool) -> Result<Self> {
        use std::os::unix::fs::MetadataExt;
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
        Ok(Self { path, meta })
    }

    fn needs_schema(&self) -> Result<bool> {
        use rusqlite::OpenFlags;
        let sidecar = |suffix: &str| {
            let mut path = self.path.clone().into_os_string();
            path.push(suffix);
            std::path::PathBuf::from(path)
        };
        let wal = sidecar("-wal");
        if !wal.try_exists()? {
            // A plain read-only SQLite connection can create WAL sidecars even for a
            // checkpointed database. In immutable mode SQLite only reads the main file.
            return needs_schema(&self.connect_uri("immutable=1")?);
        }
        if sidecar("-shm").try_exists()? {
            let result = self.connect_uri("readonly_shm=1").and_then(|conn| needs_schema(&conn));
            match result {
                Err(ref err) if err.is::<rusqlite::Error>() => {}
                result => return result,
            }
        }
        // An orphaned WAL can contain the committed version and schema. Let SQLite
        // recover its index in a private snapshot so it cannot create a live -shm.
        let temp = tempfile::tempdir()?;
        let copy = temp.path().join("probe.db");
        std::fs::copy(&self.path, &copy)?;
        std::fs::copy(wal, temp.path().join("probe.db-wal"))?;
        needs_schema(&Connection::open_with_flags(copy, OpenFlags::SQLITE_OPEN_READ_ONLY)?)
    }

    fn connect_uri(&self, query: &str) -> Result<Connection> {
        use std::fmt::Write as _;
        use std::os::unix::ffi::OsStrExt;
        use rusqlite::OpenFlags;
        let mut uri = String::from("file:");
        for &b in self.path.as_os_str().as_bytes() {
            if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
                uri.push(char::from(b));
            } else {
                write!(uri, "%{b:02X}").expect("writing to a String");
            }
        }
        uri.push('?');
        uri.push_str(query);
        self.connect_at(Path::new(&uri), OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI)
    }

    fn set_private_permissions(&self) -> Result<()> {
        use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
        if self.meta.mode() & 0o7777 != 0o600 {
            let name = std::ffi::CString::new(self.path.as_os_str().as_bytes())?;
            if unsafe { libc::fchmodat(libc::AT_FDCWD, name.as_ptr(), 0o600, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
                return Err(std::io::Error::last_os_error()).with_context(|| format!("setting permissions on {}", self.path.display()));
            }
        }
        Ok(())
    }

    pub(crate) fn connect(&self, flags: rusqlite::OpenFlags) -> Result<Connection> {
        self.connect_at(&self.path, flags)
    }

    fn connect_at(&self, path: &Path, flags: rusqlite::OpenFlags) -> Result<Connection> {
        use std::os::unix::fs::MetadataExt;
        let conn = Connection::open_with_flags(path, flags | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW)
            .with_context(|| format!("opening {}", self.path.display()))?;
        let opened = std::fs::symlink_metadata(&self.path)?;
        ensure!((opened.dev(), opened.ino(), opened.nlink()) == (self.meta.dev(), self.meta.ino(), 1),
            "database changed while opening {}", self.path.display());
        Ok(conn)
    }
}

/// The version of a database, also an old one, and the ids of its sessions. SQLite gets a private copy only: it would
/// delete a WAL that it does not take for one of this database. A sidecar that is not there may be beside `moved`.
pub(crate) fn inspect(path: &Path, moved: Option<&Path>) -> Result<(i64, Vec<String>)> {
    let temp = tempfile::tempdir()?;
    let copy = temp.path().join("copy.db");
    for suffix in ["", "-journal", "-wal"] {
        let named = |path: &Path| {
            let mut name = path.as_os_str().to_owned();
            name.push(suffix);
            std::path::PathBuf::from(name)
        };
        for from in [Some(path), moved].into_iter().flatten().map(named) {
            if from.try_exists()? {
                std::fs::copy(&from, named(&copy)).with_context(|| format!("reading {}", from.display()))?;
                break;
            }
        }
    }
    let conn = Connection::open(&copy)?;
    let version = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let sessions = "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='sessions')";
    if !conn.query_row(sessions, [], |r| r.get::<_, bool>(0))? {
        return Ok((version, Vec::new()));
    }
    let ids = conn.prepare("SELECT id FROM sessions ORDER BY id")?.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    Ok((version, ids))
}

fn needs_schema(conn: &Connection) -> Result<bool> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version == SCHEMA_VERSION {
        return Ok(false);
    }
    if version > SCHEMA_VERSION {
        bail!("database version {version} is newer than supported version {SCHEMA_VERSION}");
    }
    if version == 0 && !conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table')", [], |r| r.get::<_, bool>(0),
    )? {
        return Ok(true);
    }
    bail!("old database version {version}. Your history stays where it is. Run \"frag reset\" to set it aside and start a new one.")
}

impl Store {
    /// For a look only: makes and changes nothing, and waits for nobody.
    pub fn open_to_read(path: &Path) -> Result<Self> {
        let db = DatabaseFile::resolve(path, false)?;
        // As in `DatabaseFile::needs_schema`: a plain read-only connection can leave a WAL behind.
        let mut wal = db.path.clone().into_os_string();
        wal.push("-wal");
        let conn = db.connect_uri(if Path::new(&wal).try_exists()? { "readonly_shm=1" } else { "immutable=1" })?;
        ensure!(!needs_schema(&conn)?, "the database is empty");
        conn.busy_timeout(std::time::Duration::from_millis(200))?;
        Ok(Store { conn })
    }

    pub fn open(path: &Path) -> Result<Self> {
        use rusqlite::OpenFlags;
        let db = DatabaseFile::resolve(path, true)?;
        let new = db.needs_schema()?;
        // No host may run while its schema is made or changed.
        let lock = if new {
            let data = db.path.parent().context("missing data directory")?;
            Some(crate::host::upgrade_lock(data, &crate::host::dir_of(data)?)?)
        } else {
            None
        };
        let conn = db.connect(OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        db.set_private_permissions()?;
        let store = Self::init(conn, new)?;
        if let Some(lock) = lock {
            lock.unlock()?;
        }
        Ok(store)
    }

    pub(crate) fn read_tx(&self) -> Result<Transaction<'_>> {
        Ok(Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?)
    }

    pub fn immediate_tx(&self) -> Result<Transaction<'_>> {
        Ok(Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?, true)
    }

    fn init(conn: Connection, new: bool) -> Result<Self> {
        let store = Store { conn };
        store.conn.busy_timeout(std::time::Duration::from_secs(10))?;
        store.conn.pragma_update(None, "foreign_keys", "ON")?;
        if new {
            let tx = store.immediate_tx()?;
            if needs_schema(&tx)? {
                tx.execute_batch(SCHEMA)?;
                store.set_index_since(now_ms())?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            }
            tx.commit()?;
        }
        store.conn.pragma_update(None, "journal_mode", "WAL")?;
        store.conn.pragma_update(None, "synchronous", "NORMAL")?;
        // Enter WAL read mode before returning so SQLite keeps the inode's shared lock.
        // Subsequent probes of the same inode then defer closing their descriptors.
        store.conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?;
        Ok(store)
    }

    pub fn index_since(&self) -> Result<i64> {
        let value: String = self.conn.query_row("SELECT value FROM meta WHERE key='index_since'", [], |r| r.get(0))?;
        value.parse().context("invalid index_since in frag database")
    }

    pub fn set_index_since(&self, ms: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta(key, value) VALUES ('index_since', ?1)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [ms.to_string()],
        )?;
        Ok(())
    }

    /// When the whole index was last brought up to date.
    pub fn indexed_at(&self) -> Result<Option<i64>> {
        let value: Option<String> = self.conn.query_row("SELECT value FROM meta WHERE key='indexed_at'", [], |r| r.get(0)).optional()?;
        Ok(value.and_then(|v| v.parse().ok()))
    }

    /// Written once a minute at most: other processes look again after each write.
    pub fn set_indexed(&self, now: i64) -> Result<()> {
        if self.indexed_at()?.is_none_or(|at| (now - at).abs() >= 60_000) {
            self.conn.execute(
                "INSERT INTO meta(key, value) VALUES ('indexed_at', ?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                [now.to_string()],
            )?;
        }
        Ok(())
    }

    /// Whether the TUI has offered `frag setup` already; it does so once.
    pub fn setup_offered(&self) -> Result<bool> {
        Ok(self.conn.query_row("SELECT EXISTS(SELECT 1 FROM meta WHERE key='setup_offered')", [], |r| r.get(0))?)
    }

    pub fn set_setup_offered(&self) -> Result<()> {
        self.conn.execute("INSERT OR IGNORE INTO meta(key, value) VALUES ('setup_offered', '1')", [])?;
        Ok(())
    }

    // ---------- ingest state ----------

    pub fn ingest_state(&self, path: &str) -> Result<Option<IngestState>> {
        Ok(self
            .conn
            .query_row(
                "SELECT path, inode, size, offset, mtime FROM ingest_state WHERE path=?1",
                [path],
                |r| {
                    Ok(IngestState {
                        path: r.get(0)?,
                        inode: r.get(1)?,
                        size: r.get(2)?,
                        offset: r.get(3)?,
                        mtime: r.get(4)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn put_ingest_state(&self, s: &IngestState) -> Result<()> {
        self.conn.execute(
            "INSERT INTO ingest_state (path, inode, size, offset, mtime) VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(path) DO UPDATE SET inode=excluded.inode, size=excluded.size,
             offset=excluded.offset, mtime=excluded.mtime",
            params![s.path, s.inode, s.size, s.offset, s.mtime],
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
               source = COALESCE(source, ?9)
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
        Self::session_segments_from(&self.conn, session_id)
    }

    fn session_segments_from(conn: &Connection, session_id: &str) -> Result<Vec<SegmentRow>> {
        let mut st = conn.prepare_cached(&format!("{SEGMENT_SELECT} WHERE session_id=?1 ORDER BY position, started_at"))?;
        let rows = st.query_map([session_id], segment_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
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
        self.write_items(segment_id, items, Stored::Stays)
    }

    /// SQLite conversations expose a snapshot. A rewind can replace or remove their tail.
    pub fn sync_chat_snapshot(&self, segment_id: &str, items: &[ParsedItem]) -> Result<usize> {
        self.write_items(segment_id, items, Stored::Follows)
    }

    /// A whole read of a file that is only appended to. What stands there otherwise now replaces the stored items from
    /// that place on. When only the end is gone, the stored items stay.
    pub fn sync_rewritten(&self, segment_id: &str, items: &[ParsedItem]) -> Result<usize> {
        self.write_items(segment_id, items, Stored::Replaced)
    }

    /// Whether one of these items is stored already.
    pub fn has_any_item(&self, segment_id: &str, items: &[ParsedItem]) -> Result<bool> {
        let mut st = self.conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM items WHERE segment_id=?1 AND source_ref=?2)")?;
        for item in items {
            if st.query_row([segment_id, &item.source_ref], |r| r.get(0))? { return Ok(true); }
        }
        Ok(false)
    }

    /// The place of the last stored item in its file.
    pub fn last_ref(&self, segment_id: &str) -> Result<Option<String>> {
        Ok(self.conn.query_row("SELECT source_ref FROM items WHERE segment_id=?1 ORDER BY ord DESC LIMIT 1", [segment_id], |r| r.get(0)).optional()?)
    }

    fn write_items(&self, segment_id: &str, items: &[ParsedItem], stored: Stored) -> Result<usize> {
        let tx = self.immediate_tx()?;
        if stored != Stored::Stays {
            let mut truncate = None;
            {
                let mut stmt = tx.prepare_cached("SELECT id, ord, source_ref, kind, text, ts, tool_input FROM items WHERE segment_id=?1 ORDER BY ord")?;
                let mut current = stmt.query([segment_id])?;
                let mut incoming = items.iter();
                while let Some(row) = current.next()? {
                    let item = incoming.next();
                    if item.is_none() && stored == Stored::Replaced { break; }
                    if !item.is_some_and(|item| {
                        row.get_ref(2).ok().and_then(|v| v.as_str().ok()) == Some(item.source_ref.as_str())
                            && row.get_ref(3).ok().and_then(|v| v.as_str().ok()) == Some(item.kind.as_str())
                            && row.get_ref(4).ok().and_then(|v| v.as_str_or_null().ok()).flatten() == item.text.as_deref()
                            && row.get::<_, Option<i64>>(5).ok() == Some(item.ts)
                            && row.get_ref(6).ok().and_then(|v| v.as_str_or_null().ok()).flatten() == item.tool.as_ref().map(|tool| tool.input.as_str())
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

    /// Attaches outputs to previously inserted tool calls of the segment. A call that was still open when the session went
    /// on in this one stands in an earlier segment.
    pub fn apply_outputs(&self, segment_id: &str, outputs: &[ToolOutput]) -> Result<()> {
        if outputs.is_empty() {
            return Ok(());
        }
        let tx = self.immediate_tx()?;
        let mut elsewhere = Vec::new();
        {
            let mut st = tx.prepare_cached(
                "UPDATE items SET tool_output=?3, tool_error=?4,
                   io_chars = length(COALESCE(tool_input,'')) + length(?3)
                 WHERE segment_id=?1 AND tool_call_id=?2 AND kind='tool'",
            )?;
            for o in outputs {
                if st.execute(params![segment_id, o.call_id, o.output, o.is_error])? == 0 { elsewhere.push(o); }
            }
        }
        if !elsewhere.is_empty() { self.answer_earlier(segment_id, elsewhere.into_iter())?; }
        tx.commit()?;
        Ok(())
    }

    /// Gives outputs to the calls without one in the native sessions that go on in this segment.
    fn answer_earlier<'a>(&self, segment: &str, outputs: impl Iterator<Item = &'a ToolOutput> + Clone) -> Result<()> {
        let Some((agent, native)) = segment.split_once(':') else { return Ok(()) };
        let mut native = native.to_string();
        let mut seen = HashSet::from([native.clone()]);
        loop {
            let old: Option<String> = self.conn.prepare_cached(
                "SELECT substr(key, length('continued:' || ?1 || ':') + 1) FROM meta WHERE value='joined' AND key LIKE 'continued:' || ?1 || ':%:' || ?2")?
                .query_row([agent, &native], |r| r.get(0)).optional()?;
            let Some(old) = old.and_then(|pair| Some(pair.split_once(':')?.0.to_string())).filter(|old| seen.insert(old.clone())) else { return Ok(()) };
            let id = format!("{agent}:{old}");
            let mut found = 0;
            for o in outputs.clone().filter(|o| !o.call_id.is_empty()) {
                found += self.conn.prepare_cached(
                    "UPDATE items SET tool_output=?3, tool_error=?4, io_chars=length(COALESCE(tool_input,'')) + length(?3)
                     WHERE segment_id=?1 AND tool_call_id=?2 AND kind='tool' AND tool_output IS NULL")?
                    .execute(params![id, o.call_id, o.output, o.is_error])?;
            }
            if found > 0 { Self::refresh_segment_stats_on(&self.conn, &id)?; }
            native = old;
        }
    }

    /// Items of a session in order, with session-global turn numbers: the turns of all its
    /// segments by the time they began (`layout`).
    /// `with_io` loads tool inputs and outputs (large); otherwise they are `None`.
    pub fn session_items(&self, session_id: &str, with_io: bool) -> Result<Vec<ItemRow>> {
        Self::session_items_from(&self.conn, session_id, with_io)
    }

    fn session_items_from(conn: &Connection, session_id: &str, with_io: bool) -> Result<Vec<ItemRow>> {
        let segments = Self::session_segments_from(conn, session_id)?;
        let io_cols = if with_io { "tool_input, tool_output" } else { "NULL, NULL" };
        let sql = format!(
            "SELECT id, segment_id, turn, kind, text, tool_name, marker, {io_cols}, tool_error, ts
             FROM items WHERE segment_id=?1 ORDER BY ord"
        );
        let mut st = conn.prepare_cached(&sql)?;
        let mut per_seg: Vec<Vec<ItemRow>> = Vec::new();
        for seg in &segments {
            let rows = st.query_map([&seg.id], |r| {
                Ok(ItemRow {
                    id: r.get(0)?,
                    segment_id: r.get(1)?,
                    agent: seg.agent,
                    author: seg.author.clone(),
                    // Segment-local here; made session-global below.
                    turn: r.get(2)?,
                    kind: ItemKind::parse(&r.get::<_, String>(3)?).unwrap_or(ItemKind::Injected),
                    text: r.get(4)?,
                    tool_name: r.get(5)?,
                    marker: r.get(6)?,
                    tool_input: r.get(7)?,
                    tool_output: r.get(8)?,
                    tool_error: r.get::<_, Option<i64>>(9)?.map(|v| v != 0),
                    ts: r.get(10)?,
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

    /// `session_items` without what a teammate wrote.
    pub fn own_items(&self, session_id: &str, with_io: bool) -> Result<Vec<ItemRow>> {
        Self::own_items_from(&self.conn, session_id, with_io)
    }

    pub(crate) fn own_items_from(conn: &Connection, session_id: &str, with_io: bool) -> Result<Vec<ItemRow>> {
        let mut items = Self::session_items_from(conn, session_id, with_io)?;
        // A shared session may upload only segments attached to it with sharing allowed.
        // Private sessions still expose their own dialog for local reads and explicit share previews.
        let excluded = conn.prepare_cached(
            "SELECT g.id FROM segments g JOIN sessions s ON s.id=g.session_id
             WHERE s.id=?1 AND s.share_mode!='private'
               AND NOT EXISTS (SELECT 1 FROM meta WHERE key='shared-segment:' || g.id AND value=s.id)"
        )?.query_map([session_id], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<HashSet<_>>>()?;
        items.retain(|i| i.author.is_none() && !excluded.contains(&i.segment_id));
        Ok(items)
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
        let known: bool = self.conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM crew_native_sessions WHERE agent=?1 AND native_id=?2)")?
            .query_row([agent.as_str(), native_id], |r| r.get(0))?;
        Ok(known || crate::crew::aside::native(&self.conn, agent, native_id)?)
    }


    /// Stores the side questions asked in the conversation `parent_native_id` of `agent`.
    /// Re-reading a question updates it; a known answer is never cleared.
    pub fn upsert_side_questions(&self, agent: AgentKind, parent_native_id: &str, source_mtime: Option<i64>, qas: &[SideQa]) -> Result<usize> {
        if qas.is_empty() {
            return Ok(0);
        }
        let seg = segment_id(agent, parent_native_id);
        let tx = self.immediate_tx()?;
        let mut written = 0;
        {
            let mut st = tx.prepare_cached(
                "INSERT INTO side_questions (id, segment_id, agent, asked_at, question, answer, source_mtime)
                 SELECT ?1,?2,?3,?4,?5,?6,?7
                 WHERE NOT EXISTS (SELECT 1 FROM purged_side_parents WHERE segment_id=?2)
                 ON CONFLICT(id) DO UPDATE SET segment_id=excluded.segment_id,
                   asked_at=COALESCE(excluded.asked_at, asked_at), question=excluded.question,
                   answer=COALESCE(excluded.answer, answer),
                   source_mtime=COALESCE(excluded.source_mtime, source_mtime)
                 WHERE source_mtime IS NULL OR excluded.source_mtime >= source_mtime",
            )?;
            for qa in qas {
                let id = format!("{}:{}", agent.as_str(), qa.key);
                written += st.execute(params![id, seg, agent.as_str(), qa.asked_at, qa.question, qa.answer, source_mtime])?;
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
            "SELECT g.session_id, snippet(side_fts, -1, '«', '»', '…', 16), q.asked_at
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
                    session_id: r.get(0)?,
                    turn: 0,
                    snippet: r.get(1)?,
                    asked_at: r.get(2)?,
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

    // ---------- sessions ----------

    pub fn create_session(&self, title: &str, cwd: &str, origin: &str) -> Result<String> {
        self.create_session_in(title, cwd, origin, "personal", "private")
    }

    pub fn create_session_in(&self, title: &str, cwd: &str, origin: &str, workspace: &str, share_mode: &str) -> Result<String> {
        let id = new_session_id();
        self.insert_session(&id, title, cwd, origin, workspace, share_mode)?;
        Ok(id)
    }

    /// `create_session_in` with an id that was chosen before.
    pub fn insert_session(&self, id: &str, title: &str, cwd: &str, origin: &str, workspace: &str, share_mode: &str) -> Result<()> {
        let ws = normalize_workspace_col(workspace);
        let sm = normalize_share_mode(share_mode)?;
        self.conn.execute(
            "INSERT INTO sessions (id, title, cwd, origin, created_at, updated_at, workspace, share_mode)
             VALUES (?1,?2,?3,?4,?5,?5,?6,?7)",
            params![id, title, cwd, origin, now_ms(), ws, sm],
        )?;
        Ok(())
    }

    pub fn set_session_workspace(&self, sid: &str, workspace: &str, share_mode: &str) -> Result<()> {
        let ws = normalize_workspace_col(workspace);
        let sm = normalize_share_mode(share_mode)?;
        let n = self.conn.execute(
            "UPDATE sessions SET workspace=?2, share_mode=?3, updated_at=?4, held_by=NULL WHERE id=?1",
            params![sid, ws, sm, now_ms()],
        )?;
        if n == 0 {
            bail!("session not found: {sid}");
        }
        Ok(())
    }

    pub fn session_held(&self, sid: &str) -> Result<Option<i64>> {
        Ok(self.conn.query_row("SELECT held_by FROM sessions WHERE id=?1", [sid], |r| r.get(0)).optional()?.flatten())
    }

    /// Keeps a session on this machine and forgets its copy on the server.
    pub fn set_session_private(&self, sid: &str) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE sessions SET share_mode='private', updated_at=?2, held_by=NULL WHERE id=?1",
            params![sid, now_ms()],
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

    pub fn view_counts_for_workspace(&self, workspace: Option<&str>) -> Result<[usize; 4]> {
        let mut counts = [0usize; 4];
        let mut st = self.conn.prepare(
            "SELECT status, hidden IS NOT NULL, COUNT(*) FROM sessions
             WHERE (?1 IS NULL OR workspace = ?1)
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

    /// True for a crew or one of its role sessions.
    pub fn is_crew_session(&self, sid: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM crews WHERE session_id=?1)",
            [sid], |r| r.get(0))?)
    }

    /// Claims a link for this native id and moves the segment in the same transaction. The segment
    /// moves once, and only when it is in no session yet or alone in its own new one: where the user
    /// put it since, it stays. Returns the link's session when the segment is in it.
    pub fn attach_agent_link(&self, agent: AgentKind, native_id: &str, marker: Option<&str>, segment: &str) -> Result<Option<String>> {
        let tx = self.immediate_tx()?;
        let matched: Option<(String, String, bool)> = tx.query_row(
            "SELECT link, session_id, applied FROM agent_links WHERE agent=?1
             AND (native_id=?2 OR (link=?3 AND native_id IS NULL))
             ORDER BY native_id IS NOT NULL DESC, created_at DESC, link LIMIT 1",
            params![agent.as_str(), native_id, marker], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).optional()?;
        let Some((link, session, applied)) = matched else { return Ok(None) };
        tx.execute("UPDATE agent_links SET native_id=?2, applied=1 WHERE link=?1", params![link, native_id])?;
        let (mut there, free): (bool, bool) = tx.query_row(
            "SELECT g.session_id IS ?2, g.session_id IS NULL OR EXISTS (
                SELECT 1 FROM sessions s WHERE s.id=g.session_id AND s.origin='external' AND s.named=0
                    AND NOT EXISTS (SELECT 1 FROM crews WHERE session_id=s.id)
                    AND (SELECT COUNT(*) FROM segments o WHERE o.session_id=s.id)=1)
             FROM segments g WHERE g.id=?1",
            params![segment, session], |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if !there && !applied && free {
            self.attach_segment(segment, &session)?;
            there = true;
        }
        tx.commit()?;
        Ok(there.then_some(session))
    }

    /// Moves a segment to the end of a session. An external session left empty is deleted, so the last
    /// segment of a crew stays: all the crew did would go with its session.
    pub fn attach_segment(&self, segment_id: &str, session_id: &str) -> Result<()> {
        let tx = self.conn.is_autocommit().then(|| self.immediate_tx()).transpose()?;
        let prev: Option<String> = self
            .conn
            .query_row("SELECT session_id FROM segments WHERE id=?1", [segment_id], |r| r.get(0))
            .optional()?
            .flatten();
        let shared: bool = self.conn.query_row(
            "SELECT share_mode!='private' FROM sessions WHERE id=?1", [session_id], |r| r.get(0))?;
        if let Some(from) = prev.as_deref().filter(|from| *from != session_id) {
            let unsafe_move: bool = self.conn.query_row(
                "SELECT dst.held_by IS NOT NULL OR (dst.share_mode!='private' AND
                    (src.share_mode='private' OR src.workspace!=dst.workspace OR EXISTS (
                        SELECT server,actor FROM outbox WHERE key=dst.id AND want='shared'
                        EXCEPT SELECT server,actor FROM outbox WHERE key=src.id AND want='shared')))
                 FROM sessions src, sessions dst WHERE src.id=?1 AND dst.id=?2",
                [from, session_id], |r| r.get(0))?;
            ensure!(!unsafe_move, "this move could share a private transcript. Make the destination private first");
        }
        let last_of_crew: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM crews WHERE session_id=?1 AND session_id!=?2)
                AND (SELECT COUNT(*) FROM segments WHERE session_id=?1)=1",
            [prev.as_deref(), Some(session_id)], |r| r.get(0))?;
        if last_of_crew {
            if crate::crew::db::is_solo(&self.conn, prev.as_deref().unwrap_or_default())? {
                bail!("this is the only part of a Solo session; it stays there, else what Solo did would be lost");
            }
            bail!("this is the only part of a crew's session; it stays there, else the crew would be lost");
        }
        let pos: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(position), -1) + 1 FROM segments WHERE session_id=?1",
            [session_id],
            |r| r.get(0),
        )?;
        self.conn.execute(
            "UPDATE segments SET session_id=?2, position=?3 WHERE id=?1",
            params![segment_id, session_id, pos],
        )?;
        if shared {
            self.conn.execute("INSERT OR REPLACE INTO meta(key,value) VALUES ('shared-segment:' || ?1,?2)", [segment_id, session_id])?;
        } else {
            self.conn.execute("DELETE FROM meta WHERE key='shared-segment:' || ?1", [segment_id])?;
        }
        self.touch_session(session_id)?;
        if let Some(prev) = prev.filter(|p| p != session_id) {
            self.conn.execute(
                "DELETE FROM sessions WHERE id=?1 AND origin='external'
                   AND NOT EXISTS (SELECT 1 FROM segments WHERE session_id=?1)
                   AND NOT EXISTS (SELECT 1 FROM crews WHERE session_id=?1)",
                [prev],
            )?;
        }
        if let Some(tx) = tx { tx.commit()?; }
        Ok(())
    }

    /// Gives an unassigned segment its own external session. Returns the session id.
    /// Remembers that the native session `old` goes on in `new`. Joining them happens once.
    pub fn note_continued(&self, agent: AgentKind, old: &str, new: &str) -> Result<()> {
        if old != new {
            self.conn.execute("INSERT OR IGNORE INTO meta(key, value) VALUES(?1, 'open')", [format!("continued:{}:{old}:{new}", agent.as_str())])?;
        }
        Ok(())
    }

    /// Remembers that the native session `new` has its history from `old`, until it is known who may read it.
    pub fn note_derived(&self, agent: AgentKind, old: &str, new: &str) -> Result<()> {
        if old != new {
            self.conn.execute("INSERT OR IGNORE INTO meta(key, value) VALUES(?1, '')", [format!("derived:{}:{old}:{new}", agent.as_str())])?;
        }
        Ok(())
    }

    /// The native sessions this one continues: by the word of its agent, and those whose lines it begins with. An id
    /// may be of a session frag does not know.
    pub fn origins(&self, agent: AgentKind, native: &str) -> Result<Vec<String>> {
        let name = agent.as_str();
        let mut origins: Vec<String> = Vec::new();
        for word in ["continued", "derived"] {
            let prefix = format!("{word}:{name}:");
            let mut st = self.conn.prepare_cached("SELECT substr(key, length(?1) + 1) FROM meta WHERE key LIKE ?1 || '%:' || ?2")?;
            for pair in st.query_map([&prefix, native], |r| r.get::<_, String>(0))? {
                origins.extend(pair?.split_once(':').map(|(old, _)| old.to_string()));
            }
        }
        // Only Claude's records have ids of their own. One whose readers are known counts as the origin, else
        // the older of the two.
        if agent == AgentKind::Claude {
            let mut st = self.conn.prepare_cached(
                "SELECT g.native_id FROM segments me JOIN segments g ON g.agent=me.agent AND g.id<>me.id
                 LEFT JOIN sessions s ON s.id=g.session_id
                 WHERE me.id=?1 AND g.author IS NULL
                   AND (s.held_by IS NULL OR (COALESCE(g.started_at,0), COALESCE(g.last_activity_at,0), g.id) < (COALESCE(me.started_at,0), COALESCE(me.last_activity_at,0), me.id))
                   AND EXISTS (SELECT 1 FROM (SELECT source_ref FROM items WHERE segment_id=me.id AND source_ref NOT LIKE '#%' ORDER BY ord LIMIT 20) mine
                       JOIN items i ON i.segment_id=g.id AND i.source_ref=mine.source_ref)")?;
            for old in st.query_map([segment_id(agent, native)], |r| r.get(0))? { origins.push(old?); }
        }
        origins.sort();
        origins.dedup();
        Ok(origins)
    }

    /// Joins the sessions of `note_continued`, the newer native session behind the older. One of the two has to be
    /// free: only a segment, with nothing of frag or the user attached. Else both stay, until one is.
    pub fn join_continued(&self) -> Result<usize> {
        let pending: Vec<String> = self.conn.prepare("SELECT key FROM meta WHERE value='open' AND key LIKE 'continued:%'")?
            .query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        let mut joined = 0;
        for key in pending {
            let [_, agent, old, new] = key.split(':').collect::<Vec<_>>()[..] else { continue };
            let Some(agent) = AgentKind::parse(agent) else { continue };
            joined += usize::from(self.join_pair(&key, &segment_id(agent, old), &segment_id(agent, new))?);
        }
        Ok(joined)
    }

    fn join_pair(&self, key: &str, old: &str, new: &str) -> Result<bool> {
        let tx = self.immediate_tx()?;
        // Nothing gets shared by this, and nothing the user put away comes back.
        let session = |segment: &str| tx.query_row(
            "SELECT s.id, s.origin='external' AND s.named=0 AND (SELECT COUNT(*) FROM segments o WHERE o.session_id=s.id)=1
                AND NOT EXISTS (SELECT 1 FROM starts WHERE session_id=s.id) AND NOT EXISTS (SELECT 1 FROM crews WHERE session_id=s.id)
                AND NOT EXISTS (SELECT 1 FROM agent_links WHERE session_id=s.id) AND NOT EXISTS (SELECT 1 FROM memory_capture WHERE session_id=s.id)
                AND NOT EXISTS (SELECT 1 FROM outbox WHERE key=s.id), s.workspace
             FROM segments g JOIN sessions s ON s.id=g.session_id
             WHERE g.id=?1 AND g.author IS NULL AND s.status='active' AND s.share_mode='private' AND s.held_by IS NULL",
            [segment], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?, r.get::<_, String>(2)?)),
        ).optional();
        let (Some((first, first_free, of_first)), Some((second, second_free, of_second))) = (session(old)?, session(new)?) else { return Ok(false) };
        if of_first != of_second { return Ok(false); }
        let (keep, gone) = match (first_free, second_free) {
            (_, true) => (&first, &second),
            (true, false) => (&second, &first),
            (false, false) if first == second => (&first, &second),
            (false, false) => return Ok(false),
        };
        if keep != gone {
            if keep == &first {
                tx.execute("UPDATE segments SET session_id=?1, position=(SELECT MAX(position)+1 FROM segments WHERE session_id=?1) WHERE id=?2", [keep, new])?;
            } else {
                let at: i64 = tx.query_row("SELECT position FROM segments WHERE id=?1", [new], |r| r.get(0))?;
                tx.execute("UPDATE segments SET position=position+1 WHERE session_id=?1 AND position>=?2", params![keep, at])?;
                tx.execute("UPDATE segments SET session_id=?1, position=?2 WHERE id=?3", params![keep, at, old])?;
            }
            tx.execute(
                "UPDATE sessions AS s SET created_at=MIN(s.created_at, o.created_at), updated_at=MAX(s.updated_at, o.updated_at), keep=MAX(s.keep, o.keep)
                 FROM sessions o WHERE s.id=?1 AND o.id=?2", [keep, gone])?;
            tx.execute("DELETE FROM sessions WHERE id=?1", [gone])?;
            // Somebody may just have asked for it.
            tx.execute("INSERT OR REPLACE INTO meta(key, value) VALUES('merged:' || ?1, ?2)", [gone, keep])?;
        }
        tx.execute("UPDATE meta SET value='joined' WHERE key=?1", [key])?;
        // The new file begins with a copy of the end of the old one.
        let copied: Option<i64> = tx.query_row(&format!("SELECT MAX(turn) FROM items WHERE segment_id=?1 AND source_ref IN ({EARLIER_REFS})"), [new], |r| r.get(0))?;
        if let Some(turn) = copied {
            let outputs = tx.prepare(&format!(
                "SELECT tool_call_id, tool_output, COALESCE(tool_error, 0) FROM items
                 WHERE segment_id=?1 AND kind='tool' AND tool_output IS NOT NULL AND source_ref IN ({EARLIER_REFS})"))?
                .query_map([new], |r| Ok(ToolOutput { call_id: r.get(0)?, output: r.get(1)?, is_error: r.get(2)? }))?.collect::<rusqlite::Result<Vec<_>>>()?;
            self.answer_earlier(new, outputs.iter())?;
            tx.execute(&format!("DELETE FROM items WHERE segment_id=?1 AND source_ref IN ({EARLIER_REFS})"), [new])?;
            tx.execute("UPDATE items SET turn=MAX(turn-?2, 0) WHERE segment_id=?1", params![new, turn])?;
            Self::refresh_segment_stats_on(&tx, new)?;
        }
        tx.commit()?;
        self.sync_session_title(keep)?;
        self.refresh_hidden(keep)?;
        Ok(true)
    }

    /// What a joined continuation has only as a copy, for reading its file from the start again.
    pub fn copied_refs(&self, agent: AgentKind, native_id: &str) -> Result<HashSet<String>> {
        let joined: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM meta WHERE value='joined' AND key LIKE 'continued:' || ?1 || ':%:' || ?2)",
            [agent.as_str(), native_id], |r| r.get(0))?;
        if !joined {
            return Ok(HashSet::new());
        }
        Ok(self.conn.prepare(EARLIER_REFS)?.query_map([segment_id(agent, native_id)], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }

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

    /// Native segments in a session that never got a title (`(segment, session)`).
    pub fn untitled_segments(&self) -> Result<Vec<(String, String)>> {
        let mut st = self.conn.prepare(
            "SELECT g.id, g.session_id FROM segments g
             WHERE g.session_id IS NOT NULL AND (g.title IS NULL OR trim(g.title) = '')
               AND EXISTS (SELECT 1 FROM items i WHERE i.segment_id = g.id AND i.kind = 'user')",
        )?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Marks a session title as given by the user in frag: segments no longer change it.
    pub fn is_named(&self, session_id: &str) -> Result<bool> {
        Ok(self.conn.query_row("SELECT named FROM sessions WHERE id=?1", [session_id], |row| row.get(0))?)
    }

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
             WHERE id=?1",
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
                        s.origin='external' AND s.keep=0 AND (s.hidden IS NULL OR s.hidden='copy'),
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
        self.conn.execute("UPDATE sessions SET keep=1, hidden=NULL WHERE id=?1", [session_id])?;
        Ok(())
    }

    pub fn touch_session(&self, session_id: &str) -> Result<()> {
        self.conn.execute("UPDATE sessions SET updated_at=?2 WHERE id=?1", params![session_id, now_ms()])?;
        Ok(())
    }


    /// `active` | `archived` | `trashed`
    pub fn set_status(&self, session_id: &str, status: &str) -> Result<()> {
        let trashed_at = (status == "trashed").then(now_ms);
        self.conn.execute(
            // A trashed session stays private: a start found later does not share it.
            "UPDATE sessions SET status=?2, trashed_at=?3, updated_at=?4,
                 held_by=CASE WHEN ?2='trashed' THEN NULL ELSE held_by END WHERE id=?1",
            params![session_id, status, trashed_at, now_ms()],
        )?;
        Ok(())
    }

    /// Deletes a session and all its segments and items from the store (not native files).
    pub fn purge_session(&self, session_id: &str) -> Result<()> {
        let tx = self.immediate_tx()?;
        self.purge_rows(session_id)?;
        tx.commit()?;
        Ok(())
    }

    /// [`Self::purge_session`] inside a transaction of the caller.
    pub(crate) fn purge_rows(&self, session_id: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM ingest_state WHERE path IN (SELECT transcript_path FROM segments WHERE session_id=?1)",
            [session_id],
        )?;
        self.conn.execute("DELETE FROM meta WHERE key GLOB 'shared-segment:*' AND value=?1", [session_id])?;
        self.conn.execute("DELETE FROM segments WHERE session_id=?1", [session_id])?;
        self.conn.execute("DELETE FROM sessions WHERE id=?1", [session_id])?;
        Ok(())
    }

    /// True for a segment that was once removed from the store (trash purge).
    pub fn was_purged(&self, segment_id: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM purged_side_parents WHERE segment_id=?1)",
            [segment_id], |r| r.get(0))?)
    }

    /// Resolves a full id or a unique prefix.
    pub fn resolve_session(&self, id_or_prefix: &str) -> Result<String> {
        let mut st = self.conn.prepare_cached("SELECT id FROM sessions WHERE id LIKE ?1 || '%' LIMIT 2")?;
        let ids: Vec<String> = st
            .query_map([id_or_prefix], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        match ids.len() {
            0 if let Some(id) = self.merged_into(id_or_prefix)? => Ok(id),
            0 => bail!("no session matches '{id_or_prefix}'"),
            1 => Ok(ids.into_iter().next().unwrap()),
            _ => bail!("'{id_or_prefix}' is ambiguous; use more characters"),
        }
    }

    /// The session that took over the one with this id or beginning of an id, which was the same conversation (`join_continued`).
    fn merged_into(&self, gone: &str) -> Result<Option<String>> {
        let mut found = self.conn.prepare(
            "WITH RECURSIVE next(id) AS (SELECT value FROM meta WHERE key LIKE 'merged:' || ?1 || '%'
                 UNION SELECT value FROM meta JOIN next ON key='merged:' || next.id)
             SELECT id FROM sessions WHERE id IN next LIMIT 2")?
            .query_map([gone], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>()?;
        ensure!(found.len() < 2, "'{gone}' is ambiguous; use more characters");
        Ok(found.pop())
    }

    pub fn session(&self, id: &str) -> Result<SessionRow> {
        let mut rows = self.query_sessions("WHERE s.id = ?1", &[&id], None)?;
        rows.pop().context("session not found")
    }

    /// The agents that have an own session in every session, the one used last first. What a crew made is the crew's.
    pub fn agents_by_use(&self) -> Result<HashMap<String, Vec<AgentKind>>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT session_id, agent FROM segments g WHERE session_id IS NOT NULL AND NOT {} GROUP BY session_id, agent
             ORDER BY MAX(COALESCE(last_activity_at, started_at, 0)) DESC, MAX(position) DESC", made_by_crew("g")))?;
        let mut out: HashMap<String, Vec<AgentKind>> = HashMap::new();
        for row in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (session, agent) = row?;
            out.entry(session).or_default().extend(AgentKind::parse(&agent));
        }
        Ok(out)
    }

    /// The agent used last, in any session.
    pub fn last_agent(&self) -> Result<Option<AgentKind>> {
        let agent: Option<String> = self.conn.query_row(
            "SELECT agent FROM segments WHERE author IS NULL ORDER BY COALESCE(last_activity_at, started_at, 0) DESC LIMIT 1", [], |r| r.get(0),
        ).optional()?;
        Ok(agent.as_deref().and_then(AgentKind::parse))
    }

    pub fn list_sessions(&self, f: &SessionFilter) -> Result<Vec<SessionRow>> {
        let (where_, params) = filter_sql(f);
        let args: Vec<&dyn rusqlite::ToSql> = params.iter().map(|p| p as &dyn rusqlite::ToSql).collect();
        self.query_sessions(&where_, &args, f.limit)
    }

    /// Folders (`SESSION_CWD`) of active or archived sessions that are private or personal and
    /// had activity at or after `since`, together with recent or still-open private starts.
    pub fn private_or_personal_cwds_since(&self, since: i64) -> Result<Vec<String>> {
        let sql = format!(
            "SELECT DISTINCT {SESSION_CWD}
             FROM sessions s
             WHERE s.status IN ('active', 'archived')
               AND (s.share_mode = 'private' OR s.workspace = 'personal'
                    OR NOT EXISTS (SELECT 1 FROM shared_here h WHERE h.workspace=s.workspace AND h.key=s.id))
               AND COALESCE((SELECT MAX(last_activity_at) FROM segments WHERE session_id=s.id), s.updated_at) >= ?1
             UNION SELECT cwd FROM private_starts WHERE started_at >= ?1 OR ended_at >= ?1 OR ended_at IS NULL"
        );
        let mut st = self.conn.prepare(&sql)?;
        let rows = st.query_map([since], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Folders with a private start that is recent or still open.
    pub fn private_start_cwds_since(&self, since: i64) -> Result<Vec<String>> {
        let mut st = self.conn.prepare("SELECT DISTINCT cwd FROM private_starts WHERE started_at >= ?1 OR ended_at >= ?1 OR ended_at IS NULL")?;
        Ok(st.query_map([since], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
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
        let sql = format!(
            "SELECT s.id, s.title, {SESSION_CWD}, s.origin, s.status, s.created_at, s.updated_at,
                    (SELECT group_concat(agent, ',') FROM (SELECT agent FROM segments WHERE session_id=s.id ORDER BY position)),
                    (SELECT MAX(last_activity_at) FROM segments WHERE session_id=s.id),
                    (SELECT COALESCE(SUM(dialog_chars),0) FROM segments WHERE session_id=s.id),
                    (SELECT COALESCE(SUM(marker_chars),0) FROM segments WHERE session_id=s.id),
                    (SELECT COALESCE(SUM(io_chars),0) FROM segments WHERE session_id=s.id),
                    (SELECT COALESCE(SUM(turns),0) FROM segments WHERE session_id=s.id),
                    s.hidden,
                    s.workspace,
                    s.share_mode,
                    h.key IS NOT NULL,
                    h.snapshot,
                    s.sync_status,
                    s.redact_on_push,
                    s.held_by
             FROM sessions s LEFT JOIN shared_here h ON h.workspace=s.workspace AND h.key=s.id {where_}
             ORDER BY COALESCE((SELECT MAX(last_activity_at) FROM segments WHERE session_id=s.id), s.updated_at) DESC{limit}",
        );
        let mut st = self.conn.prepare(&sql)?;
        let rows = st.query_map(args, |r| {
            let mut chain: Vec<AgentKind> = r.get::<_, Option<String>>(7)?.unwrap_or_default().split(',').filter_map(AgentKind::parse).collect();
            chain.dedup();
            Ok(SessionRow {
                id: r.get(0)?,
                title: r.get(1)?,
                cwd: r.get(2)?,
                origin: r.get(3)?,
                status: r.get(4)?,
                created_at: r.get(5)?,
                updated_at: r.get(6)?,
                chain,
                last_activity_at: r.get(8)?,
                dialog_chars: r.get(9)?,
                marker_chars: r.get(10)?,
                io_chars: r.get(11)?,
                turns: r.get(12)?,
                hidden: r.get(13)?,
                workspace: r.get(14)?,
                share_mode: r.get(15)?,
                shared_here: r.get(16)?,
                remote_snap_id: r.get(17)?,
                sync_status: r.get(18)?,
                redact_on_push: r.get::<_, i64>(19)? != 0,
                held: r.get(20)?,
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
    #[cfg(test)]
    pub fn search_for_agent(&self, query: &str, session: Option<&str>, limit: usize, include_hidden: bool) -> Result<Vec<SearchHit>> {
        self.search_for_agent_in_workspace(query, session, None, limit, include_hidden)
    }

    pub fn search_for_agent_in_workspace(&self, query: &str, session: Option<&str>, workspace: Option<&str>, limit: usize, include_hidden: bool) -> Result<Vec<SearchHit>> {
        self.search_by(query, session, workspace, limit, include_hidden, "rank", Within::ForAgent)
    }

    /// The newest `limit` matches.
    #[cfg(test)]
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
                    snippet(items_fts, -1, '«', '»', '…', 16), g.agent, i.tool_name, i.ts, g.author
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
                author: r.get(10)?,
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
        other => bail!("invalid share_mode '{other}' (expected 'private' or 'ro')"),
    }
}

const SEGMENT_SELECT: &str = "SELECT id, session_id, position, agent, transcript_path, cwd, title, model, effort, git_branch, started_at, last_activity_at,
    turns, author FROM segments";

fn segment_from_row(r: &rusqlite::Row) -> rusqlite::Result<SegmentRow> {
    Ok(SegmentRow {
        id: r.get(0)?,
        session_id: r.get(1)?,
        position: r.get(2)?,
        agent: AgentKind::parse(&r.get::<_, String>(3)?).unwrap_or(AgentKind::Claude),
        transcript_path: r.get(4)?,
        cwd: r.get(5)?,
        title: r.get(6)?,
        model: r.get(7)?,
        effort: r.get(8)?,
        git_branch: r.get(9)?,
        started_at: r.get(10)?,
        last_activity_at: r.get(11)?,
        turns: r.get(12)?,
        author: r.get(13)?,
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
             WHERE g.agent = ?1 AND g.author IS NULL AND COALESCE(s.status, 'active') != 'trashed'",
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

    pub fn upsert_shared_session_cache(&self, row: &SharedSessionCacheRow) -> Result<()> {
        self.conn.execute(
            "INSERT INTO shared_sessions_cache (
               id, workspace, title, summary, topics_json, shared_by, agent,
               version, turns_json, tools_included, updated_at
             ) SELECT ?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11
             WHERE NOT EXISTS (
                 SELECT 1 FROM outbox JOIN team_accounts USING(workspace,server)
                 WHERE workspace=?2 AND want='removed' AND json_extract(sent_json,'$.snapshot')=?1
             )
             ON CONFLICT(id) DO UPDATE SET
               workspace = excluded.workspace,
               title = excluded.title,
               summary = excluded.summary,
               topics_json = excluded.topics_json,
               shared_by = excluded.shared_by,
               agent = excluded.agent,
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
                row.agent,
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

    #[cfg(test)]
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

    pub fn list_memory_topics(&self, page_path: &str) -> Result<Vec<String>> {
        let mut st = self
            .conn
            .prepare("SELECT topic FROM memory_topics WHERE page_path = ?1 ORDER BY topic")?;
        let rows = st.query_map([page_path], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

const SHARED_SESSION_SELECT: &str = "SELECT id, workspace, title, summary, topics_json, shared_by,
    agent, version, turns_json, tools_included, updated_at
    FROM shared_sessions_cache";

fn shared_session_from_row(r: &rusqlite::Row) -> rusqlite::Result<SharedSessionCacheRow> {
    Ok(SharedSessionCacheRow {
        id: r.get(0)?,
        workspace: r.get(1)?,
        title: r.get(2)?,
        summary: r.get(3)?,
        topics_json: r.get(4)?,
        shared_by: r.get(5)?,
        agent: r.get(6)?,
        version: r.get(7)?,
        turns_json: r.get(8)?,
        tools_included: r.get::<_, i64>(9)? != 0,
        updated_at: r.get(10)?,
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
    fn a_joined_session_is_found_by_the_beginning_of_its_old_id() {
        let st = Store::open_in_memory().unwrap();
        let sid = st.create_session("kept", "/w", "frag").unwrap();
        let merged = |gone: &str, keep: &str| st.conn.execute("INSERT INTO meta(key, value) VALUES('merged:' || ?1, ?2)", [gone, keep]).unwrap();
        merged("zz01aaaa0000", "zz02bbbb0000");
        merged("zz02bbbb0000", &sid);
        for id in ["zz01aaaa0000", "zz01aaaa", "zz02", "zz"] { assert_eq!(st.resolve_session(id).unwrap(), sid, "{id}"); }
        // Two that went to different sessions, one that leads nowhere, and a circle.
        merged("zz03cccc0000", &st.create_session("another", "/w", "frag").unwrap());
        merged("zy01aaaa0000", "zy02bbbb0000");
        merged("zy02bbbb0000", "zy01aaaa0000");
        for id in ["zz", "zy01", "zx"] { assert!(st.resolve_session(id).is_err(), "{id}"); }
    }

    #[test]
    fn old_database_is_refused_untouched() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        for version in 0..=9 {
            for wal in [false, true] {
                let dir = tempfile::tempdir()?;
                let path = dir.path().join("frag.db");
                let conn = Connection::open(&path)?;
                if wal {
                    conn.pragma_update(None, "journal_mode", "WAL")?;
                }
                conn.execute_batch("CREATE TABLE old_history (text TEXT); INSERT INTO old_history VALUES ('keep me');")?;
                conn.pragma_update(None, "user_version", version)?;
                drop(conn);
                let before = std::fs::read(&path)?;
                let mode = std::fs::metadata(&path)?.permissions().mode();
                let err = Store::open(&path).err().expect("old database must be refused");
                assert!(err.to_string().contains("frag reset"), "{err:#}");
                assert_eq!(std::fs::read(&path)?, before);
                assert_eq!(std::fs::metadata(&path)?.permissions().mode(), mode);
                assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
            }
        }
        Ok(())
    }

    #[test]
    fn old_version_in_an_orphaned_wal_is_refused_untouched() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("source.db");
        let conn = Connection::open(&source)?;
        conn.execute_batch("CREATE TABLE old_history (text TEXT); PRAGMA journal_mode=WAL; PRAGMA user_version=9;")?;
        let target = dir.path().join("orphan.db");
        let wal = dir.path().join("orphan.db-wal");
        std::fs::copy(source, &target)?;
        std::fs::copy(dir.path().join("source.db-wal"), &wal)?;
        let before = std::fs::read(&target)?;
        let before_wal = std::fs::read(&wal)?;
        let err = Store::open(&target).err().expect("orphaned old WAL must be refused");
        assert!(err.to_string().contains("version 9"), "{err:#}");
        assert_eq!(std::fs::read(target)?, before);
        assert_eq!(std::fs::read(wal)?, before_wal);
        assert!(!dir.path().join("orphan.db-shm").exists());
        assert!(!dir.path().join("orphan.db-journal").exists());
        Ok(())
    }

    #[test]
    fn new_database_has_every_table() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("frag.db");
        drop(Connection::open(&path)?);
        let store = Store::open(&path)?;
        let version: i64 = store.conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        assert_eq!(version, 10);
        for name in [
            "meta", "sessions", "segments", "items", "ingest_state", "items_fts",
            "agent_links", "starts", "private_starts", "outbox", "team_accounts", "crews", "crew_roles", "crew_jobs", "crew_events",
            "crew_inbox", "crew_native_sessions", "memory_pages", "memory_file_hashes",
            "memory_tags", "memory_projects", "memory_links", "memory_access_log",
            "memory_capture", "memory_fts", "memory_topics", "shared_sessions_cache",
            "side_questions", "purged_side_parents", "side_fts",
        ] {
            let present: bool = store.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name=?1 AND type='table')",
                [name], |r| r.get(0),
            )?;
            assert!(present, "missing {name}");
        }
        for name in ["summaries", "launches", "crew_tasks"] {
            let present: bool = store.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name=?1)",
                [name], |r| r.get(0),
            )?;
            assert!(!present, "obsolete table {name}");
        }
        drop(store);
        Store::open(&path)?;
        Ok(())
    }

    #[test]
    fn a_newer_database_is_refused() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("frag.db");
        let conn = Connection::open(&path)?;
        conn.pragma_update(None, "user_version", 42)?;
        drop(conn);
        let before = std::fs::read(&path)?;
        let err = Store::open(&path).err().expect("newer database must be refused");
        assert!(err.to_string().contains("42"), "{err:#}");
        assert_eq!(std::fs::read(&path)?, before);
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn a_running_host_blocks_a_schema_change() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("frag.db");
        let guard = crate::host::upgrade_guard(dir.path())?;
        assert!(Store::open(&path).is_err());
        guard.unlock()?;
        drop(Store::open(&path)?);
        let _guard = crate::host::upgrade_guard(dir.path())?;
        Store::open(&path)?; // nothing to change
        Ok(())
    }

    #[test]
    fn ordinary_sessions_work_without_a_crew() -> Result<()> {
        let st = Store::open_in_memory()?;
        let dir = tempfile::tempdir()?;
        let paths = crate::config::Paths::with_home(dir.path());
        let meta = SegmentMeta { title: Some("Session".into()), ..Default::default() };
        let seg = st.upsert_segment(&SegmentUpsert {
            agent: AgentKind::Claude, native_id: "ordinary", transcript_path: "/fixture", cwd: "/work", meta: &meta,
        })?;
        st.insert_items(&seg, &[item("1", ItemKind::User, "pelican fixture", true)])?;
        st.refresh_segment_stats(&seg)?;
        let chat = st.ensure_session_for_segment(&seg)?;
        let listed = st.list_sessions(&SessionFilter { visibility: Visibility::Any, ..Default::default() })?;
        assert_eq!(listed[0].id, chat);
        assert_eq!(st.view_counts_for_workspace(Some("personal"))?, [1, 0, 0, 0]);
        let hits = st.search("pelican", None, 10, true)?;
        assert_eq!(hits[0].session_id, chat);
        let shown = st.resolve_session(&chat)?;
        assert_eq!(st.session_items(&shown, false)?[0].text.as_deref(), Some("pelican fixture"));
        st.set_status(&shown, "archived")?;
        assert_eq!(st.session(&shown)?.status, "archived");
        paths.ensure()?;
        std::fs::create_dir_all(&paths.config_dir)?;
        std::fs::write(paths.config_dir.join("config.toml"), "[crew]\napprovals = 'obsolete'\n")?;
        let cfg = crate::config::Config::load(&paths)?;
        let instructions = crate::settings::entries(&paths, &cfg, crate::settings::Tab::Instructions);
        assert_eq!(instructions[0].name, "AGENTS.md");
        assert!(!crate::settings::Tab::ALL.iter().any(|tab| tab.title() == "Roles"));
        Ok(())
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
    fn private_segment_cannot_enter_shared_dialog() -> Result<()> {
        let st = Store::open_in_memory()?;
        let seg = st.upsert_segment(&SegmentUpsert {
            agent: AgentKind::Claude, native_id: "a", transcript_path: "/a", cwd: "/w", meta: &SegmentMeta::default(),
        })?;
        st.insert_items(&seg, &[item("1", ItemKind::User, "private text", true)])?;
        let from = st.ensure_session_for_segment(&seg)?;
        st.set_session_workspace(&from, "eng", "private")?;
        let shared = st.create_session_in("shared", "/w", "frag", "eng", "ro")?;
        crate::sync::test_share(&st, &shared, "eng");
        assert!(st.attach_segment(&seg, &shared).is_err());
        assert_eq!(st.segment(&seg)?.unwrap().session_id, Some(from));
        // Even a misplaced segment without a share must not reach the upload.
        st.conn.execute("UPDATE segments SET session_id=?1 WHERE id=?2", [&shared, &seg])?;
        assert!(crate::workspace::build_session_turns_from_store(&st, &shared)?.2.is_empty());
        Ok(())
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

    #[test]
    fn a_crew_never_goes_with_its_last_segment() {
        let st = Store::open_in_memory().unwrap();
        let meta = SegmentMeta::default();
        let put = |native: &str| st.upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: native, transcript_path: native, cwd: "/w", meta: &meta }).unwrap();
        let (a, b) = (put("a"), put("b"));
        let (crew, other) = (st.ensure_session_for_segment(&a).unwrap(), st.create_session("other", "/w", "frag").unwrap());
        st.conn.execute("INSERT INTO crews(session_id, name, def_json, mode, status, flow_json, recorder_json, created_at, updated_at)
            VALUES(?1, 'default', '{}', 'ask', 'idle', '{}', '{}', 0, 0)", [&crew]).unwrap();
        assert!(st.attach_segment(&a, &other).unwrap_err().to_string().contains("only part of a crew"));
        // A link that is claimed later takes it neither.
        st.conn.execute("INSERT INTO agent_links(link, session_id, agent, native_id, created_at) VALUES('l1', ?1, 'claude', 'a', 0)", [&other]).unwrap();
        assert_eq!(st.attach_agent_link(AgentKind::Claude, "a", None, &a).unwrap(), None);
        assert_eq!(st.segment(&a).unwrap().unwrap().session_id.as_deref(), Some(crew.as_str()));
        st.attach_segment(&a, &crew).unwrap();
        // With another segment in the crew the first may go.
        st.attach_segment(&b, &crew).unwrap();
        st.attach_segment(&a, &other).unwrap();
        assert!(st.is_crew_session(&crew).unwrap() && st.attach_segment(&b, &other).is_err());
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
    fn search_in_workspace_isolates_results() {
        let st = Store::open_in_memory().unwrap();
        let meta = SegmentMeta::default();

        let s_pers = st.create_session_in("Personal work", "/w", "frag", "personal", "private").unwrap();
        let g_pers = st.upsert_segment(&SegmentUpsert { agent: AgentKind::Claude, native_id: "p1", transcript_path: "/p1", cwd: "/w", meta: &meta }).unwrap();
        st.insert_items(&g_pers, &[item("u1", ItemKind::User, "albatross personal prompt", true)]).unwrap();
        st.attach_segment(&g_pers, &s_pers).unwrap();

        let s_a = st.create_session_in("Team A work", "/w", "frag", "team-a", "ro").unwrap();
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
        st.upsert_side_questions(AgentKind::Codex, "b", None, &[side("s#1", Some(250), "codex side", None)]).unwrap();
        st.upsert_side_questions(AgentKind::Claude, "a", None, &[side("a@350", Some(350), "claude side", None)]).unwrap();
        st.upsert_side_questions(AgentKind::Claude, "a", None, &[side("a@50", Some(50), "early side", None)]).unwrap();
        st.upsert_side_questions(AgentKind::Claude, "a", None, &[side("a@x", None, "untimed side", None)]).unwrap();
        let rows = st.side_questions(&sid).unwrap();
        let got: Vec<(i64, &str)> = rows.iter().map(|r| (r.turn, r.question.as_str())).collect();
        assert_eq!(got, [(0, "early side"), (2, "codex side"), (3, "untimed side"), (3, "claude side")]);
        // Re-reading fills the answer; a later read without one keeps it.
        st.upsert_side_questions(AgentKind::Codex, "b", Some(2), &[side("s#1", Some(250), "codex side", Some("pelican answer"))]).unwrap();
        st.upsert_side_questions(AgentKind::Codex, "b", Some(2), &[side("s#1", Some(250), "codex side", None)]).unwrap();
        assert_eq!(st.upsert_side_questions(AgentKind::Codex, "b", Some(1), &[side("s#1", Some(250), "codex side", Some("old answer"))]).unwrap(), 0);
        let row = st.side_questions(&sid).unwrap().into_iter().find(|r| r.id == "codex:s#1").unwrap();
        assert_eq!(row.answer.as_deref(), Some("pelican answer"));
        let hits = st.search_side("pelican", None, None, 5, false).unwrap();
        assert_eq!((hits.len(), hits[0].turn, hits[0].session_id.as_str()), (1, 2, sid.as_str()));
        // A trashed session is never searched; purging it removes its side questions.
        st.set_status(&sid, "trashed").unwrap();
        assert!(st.search_side("pelican", None, None, 5, true).unwrap().is_empty());
        st.purge_session(&sid).unwrap();
        assert_eq!(st.upsert_side_questions(AgentKind::Codex, "b", Some(3), &[side("s#1", Some(250), "codex side", Some("pelican answer"))]).unwrap(), 0);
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
            st.upsert_side_questions(AgentKind::Agy, n, None, &[side(&format!("{n}#1"), Some(20), "albatross side", Some("ok"))]).unwrap();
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
}
