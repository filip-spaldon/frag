//! What runs in the background, and which frag session it belongs to (SPEC §16.6).

use crate::crew::{self, db::State};
use crate::config::Paths;
use crate::herdr::{Herdr, PaneAgent};
use crate::host::{self, HostInfo, HostKind, RunState};
use crate::launch::{self, ActiveSessionLock};
use crate::model::{AgentKind, now_ms};
use crate::private_start;
use crate::store::Store;
use anyhow::{Context, Result, bail};
use rusqlite::{OptionalExtension, params};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// A native session may carry a start a little before the one of its host.
pub(crate) const CLOCK_SLACK_MS: i64 = 1000;

/// Where an agent runs, and so how to get to it.
#[derive(Clone, Debug, PartialEq)]
pub enum Place {
    Host(HostInfo),
    Tab(PaneAgent),
}

/// What herdr's panes hold, as of the time it was asked.
#[derive(Clone, Debug, Default)]
pub struct Tabs {
    pub list: Vec<PaneAgent>,
    pub asked_at: i64,
}

/// One start frag made, kept while its host or its herdr pane is there.
#[derive(Clone, Debug)]
pub struct Start {
    /// The host's id, or the pane's.
    pub id: String,
    pub session: Option<String>,
    pub agent: AgentKind,
    pub native: Option<String>,
    pub cwd: PathBuf,
    pub tab: Option<String>,
    /// Native sessions of this agent and folder that were there before.
    pub before: Vec<String>,
    pub workspace: String,
    pub started_at: i64,
    /// Pid and start time of its host.
    pub process: Option<(i32, u64)>,
}

impl Start {
    /// Its host lives, also when its files are gone.
    fn lives(&self) -> bool { self.process.is_some_and(host::lives) }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Running {
    /// The frag session; unknown until the agent has written something frag can tell it by.
    pub session: Option<String>,
    /// Of a crew the Coordinator's.
    pub agent: AgentKind,
    /// What a crew does, as its runner wrote it down.
    pub crew: Option<State>,
    /// It is Solo, which runs like a crew.
    pub solo: bool,
    /// The native session, when it was known at the start.
    pub native: Option<String>,
    pub cwd: PathBuf,
    pub title: String,
    pub started_at: Option<i64>,
    /// The workspace frag showed when it started this.
    pub workspace: Option<String>,
    pub state: Option<RunState>,
    /// Another window shows it.
    pub attached: bool,
    pub place: Place,
}

impl Running {
    fn of_host(host: HostInfo) -> Option<Self> {
        Some(Running {
            session: host.session.clone(),
            agent: host.agent?,
            crew: None,
            solo: false,
            native: host.native.clone(),
            cwd: host.cwd.clone(),
            title: host.title.clone(),
            started_at: Some(host.started_at),
            workspace: None,
            state: Some(host.state),
            attached: host.attached,
            place: Place::Host(host),
        })
    }

    fn of_tab(tab: PaneAgent, start: Option<&Start>) -> Option<Self> {
        let agent = tab.agent.or(start.map(|s| s.agent))?;
        Some(Running {
            session: None,
            agent,
            crew: None,
            solo: false,
            native: tab.native_id.clone(),
            cwd: tab.cwd.clone(),
            title: format!("new {} session", agent.name()),
            started_at: None,
            workspace: None,
            state: tab.state,
            attached: false,
            place: Place::Tab(tab),
        })
    }

    pub fn id(&self) -> &str {
        match &self.place {
            Place::Host(host) => &host.id,
            Place::Tab(tab) => &tab.pane,
        }
    }

    /// The id of its row in the list: the session, or its own until it has one.
    pub fn row_id(&self) -> String {
        self.session.clone().unwrap_or_else(|| format!("new:{}", self.id()))
    }

    /// Who runs, for the user.
    pub fn who(&self) -> &'static str {
        match self.crew {
            Some(_) if self.solo => "solo",
            Some(_) => "crew",
            None => self.agent.name(),
        }
    }

    /// The state in the words of the list.
    pub fn word(&self) -> &'static str {
        if let Some(state) = self.crew { return crew::cli::word(state, true); }
        match self.state {
            Some(RunState::Works) => "works",
            Some(RunState::NeedsYou) => "needs you",
            _ if self.attached => "open in another window",
            Some(RunState::Idle) => "idle",
            Some(RunState::Done) => "done in the background",
            Some(RunState::Starting) => "starting",
            None => "",
        }
    }

    pub fn busy(&self) -> bool {
        matches!(self.state, Some(RunState::Works | RunState::NeedsYou | RunState::Starting))
    }

    /// The smaller, the more the user wants to see it when a session has two agents.
    pub fn urgency(&self) -> u8 {
        match self.state {
            Some(RunState::NeedsYou) => 0,
            Some(RunState::Works | RunState::Starting) => 1,
            _ if self.attached => 2,
            Some(RunState::Idle) => 3,
            Some(RunState::Done) => 4,
            None => 5,
        }
    }
}

