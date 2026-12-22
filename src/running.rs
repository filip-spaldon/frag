//! What runs in the background, and which frag session it belongs to (SPEC §16.6).

use crate::crew::{self, db::State};
use crate::herdr::PaneAgent;
use crate::host::{self, HostInfo, HostKind, RunState};
use crate::model::{AgentKind, now_ms};
use crate::store::Store;
use anyhow::{Result, bail};
use rusqlite::{OptionalExtension, params};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// A native session may carry a start a little before the one of its host.
const CLOCK_SLACK_MS: i64 = 1000;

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
}

#[derive(Clone, Debug, PartialEq)]
pub struct Running {
    /// The frag session; unknown until the agent has written something frag can tell it by.
    pub session: Option<String>,
    /// Of a crew the Coordinator's.
    pub agent: AgentKind,
    /// What a crew does, as its runner wrote it down.
    pub crew: Option<State>,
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
    pub fn who(&self) -> &'static str { if self.crew.is_some() { "crew" } else { self.agent.name() } }

    /// The state in the words of the list.
    pub fn word(&self) -> &'static str {
        if let Some(state) = self.crew { return crew::cli::word(state, true); }
        match self.state {
            _ if self.attached => "open in another window",
            Some(RunState::Works) => "works",
            Some(RunState::NeedsYou) => "needs you",
            Some(RunState::Idle) => "idle",
            Some(RunState::Done) => "done in the background",
            None => "",
        }
    }

    pub fn busy(&self) -> bool {
        matches!(self.state, Some(RunState::Works | RunState::NeedsYou))
    }

    /// The smaller, the more the user wants to see it when a session has two agents.
    pub fn urgency(&self) -> u8 {
        match self.state {
            Some(RunState::NeedsYou) => 0,
            Some(RunState::Works) => 1,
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
        "INSERT OR REPLACE INTO starts(id, session_id, agent, native_id, cwd, tab, before, workspace, started_at, recorded_at)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![start.id, start.session, start.agent.as_str(), start.native, start.cwd.to_string_lossy(), start.tab,
            serde_json::to_string(&start.before)?, start.workspace, start.started_at, now_ms()],
    )?;
    Ok(())
}

/// Every record with the time it was written.
fn starts(store: &Store) -> Result<Vec<(Start, i64)>> {
    let mut query = store.conn.prepare(
        "SELECT id, session_id, agent, native_id, cwd, tab, before, workspace, started_at, recorded_at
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

/// The herdr tabs frag opened for this session and agent, newest first.
pub fn tab_starts(store: &Store, session: &str, agent: AgentKind) -> Result<Vec<Start>> {
    Ok(starts(store)?.into_iter().map(|(start, _)| start)
        .filter(|s| s.tab.is_some() && s.agent == agent && s.session.as_deref() == Some(session))
        .collect())
}

/// For a window outside herdr, which cannot ask it: what to tell before the session is opened again.
pub fn tab_warning(store: &Store, session: &str, agent: AgentKind) -> Result<Option<String>> {
    Ok(tab_starts(store, session, agent)?.first().map(|s| format!(
        "{} was opened in a herdr tab {}; if it still runs, go there",
        agent.name(), crate::tui::theme::last_active(Some(s.started_at), now_ms()))))
}

/// A tab started after herdr was last asked may run the session, though the list does not show it.
pub fn refuse_unseen(store: &Store, session: &str, asked_at: i64) -> Result<()> {
    match starts(store)?.iter().find(|(s, at)| s.tab.is_some() && *at >= asked_at && s.session.as_deref() == Some(session)) {
        Some((s, _)) => bail!("{} still runs this session; stop it first", s.agent.name()),
        None => Ok(()),
    }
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
            (None, _) => hosts.is_none() || listed.iter().any(|h| h.id == start.id),
            (Some(_), None) => true,
            (Some(_), Some(tabs)) => *at >= tabs.asked_at
                || tabs.list.iter().any(|t| t.pane == start.id && t.agent.is_none_or(|a| a == start.agent)),
        };
        if !there {
            gone.push(start.id.clone());
        }
        there
    });
    for id in gone {
        forget(store, &id)?;
    }
    let record = |id: &str, tab: bool| records.iter().map(|(s, _)| s).find(|s| s.id == id && s.tab.is_some() == tab);
    let (mut running, crews) = (Vec::new(), crew::db::states(&store.conn)?);
    for host in listed {
        let crew = host.session.as_ref().filter(|_| host.kind == HostKind::Crew).and_then(|session| crews.get(session).copied());
        // One without a state belongs to another database.
        if host.kind == HostKind::Crew && crew.is_none() { continue; }
        running.extend(Running::of_host(host).map(|r| Running { crew, state: crew.map(Into::into).or(r.state), ..r }));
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
        }
    }
    let taken: HashSet<String> = records.iter().filter_map(|(s, _)| s.native.clone())
        .chain(running.iter().filter_map(|r| r.native.clone())).collect();
    link(store, &mut running, &mine, &taken)?;
    // A tab of an unknown session counts only when frag opened it.
    running.retain(|r| r.session.is_some() || r.started_at.is_some() || matches!(r.place, Place::Host(_)));
    Ok(running)
}

