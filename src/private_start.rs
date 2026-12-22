//! New sessions the user wanted private before they started (SPEC §17.2). The choice is stored before
//! the agent runs. A native session that came out of such a start is private from its first index
//! run; when more than one could be it, none of them is shared until frag knows.

use crate::model::AgentKind;
use crate::running::{CLOCK_SLACK_MS, real};
use crate::store::Store;
use crate::sync;
use anyhow::Result;
use rusqlite::{OptionalExtension, params};
use std::path::Path;

/// What a new native session is to the private starts.
#[derive(Debug, PartialEq)]
pub enum Claim {
    Is,
    /// It may have come from this one.
    MayBe(i64),
}

pub fn record(store: &Store, agent: AgentKind, native: Option<&str>, cwd: &Path, before: &[String], started_at: i64) -> Result<i64> {
    store.conn.execute(
        "INSERT INTO private_starts(agent, native_id, cwd, before, started_at) VALUES(?1,?2,?3,?4,?5)",
        params![agent.as_str(), native, cwd.to_string_lossy(), serde_json::to_string(before)?, started_at],
    )?;
    Ok(store.conn.last_insert_rowid())
}

/// The agent did not start.
pub fn drop(store: &Store, id: i64) -> Result<()> {
    store.conn.execute("DELETE FROM private_starts WHERE id=?1", [id])?;
    Ok(())
}

/// Its agent runs under this id of `starts`.
pub fn runs(store: &Store, id: i64, start: &str) -> Result<()> {
    store.conn.execute("UPDATE private_starts SET start=?2 WHERE id=?1", params![id, start])?;
    Ok(())
}

/// The agent of `start` is gone: what starts from now on is not it.
pub fn ended(store: &Store, start: &str, at: i64) -> Result<()> {
    store.conn.execute("UPDATE private_starts SET ended_at=?2 WHERE start=?1 AND ended_at IS NULL", params![start, at])?;
    Ok(())
}

/// The native session `start` runs, from who sees it. The others that could have been it are free.
pub fn found(store: &Store, start: &str, native: &str) -> Result<()> {
    let open: Option<i64> = store.conn.query_row(
        "SELECT id FROM private_starts WHERE start=?1 AND ended_at IS NULL AND native_id IS NULL", [start], |r| r.get(0)).optional()?;
    let Some(id) = open else { return Ok(()) };
    store.conn.execute("UPDATE private_starts SET native_id=?2 WHERE id=?1", params![id, native])?;
    settle(store, id)
}

/// `started`: the oldest trace of the session; `cwd`: the folder it began in.
pub fn claim(store: &Store, agent: AgentKind, native: &str, cwd: &Path, started: i64) -> Result<Option<Claim>> {
    let mut query = store.conn.prepare(
        "SELECT id, native_id, cwd, before FROM private_starts
         WHERE agent=?1 AND (native_id=?2 OR (native_id IS NULL AND started_at<=?3 AND COALESCE(ended_at, ?4)>=?4))
         ORDER BY native_id IS NULL, id")?;
    let mut rows = query.query(params![agent.as_str(), native, started + CLOCK_SLACK_MS, started])?;
    let here = real(cwd);
    while let Some(row) = rows.next()? {
        if row.get::<_, Option<String>>(1)?.is_some() {
            return Ok(Some(Claim::Is));
        }
        // Agy may name the repository instead of a folder in it.
        let folder = real(Path::new(&row.get::<_, String>(2)?));
        let before: Vec<String> = serde_json::from_str(&row.get::<_, String>(3)?)?;
        if (here.starts_with(&folder) || folder.starts_with(&here)) && !before.iter().any(|id| id == native) {
            return Ok(Some(Claim::MayBe(row.get(0)?)));
        }
    }
    Ok(None)
}

/// Marks a private session as one that may have come from the start `id`.
pub fn hold(store: &Store, session: &str, id: i64) -> Result<()> {
    store.conn.execute("UPDATE sessions SET held_by=?2 WHERE id=?1", params![session, id])?;
    // Another frag may have found the right one meanwhile.
    settle(store, id)
}

/// Once the native session of a start is known: it stays private, the others go to their team.
fn settle(store: &Store, id: i64) -> Result<()> {
    let known: Option<String> = store.conn.query_row("SELECT native_id FROM private_starts WHERE id=?1", [id], |r| r.get(0))?;
    if known.is_none() {
        return Ok(());
    }
    let mut query = store.conn.prepare(
        "SELECT s.id, s.workspace, g.agent, g.native_id, g.cwd, COALESCE(g.started_at, g.last_activity_at, 0)
         FROM sessions s JOIN segments g ON g.session_id=s.id
         WHERE s.held_by=?1 AND g.position=(SELECT MIN(position) FROM segments WHERE session_id=s.id)")?;
    let held = query.query_map([id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, i64>(5)?))
    })?.collect::<rusqlite::Result<Vec<_>>>()?;
    for (session, workspace, agent, native, cwd, started) in held {
        let Some(agent) = AgentKind::parse(&agent) else { continue };
        let by = match claim(store, agent, &native, Path::new(&cwd), started)? {
            None => {
                sync::share(store, &session, &workspace)?;
                continue;
            }
            Some(Claim::Is) => None,
            Some(Claim::MayBe(other)) => Some(other),
        };
        store.conn.execute("UPDATE sessions SET held_by=?2 WHERE id=?1", params![session, by])?;
    }
    Ok(())
}