/// The native sessions of `agent` that frag knows in `cwd`.
pub fn natives_in(store: &Store, agent: AgentKind, cwd: &Path) -> Result<Vec<String>> {
    let folder = real(cwd);
    let mut query = store.conn.prepare("SELECT native_id, cwd FROM segments WHERE agent=?1")?;
    let rows = query.query_map([agent.as_str()], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
    let mut found = Vec::new();
    for row in rows {
        let (native, cwd) = row?;
        if real(Path::new(&cwd)) == folder {
            found.push(native);
        }
    }
    Ok(found)
}

pub fn record(store: &Store, start: &Start) -> Result<()> {
    store.conn.execute(
        "INSERT OR REPLACE INTO starts(id, session_id, agent, native_id, cwd, tab, before, workspace, started_at, recorded_at, pid, start_ticks)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
        params![start.id, start.session, start.agent.as_str(), start.native, start.cwd.to_string_lossy(), start.tab,
            serde_json::to_string(&start.before)?, start.workspace, start.started_at, now_ms(),
            start.process.map(|p| p.0), start.process.map(|p| p.1 as i64)],
    )?;
    Ok(())
}

/// Every record with the time it was written.
fn starts(store: &Store) -> Result<Vec<(Start, i64)>> {
    let mut query = store.conn.prepare(
        "SELECT id, session_id, agent, native_id, cwd, tab, before, workspace, started_at, recorded_at, pid, start_ticks
         FROM starts ORDER BY recorded_at DESC")?;
    let rows = query.query_map([], |row| {
        let agent: String = row.get(2)?;
        let before: String = row.get(6)?;
        Ok((AgentKind::parse(&agent).map(|agent| Ok::<_, rusqlite::Error>(Start {
            id: row.get(0)?,
            session: row.get(1)?,
            agent,
            native: row.get(3)?,
            cwd: row.get::<_, String>(4)?.into(),
            tab: row.get(5)?,
            before: serde_json::from_str(&before).unwrap_or_default(),
            workspace: row.get(7)?,
            started_at: row.get(8)?,
            process: row.get::<_, Option<i32>>(10)?.zip(row.get::<_, Option<i64>>(11)?.map(|ticks| ticks as u64)),
        })).transpose()?, row.get::<_, i64>(9)?))
    })?;
    let mut found = Vec::new();
    for row in rows {
        if let (Some(start), at) = row? {
            found.push((start, at));
        }
    }
    Ok(found)
}

fn forget(store: &Store, id: &str) -> Result<()> {
    store.conn.execute("DELETE FROM starts WHERE id=?1", [id])?;
    Ok(())
}

/// The frag session a native one has joined.
fn of_native(store: &Store, agent: AgentKind, native: &str) -> Result<Option<String>> {
    Ok(store.conn.query_row(
        "SELECT session_id FROM segments WHERE agent=?1 AND native_id=?2 AND session_id IS NOT NULL",
        params![agent.as_str(), native], |row| row.get(0)).optional()?)
}

/// The session the agent of a host runs, once frag knows it: by its record, or by its native session.
pub fn session_of(store: &Store, id: &str, agent: AgentKind, native: Option<&str>) -> Result<Option<String>> {
    let (session, found) = store.conn.query_row("SELECT session_id, native_id FROM starts WHERE id=?1", [id],
        |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?))).optional()?.unwrap_or_default();
    match (session, found.as_deref().or(native)) {
        (None, Some(native)) => of_native(store, agent, native),
        (session, _) => Ok(session),
    }
}

/// Whether a host runs this native session already, also one frag no longer lists.
pub fn runs_native(store: &Store, hosts: &[HostInfo], agent: AgentKind, native: &str) -> Result<bool> {
    let listed = |id: &str| hosts.iter().any(|h| h.id == id);
    Ok(hosts.iter().any(|h| h.kind == HostKind::Agent && h.agent == Some(agent) && h.native.as_deref() == Some(native))
        || starts(store)?.iter().any(|(s, _)| s.tab.is_none() && s.agent == agent && s.native.as_deref() == Some(native)
            && (listed(&s.id) || s.lives())))
}

/// Whether the host of this session is ending: its agent is gone, and frag still reads what it wrote.
pub fn ends(store: &Store, hosts: &[HostInfo], session: &str, agent: AgentKind, native: Option<&str>) -> Result<bool> {
    let records = starts(store)?;
    let recorded = |h: &HostInfo| records.iter().any(|(s, _)| s.id == h.id && s.native.as_deref() == native);
    let mut found = hosts.iter().filter(|h| h.kind == HostKind::Agent && h.agent == Some(agent)
        && (h.session.as_deref() == Some(session) || native.is_some() && (h.native.as_deref() == native || recorded(h)))).peekable();
    Ok(found.peek().is_some() && found.all(|h| h.state == RunState::Done))
}

/// The start runs this session: by its record, or by its native session.
fn starts_of(store: &Store, start: &Start, session: &str) -> Result<bool> {
    Ok(start.session.as_deref() == Some(session) || match &start.native {
        Some(native) => of_native(store, start.agent, native)?.as_deref() == Some(session),
        None => false,
    })
}

/// The herdr tabs frag opened for this session and agent, newest first.
pub fn tab_starts(store: &Store, session: &str, agent: AgentKind) -> Result<Vec<Start>> {
    let mut found = Vec::new();
    for (start, _) in starts(store)? {
        if start.tab.is_some() && start.agent == agent && starts_of(store, &start, session)? {
            found.push(start);
        }
    }
    Ok(found)
}

/// For a window outside herdr, which cannot ask it: what to tell before the session is opened again.
pub fn tab_warning(store: &Store, session: &str, agent: AgentKind) -> Result<Option<String>> {
    Ok(tab_starts(store, session, agent)?.first().map(|s| format!(
        "{} was opened in a herdr tab {}; if it still runs, go there",
        agent.name(), crate::tui::theme::last_active(Some(s.started_at), now_ms()))))
}

