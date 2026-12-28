//! New sessions the user wanted private before they started (SPEC §16.4). The choice is stored before
//! the agent runs. A native session that came out of such a start is private from its first index
//! run; when more than one could be it, none of them is shared until frag knows.

use crate::config::Paths;
use crate::host::{self, HostInfo, HostKind};
use crate::launch::{self, ActiveSessionLock};
use crate::model::{AgentKind, now_ms};
use crate::running::{CLOCK_SLACK_MS, real};
use crate::store::{Store, segment_id};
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

fn record(store: &Store, agent: AgentKind, native: Option<&str>, cwd: &Path, before: &[String], started_at: i64) -> Result<i64> {
    store.conn.execute(
        "INSERT INTO private_starts(agent, native_id, cwd, before, started_at) VALUES(?1,?2,?3,?4,?5)",
        params![agent.as_str(), native, cwd.to_string_lossy(), serde_json::to_string(before)?, started_at],
    )?;
    Ok(store.conn.last_insert_rowid())
}

pub struct Wish {
    pub id: i64,
    _lock: ActiveSessionLock,
}

fn lock_id(id: i64) -> String {
    format!("private-start-{id}")
}

/// Keep the wish open through the gap between storing it and recording its host or tab.
pub fn record_locked(store: &Store, paths: &Paths, agent: AgentKind, native: Option<&str>, cwd: &Path,
                     before: &[String], started_at: i64) -> Result<Wish> {
    let tx = store.immediate_tx()?;
    let id = record(store, agent, native, cwd, before, started_at)?;
    let lock = ActiveSessionLock::try_acquire(paths, &lock_id(id))?;
    tx.commit()?;
    Ok(Wish { id, _lock: lock })
}

pub fn end_orphans(store: &Store, paths: &Paths) -> Result<()> {
    let at = now_ms();
    let hosts = host::list(&host::dir_of(&paths.data_dir)?);
    end_orphans_with_hosts(store, paths, at, &hosts)
}