/// The name of an agent's tab, for show only: `frag-<8 characters of the session>-<agent>`.
pub fn tab_name(id: &str, agent: AgentKind) -> String {
    let short: String = id.chars().filter(char::is_ascii_alphanumeric).take(8).collect();
    format!("frag-{}-{agent}", short.to_ascii_lowercase())
}

/// Finds the session of those that started without one: by the native session, by the record of the
/// start, else as the first native session that appeared since the start. That match is stored; with
/// two of them, or two starts for one, there is none.
fn link(store: &Store, running: &mut [Running], mine: &[Option<&Start>], taken: &HashSet<String>) -> Result<()> {
    let of_native = |agent: AgentKind, native: &str| -> Result<Option<String>> {
        Ok(store.conn.query_row(
            "SELECT session_id FROM segments WHERE agent=?1 AND native_id=?2 AND session_id IS NOT NULL",
            params![agent.as_str(), native], |row| row.get(0)).optional()?)
    };
    for (r, start) in running.iter_mut().zip(mine).filter(|(r, _)| r.session.is_none()) {
        if let Some(native) = &r.native {
            r.session = of_native(r.agent, native)?;
        }
        if r.session.is_none() {
            r.session = start.and_then(|s| s.session.clone());
        }
    }
    let mut found: HashMap<usize, (AgentKind, String)> = HashMap::new();
    for (i, r) in running.iter().enumerate().filter(|(_, r)| r.session.is_none() && r.native.is_none()) {
        let Some(start) = mine[i] else { continue };
        let mut query = store.conn.prepare(
            "SELECT native_id FROM segments
             WHERE agent=?1 AND session_id IS NOT NULL AND COALESCE(started_at, last_activity_at, 0) >= ?2")?;
        let rows = query.query_map(params![r.agent.as_str(), start.started_at - CLOCK_SLACK_MS], |row| row.get::<_, String>(0))?;
        let here: HashSet<String> = natives_in(store, r.agent, &start.cwd)?.into_iter().collect();
        let mut new = Vec::new();
        for native in rows {
            let native = native?;
            if here.contains(&native) && !start.before.contains(&native) && !taken.contains(&native) {
                new.push(native);
            }
        }
        if let [native] = new.as_slice() {
            found.insert(i, (r.agent, native.clone()));
        }
    }
    for (i, claim) in &found {
        // Two that could both be it: neither.
        if found.values().filter(|other| *other == claim).count() == 1 {
            store.conn.execute("UPDATE starts SET native_id=?2 WHERE id=?1", params![running[*i].id(), claim.1])?;
            running[*i].session = of_native(claim.0, &claim.1)?;
            running[*i].native = Some(claim.1.clone());
        }
    }
    Ok(())
}

fn real(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// The agent itself; a crew is not opened as one.
pub fn find<'a>(running: &'a [Running], session: &str, agent: AgentKind) -> Option<&'a Running> {
    running.iter().find(|r| r.crew.is_none() && r.agent == agent && r.session.as_deref() == Some(session))
}

/// A session an agent runs stays where it is: its files are in use.
pub fn refuse(running: &[Running], session: &str) -> Result<()> {
    match running.iter().find(|r| r.session.as_deref() == Some(session)) {
        Some(r) => bail!("{} still runs this session; stop it first", if r.crew.is_some() { "a crew" } else { r.agent.name() }),
        None => Ok(()),
    }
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
            attached: false, schema: 1, state: RunState::Works,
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
            cwd: info.cwd.clone(), tab: None, before: Vec::new(), workspace: "personal".into(), started_at: info.started_at,
        }).unwrap();
    }

    fn native(store: &Store, agent: AgentKind, id: &str, cwd: &Path, started_at: i64) -> String {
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
            before: natives_in(&store, AgentKind::Codex, &cwd).unwrap(), workspace: "personal".into(), started_at: 10_000,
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
    }
}