/// A tab started after herdr was last asked may run the session, though the list does not show it.
pub fn refuse_unseen(store: &Store, session: &str, asked_at: i64) -> Result<()> {
    for (start, at) in starts(store)? {
        if start.tab.is_some() && at >= asked_at && starts_of(store, &start, session)? {
            bail!("{} still runs this session; stop it first", start.agent.name());
        }
    }
    Ok(())
}

/// What runs now, with herdr asked at this moment: for a move of files of these sessions, under their
/// start locks. A tab frag opened since `asked_at` counts even when herdr does not list it yet.
pub fn before_move(store: &Store, sessions: &[&str], hosts: Option<&Path>, herdr: Option<&Herdr>, asked_at: i64) -> Result<Vec<Running>> {
    let tabs = herdr.map(|herdr| {
        sessions.iter().try_for_each(|session| refuse_unseen(store, session, asked_at))?;
        let asked_at = now_ms();
        anyhow::Ok(Tabs { list: herdr.agents()?, asked_at })
    }).transpose()?;
    collect(store, hosts, tabs.as_ref())
}

/// The agents that run now, in frag's hosts and in herdr's panes, each with the session it belongs
/// to. Records of what is gone are dropped; `tabs` is absent outside herdr, which then keeps them.
pub fn collect(store: &Store, hosts: Option<&Path>, tabs: Option<&Tabs>) -> Result<Vec<Running>> {
    // Read first: what a record names was there before it was written.
    let mut records = starts(store)?;
    let listed = hosts.map(host::list).unwrap_or_default();
    let mut gone = Vec::new();
    records.retain(|(start, at)| {
        let there = match (&start.tab, tabs) {
            (None, _) => hosts.is_none() || start.lives() || listed.iter().any(|h| h.id == start.id),
            (Some(_), None) => true,
            (Some(_), Some(tabs)) => *at >= tabs.asked_at
                || tabs.list.iter().any(|t| t.pane == start.id && t.agent.is_none_or(|a| a == start.agent)),
        };
        if !there {
            gone.push(start.id.clone());
        }
        there
    });
    // Before the records of what ended are dropped.
    keep_answered(store)?;
    // Each is matched while the others are still known: two that could have one session get none.
    for id in &gone { ended(store, id, now_ms())?; }
    for id in gone {
        private_start::ended(store, &id, now_ms())?;
        forget(store, &id)?;
    }
    let record = |id: &str, tab: bool| records.iter().map(|(s, _)| s).find(|s| s.id == id && s.tab.is_some() == tab);
    let (mut running, crews, solos) = (Vec::new(), crew::db::states(&store.conn)?, crew::db::solos(&store.conn)?);
    for host in listed {
        let crew = host.session.as_ref().filter(|_| host.kind == HostKind::Crew).and_then(|session| crews.get(session).copied());
        // One without a state runs a session that is gone from the database.
        if host.kind == HostKind::Crew && crew.is_none() { continue; }
        let solo = host.session.as_ref().is_some_and(|session| solos.contains(session));
        running.extend(Running::of_host(host).map(|r| Running { crew, solo, state: crew.map(Into::into).or(r.state), ..r }));
    }
    if let Some(tabs) = tabs {
        running.extend(tabs.list.iter().filter_map(|tab| Running::of_tab(tab.clone(), record(&tab.pane, true))));
    }
    let mine: Vec<Option<&Start>> = running.iter().map(|r| record(r.id(), matches!(r.place, Place::Tab(_)))).collect();
    for (r, start) in running.iter_mut().zip(&mine) {
        if let Some(start) = start {
            r.native = r.native.take().or_else(|| start.native.clone());
            r.started_at = Some(start.started_at);
            r.workspace = Some(start.workspace.clone());
            // Only herdr sees which session a pane runs; `link` below guesses.
            if let Place::Tab(PaneAgent { native_id: Some(native), .. }) = &r.place {
                private_start::found(store, &start.id, native)?;
                // The user may have gone to another session in the agent itself.
                store.conn.execute("UPDATE starts SET native_id=?2, session_id=COALESCE(?3, session_id) WHERE id=?1",
                    params![start.id, native, of_native(store, start.agent, native)?])?;
            }
        }
    }
    let records: Vec<&Start> = records.iter().map(|(s, _)| s).collect();
    link(store, &mut running, &mine, &records)?;
    // What a record's native session has joined is its session.
    store.conn.execute(
        "UPDATE starts SET session_id=(SELECT g.session_id FROM segments g
             WHERE g.agent=starts.agent AND g.native_id=starts.native_id)
         WHERE session_id IS NULL", [])?;
    keep_answered(store)?;
    // A tab of an unknown session counts only when frag opened it.
    running.retain(|r| r.session.is_some() || r.started_at.is_some() || matches!(r.place, Place::Host(_)));
    Ok(running)
}

