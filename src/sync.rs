//! The team queue: the only way a session is uploaded (design section 8).
//!
//! An outbox row says what the server should hold ("shared" or "removed"), never a copy of the
//! text: `flush` builds it from the index at that moment and filters it. `rev` grows with every
//! change of the wish or the dialog and is kept after the upload, so the server can tell an old
//! request from a new one.

use crate::config::{Config, Paths};
use crate::memory::resolve_project;
use crate::model::{ItemKind, now_ms};
use crate::store::{NOT_HERE, SessionRow, Store};
use crate::workspace::{self, WorkspaceRuntimeMeta};
use crate::ingest;
use anyhow::{Context, Result};
use frag_privacy::{Firewall, ScanPolicy};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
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

/// What a queue row is about. Notes are still published directly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Session,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Session => "session",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Want {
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
    destination: Option<Destination>,
    /// The server the wish is about, also before anything was sent.
    server: Option<String>,
    /// The server a session that is `NOT_HERE` was shared with.
    from: Option<String>,
    /// The server's id of the copy.
    snapshot: Option<String>,
    /// Copies other accounts or servers hold since the workspace was joined again. Only they can remove them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    others: Vec<Other>,
    /// A hash of each turn the server surely holds.
    turns: Vec<String>,
    /// The state of the dialog `rev` stands for.
    print: String,
    /// The state the secret filter refused.
    blocked: String,
}

/// What the queue knew of a copy when another account or server took its place.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Other {
    rev: i64,
    /// Its removal was confirmed.
    gone: bool,
    sent: Sent,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Destination {
    url: String,
    actor: String,
}

impl Destination {
    pub(crate) fn new(url: &str, actor: &str) -> Self {
        Self { url: url.trim_end_matches('/').into(), actor: actor.to_string() }
    }

    fn label(&self) -> String {
        format!("{} at {}", self.actor, self.url)
    }
}

fn may_have_copy(sent: &Sent) -> bool {
    sent.rev > 0 || sent.put_sent
}

fn needs_removal(rev: i64, sent: &Sent) -> bool {
    may_have_copy(sent) && sent.rev < rev
}

/// Makes `now` the account the queue of `ws` sends to. What another one was sent stays with its session; what `now`
/// was sent before counts again. Another server may belong to other people: what was not shared there stays here until
/// the user shares it again.
pub(crate) fn change_identity(store: &Store, ws: &str, now: &Destination) -> Result<()> {
    let tx = store.immediate_tx()?;
    change_rows(&tx, ws, now)?;
    tx.commit()?;
    Ok(())
}

/// The same inside the transaction of a join. A wish that was never sent was about the server joined until now.
pub(crate) fn joined(conn: &rusqlite::Connection, ws: &str, previous_url: Option<&str>, now: &Destination) -> Result<()> {
    if let Some(url) = previous_url {
        conn.execute(
            "UPDATE outbox SET sent_json=json_set(sent_json,'$.server',?2) WHERE workspace=?1 AND kind='session'
             AND json_extract(sent_json,'$.server') IS NULL AND json_extract(sent_json,'$.destination.url') IS NULL",
            params![ws, url.trim_end_matches('/')],
        )?;
    }
    change_rows(conn, ws, now)
}

fn change_rows(conn: &rusqlite::Connection, ws: &str, now: &Destination) -> Result<()> {
    let mut st = conn.prepare("SELECT key FROM outbox WHERE workspace=?1 AND kind='session'")?;
    for key in st.query_map([ws], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()? {
        let Some(mut row) = row(conn, ws, &key)? else { continue };
        let server = row.sent.server.take().or_else(|| row.sent.destination.as_ref().map(|d| d.url.clone()));
        let known = server.as_deref() == Some(now.url.as_str());
        let earlier = row.sent.others.iter().position(|o| o.sent.destination.as_ref() == Some(now));
        let swap = match &row.sent.destination {
            Some(saved) => saved != now,
            None => !may_have_copy(&row.sent) && earlier.is_some(),
        };
        if known && !swap { continue; }
        let mut from = row.sent.from.take();
        if row.want == Want::Shared && let Some(old) = server.filter(|_| !known) {
            let held = conn.query_row("SELECT sync_status=?2 FROM sessions WHERE id=?1", params![key, NOT_HERE], |r| r.get(0))
                .optional()?.unwrap_or(false);
            let back = held && from.as_deref() == Some(now.url.as_str())
                || row.sent.others.iter().any(|o| !o.gone && o.sent.destination.as_ref().is_some_and(|d| d.url == now.url));
            if back {
                from = None;
            } else if !held {
                from = Some(old);
            }
            if back == held {
                let status = if back { "" } else { NOT_HERE };
                conn.execute("UPDATE sessions SET sync_status=?2 WHERE id=?1 AND share_mode!='private'", params![key, status])?;
            }
        }
        if !swap {
            (row.sent.server, row.sent.from) = (Some(now.url.clone()), from);
            row.sent.blocked.clear();
            conn.execute(
                "UPDATE outbox SET sent_json=?3 WHERE workspace=?1 AND kind='session' AND key=?2",
                params![ws, key, serde_json::to_string(&row.sent)?],
            )?;
            continue;
        }
        let mut others = std::mem::take(&mut row.sent.others);
        let earlier = earlier.map(|i| others.remove(i));
        if may_have_copy(&row.sent) {
            if row.sent.snapshot.is_none() {
                row.sent.snapshot = conn.query_row("SELECT remote_snap_id FROM sessions WHERE id=?1", [&key], |r| r.get(0))
                    .optional()?.flatten();
            }
            let gone = row.want == Want::Removed && !needs_removal(row.rev, &row.sent);
            others.push(Other { rev: row.rev, gone, sent: row.sent });
        }
        let (rev, mut sent) = match earlier {
            Some(o) if row.want == Want::Removed && !o.gone => (o.rev.max(o.sent.rev + 1), o.sent),
            Some(o) => (o.rev, o.sent),
            // The same account behind a new address may find its copy there: above what that one has.
            None => {
                let same = others.iter().filter(|o| o.sent.destination.as_ref().is_some_and(|d| d.actor == now.actor));
                (same.map(|o| o.rev).max().unwrap_or(0) + 1, Sent::default())
            }
        };
        (sent.others, sent.server, sent.from) = (others, Some(now.url.clone()), from);
        sent.blocked.clear();
        conn.execute("UPDATE sessions SET remote_snap_id=?2 WHERE id=?1", params![key, sent.snapshot])?;
        conn.execute(
            "UPDATE outbox SET rev=?3, sent_json=?4, next_at=0, tries=0, last_error=NULL
             WHERE workspace=?1 AND kind='session' AND key=?2",
            params![ws, key, rev, serde_json::to_string(&sent)?],
        )?;
    }
    Ok(())
}

/// The joined server is the one at `url`, too: what was shared there goes on.
fn same_server(conn: &rusqlite::Connection, ws: &str, url: &str) -> Result<()> {
    conn.execute(
        "UPDATE sessions SET sync_status='' WHERE sync_status=?3 AND id IN
         (SELECT key FROM outbox WHERE workspace=?1 AND kind='session' AND want='shared' AND json_extract(sent_json,'$.from')=?2)",
        params![ws, url, NOT_HERE],
    )?;
    Ok(())
}

/// The server that gave the id `snapshot` to an earlier copy of this session.
fn server_of(sent: &Sent, snapshot: &str) -> Option<String> {
    sent.others.iter().find(|o| o.sent.snapshot.as_deref() == Some(snapshot))
        .and_then(|o| o.sent.destination.as_ref()).map(|d| d.url.clone())
}

/// The server showed the copy `snapshot` to the account that sent it, at another address: the copy is this row's own.
fn same_copy(conn: &rusqlite::Connection, ws: &str, key: &str, now: &Destination, snapshot: &str) -> Result<()> {
    let Some(mut row) = row(conn, ws, key)? else { return Ok(()) };
    let Some(i) = row.sent.others.iter().position(|o| {
        !o.gone && o.sent.snapshot.as_deref() == Some(snapshot)
            && o.sent.destination.as_ref().is_some_and(|d| d.actor == now.actor)
    }) else { return Ok(()) };
    let other = row.sent.others.remove(i);
    if !may_have_copy(&row.sent) {
        row.rev = if row.want == Want::Removed { other.sent.rev + 1 } else { other.rev };
        row.sent = Sent { destination: Some(now.clone()), server: Some(now.url.clone()), from: None, others: row.sent.others, ..other.sent };
        conn.execute("UPDATE sessions SET remote_snap_id=?2 WHERE id=?1 AND share_mode!='private'", params![key, snapshot])?;
    }
    conn.execute(
        "UPDATE outbox SET rev=?3, sent_json=?4 WHERE workspace=?1 AND kind='session' AND key=?2",
        params![ws, key, row.rev, serde_json::to_string(&row.sent)?],
    )?;
    Ok(())
}

struct Row {
    want: Want,
    rev: i64,
    sent: Sent,
    next_at: i64,
}

/// Records what the server should hold. The newest wish wins and is tried at once. A private
/// session never enters the queue: `share` says otherwise first.
pub fn want(store: &Store, ws: &str, kind: Kind, key: &str, want: Want) -> Result<()> {
    let private: bool = store.conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1 AND share_mode='private')",
        [key],
        |r| r.get(0),
    )?;
    if want == Want::Shared && private {
        return Ok(());
    }
    store.conn.execute(
        "INSERT INTO outbox (workspace, kind, key, want, rev) VALUES (?1,?2,?3,?4,1)
         ON CONFLICT(workspace, kind, key) DO UPDATE SET
           rev = rev + (want != excluded.want), want = excluded.want, next_at = 0, tries = 0, last_error = NULL",
        params![ws, kind.as_str(), key, want.as_str()],
    )?;
    Ok(())
}