fn end_orphans_with_hosts(store: &Store, paths: &Paths, at: i64, hosts: &[HostInfo]) -> Result<()> {
    // The start record and the lock hand over ownership of the wish. Keep writers out while
    // checking both so the start cannot disappear from one check and arrive after the other.
    let tx = store.immediate_tx()?;
    let open = {
        let mut query = tx.prepare(
            "SELECT p.id, p.agent, p.native_id, p.cwd, p.started_at, p.start FROM private_starts p
             WHERE p.ended_at IS NULL AND p.started_at <= ?1 AND NOT EXISTS (
                 SELECT 1 FROM starts s WHERE s.id = p.start OR
                     (p.start IS NULL AND s.agent = p.agent AND s.cwd = p.cwd AND s.started_at = p.started_at))")?;
        query.query_map([at], |r| Ok((
            r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?,
            r.get::<_, String>(3)?, r.get::<_, i64>(4)?, r.get::<_, Option<String>>(5)?,
        )))?.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (id, agent, native, cwd, started, start) in open {
        let folder = real(Path::new(&cwd));
        if launch::is_session_active(paths, &lock_id(id)) || hosts.iter().any(|h| {
            h.kind == HostKind::Agent && match &start {
                Some(start) => h.id == *start,
                None => h.started_at >= started && h.agent.is_some_and(|a| a.as_str() == agent)
                    && native.as_ref().is_none_or(|id| h.native.as_ref() == Some(id))
                    && real(&h.cwd) == folder,
            }
        }) {
            continue;
        }
        tx.execute("UPDATE private_starts SET ended_at=?2 WHERE id=?1", params![id, at])?;
    }
    tx.commit()?;
    Ok(())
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
         WHERE agent=?1
           AND (native_id=?2 OR ((native_id IS NULL OR agent IN ('claude','copilot')) AND started_at<=?3 AND (ended_at IS NULL OR ended_at>?4)))
         ORDER BY native_id IS NULL, id")?;
    let mut rows = query.query(params![agent.as_str(), native, started + CLOCK_SLACK_MS, started])?;
    let here = real(cwd);
    while let Some(row) = rows.next()? {
        if row.get::<_, Option<String>>(1)?.as_deref() == Some(native) {
            return Ok(Some(Claim::Is));
        }
        // Agy may name the repository instead of a folder in it.
        let folder = real(Path::new(&row.get::<_, String>(2)?));
        let before: Vec<String> = serde_json::from_str(&row.get::<_, String>(3)?)?;
        // Both take the id frag chose, and go to another one on their own (`/clear`).
        let known_at_start = matches!(agent, AgentKind::Claude | AgentKind::Copilot);
        let same_folder = if known_at_start {
            here == folder
        } else {
            here.starts_with(&folder) || folder.starts_with(&here)
        };
        if same_folder && !before.iter().any(|id| id == native) {
            return Ok(Some(if known_at_start { Claim::Is } else { Claim::MayBe(row.get(0)?) }));
        }
    }
    Ok(None)
}

/// Marks a private session, which began in `cwd` at `started`, as one that may have come from the
/// start `id`.
#[cfg(test)]
fn hold(store: &Store, session: &str, id: i64, cwd: &Path, started: i64) -> Result<()> {
    let ws = store.session(session)?.workspace;
    let to = sync::here(&store.conn, &ws)?;
    hold_for(store, session, id, cwd, started, to.as_ref())?;
    settle(store, id)
}

pub(crate) fn hold_for(
    store: &Store, session: &str, id: i64, cwd: &Path, started: i64, intended: Option<&sync::Destination>,
) -> Result<()> {
    store.conn.execute("UPDATE sessions SET held_by=?2, held_cwd=?3, held_since=?4, held_destination=?5 WHERE id=?1",
        params![session, id, cwd.to_string_lossy(), started, intended.map(serde_json::to_string).transpose()?])?;
    Ok(())
}

/// `held_by` of a new session in a team's folder until frag knows what it continues. The ids of `private_starts` begin at 1.
pub const ORIGIN: i64 = 0;

/// Decides about the sessions held by `ORIGIN`, after files were read. One with a first prompt goes to its team, unless it
/// continues a session the team does not read, or one frag does not know: then it waits. `all_read`: every file of the agent
/// was read. Another file can say what a session continues, so without that none is shared.
pub(crate) fn settle_origins(store: &Store, all_read: &dyn Fn(AgentKind) -> bool) -> Result<()> {
    // A session can continue one that is decided here too.
    while settle_some(store, all_read)? {}
    Ok(())
}

fn settle_some(store: &Store, all_read: &dyn Fn(AgentKind) -> bool) -> Result<bool> {
    let waits = || store.conn.query_row("SELECT EXISTS(SELECT 1 FROM sessions WHERE held_by=?1)", [ORIGIN], |r| r.get::<_, bool>(0));
    if !waits()? { return Ok(false); }
    // The user's own choice cannot arrive between reading the held sessions and sharing one.
    let tx = store.immediate_tx()?;
    let held = store.conn.prepare(
        "SELECT s.id, s.workspace, g.agent, g.native_id, s.held_cwd, s.held_since, s.held_destination,
                EXISTS (SELECT 1 FROM items WHERE segment_id=g.id AND kind='user')
         FROM sessions s JOIN segments g ON g.session_id=s.id
         WHERE s.held_by=?1 AND s.status != 'trashed' AND s.share_mode = 'private'
           AND g.position=(SELECT MIN(position) FROM segments WHERE session_id=s.id)")?
        .query_map([ORIGIN], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, i64>(5)?, r.get::<_, Option<String>>(6)?, r.get::<_, bool>(7)?))
        })?.collect::<rusqlite::Result<Vec<_>>>()?;
    let (mut decided, mut wishes) = (false, Vec::new());
    for (session, workspace, agent, native, cwd, started, intended, asked) in held {
        let Some(agent) = AgentKind::parse(&agent) else { continue };
        match heir_of(store, &session, &workspace, agent, &native)? {
            Heir::Waits => continue,
            Heir::Free if !asked || !all_read(agent) => continue,
            Heir::Private(of) => store.set_session_workspace(&session, &of, "private")?,
            Heir::Free => {
                let intended = intended.as_deref().map(serde_json::from_str::<sync::Destination>).transpose()?;
                let there = intended.zip(sync::here(&tx, &workspace)?).is_some_and(|(to, now)| to.is(&now));
                match claim(store, agent, &native, Path::new(&cwd), started)? {
                    None if there => sync::share(store, &session, &workspace)?,
                    Some(Claim::MayBe(wish)) => {
                        store.conn.execute("UPDATE sessions SET held_by=?2 WHERE id=?1", params![session, wish])?;
                        wishes.push(wish);
                    }
                    None | Some(Claim::Is) => store.set_session_private(&session)?,
                }
            }
        }
        decided = true;
    }
    tx.commit()?;
    for wish in wishes { settle(store, wish)?; }
    Ok(decided)
}

/// Who may read a session, by what it continues.
enum Heir {
    Free,
    /// Nobody, in the workspace of its origin.
    Private(String),
    Waits,
}