/// The agent of `start` is gone and its files are read: finds the session of one that started without any, by the
/// rules of `link`, before nothing knows the start.
pub(crate) fn ended(store: &Store, id: &str, at: i64) -> Result<()> {
    let records: Vec<Start> = starts(store)?.into_iter().map(|(start, _)| start).collect();
    let waits = |s: &Start| s.session.is_none() && s.native.is_none();
    if let Some(start) = records.iter().find(|s| s.id == id && waits(s)) {
        let mut mine = appeared(store, start, at)?;
        mine.retain(|(native, session)| !records.iter().any(|s| s.agent == start.agent
            && (s.native.as_ref() == Some(native) || s.session.as_ref() == Some(session))));
        if let [(native, session)] = mine.as_slice() {
            let mut of_others = false;
            for other in records.iter().filter(|s| s.id != id && s.agent == start.agent && waits(s)) {
                of_others |= appeared(store, other, at)?.iter().any(|(n, _)| n == native);
            }
            if !of_others {
                store.conn.execute("UPDATE starts SET native_id=?2, session_id=?3 WHERE id=?1", params![id, native, session])?;
            }
        }
    }
    keep_answered(store)
}

/// The native sessions, with their sessions, that began in the folder of a start after it and until `until`, and that no
/// link explains.
fn appeared(store: &Store, start: &Start, until: i64) -> Result<Vec<(String, String)>> {
    let mut query = store.conn.prepare(
        "SELECT native_id, session_id FROM segments g
         WHERE agent=?1 AND session_id IS NOT NULL AND COALESCE(started_at, last_activity_at, 0) BETWEEN ?2 AND ?3
         AND NOT EXISTS (SELECT 1 FROM agent_links l WHERE l.agent=g.agent AND l.native_id=g.native_id)")?;
    let rows = query.query_map(params![start.agent.as_str(), start.started_at - CLOCK_SLACK_MS, until], |row| Ok((row.get(0)?, row.get(1)?)))?;
    let mut found: Vec<(String, String)> = rows.collect::<rusqlite::Result<_>>()?;
    let here: HashSet<String> = natives_in(store, start.agent, &start.cwd)?.into_iter().collect();
    found.retain(|(native, _)| here.contains(native) && !start.before.contains(native));
    Ok(found)
}

/// A session the user opened from frag stays in the list, however little was said in it.
fn keep_answered(store: &Store) -> Result<()> {
    store.conn.execute(
        "UPDATE sessions SET keep=1, hidden=NULL WHERE hidden IN ('no-task','smoke-test','no-reply') AND id IN (
             SELECT session_id FROM starts WHERE session_id IS NOT NULL
             UNION SELECT g.session_id FROM segments g JOIN starts s ON s.agent=g.agent AND s.native_id=g.native_id)", [])?;
    Ok(())
}

/// The name of an agent's tab, for show only: `frag-<8 characters of the session>-<agent>`.
pub fn tab_name(id: &str, agent: AgentKind) -> String {
    let short: String = id.chars().filter(char::is_ascii_alphanumeric).take(8).collect();
    format!("frag-{}-{agent}", short.to_ascii_lowercase())
}

/// Finds the session of those that started without one: by the native session, by the record of the
/// start, else as the first native session that appeared since the start. That match is stored; with
/// two of them, or two starts for one, there is none. A native session of another entry or link is
/// never a candidate. A record without an entry (a tab herdr is not asked about) is matched too.
fn link(store: &Store, running: &mut [Running], mine: &[Option<&Start>], records: &[&Start]) -> Result<()> {
    for (r, start) in running.iter_mut().zip(mine).filter(|(r, _)| r.session.is_none()) {
        if let Some(native) = &r.native {
            r.session = of_native(store, r.agent, native)?;
        }
        if r.session.is_none() {
            r.session = start.and_then(|s| s.session.clone());
        }
    }
    let taken: HashSet<&str> = records.iter().filter_map(|s| s.native.as_deref())
        .chain(running.iter().filter_map(|r| r.native.as_deref())).collect();
    let owned: HashSet<(AgentKind, &str)> = running.iter().filter_map(|r| Some((r.agent, r.session.as_deref()?)))
        .chain(records.iter().filter_map(|s| Some((s.agent, s.session.as_deref()?)))).collect();
    // Each start that waits for its session, with its entry when it has one.
    let entries = running.iter().zip(mine).enumerate()
        .filter(|(_, (r, _))| r.session.is_none() && r.native.is_none())
        .filter_map(|(i, (_, start))| Some(((*start)?, Some(i))));
    let others = records.iter().copied()
        .filter(|s| s.session.is_none() && s.native.is_none() && !mine.iter().flatten().any(|m| m.id == s.id))
        .map(|s| (s, None));
    let mut found: Vec<(&Start, Option<usize>, String)> = Vec::new();
    for (start, entry) in entries.chain(others) {
        let mut new = appeared(store, start, i64::MAX)?;
        new.retain(|(native, session)| !taken.contains(native.as_str()) && !owned.contains(&(start.agent, session.as_str())));
        if new.len() == 1 {
            found.extend(new.pop().map(|(native, _)| (start, entry, native)));
        }
    }
    drop((taken, owned));
    for (start, entry, native) in &found {
        // Two that could both be it: neither.
        if found.iter().filter(|(s, _, n)| s.agent == start.agent && n == native).count() == 1 {
            store.conn.execute("UPDATE starts SET native_id=?2 WHERE id=?1", params![start.id, native])?;
            if let Some(i) = *entry {
                running[i].session = of_native(store, start.agent, native)?;
                running[i].native = Some(native.clone());
            }
        }
    }
    Ok(())
}

pub(crate) fn real(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// The agent itself; a crew is not opened as one.
pub fn find<'a>(running: &'a [Running], session: &str, agent: AgentKind) -> Option<&'a Running> {
    running.iter().find(|r| r.crew.is_none() && r.agent == agent && r.session.as_deref() == Some(session))
}