/// Gives a session to a team and queues its upload.
pub fn share(store: &Store, key: &str, ws: &str) -> Result<()> {
    store.set_session_workspace(key, ws, "ro")?;
    store.set_session_sync_status(key, "")?;
    want(store, ws, Kind::Session, key, Want::Shared)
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

/// The team that is to have a session.
pub(crate) fn shared_with(store: &Store, key: &str) -> Result<Option<String>> {
    Ok(store.conn.query_row(
        "SELECT o.workspace FROM outbox o JOIN sessions s ON s.id=o.key
         WHERE o.kind='session' AND o.key=?1 AND o.want='shared' AND s.share_mode!='private' AND s.sync_status!=?2",
        params![key, NOT_HERE],
        |r| r.get(0),
    ).optional()?)
}

/// Queues the removal of a session from every workspace it was queued for.
pub fn withdraw(store: &Store, key: &str) -> Result<()> {
    let mut st = store.conn.prepare("SELECT workspace FROM outbox WHERE kind='session' AND key=?1")?;
    let workspaces = st.query_map([key], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    for ws in workspaces {
        want(store, &ws, Kind::Session, key, Want::Removed)?;
    }
    Ok(())
}

/// A pull found a server copy of a session whose local wish is private.
pub(crate) fn withdraw_restored(
    store: &Store, ws: &crate::config::RemoteWorkspaceCfg, actor: &str,
    key: &str, remote_rev: i64, snapshot: &str, current_actor: Option<&str>,
) -> Result<bool> {
    let tx = store.immediate_tx()?;
    let destination = Destination::new(&ws.url, actor);
    // No other server knows this id.
    if let Some(url) = row(&tx, &ws.name, key)?.and_then(|row| server_of(&row.sent, snapshot)) {
        same_server(&tx, &ws.name, &url)?;
    }
    if Some(actor) == current_actor {
        same_copy(&tx, &ws.name, key, &destination, snapshot)?;
    }
    let previous = row(&tx, &ws.name, key)?;
    let known_snapshot: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1 AND remote_snap_id=?2)",
        params![key, snapshot], |r| r.get(0),
    )?;
    let owned = match previous.as_ref().and_then(|row| row.sent.destination.as_ref()) {
        Some(old) => old == &destination,
        None => Some(actor) == current_actor || known_snapshot,
    };
    let private: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1 AND share_mode='private')",
        [key], |r| r.get(0),
    )?;
    let withdraw = owned && (private || previous.as_ref().is_some_and(|row| row.want == Want::Removed));
    if owned && !withdraw && known_snapshot
        && let Some(row) = previous.as_ref().filter(|row| row.sent.destination.is_none())
    {
        tx.execute(
            "UPDATE outbox SET sent_json=json_set(sent_json,'$.destination',json(?4))
             WHERE workspace=?1 AND kind='session' AND key=?2 AND rev=?3",
            params![ws.name, key, row.rev, serde_json::to_string(&destination)?],
        )?;
    }
    if withdraw {
        // Keep the sent fingerprint/revision when rediscovering a restored copy.
        let rev = remote_rev.max(previous.as_ref().map_or(0, |row| row.rev)).saturating_add(1);
        let mut saved = previous.map_or_else(Sent::default, |row| row.sent);
        saved.put_sent = true;
        saved.destination = Some(destination);
        tx.execute(
            "INSERT INTO outbox (workspace, kind, key, want, rev, sent_json)
             VALUES (?1,'session',?2,'removed',?3,?4)
             ON CONFLICT(workspace, kind, key) DO UPDATE SET
                 want='removed', rev=excluded.rev, next_at=0, sent_json=excluded.sent_json",
            params![ws.name, key, rev, serde_json::to_string(&saved)?],
        )?;
        tx.execute("DELETE FROM shared_sessions_cache WHERE workspace=?1 AND id=?2", params![ws.name, snapshot])?;
    }
    tx.commit()?;
    Ok(withdraw)
}

