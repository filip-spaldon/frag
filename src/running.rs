//! What runs in the background, and which frag session it belongs to (SPEC §16.6).

use crate::herdr::{Herdr, PaneAgent};
use crate::host::{self, HostInfo, HostKind, RunState};
use crate::model::AgentKind;
use crate::store::Store;
use anyhow::{Result, bail};
use rusqlite::{OptionalExtension, params};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// A native session may carry a start a little before the one of its host.
const CLOCK_SLACK_MS: i64 = 1000;

/// Where an agent runs, and so how to get to it.
#[derive(Clone, Debug, PartialEq)]
pub enum Place {
    Host(HostInfo),
    Tab(PaneAgent),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Running {
    /// The frag session; unknown until the agent has written something frag can tell it by.
    pub session: Option<String>,
    pub agent: AgentKind,
    /// The native session, when it was known at the start.
    pub native: Option<String>,
    pub cwd: PathBuf,
    pub title: String,
    pub started_at: Option<i64>,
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
            native: host.native.clone(),
            cwd: host.cwd.clone(),
            title: host.title.clone(),
            started_at: Some(host.started_at),
            state: Some(host.state),
            attached: host.attached,
            place: Place::Host(host),
        })
    }

    /// A tab frag did not start has no name: it is its pane.
    fn of_tab(tab: PaneAgent, starts: &HashMap<String, i64>) -> Option<Self> {
        Some(Running {
            session: None,
            agent: tab.agent?,
            native: tab.native_id.clone(),
            cwd: tab.cwd.clone(),
            title: format!("new {} session", tab.agent?.name()),
            started_at: starts.get(&tab.name).copied(),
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

    /// The state in the words of the list.
    pub fn word(&self) -> &'static str {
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

/// The agents that run now, in frag's hosts and in herdr's panes, each with the session it belongs
/// to. `starts` says when this frag opened the tab of a name.
pub fn collect(store: &Store, hosts: Option<&Path>, herdr: Option<&Herdr>, starts: &HashMap<String, i64>) -> Result<Vec<Running>> {
    let mut running: Vec<Running> = hosts.map(host::list).unwrap_or_default().into_iter()
        .filter(|h| h.kind == HostKind::Agent)
        .filter_map(Running::of_host)
        .collect();
    if let Some(herdr) = herdr {
        running.extend(herdr.agents()?.into_iter().filter_map(|tab| Running::of_tab(tab, starts)));
    }
    link(store, &mut running)?;
    // A tab of an unknown session counts only when this frag opened it.
    running.retain(|r| r.session.is_some() || r.started_at.is_some() || matches!(r.place, Place::Host(_)));
    Ok(running)
}

/// The name frag gives an agent's tab: `frag-<8 characters of the session>-<agent>`.
pub fn tab_name(id: &str, agent: AgentKind) -> String {
    let short: String = id.chars().filter(char::is_ascii_alphanumeric).take(8).collect();
    format!("frag-{}-{agent}", short.to_ascii_lowercase())
}

/// The session a tab's name stands for: by its own id, or by that of its native session.
fn named(store: &Store, r: &Running) -> Result<Option<String>> {
    let Place::Tab(tab) = &r.place else { return Ok(None) };
    let Some(short) = tab.name.strip_prefix("frag-").and_then(|n| n.split_once('-')).map(|n| n.0) else { return Ok(None) };
    let mut query = store.conn.prepare(
        "SELECT id FROM sessions WHERE substr(id, 1, 8)=?1
         UNION SELECT session_id FROM segments WHERE agent=?2 AND substr(native_id, 1, 8)=?1 AND session_id IS NOT NULL")?;
    let found = query.query_map(params![short, r.agent.as_str()], |row| row.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
    Ok(match found.as_slice() {
        [session] => Some(session.clone()),
        _ => None,
    })
}

/// Finds the session of those that started without one: by the native session, else by agent,
/// folder and start time, and only when that leaves exactly one.
fn link(store: &Store, running: &mut [Running]) -> Result<()> {
    for r in running.iter_mut().filter(|r| r.session.is_none()) {
        if let Some(native) = &r.native {
            r.session = store.conn.query_row(
                "SELECT session_id FROM segments WHERE agent=?1 AND native_id=?2 AND session_id IS NOT NULL",
                params![r.agent.as_str(), native], |row| row.get(0)).optional()?;
        }
    }
    for r in running.iter_mut().filter(|r| r.session.is_none()) {
        r.session = named(store, r)?;
    }
    let mut found: HashMap<usize, (AgentKind, String)> = HashMap::new();
    for (i, r) in running.iter().enumerate().filter(|(_, r)| r.session.is_none() && r.native.is_none()) {
        let Some(started_at) = r.started_at else { continue };
        let folder = real(&r.cwd);
        let mut query = store.conn.prepare(
            "SELECT DISTINCT session_id, cwd FROM segments
             WHERE agent=?1 AND session_id IS NOT NULL AND COALESCE(started_at, last_activity_at, 0) >= ?2")?;
        let rows = query.query_map(params![r.agent.as_str(), started_at - CLOCK_SLACK_MS],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
        let mut sessions = Vec::new();
        for row in rows {
            let (session, cwd) = row?;
            let taken = running.iter().any(|o| o.agent == r.agent && o.session.as_ref() == Some(&session));
            if !taken && real(Path::new(&cwd)) == folder {
                sessions.push(session);
            }
        }
        if let [session] = sessions.as_slice() {
            found.insert(i, (r.agent, session.clone()));
        }
    }
    for (i, claim) in &found {
        // Two that could both be it: neither.
        if found.values().filter(|other| *other == claim).count() == 1 {
            running[*i].session = Some(claim.1.clone());
        }
    }
    Ok(())
}

fn real(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

pub fn find<'a>(running: &'a [Running], session: &str, agent: AgentKind) -> Option<&'a Running> {
    running.iter().find(|r| r.agent == agent && r.session.as_deref() == Some(session))
}

/// A session an agent runs stays where it is: its files are in use.
pub fn refuse(running: &[Running], session: &str) -> Result<()> {
    match running.iter().find(|r| r.session.as_deref() == Some(session)) {
        Some(r) => bail!("{} still runs this session; stop it first", r.agent.name()),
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

    fn native(store: &Store, agent: AgentKind, id: &str, cwd: &Path, started_at: i64) -> String {
        let meta = SegmentMeta { started_at: Some(started_at), ..Default::default() };
        let segment = store.upsert_segment(&SegmentUpsert {
            agent, native_id: id, transcript_path: id, cwd: &cwd.to_string_lossy(), meta: &meta,
        }).unwrap();
        store.ensure_session_for_segment(&segment).unwrap()
    }

    fn sessions(store: &Store, dir: &Path) -> Vec<Option<String>> {
        let mut running = collect(store, Some(dir), None, &Default::default()).unwrap();
        running.sort_by(|a, b| a.id().cmp(b.id()));
        running.into_iter().map(|r| r.session).collect()
    }

    #[test]
    fn a_new_session_belongs_to_the_host_when_exactly_one_appeared_since_the_start() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, cwd) = (tmp.path().join("hosts"), tmp.path().to_path_buf());
        let store = Store::open_in_memory().unwrap();
        put(&dir, &info("h1", None, AgentKind::Codex, &cwd));
        native(&store, AgentKind::Codex, "old", &cwd, 100);
        native(&store, AgentKind::Codex, "elsewhere", Path::new("/nowhere"), 20_000);
        native(&store, AgentKind::Agy, "other-agent", &cwd, 20_000);
        assert_eq!(sessions(&store, &dir), [None]);
        let new = native(&store, AgentKind::Codex, "new", &cwd, 20_000);
        assert_eq!(sessions(&store, &dir), [Some(new)]);
        native(&store, AgentKind::Codex, "second", &cwd, 30_000);
        assert_eq!(sessions(&store, &dir), [None]);
    }

    #[test]
    fn two_hosts_that_could_both_have_it_get_neither() {
        let tmp = tempfile::tempdir().unwrap();
        let (dir, cwd) = (tmp.path().join("hosts"), tmp.path().to_path_buf());
        let store = Store::open_in_memory().unwrap();
        put(&dir, &info("h1", None, AgentKind::Agy, &cwd));
        put(&dir, &info("h2", None, AgentKind::Agy, &cwd));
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