/// A session an agent runs stays where it is: its files are in use.
pub fn refuse(running: &[Running], session: &str) -> Result<()> {
    match running.iter().find(|r| r.session.as_deref() == Some(session)) {
        Some(r) => bail!("{} still runs this session; stop it first", if r.crew.is_some() { "a window of frag" } else { r.agent.name() }),
        None => Ok(()),
    }
}

/// Refuses while an agent has this native session open, also under another session of frag.
pub fn refuse_native(store: &Store, running: &[Running], agent: AgentKind, native: &str) -> Result<()> {
    for r in running.iter().filter(|r| r.agent == agent) {
        // A session begun in a host is known by its link only.
        let linked = match &r.place {
            Place::Host(HostInfo { link: Some(link), .. }) => store.conn.query_row(
                "SELECT native_id FROM agent_links WHERE link=?1", [link], |row| row.get::<_, Option<String>>(0)).optional()?.flatten(),
            _ => None,
        };
        if r.native.as_deref() == Some(native) || linked.as_deref() == Some(native) {
            bail!("{} still runs this session; stop it first", agent.name());
        }
    }
    Ok(())
}

/// Moves a segment to another session, unless its agent runs it: a host keeps the session it was started
/// with, so everything that asks for the new one would miss it. `running` is asked under the start locks.
pub fn move_segment(store: &Store, paths: &Paths, segment: &str, target: &str, running: impl FnOnce(&[&str]) -> Result<Vec<Running>>) -> Result<()> {
    let found = store.segment(segment)?.context("unknown segment")?;
    let native = segment.split_once(':').map_or("", |(_, native)| native);
    let from = found.session_id.filter(|from| from != target);
    let _starts = from.as_deref().into_iter().chain([target])
        .map(|sid| ActiveSessionLock::try_acquire_start(paths, sid, found.agent))
        .collect::<Result<Vec<_>>>().context("an agent is starting in one of these sessions")?;
    let both: Vec<&str> = from.as_deref().into_iter().chain([target]).collect();
    let mut running = running(&both)?;
    refuse_native(store, &running, found.agent, native)?;
    running.retain(|r| r.crew.is_some() || r.agent == found.agent);
    for sid in both {
        refuse(&running, sid)?;
        if launch::running_agents(paths, sid).contains(&found.agent) {
            bail!("{} still runs this session; stop it first", found.agent.name());
        }
        // Only a crew holds the session itself, whatever its Coordinator is.
        if launch::is_session_active(paths, sid) {
            bail!("a window of frag still works in this session; stop it first");
        }
    }
    store.attach_segment(segment, target)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::model::SegmentMeta;
    use crate::store::SegmentUpsert;

    /// The state of a host that runs in this process, as a state file has it.
    pub(crate) fn info(id: &str, session: Option<&str>, agent: AgentKind, cwd: &Path) -> HostInfo {
        let (pid, start_ticks) = host::own_process().unwrap();
        HostInfo {
            id: id.into(), kind: HostKind::Agent, pid, start_ticks, session: session.map(str::to_string), link: None,
            agent: Some(agent), native: None, cwd: cwd.into(), title: "stub".into(), started_at: 10_000,
            attached: false, schema: 1, state: RunState::Works, socket: None,
        }
    }

    pub(crate) fn put(dir: &Path, info: &HostInfo) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(format!("{}.json", info.id)), serde_json::to_vec(info).unwrap()).unwrap();
    }

    /// The record frag keeps of a start in a host, with nothing there before.
    pub(crate) fn recorded(store: &Store, info: &HostInfo) {
        record(store, &Start {
            id: info.id.clone(), session: info.session.clone(), agent: info.agent.unwrap(), native: info.native.clone(),
            cwd: info.cwd.clone(), tab: None, before: Vec::new(), workspace: "personal".into(), started_at: info.started_at, process: None,
        }).unwrap();
    }

    pub(crate) fn native(store: &Store, agent: AgentKind, id: &str, cwd: &Path, started_at: i64) -> String {
        let meta = SegmentMeta { started_at: Some(started_at), ..Default::default() };
        let segment = store.upsert_segment(&SegmentUpsert {
            agent, native_id: id, transcript_path: id, cwd: &cwd.to_string_lossy(), meta: &meta,
        }).unwrap();
        store.ensure_session_for_segment(&segment).unwrap()
    }

    #[test]
    fn a_crew_of_another_database_is_left_out() {
        let root = tempfile::tempdir().unwrap();
        let (store, dir) = (Store::open_in_memory().unwrap(), root.path().join("hosts"));
        put(&dir, &HostInfo { kind: HostKind::Crew, ..info("c1", Some("elsewhere"), AgentKind::Claude, root.path()) });
        assert!(collect(&store, Some(&dir), None).unwrap().is_empty());
    }

    #[test]
    fn a_segment_its_agent_runs_does_not_move() {
        let tmp = tempfile::tempdir().unwrap();
        let (paths, hosts) = (Paths::with_home(tmp.path()), tmp.path().join("hosts"));
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();
        let from = native(&store, AgentKind::Claude, "live", tmp.path(), 100);
        let target = store.create_session("target", "/w", "frag").unwrap();
        let go = || move_segment(&store, &paths, "claude:live", &target, |sids| before_move(&store, sids, Some(&hosts), None, 0));
        put(&hosts, &info("h1", Some(&from), AgentKind::Claude, tmp.path()));
        assert_eq!(go().unwrap_err().to_string(), "Claude still runs this session; stop it first");
        std::fs::remove_file(hosts.join("h1.json")).unwrap();
        let held = ActiveSessionLock::try_acquire_agent(&paths, &from, AgentKind::Claude).unwrap();
        assert!(go().is_err());
        drop(held);
        // Another agent of the session holds nothing of it, and a start in the target does.
        put(&hosts, &info("h2", Some(&from), AgentKind::Codex, tmp.path()));
        let start = ActiveSessionLock::try_acquire_start(&paths, &target, AgentKind::Claude).unwrap();
        assert_eq!(go().unwrap_err().to_string(), "an agent is starting in one of these sessions");
        drop(start);
        go().unwrap();
        assert_eq!(store.segment("claude:live").unwrap().unwrap().session_id, Some(target.clone()));
        // Moved before frag looked at that: the files stay while the agent has them, by its native session or its link.
        store.conn.execute("INSERT INTO agent_links(link, session_id, agent, native_id, created_at) VALUES('l1', ?1, 'claude', 'live', 0)", [&target]).unwrap();
        for host in [HostInfo { native: Some("live".into()), ..info("h3", Some("gone"), AgentKind::Claude, tmp.path()) },
            HostInfo { link: Some("l1".into()), ..info("h3", Some("gone"), AgentKind::Claude, tmp.path()) }] {
            put(&hosts, &host);
            let running = collect(&store, Some(&hosts), None).unwrap();
            refuse(&running, &target).unwrap();
            let shown = crate::trash::native_files(&store, &target).unwrap();
            let err = crate::trash::trash_native(&store, &paths, &target, &shown, || Ok(running)).unwrap_err();
            assert_eq!(err.to_string(), "Claude still runs this session; stop it first");
        }
    }

    #[test]
    fn a_segment_moves_into_no_session_that_its_agent_or_a_crew_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let (paths, hosts) = (Paths::with_home(tmp.path()), tmp.path().join("hosts"));
        paths.ensure().unwrap();
        let store = Store::open_in_memory().unwrap();
        let from = native(&store, AgentKind::Claude, "one", tmp.path(), 100);
        let target = store.create_session("target", "/w", "frag").unwrap();
        let go = |segment: &str| move_segment(&store, &paths, segment, &target, |sids| before_move(&store, sids, Some(&hosts), None, 0));
        put(&hosts, &info("h1", Some(&target), AgentKind::Claude, tmp.path()));
        assert_eq!(go("claude:one").unwrap_err().to_string(), "Claude still runs this session; stop it first");
        std::fs::remove_file(hosts.join("h1.json")).unwrap();
        // A crew whose Coordinator is another agent, on either side; its host is not listed.
        for sid in [&from, &target] {
            let crew = ActiveSessionLock::try_acquire(&paths, sid).unwrap();
            assert_eq!(go("claude:one").unwrap_err().to_string(), "a window of frag still works in this session; stop it first");
            drop(crew);
        }
        // One that is in no session yet, and runs.
        store.conn.execute("UPDATE segments SET session_id=NULL WHERE id='claude:one'", []).unwrap();
        put(&hosts, &HostInfo { native: Some("one".into()), ..info("h2", None, AgentKind::Claude, tmp.path()) });
        assert_eq!(go("claude:one").unwrap_err().to_string(), "Claude still runs this session; stop it first");
        std::fs::remove_file(hosts.join("h2.json")).unwrap();
        go("claude:one").unwrap();
    }

    fn sessions(store: &Store, dir: &Path) -> Vec<Option<String>> {
        let mut running = collect(store, Some(dir), None).unwrap();
        running.sort_by(|a, b| a.id().cmp(b.id()));
        running.into_iter().map(|r| r.session).collect()
    }

    #[test]
    fn a_new_session_belongs_to_the_host_when_exactly_one_appeared_since_the_start() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, cwd) = (tmp.path().join("hosts"), tmp.path().to_path_buf());
        let store = Store::open_in_memory().unwrap();
        put(&dir, &info("h1", None, AgentKind::Codex, &cwd));
        recorded(&store, &info("h1", None, AgentKind::Codex, &cwd));
        native(&store, AgentKind::Codex, "old", &cwd, 100);
        native(&store, AgentKind::Codex, "elsewhere", Path::new("/nowhere"), 20_000);
        native(&store, AgentKind::Agy, "other-agent", &cwd, 20_000);
        assert_eq!(sessions(&store, &dir), [None]);
        let new = native(&store, AgentKind::Codex, "new", &cwd, 20_000);
        assert_eq!(sessions(&store, &dir), [Some(new.clone())]);
        native(&store, AgentKind::Codex, "second", &cwd, 30_000);
        assert_eq!(sessions(&store, &dir), [Some(new)]);
    }

    #[test]
    fn what_was_there_before_is_not_it_and_two_new_ones_are_no_guess() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, cwd) = (tmp.path().join("hosts"), tmp.path().to_path_buf());
        let store = Store::open_in_memory().unwrap();
        let host = info("h1", None, AgentKind::Codex, &cwd);
        put(&dir, &host);
        native(&store, AgentKind::Codex, "earlier", &cwd, 20_000);
        record(&store, &Start {
            id: "h1".into(), session: None, agent: AgentKind::Codex, native: None, cwd: cwd.clone(), tab: None,
            before: natives_in(&store, AgentKind::Codex, &cwd).unwrap(), workspace: "personal".into(), started_at: 10_000, process: None,
        }).unwrap();
        assert_eq!(sessions(&store, &dir), [None]);
        native(&store, AgentKind::Codex, "one", &cwd, 20_000);
        native(&store, AgentKind::Codex, "two", &cwd, 20_000);
        assert_eq!(sessions(&store, &dir), [None]);
    }

    #[test]
    fn two_hosts_that_could_both_have_it_get_neither() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, cwd) = (tmp.path().join("hosts"), tmp.path().to_path_buf());
        let store = Store::open_in_memory().unwrap();
        put(&dir, &info("h1", None, AgentKind::Agy, &cwd));
        put(&dir, &info("h2", None, AgentKind::Agy, &cwd));
        recorded(&store, &info("h1", None, AgentKind::Agy, &cwd));
        recorded(&store, &info("h2", None, AgentKind::Agy, &cwd));
        native(&store, AgentKind::Agy, "new", &cwd, 20_000);
        assert_eq!(sessions(&store, &dir), [None, None]);
    }

    #[test]
    fn a_start_stays_while_its_host_lives() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let (pid, ticks) = host::own_process().unwrap();
        let start = |id: &str, process| record(&store, &Start {
            id: id.into(), session: None, agent: AgentKind::Codex, native: None, cwd: tmp.path().into(), tab: None,
            before: Vec::new(), workspace: "personal".into(), started_at: 10_000, process,
        }).unwrap();
        start("lives", Some((pid, ticks)));
        start("ended", Some((pid, ticks + 1)));
        store.conn.execute("UPDATE starts SET recorded_at=0", []).unwrap();
        collect(&store, Some(&tmp.path().join("hosts")), None).unwrap();
        let ids: Vec<String> = starts(&store).unwrap().into_iter().map(|(start, _)| start.id).collect();
        assert_eq!(ids, ["lives"]);
        // What appears then is found by the record alone.
        assert_eq!(session_of(&store, "lives", AgentKind::Codex, None).unwrap(), None);
        let sid = native(&store, AgentKind::Codex, "n1", tmp.path(), 20_000);
        store.conn.execute("UPDATE starts SET native_id='n1'", []).unwrap();
        assert_eq!(session_of(&store, "lives", AgentKind::Codex, None).unwrap(), Some(sid));
        assert!(runs_native(&store, &[], AgentKind::Codex, "n1").unwrap());
        assert!(!runs_native(&store, &[], AgentKind::Agy, "n1").unwrap());
    }

    #[test]
    fn a_short_answer_of_an_agent_frag_started_is_not_hidden() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let start = |id: &str, native: &str| record(&store, &Start {
            id: id.into(), session: None, agent: AgentKind::Codex, native: Some(native.into()), cwd: tmp.path().into(), tab: None,
            before: Vec::new(), workspace: "personal".into(), started_at: 10_000, process: None,
        }).unwrap();
        let hide = |sid: &str, why: &str| store.conn.execute("UPDATE sessions SET hidden=?2 WHERE id=?1", params![sid, why]).unwrap();
        let hidden = |sid: &str| store.session(sid).unwrap().hidden;
        let ids: Vec<String> = ["n1", "n2", "n3"].iter().map(|n| native(&store, AgentKind::Codex, n, tmp.path(), 20_000)).collect();
        start("h1", "n1");
        start("h2", "n2");
        for (sid, why) in ids.iter().zip(["no-task", "subagent", "no-reply"]) { hide(sid, why); }
        store.conn.execute("UPDATE starts SET recorded_at=0", []).unwrap();
        // Both have ended by now, which drops their records.
        collect(&store, Some(&tmp.path().join("hosts")), None).unwrap();
        assert!(starts(&store).unwrap().is_empty());
        assert_eq!([hidden(&ids[0]), hidden(&ids[1]), hidden(&ids[2])], [None, Some("subagent".into()), Some("no-reply".into())]);
        store.refresh_hidden(&ids[0]).unwrap();
        assert_eq!(hidden(&ids[0]), None);
    }

    #[test]
    fn a_short_session_is_found_when_its_agent_has_ended() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("hosts");
        let short = |store: &Store, id: &str, at| {
            let sid = native(store, AgentKind::Codex, id, tmp.path(), at);
            store.conn.execute("UPDATE sessions SET hidden='no-reply' WHERE id=?1", [&sid]).unwrap();
            sid
        };
        let start = |store: &Store, id: &str| recorded(store, &info(id, None, AgentKind::Codex, tmp.path()));
        let shown = |store: &Store, sid: &str| store.session(sid).unwrap().hidden.is_none();

        // Its host reads the files last. What came later, from the user's own terminal, is not it.
        let store = Store::open_in_memory().unwrap();
        start(&store, "h1");
        let (mine, later) = (short(&store, "n1", 20_000), short(&store, "n2", 40_000));
        ended(&store, "h1", 30_000).unwrap();
        assert!(shown(&store, &mine) && !shown(&store, &later));

        // Nobody looked before it was gone.
        let store = Store::open_in_memory().unwrap();
        start(&store, "h1");
        store.conn.execute("UPDATE starts SET recorded_at=0", []).unwrap();
        let mine = short(&store, "n1", 20_000);
        collect(&store, Some(&dir), None).unwrap();
        assert!(shown(&store, &mine) && starts(&store).unwrap().is_empty());

        // Two sessions for one start, or two starts for one session, are no guess.
        let store = Store::open_in_memory().unwrap();
        start(&store, "h1");
        let both = [short(&store, "n1", 20_000), short(&store, "n2", 21_000)];
        ended(&store, "h1", 30_000).unwrap();
        assert!(both.iter().all(|sid| !shown(&store, sid)));
        let store = Store::open_in_memory().unwrap();
        start(&store, "h1");
        start(&store, "h2");
        let one = short(&store, "n1", 20_000);
        ended(&store, "h1", 30_000).unwrap();
        assert!(!shown(&store, &one));
        // Nor when both are found gone at once.
        store.conn.execute("UPDATE starts SET recorded_at=0", []).unwrap();
        collect(&store, Some(&dir), None).unwrap();
        assert!(!shown(&store, &one) && starts(&store).unwrap().is_empty());
    }

    /// A herdr tab frag opened for a new session, without a native session yet.
    fn new_tab(store: &Store, id: &str, cwd: &Path) {
        record(store, &Start {
            id: id.into(), session: None, agent: AgentKind::Codex, native: None, cwd: cwd.into(), tab: Some("w1:t1".into()),
            before: Vec::new(), workspace: "personal".into(), started_at: 10_000, process: None,
        }).unwrap();
    }

    #[test]
    fn a_tab_started_as_new_is_known_by_its_session_once_indexed() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        new_tab(&store, "w1:p1", tmp.path());
        let sid = native(&store, AgentKind::Codex, "n1", tmp.path(), 20_000);
        // Outside herdr, which cannot be asked.
        collect(&store, None, None).unwrap();
        assert_eq!(tab_starts(&store, &sid, AgentKind::Codex).unwrap().len(), 1);
        assert!(tab_warning(&store, &sid, AgentKind::Codex).unwrap().is_some());
        assert!(refuse_unseen(&store, &sid, 0).is_err());

        // A native session known at the start is enough, before anything linked it.
        store.conn.execute("UPDATE starts SET session_id=NULL", []).unwrap();
        assert_eq!(tab_starts(&store, &sid, AgentKind::Codex).unwrap().len(), 1);
        assert!(refuse_unseen(&store, &sid, 0).is_err());
        assert!(tab_starts(&store, &sid, AgentKind::Claude).unwrap().is_empty());
    }

    #[test]
    fn a_native_session_herdr_reports_for_a_pane_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        new_tab(&store, "w1:p1", tmp.path());
        let sid = native(&store, AgentKind::Codex, "resumed", Path::new("/nowhere"), 1);
        let tabs = Tabs { list: vec![PaneAgent {
            tab: "w1:t1".into(), pane: "w1:p1".into(), name: String::new(), agent: Some(AgentKind::Codex), crew: None, state: None,
            cwd: tmp.path().into(), native_id: Some("resumed".into()),
        }], asked_at: now_ms() + 1 };
        collect(&store, None, Some(&tabs)).unwrap();
        assert_eq!(tab_starts(&store, &sid, AgentKind::Codex).unwrap().len(), 1);
    }

    #[test]
    fn the_session_of_another_entry_or_link_is_never_the_new_one() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, cwd) = (tmp.path().join("hosts"), tmp.path().to_path_buf());
        let store = Store::open_in_memory().unwrap();
        // h1 took over a session with a handoff; its new native session joined that one.
        let sid = native(&store, AgentKind::Claude, "earlier", &cwd, 100);
        let first = info("h1", Some(&sid), AgentKind::Codex, &cwd);
        for host in [&first, &info("h2", None, AgentKind::Codex, &cwd)] {
            put(&dir, host);
            recorded(&store, host);
        }
        native(&store, AgentKind::Codex, "handed", &cwd, 20_000);
        store.conn.execute("UPDATE segments SET session_id=?1 WHERE native_id='handed'", [&sid]).unwrap();
        assert_eq!(sessions(&store, &dir), [Some(sid.clone()), None]);

        // h1 is gone, its link still says whose it is.
        std::fs::remove_file(dir.join("h1.json")).unwrap();
        store.conn.execute("INSERT INTO agent_links(link, session_id, agent, native_id, created_at) VALUES('9c1e44d0', ?1, 'codex', 'handed', 0)", [&sid]).unwrap();
        assert_eq!(sessions(&store, &dir), [None]);

        let own = native(&store, AgentKind::Codex, "own", &cwd, 30_000);
        assert_eq!(sessions(&store, &dir), [Some(own)]);
    }

    #[test]
    fn a_known_native_session_links_whatever_its_time() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, cwd) = (tmp.path().join("hosts"), tmp.path().to_path_buf());
        let store = Store::open_in_memory().unwrap();
        put(&dir, &HostInfo { native: Some("n1".into()), ..info("h1", None, AgentKind::Claude, &cwd) });
        let sid = native(&store, AgentKind::Claude, "n1", Path::new("/nowhere"), 1);
        assert_eq!(sessions(&store, &dir), [Some(sid)]);
    }

    #[test]
    fn the_state_has_plain_words() {
        let mut r = Running::of_host(info("h1", None, AgentKind::Claude, Path::new("/w"))).unwrap();
        let words: Vec<_> = [RunState::Works, RunState::NeedsYou, RunState::Idle, RunState::Done].map(|s| {
            r.state = Some(s);
            r.word()
        }).into();
        assert_eq!(words, ["works", "needs you", "idle", "done in the background"]);
        r.attached = true;
        assert_eq!(r.word(), "open in another window");
        r.state = Some(RunState::NeedsYou);
        assert_eq!(r.word(), "needs you", "it may be a tab nobody looks at");
    }
}
