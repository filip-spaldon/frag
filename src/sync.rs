//! The team queue: the only way a session is uploaded (design section 8).
//!
//! An outbox row says what the server should hold ("shared" or "removed"), never a copy of the
//! text: `flush` builds it from the index at that moment and filters it. `rev` grows with every
//! change of the wish or the dialog and is kept after the upload, so the server can tell an old
//! request from a new one.
//!
//! There is one row per session and destination: the server, by the id it gives itself, and the account
//! there. Each has its own wish, and only the rows of the destination joined now are sent.

use crate::config::{Config, Paths};
use crate::memory::resolve_project;
use crate::model::{ItemKind, now_ms};
use crate::store::{SessionRow, Store};
use crate::workspace::{self, Binding, WorkspaceRuntimeMeta};
use crate::ingest;
use anyhow::{Context, Result};
use frag_privacy::{Firewall, ScanPolicy};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::cell::Cell;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// A turn is uploaded after this long without a new one, so half turns are not sent.
const QUIET_MS: i64 = 10_000;
/// How long a pull or an explicit flush waits for another process to finish with the workspace.
const LOCK_WAIT: Duration = Duration::from_secs(1);
const BACKOFF_MINS: [i64; 4] = [1, 5, 15, 60];
/// How often the background thread looks at the queue.
const ROUND: Duration = Duration::from_secs(10);
/// Requests for one session in one flush: a changed wish or a server that asks for more.
const ATTEMPTS: usize = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Want {
    Shared,
    Removed,
}

impl Want {
    fn as_str(self) -> &'static str {
        match self {
            Want::Shared => "shared",
            Want::Removed => "removed",
        }
    }
}

/// What one `flush` did.
#[derive(Debug, Default)]
pub struct Flushed {
    pub sent: usize,
    pub removed: usize,
    /// Another process is uploading for this workspace.
    pub busy: bool,
    /// The server rejected the token: nothing is sent until it is replaced.
    pub stopped: Option<String>,
    /// What the user should know: failures and sessions that were not shared.
    pub problems: Vec<String>,
}

/// What the server has of one session (`outbox.sent_json`).
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Sent {
    /// The last `rev` the server confirmed.
    rev: i64,
    /// A PUT may have reached the server even when its reply was lost.
    put_sent: bool,
    /// The last observed id, kept after removal so a late GET cannot put it back in the cache.
    snapshot: Option<String>,
    /// A hash of each turn the server surely holds.
    turns: Vec<String>,
    /// The state of the dialog `rev` stands for.
    print: String,
    /// The state the secret filter refused.
    blocked: String,
}

/// A place that can hold a copy. The server is the id it gives itself, never its address or name: `url` only tells
/// the user where it was last.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Destination {
    pub server: String,
    pub actor: String,
    pub url: String,
}

impl Destination {
    pub(crate) fn label(&self) -> String {
        format!("{} at {} (server {})", self.actor, self.url, self.server)
    }

    pub(crate) fn is(&self, other: &Self) -> bool {
        (&self.server, &self.actor) == (&other.server, &other.actor)
    }
}

fn needs_removal(rev: i64, sent: &Sent) -> bool {
    (sent.rev > 0 || sent.put_sent) && sent.rev < rev
}

/// The destination `ws` is joined to now.
pub(crate) fn here(conn: &rusqlite::Connection, ws: &str) -> Result<Option<Destination>> {
    Ok(conn.query_row(
        "SELECT server, actor, url FROM team_accounts WHERE workspace=?1", [ws],
        |r| Ok(Destination { server: r.get(0)?, actor: r.get(1)?, url: r.get(2)? }),
    ).optional()?)
}

/// Makes `now` the destination of `ws`, `None` when frag does not know its server. The rows of the others stay as
/// they are.
pub(crate) fn set_here(conn: &rusqlite::Connection, ws: &str, now: Option<&Destination>) -> Result<()> {
    anyhow::ensure!(!ws.eq_ignore_ascii_case("personal"), "the workspace name 'personal' is reserved for local sessions");
    let old = here(conn, ws)?;
    if old.as_ref() == now {
        return Ok(());
    }
    if old.as_ref().map(|d| &d.server) != now.map(|d| &d.server) {
        conn.execute("DELETE FROM memory_pages WHERE workspace=?1", [ws])?;
        conn.execute("DELETE FROM shared_sessions_cache WHERE workspace=?1", [ws])?;
    }
    match now {
        Some(now) => {
            conn.execute("INSERT OR REPLACE INTO team_accounts (workspace, server, actor, url) VALUES (?1,?2,?3,?4)",
                params![ws, now.server, now.actor, now.url])?;
            conn.execute("UPDATE outbox SET url=?3 WHERE workspace=?1 AND server=?2", params![ws, now.server, now.url])?;
        }
        None => { conn.execute("DELETE FROM team_accounts WHERE workspace=?1", [ws])?; }
    }
    if !old.zip(now).is_some_and(|(old, now)| old.is(now)) {
        // What the filter refused there is looked at again here.
        conn.execute("UPDATE sessions SET sync_status='' WHERE workspace=?1", [ws])?;
        conn.execute("UPDATE outbox SET sent_json=json_set(sent_json,'$.blocked','') WHERE workspace=?1", [ws])?;
    }
    Ok(())
}

/// Brings what the store knows of the joined accounts in step with the state of the workspaces.
pub(crate) fn refresh_here(store: &Store, paths: &Paths, cfg: &Config) -> Result<()> {
    let same = |ws: &crate::config::RemoteWorkspaceCfg| -> Result<(bool, Option<Destination>)> {
        let now = workspace::load_workspace_state(paths, &ws.name).destination(&ws.url);
        let old = here(&store.conn, &ws.name)?;
        Ok((match (&old, &now) { (Some(old), Some(now)) => old.is(now), (old, now) => old.is_none() && now.is_none() }, now))
    };
    for ws in &cfg.workspaces.remote {
        if ws.name.eq_ignore_ascii_case("personal") || same(ws)?.0 { continue; }
        // A join writes the state inside its transaction: what is read in this one is whole.
        let tx = store.immediate_tx()?;
        let (same, now) = same(ws)?;
        if !same { set_here(&tx, &ws.name, now.as_ref())?; }
        tx.commit()?;
    }
    Ok(())
}

struct Row {
    want: Want,
    rev: i64,
    sent: Sent,
    next_at: i64,
}

/// Compare with the destination captured before asking the user or building a payload.
pub(crate) fn require_destination(conn: &rusqlite::Connection, ws: &str, intended: &Destination) -> Result<()> {
    anyhow::ensure!(here(conn, ws)?.is_some_and(|current| current.is(intended)),
        "workspace '{ws}' destination changed; reopen the confirmation or run the command again");
    Ok(())
}

pub(crate) fn confirm_share(
    store: &Store, key: &str, ws: &str, intended: &Destination, from: &str, redact: bool,
) -> Result<()> {
    let tx = store.immediate_tx()?;
    require_destination(&tx, ws, intended)?;
    let session = store.session(key)?;
    anyhow::ensure!(session.status != "trashed" && session.workspace == from,
        "session changed; reopen the confirmation or run the command again");
    // Asked for by name: it goes even if the list hides it.
    store.set_keep(key)?;
    store.set_session_redact_on_push(key, redact)?;
    share(store, key, ws)?;
    tx.commit()?;
    Ok(())
}

/// Queues a share to the joined destination. Moving workspaces queues withdrawal from the old workspace.
pub fn share(store: &Store, key: &str, ws: &str) -> Result<()> {
    let to = here(&store.conn, ws)?.with_context(|| workspace::unknown_server(ws))?;
    store.conn.execute(
        "INSERT OR REPLACE INTO meta(key,value) SELECT 'shared-segment:' || id, session_id FROM segments WHERE session_id=?1", [key],
    )?;
    store.set_session_workspace(key, ws, "ro")?;
    store.conn.execute(
        "UPDATE outbox SET want='removed', rev=rev+1, next_at=0, tries=0, last_error=NULL
         WHERE key=?1 AND workspace!=?2 AND want='shared'",
        params![key, ws],
    )?;
    forget_withdrawn(&store.conn)?;
    store.set_session_sync_status(key, "")?;
    store.conn.execute(
        "INSERT INTO outbox (workspace, server, actor, url, key, want, rev)
         VALUES (?1,?2,?3,?4,?5,'shared',1+COALESCE((SELECT CAST(value AS INTEGER) FROM meta
            WHERE key='retained:' || json_array(?1,?2,?3,?5)),0))
         ON CONFLICT(workspace, server, actor, key) DO UPDATE SET
           rev = rev + (want != 'shared'), want = 'shared', next_at = 0, tries = 0, last_error = NULL",
        params![ws, to.server, to.actor, to.url, key],
    )?;
    store.conn.execute("DELETE FROM meta WHERE key='retained:' || json_array(?1,?2,?3,?4)", params![ws, to.server, to.actor, key])?;
    Ok(())
}

/// Shares it with a team that is joined at least in the store.
#[cfg(test)]
pub(crate) fn test_share(store: &Store, key: &str, ws: &str) {
    if here(&store.conn, ws).unwrap().is_none() {
        let to = Destination { server: "server".into(), actor: "ann".into(), url: String::new() };
        set_here(&store.conn, ws, Some(&to)).unwrap();
    }
    share(store, key, ws).unwrap();
}

/// Stops sharing a session: the server's copy is removed and nothing queues it again. It stays
/// in its workspace.
pub fn make_private(store: &Store, key: &str) -> Result<()> {
    let tx = store.immediate_tx()?;
    keep_private(store, key)?;
    tx.commit()?;
    Ok(())
}

/// The same inside the caller's transaction.
pub(crate) fn keep_private(store: &Store, key: &str) -> Result<()> {
    withdraw(store, key)?;
    store.set_session_private(key)?;
    store.set_session_sync_status(key, "")
}

/// A share of a session that is not private: at the destination joined now, or one that goes on when that is joined again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SavedShare {
    pub team: String,
    pub here: bool,
}

pub(crate) fn saved_share(store: &Store, key: &str) -> Result<Option<SavedShare>> {
    Ok(store.conn.query_row(
        "SELECT o.workspace, EXISTS(SELECT 1 FROM shared_here h WHERE h.workspace=o.workspace AND h.key=o.key) AS here
         FROM outbox o JOIN sessions s ON s.id=o.key
         WHERE o.key=?1 AND o.want='shared' AND s.share_mode!='private' ORDER BY here DESC LIMIT 1",
        [key], |r| Ok(SavedShare { team: r.get(0)?, here: r.get(1)? }),
    ).optional()?)
}

/// Queues the removal of a session from every destination that may have a copy.
pub fn withdraw(store: &Store, key: &str) -> Result<()> {
    store.conn.execute("DELETE FROM meta WHERE key GLOB 'retained:*' AND json_extract(substr(key,10),'$[3]')=?1", [key])?;
    store.conn.execute(
        "UPDATE outbox SET rev=rev+(want!='removed'), want='removed', next_at=0, tries=0, last_error=NULL WHERE key=?1",
        [key],
    )?;
    forget_withdrawn(&store.conn)
}

/// The user's own copies that are to go are no sessions of teammates: a pull may have brought them here.
pub(crate) fn forget_withdrawn(conn: &rusqlite::Connection) -> Result<()> {
    conn.execute(
        "DELETE FROM shared_sessions_cache WHERE (workspace, id) IN
           (SELECT workspace, json_extract(sent_json, '$.snapshot') FROM outbox JOIN team_accounts USING(workspace,server) WHERE want='removed')", [])?;
    Ok(())
}

/// Every destination of `ws` gives back what is private now or went to another team.
fn withdraw_kept(conn: &rusqlite::Connection, ws: &str) -> Result<()> {
    conn.execute(
        "UPDATE outbox SET rev=rev+1, want='removed', next_at=0, tries=0, last_error=NULL
         WHERE workspace=?1 AND want='shared'
           AND key IN (SELECT id FROM sessions WHERE share_mode='private' OR workspace!=?1)",
        [ws],
    )?;
    forget_withdrawn(conn)
}

/// A pull saw the copy `actor` has of a session at the joined server. True when it is to go: it is hidden and, if its
/// removal was confirmed before (a restored server), removed again.
pub(crate) fn withdraw_restored(
    store: &Store, ws: &str, now: &Destination, actor: &str, key: &str, remote_rev: i64, snapshot: &str,
) -> Result<bool> {
    let tx = store.immediate_tx()?;
    let at = Destination { actor: actor.into(), ..now.clone() };
    let private: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1 AND share_mode='private')", [key], |r| r.get(0),
    )?;
    let previous = row(&tx, ws, &at, key)?;
    let withdraw = match &previous {
        Some(row) => private || row.want == Want::Removed,
        None => private && at.is(now) && !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM meta WHERE key='retained:' || json_array(?1,?2,?3,?4))",
            params![ws, at.server, at.actor, key], |r| r.get::<_, bool>(0),
        )?,
    };
    if withdraw {
        let mut row = previous.unwrap_or(Row { want: Want::Removed, rev: 0, sent: Sent::default(), next_at: 0 });
        if row.want == Want::Shared || !needs_removal(row.rev, &row.sent) || row.rev <= remote_rev {
            row.rev = remote_rev.max(row.rev).saturating_add(1);
            row.next_at = 0;
        }
        row.sent.put_sent = true;
        row.sent.snapshot = Some(snapshot.into());
        tx.execute(
            "INSERT INTO outbox (workspace, server, actor, url, key, want, rev, sent_json)
             VALUES (?1,?2,?3,?4,?5,'removed',?6,?7)
             ON CONFLICT(workspace, server, actor, key) DO UPDATE SET
                 want='removed', rev=excluded.rev, next_at=?8, sent_json=excluded.sent_json",
            params![ws, at.server, at.actor, at.url, key, row.rev, serde_json::to_string(&row.sent)?, row.next_at],
        )?;
        tx.execute("DELETE FROM shared_sessions_cache WHERE workspace=?1 AND id=?2", params![ws, snapshot])?;
    } else if let Some(mut row) = previous {
        // Observing a copy is enough to evict it on withdrawal, never to confirm a PUT.
        row.sent.snapshot = Some(snapshot.into());
        row.sent.put_sent = true;
        if remote_rev < row.sent.rev && (row.rev == row.sent.rev || !row.sent.turns.is_empty()) {
            // A restored server may hold a different prefix of exactly the same length.
            row.sent.turns.clear();
            row.rev = row.rev.saturating_add(1);
            row.next_at = 0;
        }
        tx.execute(
            &format!("UPDATE outbox SET rev=?5, sent_json=?6, next_at=?7 WHERE {ROW}"),
            params![ws, at.server, at.actor, key, row.rev, serde_json::to_string(&row.sent)?, row.next_at],
        )?;
    }
    tx.commit()?;
    Ok(withdraw)
}

/// True when a session is shared at the destination joined now.
pub fn any_shared(store: &Store, ws: &str) -> Result<bool> {
    Ok(store.conn.query_row("SELECT EXISTS(SELECT 1 FROM shared_here WHERE workspace=?1)", [ws], |r| r.get(0))?)
}

/// Why the server does not hold what was last asked for, or `None` when it does.
pub fn waiting(store: &Store, ws: &str, key: &str) -> Result<Option<String>> {
    let Some(to) = here(&store.conn, ws)? else { return Ok(Some(workspace::unknown_server(ws))) };
    let Some(row) = row(&store.conn, ws, &to, key)? else { return Ok(None) };
    let error = last_error(store, ws, key)?;
    if row.sent.rev >= row.rev && error.is_none() {
        return Ok(None);
    }
    Ok(Some(error.unwrap_or_else(|| "it is sent after 10 quiet seconds".into())))
}

/// What the last try to bring the joined destination in step said: a failure, or what the secret filter found.
pub fn last_error(store: &Store, ws: &str, key: &str) -> Result<Option<String>> {
    Ok(store
        .conn
        .query_row(
            "SELECT last_error FROM outbox JOIN team_accounts USING (workspace, server, actor) WHERE workspace=?1 AND key=?2",
            params![ws, key],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten())
}

/// True when the periodic sync of a workspace should run.
pub fn due(meta: &WorkspaceRuntimeMeta, mins: u32, now: i64) -> bool {
    mins > 0 && if meta.auth_error.is_some() {
        meta.auth_retry_at <= now
    } else {
        meta.last_synced_at.is_none_or(|at| now - at >= i64::from(mins) * 60_000)
    }
}

/// State of a private session whose server copy has not been confirmed removed yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemovalState {
    /// Queued for removal; no failure yet.
    Pending,
    /// Removal failed or stopped with a reason (offline, HTTP error, or rejected token).
    Failed(String),
}

/// The exact withdrawals shown before confirming a departure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingRemoval {
    key: String,
    rev: i64,
    destination: Destination,
    /// Held by an account or server that is not the joined one: only when that is joined can it go.
    pub(crate) left: bool,
}

/// Every copy of `ws` that is still to be removed, wherever it is.
pub(crate) fn pending_withdrawals(conn: &rusqlite::Connection, ws: &str) -> Result<Vec<PendingRemoval>> {
    let now = here(conn, ws)?;
    let mut st = conn.prepare(
        "SELECT key, rev, sent_json, server, actor, url FROM outbox WHERE workspace=?1 AND want='removed' ORDER BY key, rowid",
    )?;
    let rows = st.query_map([ws], |r| Ok((
        r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?,
        Destination { server: r.get(3)?, actor: r.get(4)?, url: r.get(5)? },
    )))?;
    let mut pending = Vec::new();
    for row in rows {
        let (key, rev, sent_json, destination) = row?;
        if needs_removal(rev, &serde_json::from_str(&sent_json)?) {
            let left = !now.as_ref().is_some_and(|now| now.is(&destination));
            pending.push(PendingRemoval { key, rev, destination, left });
        }
    }
    Ok(pending)
}

/// The withdrawals that wait for an account or server that is not the joined one.
pub(crate) fn left_behind(conn: &rusqlite::Connection, ws: &str) -> Result<Vec<PendingRemoval>> {
    Ok(pending_withdrawals(conn, ws)?.into_iter().filter(|row| row.left).collect())
}

pub(crate) fn withdrawal_identities(pending: &[PendingRemoval]) -> String {
    pending.iter().map(|row| row.destination.label())
        .collect::<std::collections::BTreeSet<_>>().into_iter().collect::<Vec<_>>().join(", ")
}

/// Only the account that is joined now can remove its copies: it stays until it has. What an earlier one left does not
/// hold back another join; no join could remove all of it.
pub(crate) fn check_join_identity(conn: &rusqlite::Connection, ws: &str, incoming: &Destination) -> Result<()> {
    let mut pending = pending_withdrawals(conn, ws)?;
    pending.retain(|row| !row.left && !row.destination.is(incoming));
    if !pending.is_empty() {
        anyhow::bail!("workspace '{ws}' has pending withdrawals requiring {}", withdrawal_identities(&pending));
    }
    Ok(())
}

#[cfg(test)]
pub fn pending_removals(store: &Store, ws: &str) -> Result<usize> {
    Ok(pending_withdrawals(&store.conn, ws)?.len())
}

/// All unconfirmed copies of this session, including workspaces it has left.
pub(crate) fn session_removals(store: &Store, paths: &Paths, key: &str) -> Result<Option<(RemovalState, String)>> {
    let mut st = store.conn.prepare_cached(
        "SELECT o.workspace, o.server, o.actor, o.url, o.rev, o.sent_json, o.last_error, a.server IS NULL
         FROM outbox o LEFT JOIN team_accounts a USING(workspace,server,actor)
         WHERE o.key=?1 AND o.want='removed' ORDER BY o.workspace,o.rowid",
    )?;
    let mut rows = st.query([key])?;
    let mut copies = Vec::new();
    let mut failed = false;
    while let Some(row) = rows.next()? {
        if !needs_removal(row.get(4)?, &serde_json::from_str(&row.get::<_, String>(5)?)?) {
            continue;
        }
        let ws: String = row.get(0)?;
        let at = Destination { server: row.get(1)?, actor: row.get(2)?, url: row.get(3)? };
        let reason = if row.get::<_, bool>(7)? {
            Some("rejoin to remove".into())
        } else {
            row.get::<_, Option<String>>(6)?.or_else(|| workspace::load_workspace_state(paths, &ws).auth_error)
        };
        let mut label = format!("{ws} · {}", at.label());
        if let Some(reason) = reason.filter(|why| !why.trim().is_empty()) {
            failed = true;
            label.push_str(&format!(" · {reason}"));
        }
        copies.push(label);
    }
    if copies.is_empty() {
        return Ok(None);
    }
    let noun = if copies.len() == 1 { "withdrawal" } else { "withdrawals" };
    let label = format!("{} pending {noun} · {}", copies.len(), copies.join(", "));
    let state = if failed { RemovalState::Failed(label.clone()) } else { RemovalState::Pending };
    Ok(Some((state, label)))
}

pub fn removal_state(store: &Store, paths: &Paths, _ws: &str, key: &str) -> Result<Option<RemovalState>> {
    Ok(session_removals(store, paths, key)?.map(|(state, _)| state))
}

/// Sends what is queued for `ws`. Blocks on the network: never call it on the drawing thread.
pub fn flush(store: &Store, paths: &Paths, ws: &str) -> Result<Flushed> {
    flush_at(store, paths, ws, now_ms(), false)
}