fn heir_of(store: &Store, session: &str, workspace: &str, agent: AgentKind, native: &str) -> Result<Heir> {
    let mut waits = false;
    for old in store.origins(agent, native)? {
        let segment = segment_id(agent, &old);
        let origin = store.conn.query_row(
            // What only another server or account has is private to the one joined now.
            "SELECT s.id, s.workspace, s.share_mode='private' OR s.status='trashed'
                    OR NOT EXISTS (SELECT 1 FROM shared_here h WHERE h.workspace=s.workspace AND h.key=s.id), s.held_by IS NOT NULL
             FROM segments g JOIN sessions s ON s.id=g.session_id WHERE g.id=?1",
            [&segment], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, bool>(2)?, r.get::<_, bool>(3)?))).optional()?;
        match origin {
            Some((id, ..)) if id == session => {}
            Some((.., true)) => waits = true,
            Some((_, of, true, _)) => return Ok(Heir::Private(of)),
            Some((_, of, ..)) if of != workspace => return Ok(Heir::Private(workspace.into())),
            Some(_) => {}
            None if store.was_purged(&segment)? => return Ok(Heir::Private(workspace.into())),
            None => waits = true,
        }
    }
    Ok(if waits { Heir::Waits } else { Heir::Free })
}

/// Once the native session of a start is known: it stays private, the others go to their team.
pub(crate) fn settle(store: &Store, id: i64) -> Result<()> {
    // The user's own choice cannot arrive between reading the held sessions and sharing one.
    let tx = store.immediate_tx()?;
    let known: Option<String> = store.conn.query_row("SELECT native_id FROM private_starts WHERE id=?1", [id], |r| r.get(0))?;
    if known.is_none() {
        return Ok(());
    }
    let mut query = store.conn.prepare(
        "SELECT s.id, s.workspace, g.agent, g.native_id, s.held_cwd, s.held_since, s.held_destination
         FROM sessions s JOIN segments g ON g.session_id=s.id
         WHERE s.held_by=?1 AND s.status != 'trashed' AND s.share_mode = 'private'
           AND g.position=(SELECT MIN(position) FROM segments WHERE session_id=s.id)")?;
    let held = query.query_map([id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, i64>(5)?, r.get::<_, Option<String>>(6)?))
    })?.collect::<rusqlite::Result<Vec<_>>>()?;
    for (session, workspace, agent, native, cwd, started, intended) in held {
        let Some(agent) = AgentKind::parse(&agent) else { continue };
        let intended = intended.as_deref().map(serde_json::from_str::<sync::Destination>).transpose()?;
        let current = sync::here(&tx, &workspace)?;
        let by = match claim(store, agent, &native, Path::new(&cwd), started)? {
            // Without a joined server there is no team to share it with.
            None if intended.zip(current).is_some_and(|(to, now)| to.is(&now)) => {
                sync::share(store, &session, &workspace)?;
                continue;
            }
            None | Some(Claim::Is) => None,
            Some(Claim::MayBe(other)) => Some(other),
        };
        store.conn.execute("UPDATE sessions SET held_by=?2 WHERE id=?1", params![session, by])?;
    }
    std::mem::drop(query);
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Paths;
    use crate::launch::ActiveSessionLock;
    use crate::model::SegmentMeta;
    use crate::store::SegmentUpsert;

    #[test]
    fn a_cleared_session_stays_private_for_the_run() {
        for agent in [AgentKind::Claude, AgentKind::Copilot] {
            let store = Store::open_in_memory().unwrap();
            let cwd = Path::new("/app");
            let wish = record(&store, agent, Some("initial"), cwd, &["earlier".into()], 1000).unwrap();
            runs(&store, wish, "run").unwrap();
            let claim_at = |native, dir, at| claim(&store, agent, native, dir, at).unwrap();
            assert_eq!(claim_at("initial", cwd, 1000), Some(Claim::Is));
            assert_eq!(claim_at("cleared", cwd, 1100), Some(Claim::Is));
            assert_eq!(claim_at("earlier", cwd, 1100), None);
            assert_eq!(claim_at("elsewhere", Path::new("/app/other"), 1100), None);
            ended(&store, "run", 1200).unwrap();
            assert_eq!(claim_at("initial", cwd, 1200), Some(Claim::Is));
            assert_eq!(claim_at("late-indexed", cwd, 1150), Some(Claim::Is));
            assert_eq!(claim_at("later", cwd, 1300), None);
        }
    }

    /// A private session of `agent` in a team's folder, as the first index run leaves it.
    fn indexed(store: &Store, sid: &str, cwd: &str, started: i64) {
        store.insert_session(sid, sid, cwd, "external", "eng", "private").unwrap();
        let meta = SegmentMeta { started_at: Some(started), ..Default::default() };
        let segment = store.upsert_segment(&SegmentUpsert {
            agent: AgentKind::Codex, native_id: sid, transcript_path: "", cwd, meta: &meta,
        }).unwrap();
        store.attach_segment(&segment, sid).unwrap();
    }

    fn held(store: &Store, sid: &str) -> (String, Option<i64>) {
        store.conn.query_row("SELECT share_mode, held_by FROM sessions WHERE id=?1", [sid], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
    }

    #[test]
    fn a_held_session_is_judged_by_how_it_began() {
        let store = Store::open_in_memory().unwrap();
        let cwd = Path::new("/proj");
        let first = record(&store, AgentKind::Codex, None, cwd, &[], 1000).unwrap();
        runs(&store, first, "one").unwrap();
        let second = record(&store, AgentKind::Codex, None, cwd, &[], 1000).unwrap();
        runs(&store, second, "two").unwrap();
        indexed(&store, "s2", "/proj", 1100);
        hold(&store, "s2", first, cwd, 1100).unwrap();
        ended(&store, "two", 1200).unwrap();
        // The agent changed folder, and the index lost when it began.
        store.conn.execute("UPDATE segments SET cwd='/elsewhere', started_at=NULL, last_activity_at=5000 WHERE native_id='s2'", []).unwrap();
        found(&store, "one", "s1").unwrap();
        assert_eq!(held(&store, "s2"), ("private".into(), Some(second)));
    }

    #[test]
    fn w5_held_session_stays_private_after_rejoin() {
        let store = Store::open_in_memory().unwrap();
        let cwd = Path::new("/proj");
        let wish = record(&store, AgentKind::Codex, None, cwd, &[], 1000).unwrap();
        runs(&store, wish, "one").unwrap();
        indexed(&store, "other", "/proj", 1100);
        let mut to = sync::Destination { server: "first".into(), actor: "ann".into(), url: "same".into() };
        sync::set_here(&store.conn, "eng", Some(&to)).unwrap();
        hold(&store, "other", wish, cwd, 1100).unwrap();
        to.server = "second".into();
        sync::set_here(&store.conn, "eng", Some(&to)).unwrap();
        found(&store, "one", "mine").unwrap();
        assert_eq!(held(&store, "other"), ("private".into(), None));
    }

    #[test]
    fn a_trashed_session_is_never_shared_by_a_later_answer() {
        let store = Store::open_in_memory().unwrap();
        let cwd = Path::new("/proj");
        let wish = record(&store, AgentKind::Codex, None, cwd, &[], 1000).unwrap();
        runs(&store, wish, "one").unwrap();
        for sid in ["trashed", "restored"] {
            indexed(&store, sid, "/proj", 1100);
            hold(&store, sid, wish, cwd, 1100).unwrap();
            store.set_status(sid, "trashed").unwrap();
        }
        store.set_status("restored", "active").unwrap();
        found(&store, "one", "mine").unwrap();
        for sid in ["trashed", "restored"] {
            assert_eq!(held(&store, sid), ("private".into(), None), "{sid}");
        }
    }

    #[test]
    fn an_orphaned_wish_applies_only_before_startup() {
        let store = Store::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        let cwd = dir.path();
        let agent = AgentKind::Codex;
        let orphan = record(&store, agent, None, cwd, &[], 1000).unwrap();
        let locked = record(&store, agent, None, cwd, &[], 1000).unwrap();
        let lock = ActiveSessionLock::try_acquire(&paths, &lock_id(locked)).unwrap();
        let linked = record(&store, agent, None, cwd, &[], 900).unwrap();
        crate::running::record(&store, &crate::running::Start {
            id: "run".into(), session: None, agent, native: None, cwd: cwd.to_owned(),
            tab: None, before: vec![], workspace: "personal".into(), started_at: 900, process: None,
        }).unwrap();
        runs(&store, linked, "run").unwrap();

        end_orphans_with_hosts(&store, &paths, 2000, &[]).unwrap();
        let cutoff = |wish| store.conn.query_row(
            "SELECT ended_at FROM private_starts WHERE id=?1", [wish], |r| r.get::<_, Option<i64>>(0),
        ).unwrap();
        assert_eq!(cutoff(orphan), Some(2000));
        assert_eq!(cutoff(locked), None);
        assert_eq!(cutoff(linked), None);
        std::mem::drop(lock);
        end_orphans_with_hosts(&store, &paths, 2100, &[]).unwrap();
        assert_eq!(cutoff(locked), Some(2100));

        assert_eq!(claim(&store, agent, "was-running", cwd, 1999).unwrap(), Some(Claim::MayBe(orphan)));
        assert_ne!(claim(&store, agent, "future", cwd, 2000).unwrap(), Some(Claim::MayBe(orphan)));
    }
}