/// True when a session was ever queued for the team.
pub fn any_shared(store: &Store, ws: &str) -> Result<bool> {
    Ok(store.conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM outbox WHERE workspace=?1 AND want='shared'
         AND key NOT IN (SELECT id FROM sessions WHERE sync_status=?2))",
        params![ws, NOT_HERE],
        |r| r.get(0),
    )?)
}

/// Why the server does not hold what was last asked for, or `None` when it does.
pub fn waiting(store: &Store, ws: &str, key: &str) -> Result<Option<String>> {
    let Some(row) = row(&store.conn, ws, key)? else { return Ok(None) };
    if row.sent.rev >= row.rev {
        return Ok(None);
    }
    let error: Option<String> = store.conn.query_row(
        "SELECT last_error FROM outbox WHERE workspace=?1 AND kind='session' AND key=?2",
        params![ws, key],
        |r| r.get(0),
    )?;
    Ok(Some(error.unwrap_or_else(|| "it is sent after 10 quiet seconds".into())))
}

/// What the secret filter found in a session it keeps local.
pub fn blocked_reason(store: &Store, ws: &str, key: &str) -> Result<Option<String>> {
    Ok(store
        .conn
        .query_row(
            "SELECT last_error FROM outbox WHERE workspace=?1 AND kind='session' AND key=?2",
            params![ws, key],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten())
}

/// True when the periodic sync of a workspace should run.
pub fn due(meta: &WorkspaceRuntimeMeta, mins: u32, now: i64) -> bool {
    mins > 0 && meta.auth_error.is_none() && meta.last_synced_at.is_none_or(|at| now - at >= i64::from(mins) * 60_000)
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
    destination: Option<Destination>,
    /// Held by an account or server that is not the joined one any more.
    left: bool,
}

pub(crate) fn pending_withdrawals(conn: &rusqlite::Connection, ws: &str) -> Result<Vec<PendingRemoval>> {
    let mut st = conn.prepare(
        "SELECT key, rev, sent_json FROM outbox WHERE workspace=?1 AND kind='session' AND want='removed' ORDER BY key",
    )?;
    let mut pending = Vec::new();
    for row in st.query_map([ws], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?)))? {
        let (key, rev, sent_json) = row?;
        let sent: Sent = serde_json::from_str(&sent_json)?;
        let own = needs_removal(rev, &sent);
        for other in sent.others.into_iter().filter(|o| !o.gone) {
            pending.push(PendingRemoval { key: key.clone(), rev: other.rev, destination: other.sent.destination, left: true });
        }
        if own {
            pending.push(PendingRemoval { key, rev, destination: sent.destination, left: false });
        }
    }
    Ok(pending)
}

/// The withdrawals that wait for an account or server that is not the joined one.
pub(crate) fn left_behind(conn: &rusqlite::Connection, ws: &str) -> Result<Vec<PendingRemoval>> {
    Ok(pending_withdrawals(conn, ws)?.into_iter().filter(|row| row.left).collect())
}

/// How many sessions `pending` is about.
pub(crate) fn withdrawn_sessions(pending: &[PendingRemoval]) -> usize {
    pending.iter().map(|row| &row.key).collect::<std::collections::BTreeSet<_>>().len()
}

pub(crate) fn withdrawal_identities(pending: &[PendingRemoval]) -> String {
    pending.iter().map(|row| row.destination.as_ref().map_or_else(
        || "unknown original account".into(), Destination::label,
    )).collect::<std::collections::BTreeSet<_>>().into_iter().collect::<Vec<_>>().join(", ")
}

pub(crate) fn withdrawal_actors(pending: &[PendingRemoval]) -> String {
    pending.iter().map(|row| row.destination.as_ref().map_or("unknown account", |dest| dest.actor.as_str()))
        .collect::<std::collections::BTreeSet<_>>().into_iter().collect::<Vec<_>>().join(", ")
}

pub(crate) fn check_join_identity(
    conn: &rusqlite::Connection, ws: &str, url: &str, actor: &str, previous: Option<(&str, &str)>,
) -> Result<()> {
    let incoming = Destination::new(url, actor);
    let unchanged = previous.is_some_and(|(url, actor)| Destination::new(url, actor) == incoming);
    let pending = pending_withdrawals(conn, ws)?;
    // What an earlier account left does not hold back this one: no join could remove all of it.
    let mismatched: Vec<_> = pending.into_iter().filter(|row| {
        !row.left && row.destination.as_ref().map_or(!unchanged, |dest| dest != &incoming)
    }).collect();
    if !mismatched.is_empty() {
        anyhow::bail!("workspace '{ws}' has pending withdrawals requiring {}", withdrawal_identities(&mismatched));
    }
    Ok(())
}

#[cfg(test)]
pub fn pending_removals(store: &Store, ws: &str) -> Result<usize> {
    Ok(pending_withdrawals(&store.conn, ws)?.len())
}

/// Reports whether a private session still has an unconfirmed removal from `ws`, and why if failed.
pub fn removal_state(store: &Store, paths: &Paths, ws: &str, key: &str) -> Result<Option<RemovalState>> {
    let Some(row) = row(&store.conn, ws, key)? else { return Ok(None) };
    if row.want != Want::Removed {
        return Ok(None);
    }
    let left: Vec<_> = left_behind(&store.conn, ws)?.into_iter().filter(|row| row.key == key).collect();
    let own = if needs_removal(row.rev, &row.sent) { own_removal(store, paths, ws, key)? } else { None };
    if left.is_empty() {
        return Ok(own);
    }
    let left = format!("only {} can remove it", withdrawal_identities(&left));
    Ok(Some(RemovalState::Failed(match own {
        Some(RemovalState::Failed(why)) => format!("{}; {left}", why.trim_end_matches('.')),
        _ => left,
    })))
}