/// Explicit sync: retries queued removals and shares immediately, bypassing backoff and quiet waits.
pub fn flush_now(store: &Store, paths: &Paths, ws: &str) -> Result<Flushed> {
    flush_at(store, paths, ws, now_ms(), true)
}

/// Persistent lock file shared by sends, joins and leave. Leaving never removes it.
pub(crate) fn workspace_lock(paths: &Paths, ws: &str) -> Result<WorkspaceLock> {
    let name = workspace::validate_path_segment("workspace", ws)?;
    let dir = paths.data_dir.join("sync-locks");
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(WorkspaceLock(fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join(name))?))
}

/// Unlocks when it goes, on every way out: a child another thread is just starting may still hold the descriptor,
/// and closing alone would leave the lock with it.
pub(crate) struct WorkspaceLock(fs::File);

impl std::ops::Deref for WorkspaceLock {
    type Target = fs::File;
    fn deref(&self) -> &fs::File { &self.0 }
}

impl WorkspaceLock {
    /// Takes the lock, or gives up after a moment: another process holds it.
    pub(crate) fn wait(&self) -> Result<bool> {
        let end = Instant::now() + LOCK_WAIT;
        while !self.free()? {
            if workspace::request_cancelled() || Instant::now() >= end {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(true)
    }

    fn free(&self) -> Result<bool> {
        match self.try_lock() {
            Ok(()) => Ok(true),
            Err(fs::TryLockError::WouldBlock) => Ok(false),
            Err(fs::TryLockError::Error(e)) => Err(e).context("locking the workspace"),
        }
    }
}

impl Drop for WorkspaceLock {
    fn drop(&mut self) { let _ = self.0.unlock(); }
}

fn flush_at(store: &Store, paths: &Paths, ws: &str, now: i64, force: bool) -> Result<Flushed> {
    let mut out = Flushed::default();
    let lock = workspace_lock(paths, ws)?;
    // Who asked waits a moment; a background round comes again.
    if !(if force { lock.wait()? } else { lock.free()? }) {
        out.busy = true;
        return Ok(out);
    }
    // Under the same lock a join takes.
    let binding = Binding::load(paths, ws)?;
    if !force && binding.meta.auth_retry_at > now && let Some(why) = &binding.meta.auth_error {
        out.stopped = Some(why.clone());
        return Ok(out);
    }
    let to = binding.destination();
    let tx = store.immediate_tx()?;
    set_here(&tx, ws, Some(&to))?;
    withdraw_kept(&tx, ws)?;
    tx.commit()?;
    for row in left_behind(&store.conn, ws)? {
        let whose = withdrawal_identities(std::slice::from_ref(&row));
        out.problems.push(format!("{}: its withdrawal requires original account {whose}", short(&row.key)));
    }
    let mut st = store.conn.prepare("SELECT key FROM outbox WHERE workspace=?1 AND server=?2 AND actor=?3 ORDER BY rowid")?;
    let keys = st.query_map([ws, &to.server, &to.actor], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let queue = Queue { store, paths, ws, binding: &binding, to: &to, now, force, verified: Cell::new(false) };
    for key in keys {
        let mut rev = 0;
        match queue.send(&key, &mut rev, &mut out) {
            Ok(Next::Row) => {}
            Ok(Next::Stop) => break,
            Err(e) => { queue.failed(&key, rev, &format!("{e:#}"), &mut out)?; }
        }
    }
    Ok(out)
}

/// `text` with every path under `home` written from `~`.
pub(crate) fn shorten_home(text: &str, home: &str) -> String {
    let home = home.trim_end_matches('/');
    if home.is_empty() {
        return text.to_string();
    }
    let mut parts = text.split(home);
    let mut out = parts.next().unwrap_or("").to_string();
    for part in parts {
        // `/home/ann` is not part of `/home/anna`.
        let longer = part.starts_with(|c: char| c.is_alphanumeric() || c == '-' || c == '_');
        out.push_str(if longer { home } else { "~" });
        out.push_str(part);
    }
    out
}

fn short(key: &str) -> &str {
    key.get(..8).unwrap_or(key)
}

/// One row of the queue: `params![ws, server, actor, key, ...]`.
const ROW: &str = "workspace=?1 AND server=?2 AND actor=?3 AND key=?4";

fn row(conn: &rusqlite::Connection, ws: &str, at: &Destination, key: &str) -> Result<Option<Row>> {
    Ok(conn
        .query_row(
            &format!("SELECT want, rev, sent_json, next_at FROM outbox WHERE {ROW}"),
            params![ws, at.server, at.actor, key],
            |r| {
                let want = if r.get::<_, String>(0)? == "shared" { Want::Shared } else { Want::Removed };
                let sent = serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or_default();
                Ok(Row { want, rev: r.get(1)?, sent, next_at: r.get(3)? })
            },
        )
        .optional()?)
}

enum Next {
    Row,
    /// The server cannot be reached or refuses the token: the other rows would fail too.
    Stop,
}

struct Queue<'a> {
    store: &'a Store,
    paths: &'a Paths,
    ws: &'a str,
    binding: &'a Binding,
    /// Whose rows these are: the account of `binding`.
    to: &'a Destination,
    now: i64,
    force: bool,
    /// The server said in this run that it is the joined one.
    verified: Cell<bool>,
}

#[cfg(test)]
thread_local! {
    static AFTER_FINGERPRINT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = std::cell::RefCell::new(None);
}

/// The text of a session as it goes to the team.
struct Upload {
    title: String,
    summary: String,
    agent: &'static str,
    projects: Vec<String>,
    turns: Vec<Value>,
    crew: Option<Value>,
    hashes: Vec<String>,
    redact: bool,
}

impl Queue<'_> {
    fn row(&self, key: &str) -> Result<Option<Row>> {
        row(&self.store.conn, self.ws, self.to, key)
    }

    fn save(&self, key: &str, sent: &Sent) -> Result<()> {
        self.store.conn.execute(
            &format!("UPDATE outbox SET sent_json=?5 WHERE {ROW}"),
            params![self.ws, self.to.server, self.to.actor, key, serde_json::to_string(sent)?],
        )?;
        Ok(())
    }

    /// The server took the token again: forget that it once refused it.
    fn token_works(&self) -> Result<()> {
        if self.binding.meta.auth_error.is_some() {
            let mut meta = workspace::load_workspace_state(self.paths, self.ws);
            meta.clear_auth_failure();
            workspace::save_workspace_state(self.paths, self.ws, meta)?;
        }
        Ok(())
    }

    /// The server confirmed a revision. Preserve a newer wish and keep it above that revision.
    fn done(&self, key: &str, request_rev: i64, server_rev: i64, sent: &mut Sent) -> Result<()> {
        sent.rev = server_rev;
        self.store.conn.execute(
            &format!("UPDATE outbox SET sent_json=?7,
                 rev=CASE WHEN rev<=?5 THEN ?6 ELSE MAX(rev,?6+1) END,
                 tries=CASE WHEN rev<=?5 THEN 0 ELSE tries END,
                 next_at=CASE WHEN rev<=?5 THEN 0 ELSE next_at END,
                 last_error=CASE WHEN rev<=?5 THEN NULL ELSE last_error END
             WHERE {ROW}"),
            params![self.ws, self.to.server, self.to.actor, key, request_rev, server_rev, serde_json::to_string(sent)?],
        )?;
        Ok(())
    }

    fn failed(&self, key: &str, rev: i64, why: &str, out: &mut Flushed) -> Result<i64> {
        let tries: i64 = self.store.conn.query_row(
            &format!("SELECT tries FROM outbox WHERE {ROW}"),
            params![self.ws, self.to.server, self.to.actor, key],
            |r| r.get(0),
        ).optional()?.unwrap_or(0);
        let wait = BACKOFF_MINS[(tries.max(0) as usize).min(BACKOFF_MINS.len() - 1)] * 60_000;
        self.store.conn.execute(
            &format!("UPDATE outbox SET tries=tries+1, next_at=?6, last_error=?7 WHERE {ROW} AND rev=?5"),
            params![self.ws, self.to.server, self.to.actor, key, rev, self.now + wait, why],
        )?;
        out.problems.push(format!("{}: {why}", short(key)));
        Ok(self.now + wait)
    }

    /// The server cannot be asked, or is another one: every row waits.
    fn unreachable(&self, key: &str, rev: i64, why: &anyhow::Error, out: &mut Flushed) -> Result<Next> {
        let next_at = self.failed(key, rev, &format!("{why:#}"), out)?;
        self.store.conn.execute(
            "UPDATE outbox SET next_at=?5
             WHERE workspace=?1 AND server=?2 AND actor=?3 AND key!=?4 AND next_at<=?6",
            params![self.ws, self.to.server, self.to.actor, key, next_at, self.now],
        )?;
        Ok(Next::Stop)
    }

    /// The first request of a run asks the server who it is: an address may lead to another one by now. `None` when it
    /// is the joined one.
    fn other_server(&self, key: &str, rev: i64, out: &mut Flushed) -> Result<Option<Next>> {
        if self.verified.get() {
            return Ok(None);
        }
        match self.binding.verify() {
            Ok(_) => {
                self.verified.set(true);
                Ok(None)
            }
            Err(_) if workspace::request_cancelled() => Ok(Some(Next::Stop)),
            Err(e) if workspace::refused_token(&e) => {
                out.stopped = Some(workspace::record_auth_failure(self.paths, self.ws, self.now)?);
                Ok(Some(Next::Stop))
            }
            Err(e) => self.unreachable(key, rev, &e, out).map(Some),
        }
    }

    /// The local rev must be higher than one the server has seen.
    fn raise(&self, key: &str, above: i64) -> Result<()> {
        self.store.conn.execute(
            &format!("UPDATE outbox SET rev=MAX(rev, ?5 + 1) WHERE {ROW}"),
            params![self.ws, self.to.server, self.to.actor, key, above],
        )?;
        Ok(())
    }

    fn send(&self, key: &str, tried_rev: &mut i64, out: &mut Flushed) -> Result<Next> {
        for _ in 0..ATTEMPTS {
            let Some(mut row) = self.row(key)? else { return Ok(Next::Row) };
            *tried_rev = row.rev;
            if row.want == Want::Removed && !needs_removal(row.rev, &row.sent) {
                return Ok(Next::Row);
            }
            let previous_rev = row.rev;
            let mut upload = None;
            if row.want == Want::Shared {
                if !self.force && row.next_at > self.now {
                    return Ok(Next::Row);
                }
                // Read the fingerprint and the payload from the same SQLite snapshot.
                let snapshot = self.store.read_tx()?;
                let Ok(session) = self.store.session(key) else { return Ok(Next::Row) };
                if session.status == "trashed" {
                    return Ok(Next::Row);
                }
                if session.share_mode == "private" || session.workspace != self.ws {
                    snapshot.commit()?;
                    withdraw_kept(&self.store.conn, self.ws)?;
                    continue;
                }
                let may_have_copy = row.sent.rev > 0 || row.sent.put_sent;
                if session.hidden.is_some() && !may_have_copy {
                    return Ok(Next::Row);
                }
                let redact = session.redact_on_push || self.binding.meta.secret_policy.eq_ignore_ascii_case("redact");
                let Some((print, last_turn)) = self.print(&session, redact, may_have_copy)? else { return Ok(Next::Row) };
                if row.sent.print != print {
                    if !self.force && last_turn.is_some_and(|at| self.now - at < QUIET_MS) {
                        return Ok(Next::Row);
                    }
                    row.sent.print = print.clone();
                    row.rev += 1;
                }
                if row.sent.rev >= row.rev || row.sent.blocked == print {
                    return Ok(Next::Row);
                }
                #[cfg(test)]
                AFTER_FINGERPRINT.with(|hook| {
                    if let Some(run) = hook.take() {
                        run();
                    }
                });
                let built = self.build(&session, redact)?;
                snapshot.commit()?;
                match built {
                    Ok(built) => upload = Some(built),
                    Err(findings) => {
                        if self.reserve(key, previous_rev, &row)? {
                            self.blocked(key, &mut row.sent, &findings, out)?;
                        }
                        return Ok(Next::Row);
                    }
                }
            } else if !self.force && row.next_at > self.now {
                return Ok(Next::Row);
            }

            if let Some(next) = self.other_server(key, previous_rev, out)? {
                return Ok(next);
            }
            let path = format!(
                "/v1/workspaces/{}/sessions/by-source/{}",
                workspace::pct_encode(self.ws),
                workspace::pct_encode(key)
            );
            let (method, body) = match &upload {
                Some(u) => {
                    let from = row.sent.turns.iter().zip(&u.hashes).take_while(|(a, b)| a == b).count();
                    // Until the server answers, only the turns before `from` are sure.
                    row.sent.turns.truncate(from);
                    row.sent.put_sent = true;
                    let mut body = json!({
                        "rev": row.rev, "base_rev": row.sent.rev, "title": u.title, "summary": u.summary, "agent": u.agent,
                        "projects": u.projects, "from_turn": from, "turns": u.turns[from..], "redact": u.redact,
                    });
                    if let Some(crew) = &u.crew {
                        body["crew"] = crew.clone();
                    }
                    ("PUT", body)
                }
                None => {
                    row.sent.turns.clear();
                    row.sent.print.clear();
                    ("DELETE", json!({ "rev": row.rev, "actor": self.to.actor }))
                }
            };
            if !self.reserve(key, previous_rev, &row)? {
                continue;
            }
            *tried_rev = row.rev;

            let (status, reply) = match self.binding.request(method, &path, Some(&body)) {
                Ok(answer) => answer,
                Err(_) if workspace::request_cancelled() => return Ok(Next::Stop),
                Err(e) => return self.unreachable(key, row.rev, &e, out),
            };
            let value: Value = serde_json::from_str(&reply).unwrap_or(Value::Null);
            if (200..300).contains(&status) || matches!(status, 409 | 410) {
                anyhow::ensure!(value["server_id"].as_str() == Some(&self.to.server),
                    "receipt is missing the joined server identity or came from another server");
            }
            match status {
                200..=299 => {
                    let server_rev = if method == "DELETE" {
                        value["rev"].as_i64().filter(|rev| *rev >= row.rev)
                            .filter(|_| value["ok"].as_bool() == Some(true) && value["deleted"].is_boolean())
                            .context("the server answered without a valid withdrawal receipt")?
                    } else {
                        row.rev
                    };
                    match upload {
                        Some(u) => {
                            row.sent.turns = u.hashes;
                            row.sent.blocked.clear();
                            let id = value["id"].as_str().filter(|id| !id.trim().is_empty())
                                .context("the server answered without a session id")?;
                            anyhow::ensure!(value["version"].as_i64().is_some_and(|version| version > 0)
                                && value["turns"].as_u64() == Some(u.turns.len() as u64),
                                "the server answered without a valid upload receipt");
                            self.store.conn.execute("UPDATE sessions SET sync_status='' WHERE id=?1", [key])?;
                            row.sent.snapshot = Some(id.to_string());
                            out.sent += 1;
                        }
                        None => {
                            // A removed session has nothing to stand for; `print` stays empty.
                            out.removed += 1;
                        }
                    }
                    self.token_works()?;
                    self.done(key, row.rev, server_rev, &mut row.sent)?;
                }
                // Not 403: a role that may not share can still read.
                401 => {
                    out.stopped = Some(workspace::record_auth_failure(self.paths, self.ws, self.now)?);
                    return Ok(Next::Stop);
                }
                409 if upload.is_some() && value["have"].is_u64() => {
                    row.sent.turns.truncate(value["have"].as_u64().unwrap_or(0) as usize);
                    self.save(key, &row.sent)?;
                }
                410 if value["error"].as_str() == Some("stale_rev") => {
                    let current = value["current_rev"].as_i64().filter(|rev| *rev >= row.rev)
                        .context("the server did not say its current revision")?;
                    let deleted = value["deleted"].as_bool().context("the server did not say whether the session was removed")?;
                    if !deleted {
                        self.raise(key, current)?;
                    } else if upload.is_none() {
                        self.token_works()?;
                        self.done(key, row.rev, current, &mut row.sent)?;
                        out.removed += 1;
                    } else {
                        // Removed by someone else (an admin, another machine): stays removed.
                        // Confirm the tombstone only for this copy. A newer wish can retry above it.
                        self.store.conn.execute("DELETE FROM shared_sessions_cache WHERE workspace=?1 AND id=?2",
                            params![self.ws, row.sent.snapshot])?;
                        let sent = Sent { rev: current, ..Sent::default() };
                        let changed = self.store.conn.execute(
                            &format!("UPDATE outbox SET want='removed', rev=?6, sent_json=?7, next_at=0,
                                tries=0, last_error=NULL WHERE {ROW} AND rev=?5 AND want='shared'"),
                            params![self.ws, self.to.server, self.to.actor, key, row.rev, current, serde_json::to_string(&sent)?],
                        )?;
                        if changed == 0 {
                            self.raise(key, current)?;
                        }
                        self.token_works()?;
                        out.problems.push(format!("{}: removed on the server; share again to restore this copy", short(key)));
                    }
                }
                422 if upload.is_some() => {
                    let findings = workspace::extract_server_422_findings(&reply);
                    self.blocked(key, &mut row.sent, &findings, out)?;
                    return Ok(Next::Row);
                }
                _ => {
                    let why = value["error"].as_str().map(str::to_string).unwrap_or(reply);
                    let why: String = why.chars().take(200).collect();
                    self.failed(key, row.rev, &format!("HTTP {status}: {why}"), out)?;
                    return Ok(Next::Row);
                }
            }
        }
        let rev = self.row(key)?.map_or(0, |r| r.rev);
        self.failed(key, rev, "the server and this queue do not agree", out)?;
        Ok(Next::Row)
    }

    fn blocked(&self, key: &str, sent: &mut Sent, findings: &[String], out: &mut Flushed) -> Result<()> {
        sent.blocked = sent.print.clone();
        self.save(key, sent)?;
        let changed = self.store.conn.execute(
            "UPDATE sessions SET sync_status='secret_blocked' WHERE id=?1 AND share_mode!='private'",
            [key],
        )?;
        if changed != 0 {
            self.store.conn.execute(
                &format!("UPDATE outbox SET last_error=?5 WHERE {ROW} AND want='shared'"),
                params![self.ws, self.to.server, self.to.actor, key, findings.join(", ")],
            )?;
            out.problems.push(format!("{}: secret_blocked: {}", short(key), findings.join(", ")));
        }
        Ok(())
    }

    fn reserve(&self, key: &str, previous_rev: i64, row: &Row) -> Result<bool> {
        let tx = self.store.immediate_tx()?;
        let changed = tx.execute(
            &format!("UPDATE outbox SET sent_json=?7, rev=?8
             WHERE {ROW} AND rev=?5 AND want=?6
               AND (want='removed' OR EXISTS(
                   SELECT 1 FROM sessions WHERE id=?4 AND workspace=?1 AND share_mode!='private' AND status!='trashed'
               ))"),
            params![self.ws, self.to.server, self.to.actor, key, previous_rev, row.want.as_str(), serde_json::to_string(&row.sent)?, row.rev],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }

    /// Fingerprint the ordered dialog and track tool activity for the quiet interval.
    fn print(&self, session: &SessionRow, redact: bool, may_have_copy: bool) -> Result<Option<(String, Option<i64>)>> {
        if self.store.is_crew_session(&session.id)? {
            let built = crate::crew::snapshot::build(self.store, &session.id, &self.paths.home)?;
            // Nothing is finished yet: what the server may have stays.
            if built.turns.is_empty() {
                return Ok(None);
            }
            let state = serde_json::to_vec(&(
                &built.turns, &built.crew, redact, &built.title, &self.binding.meta.extra_patterns, &self.binding.redact_patterns,
            ))?;
            return Ok(Some((workspace::fnv1a_128_hex(&state), built.last_activity)));
        }
        let items = self.store.own_items(&session.id, false)?;
        let dialog: Vec<_> = items.iter()
            .filter(|item| matches!(item.kind, ItemKind::User | ItemKind::Assistant))
            .map(|item| (item.kind.as_str(), &item.text, item.ts))
            .collect();
        if dialog.is_empty() && !may_have_copy {
            return Ok(None);
        }
        let last = self.store.conn.query_row(
            "SELECT MAX(MAX(COALESCE(i.ts,0)), MAX(COALESCE(g.last_activity_at,0)))
             FROM items i JOIN segments g ON g.id=i.segment_id
             WHERE g.session_id=?1 AND g.author IS NULL",
            [&session.id], |r| r.get(0),
        )?;
        let state = serde_json::to_vec(&(
            dialog, redact, &session.title, &self.binding.meta.extra_patterns, &self.binding.redact_patterns,
        ))?;
        Ok(Some((workspace::fnv1a_128_hex(&state), last)))
    }

    /// The dialog through the secret filter, or what the filter refused.
    fn build(&self, session: &SessionRow, redact: bool) -> Result<std::result::Result<Upload, Vec<String>>> {
        let fw: Firewall = self.binding.firewall();
        let (title, summary, agent, clean_turns, crew) = if self.store.is_crew_session(&session.id)? {
            match crate::crew::snapshot::scan(self.store, &fw, &session.id, &self.paths.home, redact)? {
                Ok(scanned) => (scanned.title, scanned.summary, scanned.agent, scanned.turns, Some(scanned.crew)),
                Err(findings) => return Ok(Err(findings)),
            }
        } else {
            let (mut title, mut summary, mut turns) = workspace::build_session_turns_from_store(self.store, &session.id)?;
            // The home folder's path names the user.
            let home = self.paths.home.to_string_lossy();
            for text in [&mut title, &mut summary].into_iter().chain(turns.iter_mut().map(|t| &mut t.text)) {
                *text = shorten_home(text, &home);
            }
            let clean = match workspace::scan_session_gate1_detailed(&fw, &title, &summary, &turns, redact)? {
                Ok(clean) => clean,
                Err(findings) => return Ok(Err(findings)),
            };
            (clean.title, clean.summary, session.chain.last().map_or("", |a| a.as_str()), clean.turns, None)
        };
        let projects = match session.cwd.trim() {
            "" => Vec::new(),
            cwd => {
                let project = resolve_project(Path::new(cwd), &self.paths.home);
                let slug = project.slug;
                let mut all: Vec<String> = project.keys.into_iter().filter(|k| *k != slug).collect();
                all.insert(0, slug);
                all.iter().map(|p| fw.scan(p, ScanPolicy::Redact).sanitized).collect()
            }
        };
        let turns = clean_turns.iter().map(serde_json::to_value).collect::<serde_json::Result<Vec<_>>>()?;
        let hashes = turns.iter().map(|t| workspace::fnv1a_128_hex(t.to_string().as_bytes())).collect();
        Ok(Ok(Upload {
            title,
            summary,
            agent,
            projects,
            turns,
            crew,
            hashes,
            redact,
        }))
    }
}

/* ==================== AUTOMATIC SYNC ==================== */

/// Whose queue a background thread looks after.
#[derive(Clone)]
pub enum Scope {
    All,
    Session(String),
    Folder(PathBuf),
}

impl Scope {
    fn workspaces<'a>(&self, store: &Store, paths: &Paths, cfg: &'a Config) -> Result<Vec<&'a crate::config::RemoteWorkspaceCfg>> {
        let folder_workspace = |cwd: &Path| cfg.workspace_for(&resolve_project(cwd, &paths.home).keys);
        let ws = match self {
            Self::All => return Ok(cfg.workspaces.remote.iter().collect()),
            Self::Folder(cwd) => folder_workspace(cwd),
            Self::Session(sid) => {
                let session = store.session(sid)?;
                cfg.workspaces.remote.iter().find(|ws| ws.name == session.workspace)
                    .or_else(|| if session.cwd.is_empty() { None } else { folder_workspace(Path::new(&session.cwd)) })
            }
        };
        Ok(ws.into_iter().collect())
    }
}

/// Pull when due before opening an agent. The local cache remains usable on timeout or failure.
pub fn before_open(paths: &Paths, scope: Scope) {
    if Config::load(paths).is_ok_and(|cfg| cfg.workspaces.remote.is_empty()) {
        return;
    }
    let end = Instant::now() + Duration::from_secs(2);
    let paths = paths.clone();
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = cancelled.clone();
    let (done, ready) = channel();
    std::thread::spawn(move || {
        let run = || -> Result<()> {
            let cfg = Config::load(&paths)?;
            if cfg.workspaces.remote.is_empty() {
                return Ok(());
            }
            let store = Store::open(&paths.db)?;
            for ws in scope.workspaces(&store, &paths, &cfg)? {
                if flag.load(Ordering::Acquire) {
                    break;
                }
                let state = workspace::load_workspace_state(&paths, &ws.name);
                if due(&state, ws.auto_sync_mins, now_ms()) {
                    match workspace::sync_all_workspaces(&store, &paths, &cfg, Some(&ws.name)) {
                        // The next sync tries again.
                        Err(e) if e.is::<workspace::SyncBusy>() => {}
                        pulled => { pulled?; }
                    }
                }
            }
            Ok(())
        };
        let _ = workspace::with_request_control(&flag, Some(end - Duration::from_millis(30)), Some(&paths.data_dir), run);
        let _ = done.send(());
    });
    let _ = ready.recv_timeout(end.saturating_duration_since(Instant::now()));
    cancelled.store(true, Ordering::Release);
}

/// What a round changed and what the user should read.
#[derive(Default)]
pub struct News {
    pub changed: bool,
    pub problems: Vec<String>,
    pub manual: bool,
    pub summary: Option<String>,
}

enum Command {
    Nudge,
    SyncNow(Option<String>),
}

/// The background thread. Dropping it cancels any in-flight request.
pub struct Auto {
    nudge: Sender<Command>,
    news: Receiver<News>,
    cancelled: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Auto {
    pub fn nudge(&self) {
        let _ = self.nudge.send(Command::Nudge);
    }

    pub fn sync_now(&self, workspace: Option<String>) {
        let _ = self.nudge.send(Command::SyncNow(workspace));
    }

    pub fn news(&self) -> Option<News> {
        self.news.try_recv().ok()
    }
}

impl Drop for Auto {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        self.nudge();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub fn spawn(paths: Paths, scope: Scope) -> Auto {
    let (nudge, asked) = channel();
    let (tell, news) = channel();
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = cancelled.clone();
    let worker = std::thread::spawn(move || {
        let report = matches!(scope, Scope::All);
        let data_dir = paths.data_dir.clone();
        let mut runner = Runner { paths, scope, ingested: None, pulled: HashMap::new(), said: Vec::new() };
        let mut command = Command::Nudge;
        while !flag.load(Ordering::Acquire) {
            let manual = matches!(command, Command::SyncNow(_));
            let result = workspace::with_request_control(&flag, None, Some(&data_dir), || match command {
                Command::Nudge => runner.round(now_ms()),
                Command::SyncNow(ref ws) => runner.manual(ws.as_deref()),
            });
            if flag.load(Ordering::Acquire) {
                return;
            }
            let news = result.unwrap_or_else(|e| News { manual, problems: vec![format!("sync: {e:#}")], ..News::default() });
            let news = if manual { news } else { runner.only_new(news) };
            if report && (news.manual || news.changed || !news.problems.is_empty()) {
                let _ = tell.send(news);
            }
            command = match asked.recv_timeout(ROUND) {
                Ok(command) => command,
                Err(RecvTimeoutError::Timeout) => Command::Nudge,
                Err(RecvTimeoutError::Disconnected) => return,
            };
        }
    });
    Auto { nudge, news, cancelled, worker: Some(worker) }
}

struct Runner {
    paths: Paths,
    scope: Scope,
    ingested: Option<i64>,
    pulled: HashMap<String, i64>,
    /// The problems of the last round: each is told once while it lasts.
    said: Vec<String>,
}

impl News {
    fn flushed(&mut self, result: Result<Flushed>, ws: &str) {
        match result {
            Ok(done) => {
                self.changed |= done.sent + done.removed > 0 || !done.problems.is_empty();
                self.problems.extend(done.stopped);
                self.problems.extend(done.problems);
                if self.manual && done.busy {
                    self.problems.push(format!("{ws}: another process is flushing the queue"));
                }
            }
            Err(e) => self.problems.push(format!("sync {ws}: {e:#}")),
        }
    }
}

impl Runner {
    fn only_new(&mut self, mut news: News) -> News {
        let all = news.problems.clone();
        news.problems.retain(|p| !self.said.contains(p));
        self.said = all;
        news
    }

    fn manual(&self, target: Option<&str>) -> Result<News> {
        let mut news = News { manual: true, changed: true, ..News::default() };
        let cfg = Config::load(&self.paths)?;
        let store = Store::open(&self.paths.db)?;
        let names: Vec<_> = match target {
            Some(name) => vec![name],
            None => cfg.workspaces.remote.iter().map(|ws| ws.name.as_str()).collect(),
        };
        let mut reports = Vec::new();
        for ws in names {
            if workspace::request_cancelled() {
                return Ok(News::default());
            }
            match workspace::sync_all_workspaces(&store, &self.paths, &cfg, Some(ws)) {
                Ok(pulled) => reports.extend(pulled),
                Err(_) if workspace::request_cancelled() => return Ok(News::default()),
                Err(err) => {
                    news.problems.push(format!("sync {ws}: {err:#}"));
                    if err.is::<workspace::SyncBusy>() {
                        continue;
                    }
                }
            }
            if workspace::request_cancelled() {
                return Ok(News::default());
            }
            news.flushed(flush_now(&store, &self.paths, ws), ws);
        }
        news.summary = if reports.is_empty() && !news.problems.is_empty() {
            None
        } else {
            Some(if let [r] = reports.as_slice() {
                let assets = if r.assets_updated { ", assets updated" } else { "" };
                format!("synced {}: {} note(s), {} session(s){assets}", r.workspace, r.notes_synced, r.sessions_synced)
            } else {
                let notes: usize = reports.iter().map(|r| r.notes_synced).sum();
                let sessions: usize = reports.iter().map(|r| r.sessions_synced).sum();
                format!("synced {} workspace(s): {notes} note(s), {sessions} session(s)", reports.len())
            })
        };
        Ok(news)
    }

    fn round(&mut self, now: i64) -> Result<News> {
        let mut news = News::default();
        let cfg = Config::load(&self.paths)?;
        if cfg.workspaces.remote.is_empty() {
            return Ok(news);
        }
        let store = Store::open(&self.paths.db)?;
        let workspaces = self.scope.workspaces(&store, &self.paths, &cfg)?;
        // What the agents wrote since the last time.
        let every = workspaces.iter().map(|w| w.auto_sync_mins).filter(|m| *m > 0).min();
        if every.is_some_and(|m| self.ingested.is_none_or(|at| now - at >= i64::from(m) * 60_000)) {
            self.ingested = Some(now);
            news.changed |= ingest::run(&store, &self.paths, &cfg, false)?.items_inserted > 0;
        }
        for ws in workspaces {
            if workspace::request_cancelled() {
                return Ok(news);
            }
            let meta = workspace::load_workspace_state(&self.paths, &ws.name);
            let interval = if meta.auth_error.is_some() { 1 } else { ws.auto_sync_mins };
            let tried = self.pulled.get(&ws.name).is_some_and(|at| now - at < i64::from(interval) * 60_000);
            if !tried && due(&meta, ws.auto_sync_mins, now) {
                self.pulled.insert(ws.name.clone(), now);
                match workspace::sync_all_workspaces(&store, &self.paths, &cfg, Some(&ws.name)) {
                    Ok(_) => news.changed = true,
                    Err(_) if workspace::request_cancelled() => return Ok(news),
                    Err(e) => {
                        if e.is::<workspace::SyncBusy>() {
                            self.pulled.remove(&ws.name);
                        }
                        news.problems.push(format!("sync {}: {e:#}", ws.name));
                    }
                }
            }
            if workspace::request_cancelled() {
                return Ok(news);
            }
            let queued: bool = store.conn.query_row("SELECT EXISTS(SELECT 1 FROM outbox WHERE workspace=?1)", [&ws.name], |r| r.get(0))?;
            if queued {
                news.flushed(flush(&store, &self.paths, &ws.name), &ws.name);
            }
        }
        Ok(news)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{self, AutoPublishMode, RemoteWorkspaceCfg};
    use crate::model::{AgentKind, ItemKind, ParsedItem, SegmentMeta};
    use crate::store::SegmentUpsert;
    use crate::{noise, open};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Hub {
        /// source -> (rev, turns)
        sessions: HashMap<String, (i64, Vec<Value>)>,
        /// source -> last PUT body (for crew/title/summary/agent assertions and GET detail).
        meta: HashMap<String, Value>,
        tombs: HashMap<String, i64>,
        /// (method, source, body) of every request.
        requests: Vec<(String, String, Value)>,
        /// Answer everything with this status and change nothing.
        refuse: Option<u16>,
        /// Apply the next request and hang up without an answer.
        lose_answer: bool,
        /// Serve `GET /sessions/{id}` with the stored session record.
        serve_detail: bool,
        /// List only these many sessions, and say that there are more.
        list_only: Option<usize>,
        /// Part of the ids this server gives, its own one too, so that two servers differ.
        name: String,
        /// How often it was asked who it is.
        asked: usize,
    }

    type During = Box<dyn FnMut(&str) + Send>;

    impl Hub {
        /// The server's rules (frag-server: PUT/DELETE by source).
        fn answer(&mut self, method: &str, source: &str, body: &Value) -> (u16, Value) {
            let rev = body["rev"].as_i64().unwrap();
            let stale = |current: i64, deleted: bool| (410, json!({"error":"stale_rev","current_rev":current,"deleted":deleted}));
            if method == "DELETE" {
                if let Some((have, _)) = self.sessions.get(source)
                    && rev < *have
                {
                    return stale(*have, false);
                }
                self.sessions.remove(source);
                self.meta.remove(source);
                let tomb = self.tombs.entry(source.into()).or_default();
                *tomb = (*tomb).max(rev);
                return (200, json!({"ok": true, "rev": *tomb, "deleted": true}));
            }
            if let Some(&tomb) = self.tombs.get(source)
                && rev <= tomb
            {
                return stale(tomb, true);
            }
            let have = self.sessions.get(source).map(|(r, t)| (*r, t.len()));
            if let Some((current, len)) = have {
                if rev == current {
                    return (200, json!({"id": format!("snap-{}{source}", self.name), "version": rev, "turns": len}));
                }
                if rev < current {
                    return stale(current, false);
                }
            }
            let from = body["from_turn"].as_u64().unwrap() as usize;
            let len = have.map_or(0, |(_, len)| len);
            if from > len {
                return (409, json!({"error":"turn_gap","have":len}));
            }
            let session = self.sessions.entry(source.into()).or_default();
            session.0 = rev;
            session.1.truncate(from);
            session.1.extend(body["turns"].as_array().unwrap().iter().cloned());
            self.meta.insert(source.into(), body.clone());
            self.tombs.remove(source);
            (200, json!({"id": format!("snap-{}{source}", self.name), "version": rev, "turns": session.1.len()}))
        }
    }

    fn serve(hub: Arc<Mutex<Hub>>, during: Arc<Mutex<Option<During>>>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut parts = line.split_whitespace();
                let method = parts.next().unwrap_or_default().to_string();
                let path = parts.next().unwrap_or_default().to_string();
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap_or(0) == 0 || header.trim().is_empty() {
                        break;
                    }
                    let header = header.to_ascii_lowercase();
                    if let Some(v) = header.strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap();
                    }
                    if header.starts_with("expect:") {
                        stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let source = path.rsplit('/').next().unwrap_or_default().to_string();
                if path == "/admin/api/workspaces" {
                    let mut hub = hub.lock().unwrap();
                    hub.asked += 1;
                    let (status, reply) = match hub.refuse {
                        Some(401) => (401, json!({"error": "the hub is broken"})),
                        _ => (200, json!({"server_id": format!("{}server", hub.name), "workspaces": [
                            {"id": "eng", "name": "eng", "secret_policy": "strict", "auto_publish": "live"},
                        ]})),
                    };
                    let reply = reply.to_string();
                    let _ = write!(stream, "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len());
                    continue;
                }
                if let Some(hook) = during.lock().unwrap().as_mut() {
                    hook(&method);
                }
                let (status, reply) = {
                    let mut hub = hub.lock().unwrap();
                    hub.requests.push((method.clone(), source.clone(), body.clone()));
                    match hub.refuse {
                        Some(status) => (status, json!({"error": "the hub is broken"})),
                        None if method == "GET" => {
                            if path.ends_with("/sessions") {
                                let mut sessions: Vec<_> = hub.sessions.iter().map(|(id, (rev, turns))| {
                                    let meta = hub.meta.get(id);
                                    json!({
                                        "id": format!("snap-{}{id}", hub.name), "source_id": id, "rev": rev, "version": rev,
                                        "title": meta.and_then(|m| m["title"].as_str()).unwrap_or("restored"),
                                        "summary": meta.and_then(|m| m["summary"].as_str()).unwrap_or(""),
                                        "shared_by": "alice",
                                        "agent": meta.and_then(|m| m["agent"].as_str()).unwrap_or(""),
                                        "turn_count": turns.len(),
                                        "is_crew": meta.is_some_and(|m| m.get("crew").is_some_and(|c| !c.is_null())),
                                        "updated_at": "2026-01-01T00:00:00Z",
                                    })
                                }).collect();
                                sessions.sort_by_key(|item| item["id"].as_str().unwrap_or_default().to_string());
                                match hub.list_only {
                                    None => (200, json!({"sessions": sessions})),
                                    Some(n) => { sessions.truncate(n); (200, json!({"sessions": sessions, "truncated": true})) }
                                }
                            } else if path.contains("/notes?") {
                                (200, json!({"notes": []}))
                            } else if path.contains("/sessions/") && hub.serve_detail {
                                let sid = source.strip_prefix("snap-").unwrap_or(&source);
                                match hub.sessions.get(sid) {
                                    Some((rev, turns)) => {
                                        let meta = hub.meta.get(sid);
                                        (200, json!({
                                            "id": format!("snap-{sid}"), "workspace_id": "eng",
                                            "title": meta.and_then(|m| m["title"].as_str()).unwrap_or("restored"),
                                            "summary": meta.and_then(|m| m["summary"].as_str()).unwrap_or(""),
                                            "shared_by": "alice",
                                            "agent": meta.and_then(|m| m["agent"].as_str()).unwrap_or(""),
                                            "version": rev, "turns": turns,
                                            "crew": meta.and_then(|m| m.get("crew")).cloned().unwrap_or(Value::Null),
                                            "tools_included": false,
                                            "updated_at": "2026-01-01T00:00:00Z",
                                        }))
                                    }
                                    None => (404, json!({})),
                                }
                            } else if path.contains("/sessions/") {
                                (500, json!({"error": "private session detail must not be fetched"}))
                            } else {
                                (404, json!({}))
                            }
                        }
                        None => {
                            let (status, mut receipt) = hub.answer(&method, &source, &body);
                            receipt["server_id"] = json!(format!("{}server", hub.name));
                            if std::mem::take(&mut hub.lose_answer) {
                                continue;
                            }
                            (status, receipt)
                        }
                    }
                };
                let reply = reply.to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
            }
        });
        format!("http://{addr}")
    }

    struct Team {
        dir: tempfile::TempDir,
        paths: Paths,
        cfg: Config,
        store: Store,
        hub: Arc<Mutex<Hub>>,
        during: Arc<Mutex<Option<During>>>,
        sid: String,
        segment: String,
        turns: usize,
    }

    fn join(paths: &Paths, url: &str) -> Config {
        join_as(paths, "server", url, "alice")
    }

    fn join_as(paths: &Paths, server: &str, url: &str, actor: &str) -> Config {
        let ws = RemoteWorkspaceCfg { name: "eng".into(), url: url.into(), role: "rw".into(), ..Default::default() };
        config::save_remote_workspace(paths, &ws).unwrap();
        workspace::test_join(paths, "eng", server, actor);
        Config::load(paths).unwrap()
    }

    fn item(n: usize, kind: ItemKind, text: &str, ts: i64) -> ParsedItem {
        ParsedItem { source_ref: n.to_string(), kind, text: Some(text.into()), tool: None, ts: Some(ts), starts_turn: kind == ItemKind::User }
    }

    /// A session shared with the team, holding one user turn.
    fn team() -> Team {
        team_with_transport(true)
    }

    fn team_with_transport(socket: bool) -> Team {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();
        let store = Store::open(&paths.db).unwrap();
        let hub = Arc::new(Mutex::new(Hub::default()));
        let during = Arc::new(Mutex::new(None));
        let url = if socket { serve(hub.clone(), during.clone()) } else { "https://hub.example".into() };
        let cfg = join(&paths, &url);
        refresh_here(&store, &paths, &cfg).unwrap();
        let sid = store.create_session_in("Fix the pelican", "", "frag", "eng", "ro").unwrap();
        let segment = store
            .upsert_segment(&SegmentUpsert {
                agent: AgentKind::Claude,
                native_id: "n1",
                transcript_path: "/nonexistent/n1.jsonl",
                cwd: "",
                meta: &SegmentMeta::default(),
            })
            .unwrap();
        store.attach_segment(&segment, &sid).unwrap();
        let mut t = Team { dir, paths, cfg, store, hub, during, sid, segment, turns: 0 };
        t.say("find the pelican bug");
        t.share();
        t
    }

    impl Team {
        fn say(&mut self, text: &str) {
            self.add(ItemKind::User, text, 1_700_000_000_000);
        }

        fn add(&mut self, kind: ItemKind, text: &str, ts: i64) {
            self.turns += 1;
            self.store.insert_items(&self.segment, &[item(self.turns, kind, text, ts)]).unwrap();
            self.store.refresh_segment_stats(&self.segment).unwrap();
        }

        fn share(&self) {
            share(&self.store, &self.sid, "eng").unwrap();
        }

        fn private(&self) {
            withdraw(&self.store, &self.sid).unwrap();
            self.store.set_session_private(&self.sid).unwrap();
        }

        fn flush(&self) -> Flushed {
            self.flush_at(now_ms())
        }

        fn flush_at(&self, now: i64) -> Flushed {
            flush_at(&self.store, &self.paths, "eng", now, false).unwrap()
        }

        fn flush_now_at(&self, now: i64) -> Flushed {
            flush_at(&self.store, &self.paths, "eng", now, true).unwrap()
        }

        fn requests(&self) -> Vec<(String, String, Value)> {
            std::mem::take(&mut self.hub.lock().unwrap().requests)
        }

        fn server_texts(&self) -> Option<Vec<String>> {
            self.server_texts_of(&self.sid)
        }

        fn server_texts_of(&self, sid: &str) -> Option<Vec<String>> {
            let hub = self.hub.lock().unwrap();
            let (_, turns) = hub.sessions.get(sid)?;
            Some(turns.iter().map(|t| t["text"].as_str().unwrap().to_string()).collect())
        }

        fn last_error(&self) -> Option<String> {
            self.store.conn.query_row("SELECT last_error FROM outbox", [], |r| r.get(0)).unwrap()
        }

        fn rev(&self) -> i64 {
            self.store.conn.query_row("SELECT rev FROM outbox", [], |r| r.get(0)).unwrap()
        }
    }

    #[test]
    fn w5_wrong_server_receipt_is_ignored() {
        let t = team();
        let hub = t.hub.clone();
        *t.during.lock().unwrap() = Some(Box::new(move |_| hub.lock().unwrap().name = "other".into()));
        assert_eq!(t.flush().sent, 0);
    }

    #[test]
    fn w5_tombstone_only_removes_the_addressed_copy() {
        let mut t = team();
        assert_eq!(t.flush().sent, 1);
        t.store.conn.execute("INSERT INTO outbox(workspace,server,actor,url,key,want,rev,sent_json)
            SELECT workspace,'other',actor,url,key,want,rev,sent_json FROM outbox", []).unwrap();
        t.hub.lock().unwrap().tombs.insert(t.sid.clone(), 100);
        t.say("new turn");
        t.flush();
        let want: String = t.store.conn.query_row("SELECT want FROM outbox WHERE server='other'", [], |r| r.get(0)).unwrap();
        assert_eq!(want, "shared");
    }

    #[test]
    fn w5_auth_retry_recovers_automatically() {
        let t = team();
        let now = now_ms();
        t.hub.lock().unwrap().refuse = Some(401);
        assert!(t.flush_at(now).stopped.is_some());
        t.hub.lock().unwrap().refuse = None;
        assert_eq!(t.flush_at(now + 1_000).sent, 0);
        assert_eq!(t.flush_at(now + 61_000).sent, 1);
        assert!(workspace::load_workspace_state(&t.paths, "eng").auth_error.is_none());
    }

    #[test]
    fn w5_pending_copies_have_distinct_labels() {
        let t = team();
        assert_eq!(t.flush().sent, 1);
        t.store.conn.execute("INSERT INTO outbox(workspace,server,actor,url,key,want,rev,sent_json)
            SELECT workspace,'other',actor,url,key,want,rev,sent_json FROM outbox", []).unwrap();
        t.private();
        let pending = pending_withdrawals(&t.store.conn, "eng").unwrap();
        assert_eq!(pending.len(), 2);
        let labels = withdrawal_identities(&pending);
        assert!(labels.contains("server") && labels.contains("other"), "{labels}");
    }

    #[test]
    fn review_t_payload_and_fingerprint_share_a_snapshot() {
        let t = team();
        t.store.conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        let db = t.paths.db.clone();
        let segment = t.segment.clone();
        AFTER_FINGERPRINT.with(|hook| hook.replace(Some(Box::new(move || {
            let writer = Store::open(&db).unwrap();
            writer.conn.execute("UPDATE items SET text='dialog B' WHERE segment_id=?1", [&segment]).unwrap();
        }))));
        assert_eq!(t.flush().sent, 2);
        let requests = t.requests();
        assert_eq!(requests[0].2["turns"][0]["text"], "find the pelican bug");
        assert_eq!(requests[1].2["turns"][0]["text"], "dialog B");
        assert_eq!(t.server_texts().unwrap(), ["dialog B"]);
    }

    #[test]
    fn review_t_missing_reservation_never_sends_put() {
        let t = team();
        t.store.conn.execute_batch(
            "CREATE TRIGGER lose_queue_row BEFORE UPDATE ON outbox
             WHEN json_extract(NEW.sent_json,'$.put_sent') = 1 BEGIN
                 DELETE FROM outbox WHERE key=NEW.key;
                 SELECT RAISE(IGNORE);
             END;",
        ).unwrap();
        assert_eq!(t.flush().sent, 0);
        assert!(t.requests().is_empty());
    }

    #[test]
    fn review_t_withdrawal_keeps_its_actor() {
        let t = team();
        let mut state = workspace::load_workspace_state(&t.paths, "eng");
        state.actor = Some("alice".into());
        workspace::save_workspace_state(&t.paths, "eng", state.clone()).unwrap();
        assert_eq!(t.flush().sent, 1);
        t.private();
        t.requests();
        state.actor = Some("bob".into());
        workspace::save_workspace_state(&t.paths, "eng", state).unwrap();
        let done = t.flush();
        assert_eq!(done.removed, 0);
        assert!(done.problems.iter().any(|why| why.contains("alice")), "{done:?}");
        assert_eq!(pending_removals(&t.store, "eng").unwrap(), 1);
        assert!(t.requests().is_empty());
        assert!(workspace::remove_workspace(&t.store, &t.paths, &t.cfg, "eng").unwrap_err().to_string().contains("alice"));
    }

    impl Team {
        /// The workspace is joined again: another server, address or account.
        fn rejoin(&mut self, server: &str, url: &str, actor: &str) {
            self.cfg = join_as(&self.paths, server, url, actor);
            refresh_here(&self.store, &self.paths, &self.cfg).unwrap();
        }

        fn url(&self) -> String {
            self.cfg.workspaces.remote[0].url.clone()
        }

        fn shared_here(&self) -> bool {
            !self.store.session(&self.sid).unwrap().stays_here()
        }

        fn state(&self) -> Option<RemovalState> {
            removal_state(&self.store, &self.paths, "eng", &self.sid).unwrap()
        }
    }

    /// Another server at an address of its own.
    fn second() -> (Arc<Mutex<Hub>>, String) {
        let hub = Arc::new(Mutex::new(Hub { name: "second-".into(), serve_detail: true, ..Hub::default() }));
        let url = serve(hub.clone(), Arc::default());
        (hub, url)
    }

    fn turns_at(hub: &Arc<Mutex<Hub>>, sid: &str) -> Option<usize> {
        hub.lock().unwrap().sessions.get(sid).map(|(_, turns)| turns.len())
    }

    #[test]
    fn review_w2_another_server_at_the_same_address_gets_nothing() {
        let mut t = team();
        assert_eq!(t.flush().sent, 1);
        t.say("and the heron");
        t.requests();
        // The tunnel leads to another server now.
        let first = std::mem::replace(&mut *t.hub.lock().unwrap(), Hub { name: "second-".into(), ..Hub::default() });
        let done = t.flush();
        assert_eq!((done.sent, done.problems.len()), (0, 1), "{done:?}");
        assert!(done.problems[0].contains("another server answers at") && done.problems[0].contains("nothing is sent"), "{done:?}");
        assert!(waiting(&t.store, "eng", &t.sid).unwrap().unwrap().contains("another server"));
        // A withdrawal does not go there either, and a pull reads nothing.
        t.private();
        assert_eq!(t.flush_now_at(now_ms()).removed, 0);
        assert!(workspace::sync_all_workspaces(&t.store, &t.paths, &t.cfg, Some("eng")).is_err());
        assert!(t.requests().is_empty());
        assert_eq!(pending_removals(&t.store, "eng").unwrap(), 1);
        // The right one again.
        *t.hub.lock().unwrap() = first;
        assert_eq!(t.flush_now_at(now_ms()).removed, 1);
    }

    #[test]
    fn a_session_waits_for_the_server_it_was_shared_with() {
        let t = team();
        t.hub.lock().unwrap().name = "second-".into();
        assert_eq!(t.flush().sent, 0);
        // No byte went out: there is nothing to take back.
        t.private();
        assert_eq!(pending_removals(&t.store, "eng").unwrap(), 0);
    }

    #[test]
    fn a_server_that_does_not_say_who_it_is_gets_nothing() {
        let mut t = team();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap()).read_line(&mut line).unwrap();
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 17\r\nConnection: close\r\n\r\n{\"workspaces\":[]}").unwrap();
            line
        });
        t.rejoin("server", &url, "alice");
        let done = t.flush();
        assert_eq!(done.sent, 0);
        assert!(done.problems[0].contains("update frag-server"), "{done:?}");
        assert!(seen.join().unwrap().starts_with("GET /admin/api/workspaces "));
    }

    #[test]
    fn a_workspace_without_a_known_server_shares_nothing() {
        let t = team();
        let mut state = workspace::load_workspace_state(&t.paths, "eng");
        state.server_id = None;
        workspace::save_workspace_state(&t.paths, "eng", state).unwrap();
        let error = flush(&t.store, &t.paths, "eng").unwrap_err().to_string();
        assert!(error.contains("frag workspace join"), "{error}");
        refresh_here(&t.store, &t.paths, &t.cfg).unwrap();
        assert!(!t.shared_here());
        assert!(share(&t.store, &t.sid, "eng").unwrap_err().to_string().contains("frag workspace join"));
        assert!(t.requests().is_empty());
        assert_eq!(t.hub.lock().unwrap().asked, 0);
    }

    #[test]
    fn a_run_asks_once_who_the_server_is_and_only_when_it_sends() {
        let t = team();
        let other = t.store.create_session_in("Other", "", "frag", "eng", "ro").unwrap();
        t.store.conn.execute("UPDATE segments SET session_id=?1", [&other]).unwrap();
        share(&t.store, &other, "eng").unwrap();
        t.flush();
        assert_eq!(t.hub.lock().unwrap().asked, 1);
        t.flush();
        assert_eq!(t.hub.lock().unwrap().asked, 1);
    }

    #[test]
    fn after_a_rejoin_the_new_account_has_a_copy_of_its_own() {
        let mut t = team();
        let first = t.url();
        assert_eq!(t.flush().sent, 1);
        let (second, second_url) = second();
        let sid = t.sid.clone();
        t.rejoin("second-server", &second_url, "bob");
        t.say("and the heron");
        assert_eq!(t.flush().sent, 0);
        t.share();
        let done = t.flush();
        assert_eq!((done.sent, done.problems.len()), (1, 0), "{done:?}");
        assert_eq!((turns_at(&t.hub, &sid), turns_at(&second, &sid)), (Some(1), Some(2)));

        // The copy of the account that is joined goes at once, the other one is named.
        t.private();
        let done = t.flush();
        assert_eq!(done.removed, 1, "{done:?}");
        assert!(done.problems.iter().any(|why| why.contains("alice") && why.contains(&first)), "{done:?}");
        assert_eq!((turns_at(&t.hub, &sid), turns_at(&second, &sid)), (Some(1), None));
        assert!(matches!(t.state(), Some(RemovalState::Failed(why)) if why.contains("alice") && why.contains(&first)));
        assert_eq!(pending_removals(&t.store, "eng").unwrap(), 1);
        assert!(workspace::remove_workspace(&t.store, &t.paths, &t.cfg, "eng").unwrap_err().to_string().contains("alice"));
        second.lock().unwrap().requests.clear();
        assert_eq!(t.flush().removed, 0);
        assert!(second.lock().unwrap().requests.is_empty());
        // A new token for the same account, and the way back.
        let at = |server: &str, url: &str, actor: &str| Destination { server: server.into(), actor: actor.into(), url: url.into() };
        check_join_identity(&t.store.conn, "eng", &at("second-server", &second_url, "bob")).unwrap();
        check_join_identity(&t.store.conn, "eng", &at("server", &first, "alice")).unwrap();
        t.rejoin("server", &first, "alice");
        let done = t.flush();
        assert_eq!((done.removed, done.problems.len()), (1, 0), "{done:?}");
        assert_eq!((turns_at(&t.hub, &sid), t.state()), (None, None));
        assert_eq!(pending_removals(&t.store, "eng").unwrap(), 0);
    }

    #[test]
    fn review_w2_sharing_as_another_account_keeps_the_first_withdrawal() {
        let mut t = team();
        let url = t.url();
        t.flush();
        let hers = t.hub.lock().unwrap().sessions.clone();
        // Bob has copies of his own on the same server.
        t.hub.lock().unwrap().sessions.clear();
        t.rejoin("server", &url, "bob");
        t.share();
        assert_eq!(t.flush().sent, 1);
        t.private();
        assert_eq!(t.flush().removed, 1);
        t.share();
        assert_eq!(t.flush().sent, 1);
        // Alice's copy is still to go, also in what leaving the workspace asks.
        let pending = pending_withdrawals(&t.store.conn, "eng").unwrap();
        assert!(pending.len() == 1 && withdrawal_identities(&pending).contains("alice"), "{pending:?}");
        assert!(workspace::remove_workspace(&t.store, &t.paths, &t.cfg, "eng").unwrap_err().to_string().contains("alice"));
        assert!(t.shared_here());
        assert!(matches!(t.state(), Some(RemovalState::Failed(why)) if why.contains("alice")));
        // As alice again nothing is shared anew: her copy goes.
        {
            let mut hub = t.hub.lock().unwrap();
            (hub.sessions, hub.tombs) = (hers, HashMap::new());
        }
        t.rejoin("server", &url, "alice");
        assert!(!t.shared_here());
        let done = t.flush();
        assert_eq!((done.sent, done.removed), (0, 1), "{done:?}");
        assert_eq!(t.server_texts(), None);
    }

    #[test]
    fn another_server_gets_only_what_is_shared_again() {
        let mut t = team();
        let first = t.url();
        // One is there, one still waits when the workspace is joined elsewhere.
        assert_eq!(t.flush().sent, 1);
        let waits = t.store.create_session_in("Waits", "", "frag", "eng", "ro").unwrap();
        share(&t.store, &waits, "eng").unwrap();
        let (second, second_url) = second();
        t.rejoin("second-server", &second_url, "alice");
        t.say("and the heron");
        for _ in 0..2 {
            let done = flush_now(&t.store, &t.paths, "eng").unwrap();
            assert_eq!((done.sent, done.removed, done.problems.len()), (0, 0, 0), "{done:?}");
            workspace::sync_all_workspaces(&t.store, &t.paths, &t.cfg, Some("eng")).unwrap();
        }
        assert!(second.lock().unwrap().requests.iter().all(|r| r.0 == "GET"));
        assert!(!t.shared_here() && t.store.session(&waits).unwrap().stays_here());
        assert!(!any_shared(&t.store, "eng").unwrap());
        assert_eq!(saved_share(&t.store, &t.sid).unwrap(), Some(SavedShare { team: "eng".into(), here: false }));
        // To this server it is a personal session: its project tells the server nothing.
        assert_eq!(t.store.private_or_personal_cwds_since(0).unwrap().len(), 1);
        assert_eq!(t.server_texts().unwrap().len(), 1);

        // Asked for: it goes there, the other one stays.
        t.share();
        assert_eq!((t.flush().sent, t.shared_here()), (1, true));
        assert_eq!(second.lock().unwrap().sessions.len(), 1);
        // Back at the first server both are as they were.
        t.rejoin("server", &first, "alice");
        assert_eq!(t.flush().sent, 1);
        assert_eq!((t.shared_here(), t.server_texts().unwrap().len()), (true, 2));
        assert!(!t.store.session(&waits).unwrap().stays_here());
    }

    #[test]
    fn another_account_of_the_same_server_shares_for_itself() {
        let mut t = team();
        assert_eq!(t.flush().sent, 1);
        let url = t.url();
        t.rejoin("server", &url, "bob");
        t.say("and the heron");
        t.requests();
        assert_eq!((t.flush().sent, t.shared_here()), (0, false));
        assert!(t.requests().is_empty());
    }

    #[test]
    fn private_withdraws_at_every_destination() {
        let mut t = team();
        let first = t.url();
        t.flush();
        let (second, second_url) = second();
        t.rejoin("second-server", &second_url, "bob");
        // Not shared here, but the copy at the first server is one the user wants back.
        make_private(&t.store, &t.sid).unwrap();
        assert_eq!(pending_removals(&t.store, "eng").unwrap(), 1);
        assert_eq!(t.flush().removed, 0);
        assert!(second.lock().unwrap().requests.is_empty());
        t.rejoin("server", &first, "alice");
        assert_eq!((t.flush().removed, t.server_texts()), (1, None));
    }

    #[test]
    fn a_private_session_leaves_the_lists_and_the_offline_search_of_both_sides() {
        let t = team();
        t.hub.lock().unwrap().serve_detail = true;
        assert_eq!(t.flush().sent, 1);
        let dir = tempfile::tempdir().unwrap();
        let bob = Paths::with_home(dir.path());
        bob.ensure().unwrap();
        let (bob_cfg, bob_store) = (join_as(&bob, "server", &t.url(), "bob"), Store::open(&bob.db).unwrap());
        let sync_bob = || workspace::sync_all_workspaces(&bob_store, &bob, &bob_cfg, Some("eng"));
        let found = |store: &Store| (store.list_shared_sessions_cache(Some("eng")).unwrap().len(),
            crate::mcp::search_cached_sessions(store, "eng", "pelican").unwrap().len());
        sync_bob().unwrap();
        workspace::sync_all_workspaces(&t.store, &t.paths, &t.cfg, Some("eng")).unwrap();
        assert_eq!((found(&t.store), found(&bob_store)), ((1, 1), (1, 1)));

        t.private();
        assert_eq!(found(&t.store), (0, 0), "at once, before the server knows");
        // The server still has it.
        workspace::sync_all_workspaces(&t.store, &t.paths, &t.cfg, Some("eng")).unwrap();
        assert_eq!(found(&t.store), (0, 0));
        assert_eq!(t.flush().removed, 1);
        workspace::sync_all_workspaces(&t.store, &t.paths, &t.cfg, Some("eng")).unwrap();
        assert_eq!(found(&t.store), (0, 0));

        // A sync that did not get the whole list takes nothing away.
        t.hub.lock().unwrap().list_only = Some(0);
        sync_bob().unwrap();
        assert_eq!(found(&bob_store), (1, 1));
        t.hub.lock().unwrap().list_only = None;
        t.hub.lock().unwrap().refuse = Some(500);
        assert!(sync_bob().is_err());
        assert_eq!(found(&bob_store), (1, 1));
        t.hub.lock().unwrap().refuse = None;
        sync_bob().unwrap();
        assert_eq!(found(&bob_store), (0, 0));
    }

    #[test]
    fn a_confirmed_removal_asks_for_no_account() {
        let mut t = team();
        let first = t.url();
        t.flush();
        t.private();
        assert_eq!(t.flush().removed, 1);
        let (second, second_url) = second();
        t.rejoin("second-server", &second_url, "bob");
        let done = t.flush();
        assert!(done.problems.is_empty(), "{done:?}");
        assert!(second.lock().unwrap().requests.is_empty());
        t.share();
        assert_eq!(t.flush().sent, 1);
        // Back at the first server, where it was made private: again only when asked, above the revision of the removal.
        t.rejoin("server", &first, "alice");
        assert_eq!((t.flush().sent, t.shared_here()), (0, false));
        t.share();
        let done = t.flush();
        assert_eq!((done.sent, done.problems.len()), (1, 0), "{done:?}");
        assert_eq!(t.store.session(&t.sid).unwrap().share_mode, "ro");
        assert!(t.server_texts().is_some());
    }

    #[test]
    fn a_new_address_of_the_same_server_keeps_the_copy() {
        let mut t = team();
        t.flush();
        let rev = t.rev();
        t.rejoin("server", &serve(t.hub.clone(), Arc::default()), "alice");
        t.say("and the heron");
        t.requests();
        assert_eq!(t.flush().sent, 1);
        let put = t.requests().pop().unwrap().2;
        assert_eq!((put["rev"].as_i64(), put["from_turn"].as_u64()), (Some(rev + 1), Some(1)));
        assert_eq!(t.server_texts().unwrap().len(), 2);
        t.private();
        let done = t.flush();
        assert_eq!((done.removed, done.problems.len()), (1, 0), "{done:?}");
        assert_eq!((t.server_texts(), t.state()), (None, None));
    }

    #[test]
    fn review_t_join_cannot_replace_the_withdrawal_account() {
        let t = team();
        assert_eq!(t.flush().sent, 1);
        t.private();
        let err = check_join_identity(&t.store.conn, "eng", &Destination { server: "server".into(), actor: "bob".into(), url: t.url() }).unwrap_err();
        assert!(err.to_string().contains("alice"), "{err:#}");
        check_join_identity(&t.store.conn, "eng", &here(&t.store.conn, "eng").unwrap().unwrap()).unwrap();
    }

    #[test]
    fn review_t_leave_refuses_withdrawal_created_after_confirmation() {
        let t = team();
        assert_eq!(t.flush().sent, 1);
        let confirmed = pending_withdrawals(&t.store.conn, "eng").unwrap();
        assert!(confirmed.is_empty());
        t.private();
        let err = workspace::remove_workspace_confirmed(&t.store, &t.paths, &t.cfg, "eng", &confirmed).unwrap_err();
        assert!(err.to_string().contains("alice"), "{err:#}");
        assert_eq!(pending_removals(&t.store, "eng").unwrap(), 1);
    }

    #[test]
    fn review_t_malformed_delete_keeps_withdrawal_pending() {
        let t = team();
        assert_eq!(t.flush().sent, 1);
        t.private();
        t.hub.lock().unwrap().refuse = Some(200);
        assert_eq!(t.flush().removed, 0);
        assert_eq!(pending_removals(&t.store, "eng").unwrap(), 1);
        assert!(t.server_texts().is_some());
    }

    #[test]
    fn review_t_reconciles_every_summary_before_details() {
        let t = team();
        let mut state = workspace::load_workspace_state(&t.paths, "eng");
        state.actor = Some("alice".into());
        workspace::save_workspace_state(&t.paths, "eng", state).unwrap();
        t.flush();
        let snapshots = t.hub.lock().unwrap().sessions.clone();
        t.private();
        t.flush();
        {
            let mut hub = t.hub.lock().unwrap();
            hub.sessions = snapshots;
            hub.sessions.insert("000".into(), (1, Vec::new()));
            hub.tombs.clear();
        }
        let _ = workspace::sync_all_workspaces(&t.store, &t.paths, &t.cfg, Some("eng"));
        assert_eq!(pending_removals(&t.store, "eng").unwrap(), 1);
    }

    #[test]
    fn rejected_base_retries_without_prefix() -> Result<()> {
        let mut t = team_with_transport(false);
        let mut puts = 0;
        workspace::test_http(move |method, path, body, _| {
            if path.ends_with("workspaces") {
                return Ok((200, json!({"server_id":"server"}).to_string()));
            }
            assert_eq!(method, "PUT");
            let body = body.unwrap();
            puts += 1;
            if puts == 2 {
                assert_eq!(body["base_rev"], 2);
                assert_eq!(body["from_turn"], 1);
                return Ok((409, json!({"server_id":"server","error":"turn_gap","have":0}).to_string()));
            }
            assert_eq!(body["from_turn"], 0);
            let turns = body["turns"].as_array().unwrap().len();
            assert_eq!(turns, if puts == 1 { 1 } else { 2 });
            Ok((200, json!({"server_id":"server","id":"copy","version":puts,"turns":turns}).to_string()))
        });
        assert_eq!(flush_now(&t.store, &t.paths, "eng")?.sent, 1);
        t.say("next");
        assert_eq!(flush_now(&t.store, &t.paths, "eng")?.sent, 1);
        Ok(())
    }

    #[test]
    fn rollback_queues_full_replacement() -> Result<()> {
        let t = team_with_transport(false);
        workspace::test_http(|method, path, body, _| {
            if path.ends_with("workspaces") {
                return Ok((200, json!({"server_id":"server"}).to_string()));
            }
            assert_eq!(method, "PUT");
            let body = body.unwrap();
            assert_eq!(body["from_turn"], 0);
            Ok((200, json!({"server_id":"server","id":"copy","version":2,"turns":1}).to_string()))
        });
        assert_eq!(flush_now(&t.store, &t.paths, "eng")?.sent, 1);
        let at = here(&t.store.conn, "eng")?.unwrap();
        let rev = t.rev();
        assert!(!withdraw_restored(&t.store, "eng", &at, "alice", &t.sid, rev - 1, "copy")?);
        assert!(t.rev() > rev);
        assert_eq!(flush_now(&t.store, &t.paths, "eng")?.sent, 1);
        Ok(())
    }

    #[test]
    fn rejoin_keeps_departure_copy() -> Result<()> {
        let t = team_with_transport(false);
        let at = here(&t.store.conn, "eng")?.unwrap();
        t.store.conn.execute("UPDATE outbox SET sent_json=json_object('rev', rev, 'snapshot', 'copy')", [])?;
        workspace::remove_workspace(&t.store, &t.paths, &t.cfg, "eng")?;
        set_here(&t.store.conn, "eng", Some(&at))?;
        assert!(!withdraw_restored(&t.store, "eng", &at, "alice", &t.sid, 1, "copy")?);
        assert_eq!(pending_removals(&t.store, "eng")?, 0);
        make_private(&t.store, &t.sid)?;
        assert!(withdraw_restored(&t.store, "eng", &at, "alice", &t.sid, 1, "copy")?);
        Ok(())
    }

    #[test]
    fn move_reports_old_workspace() -> Result<()> {
        let t = team_with_transport(false);
        t.store.conn.execute("UPDATE outbox SET sent_json=json_object('rev', rev)", [])?;
        test_share(&t.store, &t.sid, "ops");
        make_private(&t.store, &t.sid)?;
        let (state, why) = session_removals(&t.store, &t.paths, &t.sid)?.unwrap();
        assert_eq!(state, RemovalState::Pending);
        assert!(why.contains("eng") && why.contains("alice") && why.contains("server") && why.contains('1'));
        Ok(())
    }

    #[test]
    fn standalone_read_tracks_unanswered_copy() -> Result<()> {
        let t = team_with_transport(false);
        t.store.conn.execute("UPDATE outbox SET sent_json=json_object('put_sent', json('true'))", [])?;
        let source = t.sid.clone();
        workspace::test_http(move |_, _, _, _| Ok((200, json!({
            "source_id":source, "shared_by":"alice", "id":"copy", "title":"mine","version":1,"updated_at":"2026-01-01T00:00:00Z"
        }).to_string())));
        workspace::fetch_remote_session(&t.store, &t.paths, "eng", "copy")?;
        assert!(t.store.get_shared_session_cache("copy")?.is_some());
        make_private(&t.store, &t.sid)?;
        assert!(t.store.get_shared_session_cache("copy")?.is_none());
        Ok(())
    }

    #[test]
    fn pull_observes_unanswered_copy() -> Result<()> {
        let t = team_with_transport(false);
        let at = here(&t.store.conn, "eng")?.unwrap();
        t.store.conn.execute("UPDATE outbox SET sent_json=json_object('put_sent', json('true'))", [])?;
        assert!(!withdraw_restored(&t.store, "eng", &at, "alice", &t.sid, 1, "copy")?);
        assert_eq!(row(&t.store.conn, "eng", &at, &t.sid)?.unwrap().sent.rev, 0);
        let rec = serde_json::from_value(json!({"id":"copy","title":"mine","version":1,"updated_at":"2026-01-01T00:00:00Z"}))?;
        workspace::cache_remote_session_record(&t.store, "eng", &rec)?;
        assert!(t.store.get_shared_session_cache("copy")?.is_some());
        make_private(&t.store, &t.sid)?;
        assert!(t.store.get_shared_session_cache("copy")?.is_none());
        workspace::cache_remote_session_record(&t.store, "eng", &rec)?;
        assert!(t.store.get_shared_session_cache("copy")?.is_none());
        Ok(())
    }

    #[test]
    fn review_restored_private_copy_is_withdrawn_again() {
        let t = team();
        t.flush();
        let snapshot = t.hub.lock().unwrap().sessions.clone();
        t.private();
        t.flush();
        let removed_rev = t.rev();
        {
            let mut hub = t.hub.lock().unwrap();
            hub.sessions = snapshot;
            hub.tombs.clear();
        }
        let mut state = workspace::load_workspace_state(&t.paths, "eng");
        state.actor = Some("alice".into());
        workspace::save_workspace_state(&t.paths, "eng", state).unwrap();
        workspace::sync_all_workspaces(&t.store, &t.paths, &t.cfg, Some("eng")).unwrap();
        assert!(t.rev() > removed_rev);
        assert!(t.store.get_shared_session_cache(&format!("snap-{}", t.sid)).unwrap().is_none());
        assert_eq!(pending_removals(&t.store, "eng").unwrap(), 1);
        assert_eq!(t.flush().removed, 1);
        assert!(t.server_texts().is_none());
    }

    #[test]
    fn review_unanswered_put_needs_confirmed_removal() {
        let t = team();
        t.hub.lock().unwrap().lose_answer = true;
        assert_eq!(t.flush().sent, 0);
        assert!(t.server_texts().is_some());
        t.private();
        assert_eq!(pending_removals(&t.store, "eng").unwrap(), 1);
        assert_eq!(removal_state(&t.store, &t.paths, "eng", &t.sid).unwrap(), Some(RemovalState::Pending));
        t.flush();
        assert_eq!(pending_removals(&t.store, "eng").unwrap(), 0);
    }

    #[test]
    fn review_gate1_blocked_downgraded_private_has_no_pending_removal() {
        let t = team();
        let key = format!("ghp_{}", "A1b2C3d4E5f6G7h8I9j0".repeat(2));
        t.store.conn.execute("UPDATE items SET text=?2 WHERE segment_id=?1", params![&t.segment, format!("token {key}")]).unwrap();
        assert_eq!(t.flush().sent, 0);
        assert!(t.requests().is_empty());
        assert_eq!(t.store.session(&t.sid).unwrap().sync_status, "secret_blocked");
        t.private();
        assert_eq!(pending_removals(&t.store, "eng").unwrap(), 0);
        assert_eq!(removal_state(&t.store, &t.paths, "eng", &t.sid).unwrap(), None);
    }

    #[test]
    fn review_equal_length_lost_answer_rewind_then_empty() {
        let t = team();
        t.hub.lock().unwrap().lose_answer = true;
        t.flush();
        let first = t.rev();
        t.store.conn.execute("UPDATE items SET text='find the penguin bug' WHERE segment_id=?1", [&t.segment]).unwrap();
        t.flush_at(now_ms() + 61_000);
        assert!(t.rev() > first);
        assert_eq!(t.server_texts().unwrap(), ["find the penguin bug"]);
        t.store.sync_chat_snapshot(&t.segment, &[]).unwrap();
        assert_eq!(t.flush().sent, 1);
        assert!(t.server_texts().unwrap().is_empty());
    }

    #[test]
    fn review_delete_adopts_server_tombstone() {
        let t = team();
        t.flush();
        t.private();
        t.hub.lock().unwrap().tombs.insert(t.sid.clone(), 40);
        assert_eq!(t.flush().removed, 1);
        assert_eq!(t.rev(), 40);
        share(&t.store, &t.sid, "eng").unwrap();
        assert_eq!(t.flush().sent, 1);
    }

    #[test]
    fn review_malformed_success_backs_off() {
        let t = team();
        t.hub.lock().unwrap().refuse = Some(200);
        let now = now_ms();
        assert!(!t.flush_at(now).problems.is_empty());
        t.requests();
        assert!(t.flush_at(now + 1).problems.is_empty());
        assert!(t.requests().is_empty());
    }

    #[test]
    fn review_connection_failure_backs_off_other_rows() {
        let t = team();
        let other = t.store.create_session_in("Other", "", "frag", "eng", "ro").unwrap();
        share(&t.store, &other, "eng").unwrap();
        let blocked = t.store.create_session_in("Blocked", "", "frag", "eng", "ro").unwrap();
        share(&t.store, &blocked, "eng").unwrap();
        t.store.conn.execute(
            "UPDATE outbox SET last_error='turn 1: github_token' WHERE workspace='eng' AND key=?1",
            [&blocked],
        ).unwrap();
        t.hub.lock().unwrap().lose_answer = true;
        let now = now_ms();
        assert!(!t.flush_at(now).problems.is_empty());
        assert!(row(&t.store.conn, "eng", &here(&t.store.conn, "eng").unwrap().unwrap(), &other).unwrap().unwrap().next_at >= now + 60_000);
        assert_eq!(last_error(&t.store, "eng", &blocked).unwrap().as_deref(), Some("turn 1: github_token"));
    }

    #[test]
    fn review_422_after_withdraw_does_not_mark_private_blocked() {
        let t = team();
        t.hub.lock().unwrap().refuse = Some(422);
        let db = t.paths.db.clone();
        let sid = t.sid.clone();
        *t.during.lock().unwrap() = Some(Box::new(move |_| {
            make_private(&Store::open(&db).unwrap(), &sid).unwrap();
        }));
        t.flush();
        assert_eq!(t.store.session(&t.sid).unwrap().sync_status, "");
        assert!(t.last_error().is_none());
    }

    #[test]
    fn review_401_on_pull_backs_off_future_pulls() {
        let t = team();
        t.hub.lock().unwrap().refuse = Some(401);
        assert!(workspace::sync_all_workspaces(&t.store, &t.paths, &t.cfg, Some("eng")).is_err());
        let meta = workspace::load_workspace_state(&t.paths, "eng");
        assert!(!due(&meta, 5, now_ms()));
        assert!(due(&meta, 5, meta.auth_retry_at));
        assert!(meta.auth_error.unwrap().contains("401"));
    }

    #[test]
    fn review_drop_closes_an_inflight_curl() {
        let t = team();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        join(&t.paths, &url);
        let mut meta = workspace::load_workspace_state(&t.paths, "eng");
        meta.last_synced_at = Some(now_ms());
        workspace::save_workspace_state(&t.paths, "eng", meta).unwrap();
        let (seen, waiting) = channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut head = [0u8; 4];
            stream.read_exact(&mut head).unwrap();
            seen.send(String::from_utf8_lossy(&head).into_owned()).unwrap();
            let mut rest = Vec::new();
            stream.read_to_end(&mut rest).unwrap();
        });
        let auto = spawn(t.paths.clone(), Scope::Session(t.sid.clone()));
        let head = waiting.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(head, "GET ");
        let start = Instant::now();
        drop(auto);
        assert!(start.elapsed() < Duration::from_secs(2), "drop took {:?}", start.elapsed());
        server.join().unwrap();
        let prefix = format!("frag-ws-{}-", std::process::id());
        let tmp_leftovers: Vec<_> = fs::read_dir(std::env::temp_dir()).into_iter().flatten().flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
            .collect();
        assert!(tmp_leftovers.is_empty(), "payload files written to /tmp: {tmp_leftovers:?}");
        assert!(t.last_error().is_none(), "cancel should not record failure: {:?}", t.last_error());
        assert_eq!(row(&t.store.conn, "eng", &here(&t.store.conn, "eng").unwrap().unwrap(), &t.sid).unwrap().unwrap().next_at, 0);
    }

    #[test]
    fn review_before_open_caps_wait_at_two_seconds() {
        let t = team();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        join(&t.paths, &url);
        let (seen, waiting) = channel();
        let (release, hold) = channel();
        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            let (_stream, _) = loop {
                match listener.accept() {
                    Ok(connection) => break connection,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => panic!("waiting for the pre-open pull: {e}"),
                }
            };
            seen.send(()).unwrap();
            let _ = hold.recv_timeout(Duration::from_secs(4));
        });
        let start = Instant::now();
        before_open(&t.paths, Scope::Session(t.sid.clone()));
        let elapsed = start.elapsed();
        assert!(waiting.try_recv().is_ok(), "pre-open pull did not connect");
        assert!(elapsed < Duration::from_millis(2250), "before_open waited {elapsed:?}");
        let _ = release.send(());
        server.join().unwrap();
    }

    #[test]
    fn offline_then_online() {
        let mut t = team();
        assert_eq!(t.flush().sent, 1);
        t.requests();
        t.hub.lock().unwrap().refuse = Some(500);
        for text in ["two", "three", "four"] {
            t.say(text);
        }
        let failed = t.flush();
        assert_eq!(failed.sent, 0);
        assert!(failed.problems[0].contains("the hub is broken"), "{:?}", failed.problems);
        assert!(t.last_error().unwrap().contains("HTTP 500: the hub is broken"));
        t.requests();
        t.hub.lock().unwrap().refuse = None;
        assert_eq!(t.flush_at(now_ms() + 61_000).sent, 1);
        let requests = t.requests();
        assert_eq!(requests.len(), 1, "{requests:?}");
        assert_eq!(requests[0].2["from_turn"], 1);
        assert_eq!(requests[0].2["turns"].as_array().unwrap().len(), 3);
        assert_eq!(t.server_texts().unwrap(), ["find the pelican bug", "two", "three", "four"]);
        assert_eq!(t.last_error(), None);
        assert_eq!(waiting(&t.store, "eng", &t.sid).unwrap(), None);
        let session = t.store.session(&t.sid).unwrap();
        assert_eq!(session.remote_snap_id, Some(format!("snap-{}", t.sid)));
        // Nothing changed: nothing is sent.
        assert_eq!(t.flush().sent, 0);
        assert!(t.requests().is_empty());
    }

    #[test]
    fn a_server_that_is_away_keeps_the_entry() {
        let mut t = team();
        t.cfg = join(&t.paths, "http://127.0.0.1:1");
        let failed = t.flush();
        assert_eq!(failed.sent, 0);
        assert!(t.last_error().is_some());
        assert!(waiting(&t.store, "eng", &t.sid).unwrap().is_some());
    }

    #[test]
    fn rewound_session_loses_its_tail() {
        let t = team();
        let all: Vec<_> = (1..=4).map(|n| item(n, ItemKind::User, &format!("turn {n}"), 1_700_000_000_000)).collect();
        let agy = t
            .store
            .upsert_segment(&SegmentUpsert {
                agent: AgentKind::Agy,
                native_id: "a1",
                transcript_path: "/nonexistent/a1.db",
                cwd: "",
                meta: &SegmentMeta::default(),
            })
            .unwrap();
        t.store.attach_segment(&agy, &t.sid).unwrap();
        t.store.sync_chat_snapshot(&agy, &all).unwrap();
        t.store.refresh_segment_stats(&agy).unwrap();
        t.flush();
        assert_eq!(t.server_texts().unwrap().len(), 5);
        t.requests();
        t.store.sync_chat_snapshot(&agy, &all[..2]).unwrap();
        t.store.refresh_segment_stats(&agy).unwrap();
        t.flush();
        assert_eq!(t.server_texts().unwrap().len(), 3);
        let requests = t.requests();
        assert_eq!(requests[0].2["from_turn"], 3);
        assert_eq!(requests[0].2["turns"], json!([]));
    }

    #[test]
    fn private_wins_while_the_upload_is_under_way() {
        let t = team();
        let (db, sid) = (t.paths.db.clone(), t.sid.clone());
        *t.during.lock().unwrap() = Some(Box::new(move |method| {
            if method == "PUT" {
                let store = Store::open(&db).unwrap();
                withdraw(&store, &sid).unwrap();
                store.set_session_private(&sid).unwrap();
            }
        }));
        let done = t.flush();
        assert_eq!((done.sent, done.removed), (1, 1), "{done:?}");
        assert_eq!(t.server_texts(), None);
        let session = t.store.session(&t.sid).unwrap();
        assert_eq!((session.share_mode.as_str(), session.remote_snap_id), ("private", None));
    }

    #[test]
    fn private_wins_offline() {
        let mut t = team();
        t.flush();
        let url = t.cfg.workspaces.remote[0].url.clone();
        t.cfg = join(&t.paths, "http://127.0.0.1:1");
        t.private();
        t.flush();
        assert!(t.server_texts().is_some());
        t.cfg = join(&t.paths, &url);
        assert_eq!(t.flush_at(now_ms() + 61_000).removed, 1);
        assert_eq!(t.server_texts(), None);
    }

    #[test]
    fn private_wins_before_a_stale_retry() {
        let t = team();
        t.hub.lock().unwrap().lose_answer = true;
        t.flush();
        assert!(t.server_texts().is_some(), "the server took it, only the answer was lost");
        t.private();
        t.requests();
        t.flush();
        t.flush_at(now_ms() + 61 * 60_000);
        assert_eq!(t.requests().iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), ["DELETE"]);
        assert_eq!(t.server_texts(), None);
    }

    #[test]
    fn a_session_made_private_without_a_wish_is_still_removed() {
        let t = team();
        t.flush();
        t.store.set_session_private(&t.sid).unwrap();
        assert_eq!(t.flush().removed, 1);
        assert_eq!(t.server_texts(), None);
    }

    #[test]
    fn shared_again_after_removal_sends_everything() {
        let t = team();
        t.flush();
        t.private();
        t.flush();
        t.store.set_session_workspace(&t.sid, "eng", "ro").unwrap();
        t.share();
        assert_eq!(t.flush().sent, 1);
        assert_eq!(t.server_texts().unwrap(), ["find the pelican bug"]);
    }

    #[test]
    fn a_lost_answer_and_a_new_turn_resend_the_tail() {
        let mut t = team();
        t.hub.lock().unwrap().lose_answer = true;
        t.flush();
        let lost = t.rev();
        t.say("two");
        t.flush_at(now_ms() + 61_000);
        assert!(t.rev() > lost, "a changed dialog never reuses a rev");
        assert_eq!(t.server_texts().unwrap(), ["find the pelican bug", "two"]);
    }

    #[test]
    fn a_gap_goes_back_to_what_the_server_has() {
        let mut t = team();
        t.flush();
        t.hub.lock().unwrap().sessions.clear();
        t.say("two");
        t.requests();
        assert_eq!(t.flush().sent, 1);
        let from: Vec<_> = t.requests().iter().map(|r| r.2["from_turn"].clone()).collect();
        assert_eq!(from, [json!(1), json!(0)]);
        assert_eq!(t.server_texts().unwrap(), ["find the pelican bug", "two"]);
    }

    #[test]
    fn a_stale_rev_is_raised_above_the_server() {
        let t = team();
        t.hub.lock().unwrap().sessions.insert(t.sid.clone(), (40, Vec::new()));
        assert_eq!(t.flush().sent, 1);
        assert_eq!(t.rev(), 41);
    }

    #[test]
    fn a_session_removed_on_the_server_stays_removed() {
        let mut t = team();
        t.flush();
        {
            let mut hub = t.hub.lock().unwrap();
            hub.sessions.clear();
            hub.tombs.insert(t.sid.clone(), 40);
        }
        t.say("two");
        let done = t.flush();
        assert!(done.problems[0].contains("removed on the server"), "{done:?}");
        assert_eq!(t.server_texts(), None);
        assert!(t.store.session(&t.sid).unwrap().stays_here());
    }

    #[test]
    fn a_half_turn_waits_ten_seconds() {
        let mut t = team();
        t.add(ItemKind::Assistant, "looking", now_ms());
        assert_eq!(t.flush().sent, 0);
        assert!(t.requests().is_empty());
        assert_eq!(t.flush_at(now_ms() + QUIET_MS).sent, 1);
    }

    #[test]
    fn only_the_dialog_is_sent_and_a_secret_stays_local() {
        let mut t = team();
        t.add(ItemKind::Reasoning, "private thoughts", 1_700_000_000_000);
        t.add(ItemKind::Assistant, "done in /home/alice/repo", 1_700_000_000_000);
        t.flush();
        assert_eq!(t.server_texts().unwrap(), ["find the pelican bug", "done in <home>/repo"]);
        t.requests();
        t.say("the key is sk-ant-api03-SuperSecretKey9876543210");
        let done = t.flush();
        assert!(done.problems[0].contains("secret_blocked"), "{done:?}");
        assert!(!done.problems[0].contains("SuperSecret"), "{done:?}");
        assert!(t.requests().is_empty());
        assert_eq!(t.store.session(&t.sid).unwrap().sync_status, "secret_blocked");
        // Told once; redacting it is a change and sends it.
        assert!(t.flush().problems.is_empty());
        t.store.set_session_redact_on_push(&t.sid, true).unwrap();
        t.share();
        assert_eq!(t.flush().sent, 1);
        assert!(t.server_texts().unwrap()[2].contains("[REDACTED"));
        assert_eq!(t.store.session(&t.sid).unwrap().sync_status, "");
    }

    #[test]
    fn two_processes_sync_once() {
        let t = team();
        let paths = t.paths.clone();
        let second = Arc::new(Mutex::new(None));
        let seen = second.clone();
        *t.during.lock().unwrap() = Some(Box::new(move |_| {
            let store = Store::open(&paths.db).unwrap();
            *seen.lock().unwrap() = Some(flush(&store, &paths, "eng").unwrap().busy);
        }));
        assert_eq!(t.flush().sent, 1);
        assert_eq!(*second.lock().unwrap(), Some(true));
        assert_eq!(t.requests().len(), 1);
    }

    #[test]
    fn backoff_after_failures() {
        let t = team();
        t.hub.lock().unwrap().refuse = Some(503);
        let mut now = now_ms();
        t.flush_at(now);
        for minutes in [1, 5, 15, 60, 60] {
            t.requests();
            t.flush_at(now + minutes * 60_000 - 1);
            assert!(t.requests().is_empty(), "before {minutes} min");
            now += minutes * 60_000;
            t.flush_at(now);
            assert_eq!(t.requests().len(), 1, "after {minutes} min");
        }
        // What the user asks for is tried at once.
        t.share();
        t.flush_at(now);
        assert_eq!(t.requests().len(), 1);
    }

    #[test]
    fn a_revoked_token_stops_and_says_so() {
        let mut t = team();
        t.hub.lock().unwrap().refuse = Some(401);
        let stopped = t.flush().stopped.unwrap();
        assert!(stopped.contains("rejected the token") && stopped.contains("frag workspace join"), "{stopped}");
        t.requests();
        t.say("two");
        assert!(t.flush_at(now_ms() + 3_600_000).stopped.is_some());
        assert!(t.requests().is_empty());
        assert!(!due(&workspace::load_workspace_state(&t.paths, "eng"), 5, now_ms()));
    }

    #[test]
    fn a_role_that_may_not_share_still_reads() {
        let t = team();
        t.hub.lock().unwrap().refuse = Some(403);
        let done = t.flush();
        assert!(done.stopped.is_none() && done.problems[0].contains("403"), "{done:?}");
        assert!(due(&workspace::load_workspace_state(&t.paths, "eng"), 5, now_ms()));
    }

    #[test]
    fn periodic_sync_is_due_after_the_interval() {
        let mut meta = WorkspaceRuntimeMeta::default();
        assert!(due(&meta, 5, 1_000_000));
        meta.last_synced_at = Some(1_000_000);
        assert!(!due(&meta, 5, 1_000_000 + 299_999));
        assert!(due(&meta, 5, 1_000_000 + 300_000));
        assert!(!due(&meta, 0, 9_000_000));
    }

    #[test]
    fn a_held_workspace_is_waited_for_and_then_left_for_later() {
        let t = team();
        t.hub.lock().unwrap().serve_detail = true;
        let hold = || {
            let lock = workspace_lock(&t.paths, "eng").unwrap();
            lock.try_lock().unwrap();
            lock
        };
        let release = |lock: WorkspaceLock| std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(lock);
        });
        let other = release(hold());
        workspace::sync_all_workspaces(&t.store, &t.paths, &t.cfg, None).unwrap();
        other.join().unwrap();
        let other = release(hold());
        assert!(!flush_now(&t.store, &t.paths, "eng").unwrap().busy);
        other.join().unwrap();

        let mut state = workspace::load_workspace_state(&t.paths, "eng");
        state.last_synced_at = None;
        workspace::save_workspace_state(&t.paths, "eng", state).unwrap();
        t.requests();
        let mut runner = Runner {
            paths: t.paths.clone(), scope: Scope::All, ingested: None, pulled: HashMap::new(), said: Vec::new(),
        };
        let lock = hold();
        let start = Instant::now();
        before_open(&t.paths, Scope::All);
        let news = runner.round(now_ms()).unwrap();
        assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
        assert!(news.problems.iter().any(|p| p.contains("already running")), "{:?}", news.problems);
        assert!(t.requests().is_empty());
        drop(lock);
        let news = runner.round(now_ms()).unwrap();
        assert!(news.problems.is_empty(), "{:?}", news.problems);
        assert!(t.requests().iter().any(|r| r.0 == "GET"));
    }

    #[test]
    fn a_host_looks_after_the_workspace_of_its_session() {
        let t = team();
        let _ = &t.dir;
        let round = |sid: &str| {
            let mut runner = Runner {
                paths: t.paths.clone(),
                scope: Scope::Session(sid.into()),
                ingested: None,
                pulled: HashMap::new(),
                said: Vec::new(),
            };
            runner.round(now_ms()).unwrap()
        };
        let other = t.store.create_session("Personal", "", "frag").unwrap();
        assert!(!round(&other).changed);
        assert!(t.requests().is_empty());
        assert!(round(&t.sid).changed);
        let requests = t.requests();
        assert_eq!(requests.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), ["GET", "GET", "GET", "PUT"]);
    }

    /// Against the real server: \`cargo build -p frag-server\`, then run with
    /// \`FRAG_TEST_DATABASE_URL\` pointing at an empty throwaway database.
    #[test]
    #[ignore = "needs FRAG_TEST_DATABASE_URL and a built frag-server"]
    fn the_real_server_takes_rewinds_and_removes() {
        use std::process::{Command, Stdio};
        struct Server(std::process::Child);
        impl Drop for Server {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let database = std::env::var("FRAG_TEST_DATABASE_URL").expect("FRAG_TEST_DATABASE_URL");
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let bind = format!("127.0.0.1:{port}");
        let _server = Server(
            Command::new(Path::new(env!("CARGO_MANIFEST_DIR")).join("target/debug/frag-server"))
                .args(["--bind", &bind, "--database-url", &database])
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        for _ in 0..200 {
            if std::net::TcpStream::connect(&bind).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let url = format!("http://{bind}");
        let mut t = team();
        let jar = t.dir.path().join("cookies");
        let post = |path: &str, body: Value| -> Value {
            let out = Command::new("curl")
                .args(["-sS", "--fail-with-body", "-H", "Content-Type: application/json", "-b"])
                .arg(&jar)
                .arg("-c")
                .arg(&jar)
                .args(["-d", &body.to_string(), &format!("{url}{path}")])
                .output()
                .unwrap();
            assert!(out.status.success(), "{path}: {}", String::from_utf8_lossy(&out.stdout));
            serde_json::from_slice(&out.stdout).unwrap()
        };
        post("/admin/api/setup", json!({"username":"tester","password":"throwaway-password","workspace_id":"eng"}));
        let token = post("/admin/api/workspaces/eng/tokens", json!({"actor":"tester","role":"rw"}))["token"]
            .as_str()
            .unwrap()
            .to_string();
        t.cfg = join(&t.paths, &url);
        config::save_workspace_token(&t.paths, "eng", &token).unwrap();
        let known = post("/admin/api/login", json!({"username":"tester","password":"throwaway-password"}));
        assert!(known.is_object());
        let out = Command::new("curl").args(["-sS", "--fail-with-body", "-b"]).arg(&jar).arg(format!("{url}/admin/api/workspaces")).output().unwrap();
        let server = serde_json::from_slice::<Value>(&out.stdout).unwrap()["server_id"].as_str().unwrap().to_string();
        let mut state = workspace::load_workspace_state(&t.paths, "eng");
        (state.server_id, state.actor) = (Some(server), Some("tester".into()));
        workspace::save_workspace_state(&t.paths, "eng", state).unwrap();
        refresh_here(&t.store, &t.paths, &t.cfg).unwrap();
        t.share();
        let binding = Binding::load(&t.paths, "eng").unwrap();
        let hits = |query: &str| -> usize {
            let body = json!({"query": query, "kinds": ["session"]});
            let (status, reply) = binding.request("POST", "/v1/workspaces/eng/search", Some(&body)).unwrap();
            assert_eq!(status, 200, "{reply}");
            serde_json::from_str::<Value>(&reply).unwrap()["hits"].as_array().unwrap().len()
        };

        t.say("the flamingo turn");
        let done = t.flush();
        assert_eq!(done.sent, 1, "{done:?}");
        assert_eq!(hits("flamingo"), 1);
        let gone = t.turns.to_string();
        t.store.conn.execute("DELETE FROM items WHERE source_ref=?1", [gone]).unwrap();
        let done = t.flush();
        assert_eq!(done.sent, 1, "{done:?}");
        assert_eq!((hits("flamingo"), hits("pelican")), (0, 1));
        t.private();
        let done = t.flush();
        assert_eq!(done.removed, 1, "{done:?}");
        assert_eq!(hits("pelican"), 0);
    }

    /// A temporary home joined to "eng" an hour ago with the project "app" bound.
    fn bound() -> Team {
        let mut t = team();
        t.cfg.workspaces.remote[0].projects = vec!["app".into()];
        config::save_remote_workspace(&t.paths, &t.cfg.workspaces.remote[0]).unwrap();
        t.cfg = Config::load(&t.paths).unwrap();
        let meta = WorkspaceRuntimeMeta { joined_at: Some(now_ms() - 3_600_000), server_id: Some("server".into()), actor: Some("alice".into()), ..Default::default() };
        workspace::save_workspace_state(&t.paths, "eng", meta).unwrap();
        t.store.set_index_since(0).unwrap();
        // The session `team` made is not part of these tests.
        t.store.conn.execute("DELETE FROM outbox", []).unwrap();
        t
    }

    const NATIVE: &str = "0190b000-0000-7000-8000-000000000001";
    /// Long enough that the session is not hidden as one without a reply.
    const ANSWER: &str = "The pelican counts its fish twice; I changed the loop so that it counts them only once.";

    fn iso(ms: i64) -> String {
        chrono::DateTime::from_timestamp_millis(ms).unwrap().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    }

    fn user(cwd: &Path, ts: i64, text: &str) -> Value {
        json!({"type":"user","uuid":format!("u{ts}{}", text.len()),"timestamp":iso(ts),"cwd":cwd,"message":{"role":"user","content":text}})
    }

    fn assistant(cwd: &Path, ts: i64, content: Value) -> Value {
        json!({"type":"assistant","uuid":format!("a{ts}"),"timestamp":iso(ts),"cwd":cwd,"message":{"role":"assistant","content":content}})
    }

    impl Team {
        /// Writes (appends to) a Claude transcript.
        fn append(&self, id: &str, records: &[Value]) {
            let path = self.paths.agent_root(AgentKind::Claude).join(format!("projects/w/{id}.jsonl"));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut file = fs::OpenOptions::new().create(true).append(true).open(&path).unwrap();
            for record in records {
                writeln!(file, "{record}").unwrap();
            }
        }

        /// `append`, and indexes it as frag does.
        fn native(&self, id: &str, records: &[Value]) -> Option<SessionRow> {
            self.append(id, records);
            let report = ingest::run(&self.store, &self.paths, &self.cfg, false).unwrap();
            assert!(report.errors.is_empty(), "{:?}", report.errors);
            let sid = self.store.segment(&format!("claude:{id}")).unwrap()?.session_id?;
            Some(self.store.session(&sid).unwrap())
        }

        fn queued(&self) -> Vec<(String, String)> {
            let mut st = self.store.conn.prepare("SELECT key, want FROM outbox").unwrap();
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect()
        }

        fn folder(&self, name: &str) -> std::path::PathBuf {
            self.dir.path().join(name)
        }
    }

    #[test]
    fn session_in_a_bound_folder_is_shared_after_ten_quiet_seconds() {
        let t = bound();
        let app = t.folder("app");
        let now = now_ms();
        let session = t.native(NATIVE, &[
            user(&app, now, &format!("fix the pelican in {}/app/src", t.paths.home.display())),
            assistant(&app, now, json!([
                {"type":"thinking","thinking":"secret reasoning"},
                {"type":"text","text":format!("Fixed. It lives under {}.", t.paths.home.display())},
                {"type":"tool_use","id":"t1","name":"Bash","input":{"command":"cargo test"}},
            ])),
            json!({"type":"user","uuid":"r1","timestamp":iso(now + 3_000),"cwd":&app,"message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"private tool output"}]}}),
        ]).unwrap();
        assert_eq!((session.workspace.as_str(), session.share_mode.as_str()), ("eng", "ro"));
        assert_eq!(t.queued(), [(session.id.clone(), "shared".to_string())]);
        // The tool result is the last thing that happened: half turns are not sent.
        assert_eq!(t.flush_at(now + 11_000).sent, 0);
        assert_eq!(t.flush_at(now + 13_000).sent, 1);
        let sent = t.requests().pop().unwrap().2;
        let text = sent.to_string();
        for absent in ["secret reasoning", "private tool output", "cargo test", &t.paths.home.display().to_string()] {
            assert!(!text.contains(absent), "{absent} in {text}");
        }
        let turns: Vec<_> = sent["turns"].as_array().unwrap().iter().map(|turn| turn["text"].as_str().unwrap()).collect();
        assert_eq!(turns, ["fix the pelican in ~/app/src", "Fixed. It lives under ~."]);
    }

    #[test]
    fn cd_into_a_bound_folder_shares_nothing() {
        let t = bound();
        let (mine, app) = (t.folder("mine"), t.folder("app"));
        let now = now_ms();
        let moved = json!({"type":"system","subtype":"local_command","uuid":"m1","timestamp":iso(now),"cwd":&app,"content":"<local-command-stdout>Moved to app</local-command-stdout>"});
        // Indexed only after the move, and again later.
        let session = t.native(NATIVE, &[user(&mine, now, "a private question"), moved, user(&app, now, "now in the team folder")]).unwrap();
        let session = t.native(NATIVE, &[user(&app, now, "one more question there")]).unwrap_or(session);
        assert_eq!(session.cwd, app.to_string_lossy());
        assert_eq!(session.workspace, "personal");
        assert!(t.queued().is_empty());
    }

    #[test]
    fn earlier_sessions_are_not_shared_by_joining() {
        let t = bound();
        let app = t.folder("app");
        let now = now_ms();
        let day = 86_400_000;
        // Started before the join, continued after it.
        let old = t.native(NATIVE, &[user(&app, now - day, "an old question"), user(&app, now, "still going on")]).unwrap();
        assert_eq!(old.workspace, "personal");
        // A new file that carries over an older history (a fork) is older too.
        let fork = "0190b000-0000-7000-8000-000000000002";
        let forked = t.native(fork, &[user(&app, now, "forked here"), user(&app, now - day, "copied history")]).unwrap();
        assert_eq!(forked.workspace, "personal");
        assert!(t.queued().is_empty());
        // Without a join time nothing is bound.
        workspace::save_workspace_state(&t.paths, "eng", WorkspaceRuntimeMeta::default()).unwrap();
        let later = "0190b000-0000-7000-8000-000000000003";
        assert_eq!(t.native(later, &[user(&app, now, "no join time")]).unwrap().workspace, "personal");
    }

    #[test]
    fn a_workspace_that_may_not_take_sessions_binds_none() {
        for (role, publish) in [("ro", AutoPublishMode::Live), ("rw", AutoPublishMode::Manual)] {
            let mut t = bound();
            t.cfg.workspaces.remote[0].role = role.into();
            t.cfg.workspaces.remote[0].auto_publish = publish;
            let session = t.native(NATIVE, &[user(&t.folder("app"), now_ms(), "hello there")]).unwrap();
            assert_eq!(session.workspace, "personal", "{role}");
            assert!(t.queued().is_empty());
        }
    }

    #[test]
    fn private_session_never_enters_the_queue() {
        let t = bound();
        let app = t.folder("app");
        let now = now_ms();
        let session = t.native(NATIVE, &[user(&app, now, "a question"), assistant(&app, now, json!([{"type":"text","text":ANSWER}]))]).unwrap();
        assert_eq!(t.flush_at(now + 11_000).sent, 1);
        t.requests();
        make_private(&t.store, &session.id).unwrap();
        let row = t.store.session(&session.id).unwrap();
        assert_eq!((row.workspace.as_str(), row.share_mode.as_str(), row.remote_snap_id), ("eng", "private", None));
        assert_eq!(t.queued(), [(session.id.clone(), "removed".to_string())]);
        assert_eq!(t.flush_at(now + 12_000).removed, 1);
        assert_eq!(t.server_texts_of(&session.id), None);
        t.requests();
        // New turns change nothing.
        t.native(NATIVE, &[user(&app, now, "more, in private")]);
        assert_eq!(t.queued(), [(session.id.clone(), "removed".to_string())]);
        assert_eq!(t.flush_at(now + 60_000).sent, 0);
        assert!(t.requests().is_empty());
    }

    #[test]
    fn a_purged_session_comes_back_only_by_an_import_and_stays_personal() {
        let t = bound();
        let app = t.folder("app");
        let session = t.native(NATIVE, &[user(&app, now_ms(), "a question")]).unwrap();
        make_private(&t.store, &session.id).unwrap();
        t.store.purge_session(&session.id).unwrap();
        assert!(t.native(NATIVE, &[user(&app, now_ms(), "one more")]).is_none(), "the trash was final");
        let again = ingest::import(&t.store, &t.paths, AgentKind::Claude, NATIVE).unwrap();
        assert_ne!(again, session.id);
        assert_eq!(t.store.session(&again).unwrap().workspace, "personal");
        assert_eq!(t.queued(), [(session.id, "removed".to_string())]);
    }

    #[test]
    fn a_continuation_frag_cannot_link_stays_personal() {
        let t = bound();
        let session = t.native(NATIVE, &[user(&t.folder("app"), now_ms(), "[frag:9c1e44d0] Call handoff first.\nGo on")]).unwrap();
        assert_eq!(session.workspace, "personal");
        assert!(t.queued().is_empty());
    }

    /// Claude moves a session to a new file: what it is told by, and whether the file sorts before the old one.
    #[test]
    fn a_continuation_of_a_private_session_stays_private() {
        let before = "0190b000-0000-7000-8000-000000000000";
        let after = "0190b000-0000-7000-8000-000000000002";
        let into = |new: &str| json!({"type":"continued-in","sessionId":NATIVE,"continuedInSessionId":new});
        let from = |via: &str| json!({"type":"derived-from","v":1,"sessionId":after,"sessions":[{"type":"claude_code_session","id":NATIVE,"via":via}]});
        for new in [before, after] {
            for told in ["continued-in", "derived-from", "copied lines"] {
                let t = bound();
                let (app, now) = (t.folder("app"), now_ms());
                let last = assistant(&app, now, json!([{"type":"text","text":ANSWER}]));
                let old = t.native(NATIVE, &[user(&app, now - 10, "a question"), last.clone()]).unwrap();
                assert_eq!(state(&old), ("eng", "ro"));
                make_private(&t.store, &old.id).unwrap();
                let queued = t.queued();
                match told {
                    "continued-in" => t.append(NATIVE, &[into(new)]),
                    "derived-from" => t.append(new, &[from("compact")]),
                    _ => t.append(new, std::slice::from_ref(&last)),
                }
                let row = t.native(new, &[user(&app, now + 10, "and now in the background"), assistant(&app, now + 20, json!([{"type":"text","text":ANSWER}]))]).unwrap();
                assert_eq!(state(&row), ("eng", "private"), "{told} {new}");
                assert_eq!(t.queued(), queued, "{told} {new}");
                assert_eq!(row.id == old.id, told == "continued-in", "Claude's own word joins them");
            }
        }
    }

    /// Only a pass over all of Claude's files knows of what a new session is the continuation.
    #[test]
    fn a_part_of_the_files_shares_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let (new, other) = ("0190b000-0000-7000-8000-000000000002", "0190b000-0000-7000-8000-000000000003");
        for unreadable in [false, true] {
            let t = bound();
            let (app, now) = (t.folder("app"), now_ms());
            let old = t.native(NATIVE, &[user(&app, now - 10, "a question")]).unwrap();
            make_private(&t.store, &old.id).unwrap();
            let x = t.native(other, &[user(&app, now - 5, "something else")]).unwrap();
            let queued = t.queued();
            t.append(NATIVE, &[json!({"type":"continued-in","sessionId":NATIVE,"continuedInSessionId":new})]);
            t.append(new, &[user(&app, now + 10, "and now in the background")]);
            let file = t.paths.agent_root(AgentKind::Claude).join(format!("projects/w/{NATIVE}.jsonl"));
            if unreadable {
                fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
                assert_eq!(ingest::run(&t.store, &t.paths, &t.cfg, false).unwrap().errors.len(), 1);
            } else {
                ingest::run_session(&t.store, &t.paths, &t.cfg, &x.id, std::time::Instant::now() + std::time::Duration::from_secs(60)).unwrap();
            }
            assert_eq!(t.queued(), queued, "unreadable: {unreadable}");
            fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
            let row = t.native(new, &[]).unwrap();
            assert_eq!((row.id.as_str(), state(&row)), (old.id.as_str(), ("eng", "private")));
            assert_eq!(t.queued(), queued);
        }
    }

    #[test]
    fn a_continuation_of_what_another_server_has_stays_private() {
        let t = bound();
        let new = "0190b000-0000-7000-8000-000000000002";
        let (app, now) = (t.folder("app"), now_ms());
        let old = t.native(NATIVE, &[user(&app, now, "a question")]).unwrap();
        t.store.conn.execute("UPDATE outbox SET server='other'", []).unwrap();
        assert!(t.store.session(&old.id).unwrap().stays_here());
        let from = json!({"type":"derived-from","v":1,"sessionId":new,"sessions":[{"type":"claude_code_session","id":NATIVE,"via":"fork"}]});
        assert_eq!(state(&t.native(new, &[from, user(&app, now + 10, "going on")]).unwrap()), ("eng", "private"));
        assert_eq!(t.queued().len(), 1);
    }

    #[test]
    fn a_private_origin_counts_however_lately_it_was_used() {
        for new in ["0190b000-0000-7000-8000-000000000000", "0190b000-0000-7000-8000-000000000002"] {
            let t = bound();
            let (app, now) = (t.folder("app"), now_ms());
            let first = user(&app, now, "a question");
            let old = t.native(NATIVE, std::slice::from_ref(&first)).unwrap();
            make_private(&t.store, &old.id).unwrap();
            let queued = t.queued();
            t.append(NATIVE, &[user(&app, now + 90_000, "and later here")]);
            assert_eq!(state(&t.native(new, &[first, user(&app, now + 10, "a fork")]).unwrap()), ("eng", "private"), "{new}");
            assert_eq!(t.queued(), queued);
        }
    }

    /// In the background Claude may only answer for long.
    #[test]
    fn a_continuation_without_a_prompt_joins_its_private_origin() {
        let t = bound();
        let new = "0190b000-0000-7000-8000-000000000002";
        let (app, now) = (t.folder("app"), now_ms());
        let old = t.native(NATIVE, &[user(&app, now, "a question")]).unwrap();
        make_private(&t.store, &old.id).unwrap();
        t.append(NATIVE, &[json!({"type":"continued-in","sessionId":NATIVE,"continuedInSessionId":new})]);
        let row = t.native(new, &[assistant(&app, now + 10, json!([{"type":"text","text":ANSWER}]))]).unwrap();
        assert_eq!((row.id.as_str(), state(&row)), (old.id.as_str(), ("eng", "private")));
    }

    #[test]
    fn a_continuation_waits_for_what_it_continues() {
        let new = "0190b000-0000-7000-8000-000000000002";
        let from = |via: &str| json!({"type":"derived-from","v":1,"sessionId":new,"sessions":[{"type":"claude_code_session","id":NATIVE,"via":via}]});
        for (via, private, expected) in [("fork", false, "ro"), ("fork", true, "private")] {
            let t = bound();
            let (app, now) = (t.folder("app"), now_ms());
            let row = t.native(new, &[from(via), user(&app, now, "going on")]).unwrap();
            assert_eq!(state(&row), ("eng", "private"), "nobody knows yet of what");
            assert!(t.queued().is_empty());
            let id = format!("0190b000-0000-7000-8000-0000000000{}", "99");
            t.native(&id, &[user(&app, now, "something else")]).unwrap();
            assert_eq!(state(&t.store.session(&row.id).unwrap()), ("eng", "private"));
            t.append(NATIVE, &[user(&app, now - 10, "the beginning")]);
            if private { t.store.conn.execute("INSERT INTO private_starts(agent, native_id, cwd, before, started_at) VALUES('claude', ?1, '/elsewhere', '[]', 1)", [NATIVE]).unwrap(); }
            t.native(&id, &[]).unwrap();
            assert_eq!(state(&t.store.session(&row.id).unwrap()), ("eng", expected));
        }
        // A program Claude started in its shell continues nothing, nor does a session resumed in its own file.
        let t = bound();
        let itself = json!({"type":"derived-from","v":1,"sessionId":new,"sessions":[{"type":"claude_code_session","id":new,"via":"resume"}]});
        assert_eq!(state(&t.native(new, &[from("subprocess"), itself, user(&t.folder("app"), now_ms(), "a job")]).unwrap()), ("eng", "ro"));
    }

    #[test]
    fn a_continuation_of_a_personal_session_is_personal() {
        let t = bound();
        let new = "0190b000-0000-7000-8000-000000000002";
        let (app, now) = (t.folder("app"), now_ms());
        let old = t.native(NATIVE, &[user(&app, now - 86_400_000, "before the team")]).unwrap();
        assert_eq!(state(&old), ("personal", "private"));
        t.append(NATIVE, &[json!({"type":"continued-in","sessionId":NATIVE,"continuedInSessionId":new})]);
        let row = t.native(new, &[user(&app, now, "after a compaction")]).unwrap();
        assert_eq!((row.id.as_str(), state(&row)), (old.id.as_str(), ("personal", "private")));
        assert!(t.queued().is_empty());
    }

    /// Codex writes its header at launch, the first prompt later.
    #[test]
    fn a_session_is_shared_only_once_its_first_prompt_is_read() {
        for (prompt, expected) in [("fix the pelican", ("eng", "ro")), ("[frag:aaaaaaaa] Call handoff first.\nGo on", ("personal", "private"))] {
            let t = bound();
            let (id, now) = ("0190b000-0000-7000-8000-000000000009", now_ms());
            let file = t.paths.agent_root(AgentKind::Codex).join(format!("sessions/2026/12/22/rollout-2026-12-22T10-00-00-{id}.jsonl"));
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            let scan = || {
                let report = ingest::run(&t.store, &t.paths, &t.cfg, false).unwrap();
                assert!(report.errors.is_empty(), "{:?}", report.errors);
                let sid = t.store.segment(&crate::store::segment_id(AgentKind::Codex, id)).unwrap().unwrap().session_id.unwrap();
                t.store.session(&sid).unwrap()
            };
            let meta = json!({"timestamp":iso(now),"ordinal":0,"type":"session_meta","payload":{"id":id,"cwd":t.folder("app"),"source":"cli"}});
            fs::write(&file, format!("{meta}\n")).unwrap();
            assert_eq!(state(&scan()), ("eng", "private"));
            assert!(t.queued().is_empty());
            let ask = json!({"timestamp":iso(now),"ordinal":1,"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":prompt}]}});
            writeln!(fs::OpenOptions::new().append(true).open(&file).unwrap(), "{ask}").unwrap();
            assert_eq!(state(&scan()), expected, "{prompt}");
            assert_eq!(t.queued().len(), usize::from(expected.1 == "ro"));
        }
    }

    /// What the message says about commands or skills does not hide the line that names its session.
    #[test]
    fn a_handoff_is_known_whatever_the_message_says() {
        for said in ["Explain <command-name>/deploy</command-name>", "Why does it print Base directory for this skill: /x?"] {
            let t = bound();
            let (id, now) = ("0190b000-0000-7000-8000-000000000009", now_ms());
            let sid = t.store.create_session_in("Private work", "", "frag", "eng", "private").unwrap();
            t.store.conn.execute("INSERT INTO agent_links(link, session_id, agent, created_at) VALUES('9c1e44d0', ?1, 'codex', 0)", [&sid]).unwrap();
            let file = t.paths.agent_root(AgentKind::Codex).join(format!("sessions/2026/12/22/rollout-2026-12-22T10-00-00-{id}.jsonl"));
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            let meta = json!({"timestamp":iso(now),"ordinal":0,"type":"session_meta","payload":{"id":id,"cwd":t.folder("app"),"source":"cli"}});
            let text = format!("{}\n\n{said}", noise::handoff_line("9c1e44d0"));
            let ask = json!({"timestamp":iso(now),"ordinal":1,"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":text}]}});
            fs::write(&file, format!("{meta}\n{ask}\n")).unwrap();
            ingest::run(&t.store, &t.paths, &t.cfg, false).unwrap();
            let segment = t.store.segment(&crate::store::segment_id(AgentKind::Codex, id)).unwrap().unwrap();
            assert_eq!(segment.session_id.as_deref(), Some(sid.as_str()), "{said}");
            assert_eq!(t.store.segment_user_texts(&segment.id, 5).unwrap(), [said]);
            assert!(t.queued().is_empty());
        }
    }

    fn cached(t: &Team, texts: &[(&str, &str)]) -> crate::store::SharedSessionCacheRow {
        let turns: Vec<Value> = texts.iter().map(|(role, text)| json!({"role":role,"text":text,"ts":"2026-12-01T10:00:00Z"})).collect();
        let row = crate::store::SharedSessionCacheRow {
            id: "snap-anna".into(), workspace: "eng".into(), title: "Fix the login".into(), summary: "Login".into(),
            topics_json: "[]".into(), shared_by: "anna".into(), agent: "codex".into(), version: 3,
            turns_json: Value::from(turns).to_string(), tools_included: false, updated_at: 1_800_000_000_000,
        };
        t.store.upsert_shared_session_cache(&row).unwrap();
        row
    }

    fn set_up(t: &Team) {
        for agent in AgentKind::ALL {
            fs::create_dir_all(t.paths.agent_root(agent)).unwrap();
        }
        crate::setup::apply(&t.paths, &crate::setup::plan(&t.paths, &AgentKind::ALL, false).unwrap()).unwrap();
        fs::create_dir_all(t.folder("app")).unwrap();
        fs::create_dir_all(t.folder("other")).unwrap();
    }

    /// Runs the plan with a host that only says it started; `meanwhile` is what the agent does first.
    fn start(t: &Team, plan: &open::OpenPlan, meanwhile: impl FnOnce()) -> Result<crate::host::HostInfo> {
        open::start(&t.paths, &t.store, &t.cfg, plan, (24, 80), |_, cwd| {
            meanwhile();
            // It ends at once.
            Ok(crate::host::HostInfo { start_ticks: 1, ..crate::running::tests::info("h1", None, plan.agent, cwd) })
        })
    }

    #[test]
    fn own_copy_does_not_change_the_original() {
        let t = bound();
        set_up(&t);
        let theirs = cached(&t, &[("user", "why does the login fail?"), ("assistant", "The cookie is dropped.")]);
        let sessions = || t.store.conn.query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get::<_, i64>(0)).unwrap();
        let before = sessions();
        let plan = |folder: &str| open::plan_teammate(&t.paths, &t.cfg, &theirs, AgentKind::Claude, &t.folder(folder), Some("go on")).unwrap();

        // A plan and a start that fails leave nothing.
        let first = plan("app");
        assert_eq!(sessions(), before);
        open::start(&t.paths, &t.store, &t.cfg, &first, (24, 80), |_, _| anyhow::bail!("no program")).unwrap_err();
        assert_eq!(sessions(), before);
        assert_eq!(t.store.conn.query_row("SELECT COUNT(*) FROM agent_links", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        assert!(t.queued().is_empty());

        start(&t, &first, || ()).unwrap();
        let own = t.store.session(first.session.as_deref().unwrap()).unwrap();
        assert_eq!((own.title.as_str(), own.workspace.as_str(), own.share_mode.as_str(), own.remote_snap_id.as_deref()),
            ("Fix the login", "eng", "ro", None));
        let segments = t.store.session_segments(&own.id).unwrap();
        assert_eq!((segments.len(), segments[0].agent, segments[0].author.as_deref()), (1, AgentKind::Codex, Some("anna")));
        assert_eq!(t.store.get_shared_session_cache("snap-anna").unwrap(), Some(theirs.clone()));
        // Nothing of anna's goes back to the server, neither as hers nor as mine.
        assert_eq!(t.flush_at(now_ms() + 60_000).sent, 0);
        assert!(t.requests().is_empty());

        // My turns go, under my own session.
        let now = now_ms();
        let line = noise::handoff_line(first.link.as_deref().unwrap());
        t.native(first.native_id().unwrap(), &[
            user(&t.folder("app"), now, &format!("{line}\n\ngo on")),
            assistant(&t.folder("app"), now, json!([{"type":"text","text":ANSWER}])),
        ]).unwrap();
        assert_eq!(t.store.session_segments(&own.id).unwrap().len(), 2);
        assert_eq!(t.flush_at(now + 60_000).sent, 1);
        assert_eq!(t.server_texts_of(&own.id).unwrap(), ["go on", ANSWER]);
        let sent = t.requests();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].2["summary"], "continues Fix the login by anna (1 turns)");
        assert_eq!(t.store.get_shared_session_cache("snap-anna").unwrap(), Some(theirs.clone()));

        // Another opening is another session; outside the team's folders, or by choice, it stays here.
        let second = plan("other");
        start(&t, &second, || ()).unwrap();
        let mut third = plan("app");
        third.private = true;
        start(&t, &third, || ()).unwrap();
        for plan in [&second, &third] {
            let own = t.store.session(plan.session.as_deref().unwrap()).unwrap();
            assert_eq!((own.workspace.as_str(), own.share_mode.as_str()), ("eng", "private"));
        }
        assert_eq!(t.queued(), [(own.id, "shared".to_string())]);
    }

    fn new_plan(t: &Team, agent: AgentKind) -> open::OpenPlan {
        let mut plan = open::plan(&t.paths, &t.store, None, agent, &t.folder("app"), None, false).unwrap();
        plan.private = true;
        plan
    }

    fn state(row: &SessionRow) -> (&str, &str) {
        (&row.workspace, &row.share_mode)
    }

    #[test]
    fn a_private_start_is_private_from_the_first_index_run() {
        let t = bound();
        set_up(&t);
        let app = t.folder("app");
        let plan = new_plan(&t, AgentKind::Claude);
        let id = plan.native_id().unwrap().to_string();
        // The agent writes and frag reads it before the start is even recorded.
        start(&t, &plan, || {
            let row = t.native(&id, &[user(&app, now_ms(), "a private question")]).unwrap();
            assert_eq!(state(&row), ("eng", "private"));
            assert!(t.queued().is_empty());
        }).unwrap();
        t.native(&id, &[assistant(&app, now_ms(), json!([{"type":"text","text":ANSWER}]))]).unwrap();
        assert!(t.queued().is_empty());
        let cleared = t.native(NATIVE, &[user(&app, now_ms(), "after clear")]).unwrap();
        assert_eq!(state(&cleared), ("eng", "private"));
        assert!(t.queued().is_empty());
        crate::running::collect(&t.store, Some(&t.folder("hosts")), None).unwrap();
        let other = t.native("0190b000-0000-7000-8000-000000000010", &[user(&app, now_ms() + 5_000, "for the team")]).unwrap();
        assert_eq!(state(&other), ("eng", "ro"));
        assert_eq!(t.queued(), [(other.id, "shared".to_string())]);
    }

    #[test]
    fn a_private_start_that_fails_leaves_nothing() {
        let t = bound();
        set_up(&t);
        open::start(&t.paths, &t.store, &t.cfg, &new_plan(&t, AgentKind::Codex), (24, 80), |_, _| anyhow::bail!("no program")).unwrap_err();
        assert_eq!(state(&codex(&t, 1, "app", now_ms())), ("eng", "ro"));
    }

    /// A Codex session that starts at `at` in `folder`, indexed as frag does.
    fn codex(t: &Team, n: u8, folder: &str, at: i64) -> SessionRow {
        let id = format!("0190b000-0000-7000-8000-0000000000{n:02}");
        let file = t.paths.agent_root(AgentKind::Codex).join(format!("sessions/2026/12/22/rollout-2026-12-22T10-00-00-{id}.jsonl"));
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let meta = json!({"timestamp":iso(at),"ordinal":0,"type":"session_meta","payload":{"id":id,"cwd":t.folder(folder),"source":"cli"}});
        let ask = json!({"timestamp":iso(at),"ordinal":1,"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"fix the pelican"}]}});
        fs::write(&file, format!("{meta}\n{ask}\n")).unwrap();
        let report = ingest::run(&t.store, &t.paths, &t.cfg, false).unwrap();
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        let sid = t.store.segment(&crate::store::segment_id(AgentKind::Codex, &id)).unwrap().unwrap().session_id.unwrap();
        t.store.session(&sid).unwrap()
    }

    #[test]
    fn nothing_that_may_be_the_private_session_is_shared_until_frag_knows() {
        let t = bound();
        set_up(&t);
        let earlier = codex(&t, 1, "app", now_ms() - 60_000);
        assert_eq!(state(&earlier), ("eng", "ro"));
        let plan = new_plan(&t, AgentKind::Codex);
        let prepared = open::prepare(&t.paths, &t.store, &plan, true).unwrap();
        let pane = |native: Option<&str>| crate::herdr::PaneAgent {
            pane: "p1".into(), tab: "t1".into(), name: String::new(), agent: Some(AgentKind::Codex), cwd: t.folder("app"),
            native_id: native.map(str::to_string), crew: None, state: None,
        };
        let started = open::Found::Started(crate::herdr::Started::Tab(pane(None)));
        open::finish(&t.paths, &t.store, &t.cfg, prepared, Some(Ok(started)), (24, 80), |_, _| unreachable!()).unwrap();
        let running = |native: Option<&str>| {
            let tabs = crate::running::Tabs { list: vec![pane(native)], asked_at: i64::MAX };
            crate::running::collect(&t.store, None, Some(&tabs)).unwrap()
        };
        let after = |row: &SessionRow| t.store.session(&row.id).unwrap();

        let one = codex(&t, 2, "app", now_ms());
        assert_eq!(state(&one), ("eng", "private"));
        // frag takes the only one for it, but another may still come.
        assert_eq!(running(None)[0].session.as_deref(), Some(one.id.as_str()));
        let two = codex(&t, 3, "app", now_ms());
        let three = codex(&t, 4, "app", now_ms());
        for row in [&one, &two, &three] {
            assert_eq!(state(&after(row)), ("eng", "private"));
        }
        // The user's own word counts, whatever frag finds out.
        make_private(&t.store, &three.id).unwrap();
        assert_eq!(t.queued(), [(earlier.id.clone(), "shared".to_string())]);

        running(Some("0190b000-0000-7000-8000-000000000003"));
        assert_eq!(state(&after(&one)), ("eng", "ro"));
        assert_eq!(state(&after(&two)), ("eng", "private"));
        assert_eq!(state(&after(&three)), ("eng", "private"));
        let queued: Vec<String> = t.queued().into_iter().map(|(key, _)| key).collect();
        assert_eq!(queued, [earlier.id, one.id]);
        // Known now: a new one is not in doubt.
        assert_eq!(state(&codex(&t, 5, "app", now_ms())), ("eng", "ro"));
    }

    #[test]
    fn a_private_start_holds_nothing_after_its_agent_ended() {
        let t = bound();
        set_up(&t);
        start(&t, &new_plan(&t, AgentKind::Codex), || ()).unwrap();
        assert_eq!(state(&codex(&t, 1, "app", now_ms())), ("eng", "private"));
        let before = now_ms();
        // Its host is gone.
        crate::running::collect(&t.store, Some(&t.folder("hosts")), None).unwrap();
        assert_eq!(state(&codex(&t, 2, "app", now_ms() + 5_000)), ("eng", "ro"));
        // One from before that is found only now may still be it.
        assert_eq!(state(&codex(&t, 3, "app", before - 10)), ("eng", "private"));
    }

    #[test]
    fn hidden_and_empty_sessions_wait() {
        let t = team();
        t.store.conn.execute("UPDATE sessions SET hidden='one_shot' WHERE id=?1", [&t.sid]).unwrap();
        assert_eq!(t.flush().sent, 0);
        t.store.set_keep(&t.sid).unwrap();
        assert_eq!(t.flush().sent, 1);
        let empty = t.store.create_session_in("untitled", "", "frag", "eng", "ro").unwrap();
        share(&t.store, &empty, "eng").unwrap();
        t.requests();
        assert_eq!(t.flush().sent, 0);
        assert!(t.requests().is_empty());
    }

    #[test]
    fn uncleanable_secret_stays_local() {
        let t = bound();
        let app = t.folder("app");
        let now = now_ms();
        let key = format!("ghp_{}", "A1b2C3d4E5f6G7h8I9j0".repeat(2));
        let session = t.native(NATIVE, &[
            user(&app, now, &format!("use the token {key}")),
            assistant(&app, now, json!([{"type":"text","text":ANSWER}])),
        ]).unwrap();
        let done = t.flush_at(now + 11_000);
        assert_eq!(done.sent, 0, "{done:?}");
        assert!(t.requests().is_empty());
        assert_eq!(t.store.session(&session.id).unwrap().sync_status, "secret_blocked");
        let reason = last_error(&t.store, "eng", &session.id).unwrap().unwrap();
        assert!(reason.contains("turn 1") && !reason.contains(&key), "{reason}");
    }

    #[test]
    fn explicit_flush_retries_backed_off_removal_and_waiting_share_at_once() {
        let t = bound();
        let app = t.folder("app");
        let now = now_ms();

        // Session 1: uploaded, then made private; removal fails with 401 -> auth_error -> Failed.
        let s1 = t.native(NATIVE, &[user(&app, now - 30_000, "first"), assistant(&app, now - 30_000, json!([{"type":"text","text":ANSWER}]))]).unwrap();
        assert_eq!(t.flush_at(now).sent, 1);
        make_private(&t.store, &s1.id).unwrap();
        assert_eq!(removal_state(&t.store, &t.paths, "eng", &s1.id).unwrap(), Some(RemovalState::Pending));
        assert_eq!(pending_removals(&t.store, "eng").unwrap(), 1);

        t.hub.lock().unwrap().refuse = Some(401);
        assert!(t.flush_at(now).stopped.is_some());
        assert!(matches!(removal_state(&t.store, &t.paths, "eng", &s1.id).unwrap(), Some(RemovalState::Failed(msg)) if msg.contains("401")));

        // Session 2: newly shared, within the 10-second quiet wait.
        let native2 = "0190b000-0000-7000-8000-000000000009";
        let s2 = t.native(native2, &[user(&app, now, "waiting share"), assistant(&app, now, json!([{"type":"text","text":ANSWER}]))]).unwrap();

        // Server recovers, but regular flush is still stopped by auth_error (and quiet wait).
        t.hub.lock().unwrap().refuse = None;
        let regular = t.flush_at(now + 1_000);
        assert_eq!((regular.sent, regular.removed), (0, 0));

        // Explicit flush tries both at once: removes s1 and uploads s2, clearing auth_error.
        let explicit = t.flush_now_at(now + 1_000);
        assert_eq!((explicit.sent, explicit.removed), (1, 1));
        assert_eq!(removal_state(&t.store, &t.paths, "eng", &s1.id).unwrap(), None);
        assert_eq!(pending_removals(&t.store, "eng").unwrap(), 0);
        assert!(t.server_texts_of(&s2.id).is_some());
        assert_eq!(workspace::load_workspace_state(&t.paths, "eng").auth_error, None);

        // Session 3: a share that failed with 500 and is waiting in backoff is also retried at once.
        let native3 = "0190b000-0000-7000-8000-000000000010";
        let s3 = t.native(native3, &[user(&app, now - 29_000, "backed off share"), assistant(&app, now - 29_000, json!([{"type":"text","text":ANSWER}]))]).unwrap();
        t.hub.lock().unwrap().refuse = Some(500);
        assert_eq!(t.flush_at(now).sent, 0);
        t.hub.lock().unwrap().refuse = None;
        assert_eq!(t.flush_at(now + 1_000).sent, 0);
        assert_eq!(t.flush_now_at(now + 1_000).sent, 1);
        assert!(t.server_texts_of(&s3.id).is_some());
    }

    #[test]
    fn a_lock_ends_although_a_child_still_has_its_descriptor() {
        let t = team();
        let mut state = workspace::load_workspace_state(&t.paths, "eng");
        state.auth_error = Some("no".into());
        workspace::save_workspace_state(&t.paths, "eng", state).unwrap();
        let lock = workspace_lock(&t.paths, "eng").unwrap();
        lock.try_lock().unwrap();
        let _child = lock.try_clone().unwrap();
        drop(lock);
        assert!(!t.flush().busy);
    }

    /// One turn of a crew's Coordinator, done.
    fn crew_turn(conn: &rusqlite::Connection, sid: &str, asked: &str, answer: &str) {
        use crate::crew::db::{self, Entry, Kind};
        let takes = db::event(conn, sid, Entry::new(Kind::User, asked)).unwrap();
        let start = db::event(conn, sid, Entry::new(Kind::Turn, "PROMPT").role("coordinator").with(json!({"takes": takes}))).unwrap();
        db::event(conn, sid, Entry::new(Kind::TurnEnd, "").role("coordinator").parent(start)).unwrap();
        db::event(conn, sid, Entry::new(Kind::Answer, answer).role("coordinator").parent(start)).unwrap();
    }

    #[test]
    fn review_w_unfinished_crew_turn_never_uploads() {
        use crate::crew::db::{self, Entry, Kind};
        use crate::crew::def::{COORDINATOR, CrewDef};
        use crate::crew::runner::Runner;

        let t = bound();
        fs::create_dir_all(t.folder("app")).unwrap();
        let runner = Runner::create(Store::open(&t.paths.db).unwrap(), &t.paths, CrewDef::built_in(), "default", None, &t.folder("app")).unwrap();
        let sid = runner.session().to_owned();
        drop(runner);
        let conn = &t.store.conn;
        let msg = db::event(conn, &sid, Entry::new(Kind::User, "unfinished")).unwrap();
        let start = db::event(conn, &sid, Entry::new(Kind::Turn, "t").role(COORDINATOR).with(json!({"takes": msg}))).unwrap();
        assert_eq!(t.flush_now_at(now_ms() + 60_000).sent, 0);
        assert!(t.requests().is_empty());
        db::event(conn, &sid, Entry::new(Kind::TurnEnd, "").role(COORDINATOR).parent(start)).unwrap();
        db::event(conn, &sid, Entry::new(Kind::Answer, "finished").role(COORDINATOR).parent(start)).unwrap();
        assert_eq!(t.flush_at(now_ms()).sent, 0);
        assert_eq!(t.flush_at(now_ms() + 60_000).sent, 1);
        assert_eq!(t.server_texts_of(&sid).unwrap(), ["unfinished", "finished"]);
        // The next turn changes nothing on the server while a job of it runs, however long nothing happens.
        t.requests();
        let msg = db::event(conn, &sid, Entry::new(Kind::User, "SECOND")).unwrap();
        assert_eq!(t.flush_at(now_ms() + 60_000).sent, 0);
        let start = db::event(conn, &sid, Entry::new(Kind::Turn, "t").role(COORDINATOR).with(json!({"takes": msg}))).unwrap();
        db::event(conn, &sid, Entry::new(Kind::Job, "j").role("executor").job(Some(1))).unwrap();
        db::add_job(conn, &sid, 1, &crate::crew::flow::NewJob { role: "executor".into(), instruction: "j".into(), files: vec![] }).unwrap();
        db::set_job(conn, &sid, 1, db::JobState::Runs).unwrap();
        db::event(conn, &sid, Entry::new(Kind::TurnEnd, "").role(COORDINATOR).parent(start)).unwrap();
        conn.execute("UPDATE crews SET status='works' WHERE session_id=?1", [&sid]).unwrap();
        assert_eq!(t.flush_now_at(now_ms() + 60_000).sent, 0);
        // The job is done, but the Coordinator has not answered.
        db::set_job(conn, &sid, 1, db::JobState::Done).unwrap();
        assert_eq!(t.flush_now_at(now_ms() + 60_000).sent, 0);
        assert!(t.requests().is_empty());
        db::event(conn, &sid, Entry::new(Kind::Answer, "both").role(COORDINATOR)).unwrap();
        conn.execute("UPDATE crews SET status='idle' WHERE session_id=?1", [&sid]).unwrap();
        assert_eq!(t.flush_at(now_ms() + 60_000).sent, 1);
        assert!(t.server_texts_of(&sid).unwrap()[3].contains("both"));
    }

    #[test]
    fn review_w_crew_conversion_preserves_native_prefix() {
        use crate::crew::def::CrewDef;
        use crate::crew::runner::Runner;

        let mut t = team();
        t.store.conn.execute("UPDATE sessions SET cwd=?2 WHERE id=?1", params![t.sid, t.dir.path().to_str().unwrap()]).unwrap();
        assert_eq!(t.flush().sent, 1);
        let prefix = t.server_texts().unwrap();
        let runner = Runner::create(Store::open(&t.paths.db).unwrap(), &t.paths, CrewDef::built_in(),
            "default", Some(&t.sid), t.dir.path()).unwrap();
        drop(runner);
        t.flush_now_at(now_ms());
        assert_eq!(t.server_texts().unwrap(), prefix);
        // The Coordinator goes on in the same transcript: its prompts are not the user's dialog.
        t.add(ItemKind::User, "PROMPT", now_ms() + 1_000);
        t.add(ItemKind::Assistant, "SAID", now_ms() + 2_000);
        crew_turn(&t.store.conn, &t.sid, "continue it", "continued");
        assert_eq!(t.flush_now_at(now_ms()).sent, 1);
        assert_eq!(t.server_texts().unwrap(), [prefix[0].as_str(), "continue it", "continued"]);
        assert_eq!(t.requests().last().unwrap().2["from_turn"], 1);
    }

    #[test]
    fn w5_converted_session_keeps_rewritten_untimed_prefix() {
        use crate::crew::def::CrewDef;
        use crate::crew::runner::Runner;

        let mut t = team();
        t.store.conn.execute("UPDATE sessions SET cwd=?2 WHERE id=?1", params![t.sid, t.dir.path().to_str().unwrap()]).unwrap();
        t.add(ItemKind::Assistant, "it is the beak", 1_700_000_000_000);
        // As an agent that writes no times: the first of them has none before it either.
        t.store.conn.execute("UPDATE items SET ts=NULL", []).unwrap();
        t.flush_now_at(now_ms());
        let prefix = t.server_texts().unwrap();
        assert_eq!(prefix, ["find the pelican bug", "it is the beak"]);
        drop(Runner::create(Store::open(&t.paths.db).unwrap(), &t.paths, CrewDef::built_in(), "default", Some(&t.sid), t.dir.path()).unwrap());
        t.flush_now_at(now_ms());
        assert_eq!(t.server_texts().unwrap(), prefix);
        t.store.conn.execute("DELETE FROM items WHERE segment_id=?1", [&t.segment]).unwrap();
        t.add(ItemKind::User, "rewritten", 0);
        // What the Coordinator's agent writes has no times either, and is not part of it.
        t.add(ItemKind::User, "PROMPT", 0);
        t.add(ItemKind::Assistant, "SAID", 0);
        t.store.conn.execute("UPDATE items SET ts=NULL", []).unwrap();
        crew_turn(&t.store.conn, &t.sid, "continue it", "continued");
        assert_eq!(t.flush_now_at(now_ms()).sent, 1);
        assert_eq!(t.server_texts().unwrap(), ["find the pelican bug", "it is the beak", "continue it", "continued"]);
        crew_turn(&t.store.conn, &t.sid, "and more", "done");
        assert_eq!(t.flush_now_at(now_ms()).sent, 1);
        assert_eq!(t.server_texts().unwrap().len(), 6);
    }

    #[test]
    fn review_w2_an_unfinished_message_is_in_no_title_or_summary() {
        use crate::crew::db::{self, Entry, Kind};
        use crate::crew::def::CrewDef;
        use crate::crew::runner::Runner;

        let t = team();
        let folder = t.dir.path().to_str().unwrap();
        t.store.conn.execute("UPDATE sessions SET cwd=?2, title=?3 WHERE id=?1", params![t.sid, folder, crate::launch::PLACEHOLDER_TITLE]).unwrap();
        assert_eq!(t.flush().sent, 1);
        drop(Runner::create(Store::open(&t.paths.db).unwrap(), &t.paths, CrewDef::built_in(), "default", Some(&t.sid), t.dir.path()).unwrap());
        // The runner names the session after the message as soon as it takes it.
        let conn = &t.store.conn;
        let msg = db::event(conn, &t.sid, Entry::new(Kind::User, "buy the PENGUIN company")).unwrap();
        let start = db::event(conn, &t.sid, Entry::new(Kind::Turn, "t").role("coordinator").with(json!({"takes": msg}))).unwrap();
        t.store.sync_title(&t.sid, "buy the PENGUIN company").unwrap();
        t.requests();
        assert_eq!(t.flush_now_at(now_ms()).sent, 1);
        let put = t.requests().pop().unwrap().2;
        assert!(!put.to_string().contains("PENGUIN"), "{put}");
        assert!(put["title"] == "find the pelican bug" && put["summary"].as_str().unwrap().contains("find the pelican bug"), "{put}");
        // Finished, it is part of the turns; the title is still the session's own.
        db::event(conn, &t.sid, Entry::new(Kind::TurnEnd, "").role("coordinator").parent(start)).unwrap();
        db::event(conn, &t.sid, Entry::new(Kind::Answer, "bought").role("coordinator").parent(start)).unwrap();
        assert_eq!(t.flush_now_at(now_ms()).sent, 1);
        assert_eq!(t.requests().pop().unwrap().2["title"], "find the pelican bug");
        assert_eq!(t.server_texts().unwrap().len(), 3);
    }

    #[test]
    fn a_crew_with_nothing_finished_leaves_the_server_copy() {
        use crate::crew::def::CrewDef;
        use crate::crew::runner::Runner;

        let t = team();
        t.store.conn.execute("UPDATE sessions SET cwd=?2 WHERE id=?1", params![t.sid, t.dir.path().to_str().unwrap()]).unwrap();
        assert_eq!(t.flush().sent, 1);
        drop(Runner::create(Store::open(&t.paths.db).unwrap(), &t.paths, CrewDef::built_in(), "default", Some(&t.sid), t.dir.path()).unwrap());
        // The index lost the dialog, such as in a run that reads the transcript anew.
        t.store.conn.execute("DELETE FROM items", []).unwrap();
        assert_eq!(t.flush_now_at(now_ms()).sent, 1);
        assert_eq!(t.requests().last().unwrap().2["from_turn"], 1);
        assert_eq!(t.server_texts().unwrap(), ["find the pelican bug"]);
    }

    #[test]
    fn crew_in_a_team_folder_is_shared_read_only() {
        use crate::crew::db::{self, Entry, JobState, Kind as CrewKind, Seen};
        use crate::crew::def::{COORDINATOR, CrewDef};
        use crate::crew::flow::NewJob;
        use crate::crew::record::ChangedFile;
        use crate::crew::report::{FailedCommand, Outcome, Report};
        use crate::crew::runner::Runner;

        let t = bound();
        set_up(&t);
        let app = t.folder("app");
        let runner = Runner::create(Store::open(&t.paths.db).unwrap(), &t.paths, CrewDef::built_in(), "default", None, &app).unwrap();
        let sid = runner.session().to_owned();
        drop(runner);

        let now = now_ms();
        let conn = &t.store.conn;
        t.store.rename_session(&sid, "Add dark mode").unwrap();
        let u1 = db::event(conn, &sid, Entry::new(CrewKind::User, "Add dark mode to the UI")).unwrap();
        let turn = db::event(conn, &sid, Entry::new(CrewKind::Turn, "Add dark mode").role(COORDINATOR).with(json!({"takes": u1}))).unwrap();
        db::event(conn, &sid, Entry::new(CrewKind::Said, "ROLE_SECRET_PROGRESS_TEXT").role("executor")).unwrap();
        db::event(conn, &sid, Entry::new(CrewKind::Job, "implement dark mode").role("executor").job(Some(1))).unwrap();
        db::add_job(conn, &sid, 1, &NewJob { role: "executor".into(), instruction: "implement dark mode".into(), files: vec![] }).unwrap();
        db::set_job(conn, &sid, 1, JobState::Partial).unwrap();
        let mut seen = Seen::default();
        seen.facts.changed.push(ChangedFile { path: app.join("src/theme.rs"), status: 'M', added: 5, removed: 1 });
        seen.facts.outside.push(t.paths.home.join(".config/unrelated.toml"));
        seen.facts.failed.push(FailedCommand {
            line: "cargo clippy".into(), exit: 1, tail: "COMMAND_OUTPUT_MUST_NOT_LEAK".into(),
            cwd: app.clone(), refused: false, passed_later: None,
        });
        db::set_seen(conn, &sid, 1, &seen).unwrap();
        db::set_report(conn, &sid, 1, &Report {
            status: Outcome::Partial,
            did: "FULL_ROLE_REPORT_TEXT_MUST_NOT_LEAK".into(),
            not_done: vec!["update docs".into()],
            why: "clippy failed".into(),
            checks: vec!["CHECK_DETAIL_MUST_NOT_LEAK".into()],
            waits_for: vec![],
        }).unwrap();
        db::event(conn, &sid, Entry::new(CrewKind::Changes, "+diff --git a/src/theme.rs\n+DIFF_BODY_MUST_NOT_LEAK").role("executor").job(Some(1))).unwrap();
        db::event(conn, &sid, Entry::new(CrewKind::Answer, "Dark mode is wired up; clippy still fails.").role(COORDINATOR)).unwrap();
        db::event(conn, &sid, Entry::new(CrewKind::TurnEnd, "").role(COORDINATOR).parent(turn)).unwrap();

        // Queued by Runner::create in the bound folder; flushing shares it through the same outbox.
        assert_eq!(t.queued(), [(sid.clone(), "shared".to_string())]);
        let flushed = t.flush_at(now + 60_000);
        assert_eq!(flushed.sent, 1, "problems: {:?}", flushed.problems);

        let sent = t.requests();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "PUT");
        assert!(sent[0].2["crew"].is_object(), "PUT body must include crew object: {}", sent[0].2);
        let wire = sent[0].2.to_string();
        for must in ["Add dark mode to the UI", "Dark mode is wired up", "Executor", "Codex", "partial", "src/theme.rs", "cargo failed with exit 1", "1 open point"] {
            assert!(wire.contains(must), "missing {must} in {wire}");
        }
        for forbidden in ["ROLE_SECRET_PROGRESS_TEXT", "FULL_ROLE_REPORT_TEXT_MUST_NOT_LEAK", "COMMAND_OUTPUT_MUST_NOT_LEAK",
            "DIFF_BODY_MUST_NOT_LEAK", "CHECK_DETAIL_MUST_NOT_LEAK", "unrelated.toml",
            "update docs", "clippy failed", "cargo clippy"] {
            assert!(!wire.contains(forbidden), "leaked {forbidden} in {wire}");
        }

        // A secret in the crew's conversation blocks upload under strict policy.
        let secret = format!("{}{}", "ghp_", "0123456789abcdefghijklmnopqrstuvwxyz");
        crew_turn(conn, &sid, &format!("use {secret}"), "no");
        let blocked = t.flush_at(now + 120_000);
        assert_eq!(blocked.sent, 0);
        assert_eq!(t.store.session(&sid).unwrap().sync_status, "secret_blocked");
        assert!(!t.requests().iter().any(|r| r.2.to_string().contains(&secret)));

        // A teammate pulls the workspace, sees the crew read-only, and continues it as an own session with a handoff.
        t.hub.lock().unwrap().serve_detail = true;
        let peer_dir = tempfile::tempdir().unwrap();
        let peer_paths = Paths::with_home(peer_dir.path());
        peer_paths.ensure().unwrap();
        let peer_store = Store::open(&peer_paths.db).unwrap();
        let mut peer_cfg = t.cfg.clone();
        peer_cfg.workspaces.remote[0].role = "ro".into();
        crate::config::save_remote_workspace(&peer_paths, &peer_cfg.workspaces.remote[0]).unwrap();
        workspace::test_join(&peer_paths, "eng", "server", "bob");
        let reps = workspace::sync_all_workspaces(&peer_store, &peer_paths, &peer_cfg, Some("eng")).unwrap();
        assert_eq!(reps[0].sessions_synced, 1);
        let cached = peer_store.list_shared_sessions_cache(Some("eng")).unwrap();
        assert_eq!(cached.len(), 1);
        let listed = workspace::list_remote_sessions_readonly(&peer_paths, "eng", None).unwrap();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].is_crew);
        let readonly = workspace::fetch_remote_session_readonly(&peer_paths, "eng", &cached[0].id).unwrap();
        assert!(readonly.crew.is_some());
        let peer_proj = peer_dir.path().join("proj");
        fs::create_dir_all(&peer_proj).unwrap();
        for agent in AgentKind::ALL { fs::create_dir_all(peer_paths.agent_root(agent)).unwrap(); }
        crate::setup::apply(&peer_paths, &crate::setup::plan(&peer_paths, &AgentKind::ALL, false).unwrap()).unwrap();
        let plan = open::plan_teammate(&peer_paths, &peer_cfg, &cached[0], AgentKind::Claude, &peer_proj, Some("continue")).unwrap();
        open::start(&peer_paths, &peer_store, &peer_cfg, &plan, (24, 80), |_, cwd| Ok(crate::running::tests::info("h2", None, plan.agent, cwd))).unwrap();
        let own = peer_store.session(plan.session.as_deref().unwrap()).unwrap();
        assert!(!peer_store.is_crew_session(&own.id).unwrap());
        let segs = peer_store.session_segments(&own.id).unwrap();
        assert_eq!(crate::teammate::line_of(&segs).as_deref(), Some("continues Add dark mode by alice"));
        let ho = crate::handoff::build(&peer_store, plan.link.as_deref().unwrap(), &crate::memory::privacy::Scrubber::new(&[]), 24 * 1024).unwrap();
        assert!(ho.text.contains("Dark mode is wired up") && ho.text.contains("src/theme.rs"));

        // Making the crew private withdraws it from the server like an ordinary session.
        make_private(&t.store, &sid).unwrap();
        let removed = t.flush_at(now + 180_000);
        assert_eq!(removed.removed, 1);
        assert!(t.hub.lock().unwrap().sessions.is_empty());
    }
}