fn own_removal(store: &Store, paths: &Paths, ws: &str, key: &str) -> Result<Option<RemovalState>> {
    let last_error: Option<String> = store.conn.query_row(
        "SELECT last_error FROM outbox WHERE workspace=?1 AND kind='session' AND key=?2",
        params![ws, key],
        |r| r.get(0),
    )?;
    if let Some(err) = last_error.filter(|s| !s.trim().is_empty()) {
        return Ok(Some(RemovalState::Failed(err)));
    }
    let meta = workspace::load_workspace_state(paths, ws);
    if let Some(auth_err) = meta.auth_error.filter(|s| !s.trim().is_empty()) {
        return Ok(Some(RemovalState::Failed(auth_err)));
    }
    Ok(Some(RemovalState::Pending))
}

/// Sends what is queued for `ws`. Blocks on the network: never call it on the drawing thread.
pub fn flush(store: &Store, paths: &Paths, cfg: &Config, ws: &str) -> Result<Flushed> {
    flush_at(store, paths, cfg, ws, now_ms(), false)
}

/// Explicit sync: retries queued removals and shares immediately, bypassing backoff and quiet waits.
pub fn flush_now(store: &Store, paths: &Paths, cfg: &Config, ws: &str) -> Result<Flushed> {
    flush_at(store, paths, cfg, ws, now_ms(), true)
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

fn flush_at(store: &Store, paths: &Paths, _cfg: &Config, ws: &str, now: i64, force: bool) -> Result<Flushed> {
    let mut out = Flushed::default();
    let lock = workspace_lock(paths, ws)?;
    // Who asked waits a moment; a background round comes again.
    if !(if force { lock.wait()? } else { lock.free()? }) {
        out.busy = true;
        return Ok(out);
    }
    // Read the endpoint and credentials under the same lock used to replace them.
    let live_cfg = Config::load(paths)?;
    let (remote, token) = workspace::find_remote_and_token(paths, &live_cfg, ws)?;
    let meta = workspace::load_workspace_state(paths, ws);
    if !force && let Some(why) = &meta.auth_error {
        out.stopped = Some(why.clone());
        return Ok(out);
    }
    if let Some(actor) = &meta.actor {
        change_identity(store, ws, &Destination::new(&remote.url, actor))?;
    }
    for row in left_behind(&store.conn, ws)? {
        let whose = withdrawal_identities(std::slice::from_ref(&row));
        out.problems.push(format!("{}: its withdrawal requires original account {whose}", short(&row.key)));
    }
    let mut st = store.conn.prepare("SELECT key FROM outbox WHERE workspace=?1 AND kind='session' ORDER BY rowid")?;
    let keys = st.query_map([ws], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let queue = Queue { store, paths, cfg: &live_cfg, ws, remote, token: &token, meta: &meta, now, force };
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

fn row(conn: &rusqlite::Connection, ws: &str, key: &str) -> Result<Option<Row>> {
    Ok(conn
        .query_row(
            "SELECT want, rev, sent_json, next_at FROM outbox WHERE workspace=?1 AND kind='session' AND key=?2",
            params![ws, key],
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
    cfg: &'a Config,
    ws: &'a str,
    remote: &'a crate::config::RemoteWorkspaceCfg,
    token: &'a str,
    meta: &'a WorkspaceRuntimeMeta,
    now: i64,
    force: bool,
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
    fn save(&self, key: &str, sent: &Sent) -> Result<()> {
        self.store.conn.execute(
            "UPDATE outbox SET sent_json=?3 WHERE workspace=?1 AND kind='session' AND key=?2",
            params![self.ws, key, serde_json::to_string(sent)?],
        )?;
        Ok(())
    }

    /// The server took the token again: forget that it once refused it.
    fn token_works(&self) -> Result<()> {
        if self.meta.auth_error.is_some() {
            let mut meta = workspace::load_workspace_state(self.paths, self.ws);
            meta.auth_error = None;
            workspace::save_workspace_state(self.paths, self.ws, meta)?;
        }
        Ok(())
    }

    /// The server confirmed a revision. Preserve a newer wish and keep it above that revision.
    fn done(&self, key: &str, request_rev: i64, server_rev: i64, sent: &mut Sent) -> Result<()> {
        sent.rev = server_rev;
        self.store.conn.execute(
            "UPDATE outbox SET sent_json=?5,
                 rev=CASE WHEN rev<=?3 THEN ?4 ELSE MAX(rev,?4+1) END,
                 tries=CASE WHEN rev<=?3 THEN 0 ELSE tries END,
                 next_at=CASE WHEN rev<=?3 THEN 0 ELSE next_at END,
                 last_error=CASE WHEN rev<=?3 THEN NULL ELSE last_error END
             WHERE workspace=?1 AND kind='session' AND key=?2",
            params![self.ws, key, request_rev, server_rev, serde_json::to_string(sent)?],
        )?;
        Ok(())
    }

    fn failed(&self, key: &str, rev: i64, why: &str, out: &mut Flushed) -> Result<i64> {
        let tries: i64 = self.store.conn.query_row(
            "SELECT tries FROM outbox WHERE workspace=?1 AND kind='session' AND key=?2",
            params![self.ws, key],
            |r| r.get(0),
        ).optional()?.unwrap_or(0);
        let wait = BACKOFF_MINS[(tries.max(0) as usize).min(BACKOFF_MINS.len() - 1)] * 60_000;
        self.store.conn.execute(
            "UPDATE outbox SET tries=tries+1, next_at=?4, last_error=?5 WHERE workspace=?1 AND kind='session' AND key=?2 AND rev=?3",
            params![self.ws, key, rev, self.now + wait, why],
        )?;
        out.problems.push(format!("{}: {why}", short(key)));
        Ok(self.now + wait)
    }

    /// The local rev must be higher than one the server has seen.
    fn raise(&self, key: &str, above: i64) -> Result<()> {
        self.store.conn.execute(
            "UPDATE outbox SET rev=MAX(rev, ?3 + 1) WHERE workspace=?1 AND kind='session' AND key=?2",
            params![self.ws, key, above],
        )?;
        Ok(())
    }

    fn send(&self, key: &str, tried_rev: &mut i64, out: &mut Flushed) -> Result<Next> {
        for _ in 0..ATTEMPTS {
            let Some(mut row) = row(&self.store.conn, self.ws, key)? else { return Ok(Next::Row) };
            *tried_rev = row.rev;
            if row.want == Want::Removed && !needs_removal(row.rev, &row.sent) {
                return Ok(Next::Row);
            }
            let destination = self.meta.actor.as_deref().map(|actor| Destination::new(&self.remote.url, actor));
            if let Some(saved) = row.sent.destination.as_ref().filter(|saved| Some(*saved) != destination.as_ref()) {
                anyhow::bail!("requires original account {}", saved.label());
            }
            if may_have_copy(&row.sent) && row.sent.destination.is_none() {
                anyhow::bail!("requires the unknown original account; sync the workspace to identify its server copy");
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
                    want(self.store, self.ws, Kind::Session, key, Want::Removed)?;
                    continue;
                }
                if session.sync_status == NOT_HERE {
                    return Ok(Next::Row);
                }
                let may_have_copy = may_have_copy(&row.sent);
                if session.hidden.is_some() && !may_have_copy {
                    return Ok(Next::Row);
                }
                let redact = session.redact_on_push || self.meta.secret_policy.eq_ignore_ascii_case("redact");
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
                    row.sent.destination = Some(destination.context("workspace actor is unknown; join the workspace again")?);
                    let mut body = json!({
                        "rev": row.rev, "title": u.title, "summary": u.summary, "agent": u.agent,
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
                    ("DELETE", json!({ "rev": row.rev, "actor": row.sent.destination.as_ref().map(|saved| saved.actor.as_str()) }))
                }
            };
            if !self.reserve(key, previous_rev, &row)? {
                continue;
            }
            *tried_rev = row.rev;

            let (status, reply) = match workspace::request(self.remote, self.token, method, &path, &body) {
                Ok(answer) => answer,
                Err(_) if workspace::request_cancelled() => return Ok(Next::Stop),
                Err(e) => {
                    let why = format!("{e:#}");
                    let next_at = self.failed(key, row.rev, &why, out)?;
                    self.store.conn.execute(
                        "UPDATE outbox SET next_at=?3
                         WHERE workspace=?1 AND kind='session' AND key!=?2 AND next_at<=?4",
                        params![self.ws, key, next_at, self.now],
                    )?;
                    return Ok(Next::Stop);
                }
            };
            let value: Value = serde_json::from_str(&reply).unwrap_or(Value::Null);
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
                            self.uploaded(key, id)?;
                            // The same id: the server is the earlier one at another address.
                            if let Some(url) = server_of(&row.sent, id) { same_server(&self.store.conn, self.ws, &url)?; }
                            row.sent.others.retain(|o| o.sent.snapshot.as_deref() != Some(id));
                            row.sent.snapshot = Some(id.to_string());
                            out.sent += 1;
                        }
                        None => {
                            // A removed session has nothing to stand for; `print` stays empty.
                            self.removed(key)?;
                            out.removed += 1;
                        }
                    }
                    self.token_works()?;
                    self.done(key, row.rev, server_rev, &mut row.sent)?;
                }
                // Not 403: a role that may not share can still read.
                401 => {
                    out.stopped = Some(workspace::record_auth_failure(self.paths, self.ws)?);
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
                        self.removed(key)?;
                        self.done(key, row.rev, current, &mut row.sent)?;
                        out.removed += 1;
                    } else {
                        // Removed by someone else (an admin, another machine): stays removed.
                        self.raise(key, current)?;
                        self.store.conn.execute("UPDATE sessions SET share_mode='private' WHERE id=?1", [key])?;
                        want(self.store, self.ws, Kind::Session, key, Want::Removed)?;
                        out.problems.push(format!("{}: removed on the server, now private here", short(key)));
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
        let rev = row(&self.store.conn, self.ws, key)?.map_or(0, |r| r.rev);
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
                "UPDATE outbox SET last_error=?3 WHERE workspace=?1 AND kind='session' AND key=?2 AND want='shared'",
                params![self.ws, key, findings.join(", ")],
            )?;
            out.problems.push(format!("{}: secret_blocked: {}", short(key), findings.join(", ")));
        }
        Ok(())
    }

    fn reserve(&self, key: &str, previous_rev: i64, row: &Row) -> Result<bool> {
        let tx = self.store.immediate_tx()?;
        let changed = tx.execute(
            "UPDATE outbox SET sent_json=?5, rev=?6
             WHERE workspace=?1 AND kind='session' AND key=?2 AND rev=?3 AND want=?4
               AND (want='removed' OR EXISTS(
                   SELECT 1 FROM sessions WHERE id=?2 AND workspace=?1 AND share_mode!='private' AND status!='trashed'
               ))",
            params![self.ws, key, previous_rev, row.want.as_str(), serde_json::to_string(&row.sent)?, row.rev],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }

    fn removed(&self, key: &str) -> Result<()> {
        self.store.conn.execute(
            "UPDATE sessions SET remote_snap_id=NULL, sync_status='' WHERE id=?1 AND share_mode='private'",
            [key],
        )?;
        Ok(())
    }

    fn uploaded(&self, key: &str, id: &str) -> Result<()> {
        self.store.conn.execute(
            "UPDATE sessions SET remote_snap_id=?2, sync_status=''
             WHERE id=?1 AND share_mode!='private'",
            params![key, id],
        )?;
        Ok(())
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
                &built.turns, &built.crew, redact, &built.title, &self.meta.extra_patterns, &self.cfg.memory.redact_patterns,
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
            dialog, redact, &session.title, &self.meta.extra_patterns, &self.cfg.memory.redact_patterns,
        ))?;
        Ok(Some((workspace::fnv1a_128_hex(&state), last)))
    }

    /// The dialog through the secret filter, or what the filter refused.
    fn build(&self, session: &SessionRow, redact: bool) -> Result<std::result::Result<Upload, Vec<String>>> {
        let fw: Firewall = workspace::build_firewall(&self.meta.extra_patterns, &self.cfg.memory.redact_patterns);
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
            news.flushed(flush_now(&store, &self.paths, &cfg, ws), ws);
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
            let tried = self.pulled.get(&ws.name).is_some_and(|at| now - at < i64::from(ws.auto_sync_mins) * 60_000);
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
                news.flushed(flush(&store, &self.paths, &cfg, &ws.name), &ws.name);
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
        /// Part of the ids this server gives, so that two servers differ.
        name: String,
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
                                (200, json!({"sessions": sessions}))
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
                            let answer = hub.answer(&method, &source, &body);
                            if std::mem::take(&mut hub.lose_answer) {
                                continue;
                            }
                            answer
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
        let ws = RemoteWorkspaceCfg { name: "eng".into(), url: url.into(), role: "rw".into(), ..Default::default() };
        config::save_remote_workspace(paths, &ws).unwrap();
        config::save_workspace_token(paths, "eng", "frag_ws_testtoken1234567890").unwrap();
        let mut state = workspace::load_workspace_state(paths, "eng");
        state.actor = Some("alice".into());
        workspace::save_workspace_state(paths, "eng", state).unwrap();
        Config::load(paths).unwrap()
    }

    fn item(n: usize, kind: ItemKind, text: &str, ts: i64) -> ParsedItem {
        ParsedItem { source_ref: n.to_string(), kind, text: Some(text.into()), tool: None, ts: Some(ts), starts_turn: kind == ItemKind::User }
    }

    /// A session shared with the team, holding one user turn.
    fn team() -> Team {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        paths.ensure().unwrap();
        let store = Store::open(&paths.db).unwrap();
        let hub = Arc::new(Mutex::new(Hub::default()));
        let during = Arc::new(Mutex::new(None));
        let cfg = join(&paths, &serve(hub.clone(), during.clone()));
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
        t.want(Want::Shared);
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

        fn want(&self, wish: Want) {
            want(&self.store, "eng", Kind::Session, &self.sid, wish).unwrap();
        }

        fn private(&self) {
            withdraw(&self.store, &self.sid).unwrap();
            self.store.set_session_private(&self.sid).unwrap();
        }

        fn flush(&self) -> Flushed {
            self.flush_at(now_ms())
        }

        fn flush_at(&self, now: i64) -> Flushed {
            flush_at(&self.store, &self.paths, &self.cfg, "eng", now, false).unwrap()
        }

        fn flush_now_at(&self, now: i64) -> Flushed {
            flush_at(&self.store, &self.paths, &self.cfg, "eng", now, true).unwrap()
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
        /// The workspace is joined again: another address, another account.
        fn rejoin(&mut self, url: &str, actor: &str) {
            let before = self.url();
            self.cfg = join(&self.paths, url);
            let mut state = workspace::load_workspace_state(&self.paths, "eng");
            state.actor = Some(actor.into());
            workspace::save_workspace_state(&self.paths, "eng", state).unwrap();
            let tx = self.store.immediate_tx().unwrap();
            joined(&tx, "eng", Some(&before), &Destination::new(url, actor)).unwrap();
            tx.commit().unwrap();
        }

        fn url(&self) -> String {
            self.cfg.workspaces.remote[0].url.clone()
        }

        fn sync_status(&self) -> String {
            self.store.session(&self.sid).unwrap().sync_status
        }

        fn state(&self) -> Option<RemovalState> {
            removal_state(&self.store, &self.paths, "eng", &self.sid).unwrap()
        }
    }

    #[test]
    fn after_a_rejoin_the_new_account_has_a_copy_of_its_own() {
        let mut t = team();
        let first = t.url();
        assert_eq!(t.flush().sent, 1);
        let second = Arc::new(Mutex::new(Hub { name: "second-".into(), ..Hub::default() }));
        let second_url = serve(second.clone(), Arc::default());
        let sid = t.sid.clone();
        let texts = |hub: &Arc<Mutex<Hub>>| hub.lock().unwrap().sessions.get(&sid).map(|(_, turns)| turns.len());
        t.rejoin(&second_url, "bob");
        t.say("and the heron");
        assert_eq!(t.flush().sent, 0);
        share(&t.store, &t.sid, "eng").unwrap();
        let done = t.flush();
        assert_eq!((done.sent, done.problems.len()), (1, 0), "{done:?}");
        assert_eq!((texts(&t.hub), texts(&second)), (Some(1), Some(2)));

        // The copy of the account that is joined goes at once, the other one is named.
        t.private();
        let done = t.flush();
        assert_eq!(done.removed, 1, "{done:?}");
        assert!(done.problems.iter().any(|why| why.contains("alice") && why.contains(&first)), "{done:?}");
        assert_eq!((texts(&t.hub), texts(&second)), (Some(1), None));
        assert!(matches!(t.state(), Some(RemovalState::Failed(why)) if why.contains("alice") && why.contains(&first)));
        assert_eq!(pending_removals(&t.store, "eng").unwrap(), 1);
        assert!(workspace::remove_workspace(&t.store, &t.paths, &t.cfg, "eng").unwrap_err().to_string().contains("alice"));
        second.lock().unwrap().requests.clear();
        assert_eq!(t.flush().removed, 0);
        assert!(second.lock().unwrap().requests.is_empty());
        // A new token for the same account, and the way back.
        check_join_identity(&t.store.conn, "eng", &second_url, "bob", None).unwrap();
        check_join_identity(&t.store.conn, "eng", &first, "alice", None).unwrap();
        t.rejoin(&first, "alice");
        let done = t.flush();
        assert_eq!((done.removed, done.problems.len()), (1, 0), "{done:?}");
        assert_eq!((texts(&t.hub), t.state()), (None, None));
        assert_eq!(pending_removals(&t.store, "eng").unwrap(), 0);
    }

    #[test]
    fn another_server_gets_only_what_is_shared_again() {
        let mut t = team();
        let first = t.url();
        // One is there, one still waits when the workspace is joined elsewhere.
        assert_eq!(t.flush().sent, 1);
        let waits = t.store.create_session_in("Waits", "", "frag", "eng", "ro").unwrap();
        want(&t.store, "eng", Kind::Session, &waits, Want::Shared).unwrap();
        let second = Arc::new(Mutex::new(Hub { name: "second-".into(), serve_detail: true, ..Hub::default() }));
        let second_url = serve(second.clone(), Arc::default());
        t.rejoin(&second_url, "alice");
        t.say("and the heron");
        for _ in 0..2 {
            let done = flush_now(&t.store, &t.paths, &t.cfg, "eng").unwrap();
            assert_eq!((done.sent, done.removed, done.problems.len()), (0, 0, 0), "{done:?}");
            workspace::sync_all_workspaces(&t.store, &t.paths, &t.cfg, Some("eng")).unwrap();
        }
        assert!(second.lock().unwrap().requests.iter().all(|r| r.0 == "GET"));
        assert_eq!(t.sync_status(), "not_here");
        assert_eq!(t.store.session(&waits).unwrap().sync_status, "not_here");
        assert!(!any_shared(&t.store, "eng").unwrap());
        assert_eq!(shared_with(&t.store, &t.sid).unwrap(), None);
        // To this server it is a personal session: its project tells the server nothing.
        assert_eq!(t.store.private_or_personal_cwds_since(0).unwrap().len(), 1);
        assert_eq!(t.server_texts().unwrap().len(), 1);

        // Asked for: it goes there, the other one stays.
        share(&t.store, &t.sid, "eng").unwrap();
        assert_eq!((t.flush().sent, t.sync_status()), (1, String::new()));
        assert_eq!(second.lock().unwrap().sessions.len(), 1);
        // Back at the first server both are as they were.
        t.rejoin(&first, "alice");
        assert_eq!(t.flush().sent, 1);
        assert_eq!((t.sync_status(), t.server_texts().unwrap().len()), (String::new(), 2));
        assert_eq!(t.store.session(&waits).unwrap().sync_status, "");
    }

    #[test]
    fn another_account_of_the_same_server_goes_on() {
        let mut t = team();
        assert_eq!(t.flush().sent, 1);
        *t.hub.lock().unwrap() = Hub { name: "bobs-".into(), ..Hub::default() };
        let url = t.url();
        t.rejoin(&url, "bob");
        assert_eq!((t.flush().sent, t.sync_status()), (1, String::new()));
    }

    #[test]
    fn a_confirmed_removal_asks_for_no_account() {
        let mut t = team();
        let first = t.url();
        t.flush();
        t.private();
        assert_eq!(t.flush().removed, 1);
        let second = Arc::new(Mutex::new(Hub { name: "second-".into(), ..Hub::default() }));
        t.rejoin(&serve(second.clone(), Arc::default()), "bob");
        let done = t.flush();
        assert!(done.problems.is_empty(), "{done:?}");
        assert!(second.lock().unwrap().requests.is_empty());
        share(&t.store, &t.sid, "eng").unwrap();
        assert_eq!(t.flush().sent, 1);
        // Back at the first server, where it was made private: again only when asked, above the revision of the removal.
        t.rejoin(&first, "alice");
        assert_eq!((t.flush().sent, t.sync_status()), (0, "not_here".into()));
        share(&t.store, &t.sid, "eng").unwrap();
        let done = t.flush();
        assert_eq!((done.sent, done.problems.len()), (1, 0), "{done:?}");
        assert_eq!(t.store.session(&t.sid).unwrap().share_mode, "ro");
        assert!(t.server_texts().is_some());
    }

    #[test]
    fn a_new_address_of_the_same_server_keeps_the_copy() {
        for pull in [true, false] {
            let mut t = team();
            t.flush();
            let rev = t.rev();
            t.rejoin(&serve(t.hub.clone(), Arc::default()), "alice");
            t.hub.lock().unwrap().serve_detail = true;
            if pull {
                workspace::sync_all_workspaces(&t.store, &t.paths, &t.cfg, Some("eng")).unwrap();
            }
            t.say("and the heron");
            t.requests();
            if !pull {
                // Nothing showed yet that it is the same server.
                assert_eq!((t.flush().sent, t.sync_status()), (0, "not_here".into()));
                share(&t.store, &t.sid, "eng").unwrap();
            }
            assert_eq!(t.flush().sent, 1);
            let put = t.requests().pop().unwrap().2;
            assert_eq!((put["rev"].as_i64(), put["from_turn"].as_u64()), (Some(rev + if pull { 1 } else { 2 }), Some(u64::from(pull))));
            assert_eq!(t.server_texts().unwrap().len(), 2);
            t.private();
            let done = t.flush();
            assert_eq!((done.removed, done.problems.len()), (1, 0), "{done:?}");
            assert_eq!((t.server_texts(), t.state()), (None, None));
        }
    }

    #[test]
    fn review_t_join_cannot_replace_the_withdrawal_account() {
        let t = team();
        assert_eq!(t.flush().sent, 1);
        t.private();
        let err = check_join_identity(&t.store.conn, "eng", &t.cfg.workspaces.remote[0].url, "bob", None).unwrap_err();
        assert!(err.to_string().contains("alice"), "{err:#}");
        check_join_identity(&t.store.conn, "eng", &t.cfg.workspaces.remote[0].url, "alice", None).unwrap();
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
        want(&t.store, "eng", Kind::Session, &other, Want::Shared).unwrap();
        let blocked = t.store.create_session_in("Blocked", "", "frag", "eng", "ro").unwrap();
        want(&t.store, "eng", Kind::Session, &blocked, Want::Shared).unwrap();
        t.store.conn.execute(
            "UPDATE outbox SET last_error='turn 1: github_token' WHERE workspace='eng' AND kind='session' AND key=?1",
            [&blocked],
        ).unwrap();
        t.hub.lock().unwrap().lose_answer = true;
        let now = now_ms();
        assert!(!t.flush_at(now).problems.is_empty());
        assert!(row(&t.store.conn, "eng", &other).unwrap().unwrap().next_at >= now + 60_000);
        assert_eq!(blocked_reason(&t.store, "eng", &blocked).unwrap().as_deref(), Some("turn 1: github_token"));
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
    fn review_401_on_pull_stops_future_pulls() {
        let t = team();
        t.hub.lock().unwrap().refuse = Some(401);
        assert!(workspace::sync_all_workspaces(&t.store, &t.paths, &t.cfg, Some("eng")).is_err());
        let meta = workspace::load_workspace_state(&t.paths, "eng");
        assert!(!due(&meta, 5, now_ms()));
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
        assert_eq!(head, "PUT ");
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
        assert_eq!(row(&t.store.conn, "eng", &t.sid).unwrap().unwrap().next_at, 0);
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
        t.want(Want::Shared);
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
        assert_eq!(t.store.session(&t.sid).unwrap().share_mode, "private");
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
        t.want(Want::Shared);
        assert_eq!(t.flush().sent, 1);
        assert!(t.server_texts().unwrap()[2].contains("[REDACTED"));
        assert_eq!(t.store.session(&t.sid).unwrap().sync_status, "");
    }

    #[test]
    fn two_processes_sync_once() {
        let t = team();
        let (paths, cfg) = (t.paths.clone(), t.cfg.clone());
        let second = Arc::new(Mutex::new(None));
        let seen = second.clone();
        *t.during.lock().unwrap() = Some(Box::new(move |_| {
            let store = Store::open(&paths.db).unwrap();
            *seen.lock().unwrap() = Some(flush(&store, &paths, &cfg, "eng").unwrap().busy);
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
        t.want(Want::Shared);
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
        assert!(!flush_now(&t.store, &t.paths, &t.cfg, "eng").unwrap().busy);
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
        assert_eq!(requests.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), ["GET", "GET", "GET", "GET", "PUT"]);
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
        let mut state = workspace::load_workspace_state(&t.paths, "eng");
        state.actor = Some("tester".into());
        workspace::save_workspace_state(&t.paths, "eng", state).unwrap();
        let remote = t.cfg.workspaces.remote[0].clone();
        let hits = |query: &str| -> usize {
            let body = json!({"query": query, "kinds": ["session"]});
            let (status, reply) = workspace::request(&remote, &token, "POST", "/v1/workspaces/eng/search", &body).unwrap();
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
        let meta = WorkspaceRuntimeMeta { joined_at: Some(now_ms() - 3_600_000), actor: Some("alice".into()), ..Default::default() };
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
        /// Writes (appends to) a Claude transcript and indexes it as frag does.
        fn native(&self, id: &str, records: &[Value]) -> Option<SessionRow> {
            let path = self.paths.agent_root(AgentKind::Claude).join(format!("projects/w/{id}.jsonl"));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut file = fs::OpenOptions::new().create(true).append(true).open(&path).unwrap();
            for record in records {
                writeln!(file, "{record}").unwrap();
            }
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
        // New turns and a stray wish change nothing.
        t.native(NATIVE, &[user(&app, now, "more, in private")]);
        want(&t.store, "eng", Kind::Session, &session.id, Want::Shared).unwrap();
        assert_eq!(t.queued(), [(session.id.clone(), "removed".to_string())]);
        assert_eq!(t.flush_at(now + 60_000).sent, 0);
        assert!(t.requests().is_empty());
        // A session that was never shared gets no entry at all.
        let other = t.store.create_session_in("Kept", "", "frag", "eng", "private").unwrap();
        want(&t.store, "eng", Kind::Session, &other, Want::Shared).unwrap();
        assert_eq!(t.queued().len(), 1);
    }

    #[test]
    fn a_purged_session_that_is_indexed_again_stays_personal() {
        let t = bound();
        let app = t.folder("app");
        let session = t.native(NATIVE, &[user(&app, now_ms(), "a question")]).unwrap();
        make_private(&t.store, &session.id).unwrap();
        t.store.purge_session(&session.id).unwrap();
        let again = t.native(NATIVE, &[]).unwrap();
        assert_ne!(again.id, session.id);
        assert_eq!(again.workspace, "personal");
        assert_eq!(t.queued(), [(session.id, "removed".to_string())]);
    }

    #[test]
    fn a_continuation_frag_cannot_link_stays_personal() {
        let t = bound();
        let session = t.native(NATIVE, &[user(&t.folder("app"), now_ms(), "[frag:9c1e44d0] Call handoff first.\nGo on")]).unwrap();
        assert_eq!(session.workspace, "personal");
        assert!(t.queued().is_empty());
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
            Ok(crate::running::tests::info("h1", None, plan.agent, cwd))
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
            native_id: native.map(str::to_string), state: None,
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
        // Its host is gone.
        crate::running::collect(&t.store, Some(&t.folder("hosts")), None).unwrap();
        assert_eq!(state(&codex(&t, 2, "app", now_ms() + 5_000)), ("eng", "ro"));
        // One from before that is found only now may still be it.
        assert_eq!(state(&codex(&t, 3, "app", now_ms() - 10)), ("eng", "private"));
    }

    #[test]
    fn hidden_and_empty_sessions_wait() {
        let t = team();
        t.store.conn.execute("UPDATE sessions SET hidden='one_shot' WHERE id=?1", [&t.sid]).unwrap();
        assert_eq!(t.flush().sent, 0);
        t.store.set_keep(&t.sid).unwrap();
        assert_eq!(t.flush().sent, 1);
        let empty = t.store.create_session_in("untitled", "", "frag", "eng", "ro").unwrap();
        want(&t.store, "eng", Kind::Session, &empty, Want::Shared).unwrap();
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
        let reason = blocked_reason(&t.store, "eng", &session.id).unwrap().unwrap();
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
        let s3 = t.native(native3, &[user(&app, now - 30_000, "backed off share"), assistant(&app, now - 30_000, json!([{"type":"text","text":ANSWER}]))]).unwrap();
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
    fn a_crew_with_nothing_finished_leaves_the_server_copy() {
        use crate::crew::def::CrewDef;
        use crate::crew::runner::Runner;

        let t = team();
        t.store.conn.execute("UPDATE sessions SET cwd=?2 WHERE id=?1", params![t.sid, t.dir.path().to_str().unwrap()]).unwrap();
        assert_eq!(t.flush().sent, 1);
        drop(Runner::create(Store::open(&t.paths.db).unwrap(), &t.paths, CrewDef::built_in(), "default", Some(&t.sid), t.dir.path()).unwrap());
        // The index lost the dialog, such as in a run that reads the transcript anew.
        t.store.conn.execute("DELETE FROM items", []).unwrap();
        assert_eq!(t.flush_now_at(now_ms()).sent, 0);
        assert_eq!(t.server_texts().unwrap(), ["find the pelican bug"]);
    }

    #[test]
    fn crew_in_a_team_folder_is_shared_read_only() {
        use crate::crew::db::{self, Entry, JobState, Kind as CrewKind, Seen};
        use crate::crew::def::{COORDINATOR, CrewDef};
        use crate::crew::flow::NewJob;
        use crate::crew::record::{ChangedFile, Undo};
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
        t.store.sync_title(&sid, "Add dark mode").unwrap();
        let u1 = db::event(conn, &sid, Entry::new(CrewKind::User, "Add dark mode to the UI")).unwrap();
        let turn = db::event(conn, &sid, Entry::new(CrewKind::Turn, "Add dark mode").role(COORDINATOR).with(json!({"takes": u1}))).unwrap();
        db::event(conn, &sid, Entry::new(CrewKind::Said, "ROLE_SECRET_PROGRESS_TEXT").role("executor")).unwrap();
        db::event(conn, &sid, Entry::new(CrewKind::Job, "implement dark mode").role("executor").job(Some(1))).unwrap();
        db::add_job(conn, &sid, 1, &NewJob { role: "executor".into(), instruction: "implement dark mode".into(), files: vec![] }).unwrap();
        db::set_job(conn, &sid, 1, JobState::Partial).unwrap();
        let mut seen = Seen::default();
        seen.facts.changed.push(ChangedFile { path: app.join("src/theme.rs"), status: 'M', added: 5, removed: 1, named: true, undo: Undo::Yes });
        seen.facts.changed.push(ChangedFile { path: t.paths.home.join(".config/unrelated.toml"), status: 'M', added: 1, removed: 0, named: false, undo: Undo::Yes });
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
        workspace::save_workspace_state(&peer_paths, "eng", workspace::WorkspaceRuntimeMeta { actor: Some("bob".into()), ..Default::default() }).unwrap();
        crate::config::save_remote_workspace(&peer_paths, &peer_cfg.workspaces.remote[0]).unwrap();
        crate::config::save_workspace_token(&peer_paths, "eng", "frag_ws_testtoken1234567890").unwrap();
        let reps = workspace::sync_all_workspaces(&peer_store, &peer_paths, &peer_cfg, Some("eng")).unwrap();
        assert_eq!(reps[0].sessions_synced, 1);
        let cached = peer_store.list_shared_sessions_cache(Some("eng")).unwrap();
        assert_eq!(cached.len(), 1);
        let listed = workspace::list_remote_sessions_readonly(&peer_paths, &peer_cfg, "eng", None).unwrap();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].is_crew);
        let readonly = workspace::fetch_remote_session_readonly(&peer_paths, &peer_cfg, "eng", &cached[0].id).unwrap();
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
