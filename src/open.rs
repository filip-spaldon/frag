//! How a frag session opens in an agent (design §4): the arguments of the agent's own program,
//! the link to its native session, and its start in a host of its own.

use crate::config::{Config, Paths};
use crate::herdr::{Herdr, PaneAgent, Started};
use crate::host::{self, HostInfo};
use crate::model::{AgentKind, now_ms};
use crate::store::{SharedSessionCacheRow, Store, made_by_crew, new_session_id, segment_id};
use crate::teammate::{self, Teammate};
use crate::{launch, noise, private_start, running, setup, sync, workspace};
use anyhow::{Context, Result, bail};
use rusqlite::{OptionalExtension, params};
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Why a plan with a handoff or news and no message is refused; the dialog then asks for one.
pub const NEEDS_MESSAGE: &str = "write a first message to hand over";

/// The longest first message: one program argument takes no much more.
const MESSAGE_MAX: usize = 100 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub enum OpenKind {
    New { handoff: bool },
    Continue { native_id: String, news: bool },
}

#[derive(Clone, Debug)]
pub struct OpenPlan {
    pub session: Option<String>,
    pub agent: AgentKind,
    pub cwd: PathBuf,
    pub kind: OpenKind,
    /// Stored as a link when the agent starts.
    pub link: Option<String>,
    /// The teammate's session that `session` continues: it is created when the agent starts.
    pub from: Option<Box<Teammate>>,
    /// A new session stays on this machine, also in a team's folder.
    pub private: bool,
    /// The workspace the row of a new session belongs to until it is indexed.
    pub workspace: String,
    pub args: Vec<OsString>,
}

/// The current native session of an agent in a frag session.
#[derive(Clone, Debug)]
pub struct Native {
    pub native_id: String,
    pub cwd: String,
    pub turns: i64,
    pub last_activity_at: Option<i64>,
    /// Another agent, or a crew, worked since.
    pub news: bool,
    /// Its transcript is outside the transcript folders of now: another account wrote it.
    pub foreign: bool,
}

/// The newest segment of the agent that is not the work of a crew, when its native file is still there.
pub fn current(paths: &Paths, store: &Store, session: &str, agent: AgentKind) -> Result<Option<Native>> { find(paths, store, session, agent, None) }

/// The segment with this native id, also one that a crew made.
pub fn by_id(paths: &Paths, store: &Store, session: &str, agent: AgentKind, native: &str) -> Result<Option<Native>> { find(paths, store, session, agent, Some(native)) }

fn find(paths: &Paths, store: &Store, session: &str, agent: AgentKind, native: Option<&str>) -> Result<Option<Native>> {
    let sql = format!(
        "SELECT g.transcript_path, g.native_id, g.cwd, g.turns, g.last_activity_at
         FROM segments g WHERE g.session_id=?1 AND g.agent=?2 AND CASE WHEN ?3 IS NULL THEN NOT {} ELSE g.native_id=?3 END
         ORDER BY g.position DESC LIMIT 1", made_by_crew("g"));
    let row: Option<(String, Native)> = store.conn.query_row(&sql, params![session, agent.as_str(), native], |r| Ok((r.get(0)?, Native {
        native_id: r.get(1)?, cwd: r.get(2)?, turns: r.get(3)?, last_activity_at: r.get(4)?, news: false, foreign: false,
    }))).optional()?;
    let Some((file, mut native)) = row.filter(|(file, _)| Path::new(file).exists()) else { return Ok(None) };
    native.foreign = !crate::homes::in_account(paths, agent, Path::new(&file));
    // What a handoff takes as new (`handoff::read`); the time of a segment also counts records without a message.
    let own = segment_id(agent, &native.native_id);
    let (since, since_ts) = last_item(store, &own)?;
    native.news = store.conn.query_row(&format!(
        "SELECT EXISTS (SELECT 1 FROM segments g JOIN segments o ON o.session_id=g.session_id AND o.id<>g.id AND (o.agent<>g.agent OR {}<>{})
             JOIN items i ON i.segment_id=o.id
             WHERE g.id=?1 AND i.kind IN ('user','assistant','tool','compact_summary')
               AND CASE WHEN i.ts IS NULL OR ?3 IS NULL THEN i.id>?2 ELSE i.ts>?3 END)", made_by_crew("o"), made_by_crew("g")),
        params![own, since, since_ts], |r| r.get(0))?;
    Ok(Some(native))
}

/// The last item of a segment: its id for what has no time, and its time.
fn last_item(store: &Store, segment: &str) -> Result<(i64, Option<i64>)> {
    Ok(store.conn.query_row("SELECT COALESCE(MAX(id), 0), MAX(ts) FROM items WHERE segment_id=?1", [segment], |r| Ok((r.get(0)?, r.get(1)?)))?)
}

/// Reads only: the link is stored by `run`, so a plan that is not run leaves nothing.
pub fn plan(paths: &Paths, store: &Store, session: Option<&str>, agent: AgentKind, cwd: &Path,
            message: Option<&str>, news: bool) -> Result<OpenPlan> {
    let (mut cwd, mut handoff, mut native) = (cwd.to_path_buf(), false, None);
    if let Some(sid) = session {
        let row = store.session(sid)?;
        if row.status == "trashed" {
            bail!("session is in the trash; restore it first");
        }
        native = current(paths, store, sid, agent)?;
        if native.as_ref().is_some_and(|n| n.foreign) {
            bail!("This {} session belongs to another account. Switch accounts to continue.", agent.name());
        }
        handoff = native.is_none() && !row.chain.is_empty();
        // A native session is resumed in its own folder.
        let folder = native.as_ref().map(|n| n.cwd.clone()).filter(|c| !c.is_empty()).unwrap_or(row.cwd);
        if !folder.is_empty() {
            cwd = folder.into();
        }
    }
    let kind = match native {
        Some(n) => OpenKind::Continue { news: news && n.news, native_id: n.native_id },
        None => OpenKind::New { handoff },
    };
    if !cwd.is_dir() {
        bail!("folder does not exist: {}", cwd.display());
    }
    assemble(paths, session.map(str::to_string), agent, cwd, kind, message)
}

/// A new session in a folder that can still be missing: who opens it makes it first.
pub fn plan_new(paths: &Paths, agent: AgentKind, cwd: &Path, message: Option<&str>) -> Result<OpenPlan> {
    assemble(paths, None, agent, cwd.to_path_buf(), OpenKind::New { handoff: false }, message)
}

/// Continues the cached session of a teammate as a new one of the user's own, in a folder that can still be missing. Reads only.
pub fn plan_teammate(paths: &Paths, cfg: &Config, from: &SharedSessionCacheRow, agent: AgentKind, cwd: &Path, message: Option<&str>) -> Result<OpenPlan> {
    teammate::dialog(from)?;
    let kind = OpenKind::New { handoff: true };
    let mut plan = assemble(paths, Some(new_session_id()), agent, cwd.to_path_buf(), kind, message)?;
    let team = workspace::workspace_of_new_session(cfg, paths, cwd, now_ms()).as_ref() == Some(&from.workspace);
    plan.from = Some(Box::new(Teammate { session: from.clone(), team }));
    Ok(plan)
}

fn assemble(paths: &Paths, session: Option<String>, agent: AgentKind, cwd: PathBuf, kind: OpenKind, message: Option<&str>) -> Result<OpenPlan> {
    let linked = matches!(kind, OpenKind::New { handoff: true } | OpenKind::Continue { news: true, .. });
    if linked && !setup::registered(paths, agent) {
        bail!("frag is not set up in {}: run frag setup", agent.name());
    }
    let link = linked.then(new_link);
    let line = link.as_deref().map(link_line);
    let message = message.filter(|m| !m.is_empty());
    if message.is_some_and(|m| m.len() > MESSAGE_MAX) {
        bail!("Message is over 100 KiB. Shorten it before opening.");
    }
    let text = match (&line, message) {
        (Some(line), Some(message)) => Some(format!("{line}\n\n{message}")),
        (None, message) => message.map(str::to_string),
        // Without a message only a new Claude or Codex session takes it, as a start option.
        (Some(_), None) if matches!(kind, OpenKind::New { .. }) && matches!(agent, AgentKind::Claude | AgentKind::Codex) => None,
        (Some(_), None) => bail!(NEEDS_MESSAGE),
    };

    let mut args: Vec<OsString> = Vec::new();
    match (&kind, agent) {
        (OpenKind::New { .. }, AgentKind::Claude | AgentKind::Copilot) => args.extend(["--session-id".into(), uuid::Uuid::new_v4().to_string().into()]),
        (OpenKind::New { .. }, _) => {}
        (OpenKind::Continue { native_id, .. }, _) => {
            let resume = match agent {
                AgentKind::Claude => "--resume",
                AgentKind::Codex => "resume",
                AgentKind::Agy => "--conversation",
                AgentKind::Copilot => "--session-id",
            };
            args.extend([resume.into(), native_id.into()]);
        }
    }
    match (text, line) {
        (Some(text), _) if agent == AgentKind::Agy => args.push(format!("--prompt-interactive={text}").into()),
        (Some(text), _) if agent == AgentKind::Copilot => args.push(format!("--interactive={text}").into()),
        (Some(text), _) => args.extend(["--".into(), text.into()]),
        (None, Some(line)) if agent == AgentKind::Claude => args.extend(["--append-system-prompt".into(), line.into()]),
        (None, Some(line)) => {
            // The option replaces the user's own instructions, and joined to it they could be read by every user of
            // the machine. A first message leaves them where they are.
            if !matches!(codex_instructions(paths), Ok(None)) {
                bail!(NEEDS_MESSAGE);
            }
            args.extend(["-c".into(), format!("developer_instructions={}", toml::Value::from(line)).into()]);
        }
        (None, None) => {}
    }
    Ok(OpenPlan { session, agent, cwd, kind, link, from: None, private: false, workspace: "personal".into(), args })
}

/// The user's own `developer_instructions` as the active profile has them. An error when the value
/// cannot be told.
fn codex_instructions(paths: &Paths) -> Result<Option<String>> {
    let file = paths.agent_root(AgentKind::Codex).join("config.toml");
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", file.display())),
    };
    let config: toml::Table = toml::from_str(&text).with_context(|| format!("reading {}", file.display()))?;
    let mut value = config.get("developer_instructions");
    if let Some(name) = config.get("profile") {
        let profile = name.as_str().and_then(|name| config.get("profiles")?.get(name)?.as_table())
            .context("the active profile is not in the config")?;
        value = profile.get("developer_instructions").or(value);
    }
    let value = value.map(|v| v.as_str().context("developer_instructions is no text")).transpose()?;
    Ok(value.filter(|v| !v.trim().is_empty()).map(str::to_string))
}

impl OpenPlan {
    /// The native session the agent will run, when it is known before the start.
    pub(crate) fn native_id(&self) -> Option<&str> {
        match &self.kind {
            OpenKind::Continue { native_id, .. } => Some(native_id),
            OpenKind::New { .. } if matches!(self.agent, AgentKind::Claude | AgentKind::Copilot) => self.args.get(1).and_then(|id| id.to_str()),
            OpenKind::New { .. } => None,
        }
    }

    /// Whether the agent gets a first message, as `assemble` puts it into the arguments.
    fn has_message(&self) -> bool {
        self.args.iter().filter_map(|arg| arg.to_str()).any(|arg| arg == "--" || ["--prompt-interactive=", "--interactive="].iter().any(|option| arg.starts_with(option)))
    }
}

/// What a start finds stored when its agent runs: the user's copy of a teammate's session, the
/// link, and the wish that a new session stays private, whose id this returns. All or nothing.
fn store_start(paths: &Paths, store: &Store, plan: &OpenPlan, before: &[String], started_at: i64) -> Result<Option<private_start::Wish>> {
    let stored = (|| {
        if let (Some(from), Some(sid)) = (&plan.from, &plan.session) {
            teammate::copy(store, sid, &from.session, &plan.cwd)?;
        }
        store_link(store, plan)?;
        // A known session has its own mode.
        (plan.private && plan.session.is_none())
            .then(|| private_start::record_locked(store, paths, plan.agent, plan.native_id(), &plan.cwd, before, started_at)).transpose()
    })();
    if stored.is_err() {
        drop_start(store, plan, None)?;
    }
    stored
}

fn store_link(store: &Store, plan: &OpenPlan) -> Result<()> {
    let (Some(link), Some(session)) = (&plan.link, &plan.session) else { return Ok(()) };
    let resumed = matches!(plan.kind, OpenKind::Continue { .. });
    add_link(store, link, session, plan.agent, plan.native_id(), resumed)
}

/// The first line of what an agent is told when it takes over a session.
pub fn link_line(link: &str) -> String { noise::handoff_line(link) }

fn new_link() -> String { uuid::Uuid::new_v4().simple().to_string()[..8].to_string() }

fn add_link(store: &Store, link: &str, session: &str, agent: AgentKind, native: Option<&str>, resumed: bool) -> Result<()> {
    // The receiving agent's last turn.
    let (since, since_ts) = match native.filter(|_| resumed) {
        Some(native) => last_item(store, &segment_id(agent, native))?,
        None => (0, None),
    };
    store.conn.execute(
        "INSERT INTO agent_links(link, session_id, agent, native_id, since_item, since_ts, created_at) VALUES(?1,?2,?3,?4,?5,?6,?7)",
        params![link, session, agent.as_str(), native, since, since_ts, now_ms()],
    )?;
    Ok(())
}

/// Links a native session that runs already to a session, and gives the link.
pub fn link_native(store: &Store, session: &str, agent: AgentKind, native: &str, resumed: bool) -> Result<String> {
    let link = new_link();
    add_link(store, &link, session, agent, Some(native), resumed)?;
    Ok(link)
}

/// What `launch` made of a plan.
pub enum Launched {
    /// A host runs it. The line says why it did not get a herdr tab.
    Host(HostInfo, Option<String>),
    /// herdr runs it, in a tab that is to be shown now.
    Tab(PaneAgent),
}

/// A start that is under way: its lock, and what it keeps for the record.
pub struct Prepared {
    pub plan: OpenPlan,
    _lock: Option<launch::ActiveSessionLock>,
    before: Vec<String>,
    started_at: i64,
    /// The stored wish of a private start.
    private: Option<private_start::Wish>,
    /// What herdr is asked, on a thread of its own when frag shows a screen.
    pub request: Option<TabRequest>,
}

#[derive(Clone)]
pub struct TabRequest {
    paths: Paths,
    plan: OpenPlan,
    name: String,
    label: String,
    /// Panes frag opened for this session and agent.
    panes: Vec<String>,
    /// The agent's native sessions of other sessions: a pane that runs one of them left this session.
    elsewhere: HashSet<String>,
}

pub enum Found {
    /// A pane runs it already.
    Running(PaneAgent),
    Started(Started),
}

impl TabRequest {
    pub fn run(&self, herdr: &Herdr) -> Result<Found> {
        let plan = &self.plan;
        let has_it = |a: &PaneAgent| {
            a.agent.is_none_or(|agent| agent == plan.agent)
                && (self.panes.contains(&a.pane) && !a.native_id.as_ref().is_some_and(|native| self.elsewhere.contains(native)) || (plan.native_id().is_some() && a.native_id.as_deref() == plan.native_id()))
        };
        // Asked first: without an answer nothing is started.
        if let Some(tab) = herdr.agents()?.into_iter().find(|a| has_it(a)) {
            return Ok(Found::Running(tab));
        }
        let scope = match &plan.session {
            Some(sid) => sync::Scope::Session(sid.clone()),
            None => sync::Scope::Folder(plan.cwd.clone()),
        };
        sync::before_open(&self.paths, scope);
        herdr.open_agent(plan, &self.name, &self.label).map(Found::Started)
    }
}

/// Takes the session for a start; `herdr` says that it goes into a tab. It does not wait: a window asks this
/// while it draws. The start of a host waits for one that is ending.
pub fn prepare(paths: &Paths, store: &Store, plan: &OpenPlan, herdr: bool) -> Result<Prepared> {
    if free(paths, store, plan)? && (herdr || launch::running_agents(paths, plan.session.as_deref().unwrap_or_default()).contains(&plan.agent)) {
        return Err(still_read(plan));
    }
    // One start of a session at a time; a new one has no session to guard.
    let lock = plan.session.as_deref().map(|sid| launch::ActiveSessionLock::try_acquire_start(paths, sid, plan.agent)
        .map_err(|_| anyhow::anyhow!("{} already runs this session", plan.agent.name()))).transpose()?;
    let (before, started_at) = (running::natives_in(store, plan.agent, &plan.cwd)?, now_ms());
    let mut private = None;
    let request = if herdr {
        let panes: Vec<String> = match &plan.session {
            Some(sid) => running::tab_starts(store, sid, plan.agent)?.into_iter().map(|s| s.id).collect(),
            None => Vec::new(),
        };
        let elsewhere = if panes.is_empty() { HashSet::new() } else {
            store.conn.prepare("SELECT native_id FROM segments WHERE agent=?1 AND session_id<>?2")?
                .query_map(params![plan.agent.as_str(), plan.session], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
        };
        let id = plan.session.as_deref().or(plan.native_id()).map_or_else(|| uuid::Uuid::new_v4().simple().to_string(), str::to_string);
        let label = crate::herdr::tab_label(&title(store, plan)?);
        // Stored first: the agent asks for its handoff as soon as it runs.
        private = store_start(paths, store, plan, &before, started_at)?;
        Some(TabRequest { paths: paths.clone(), plan: plan.clone(), name: running::tab_name(&id, plan.agent), label, panes, elsewhere })
    } else {
        None
    };
    Ok(Prepared { plan: plan.clone(), _lock: lock, before, started_at, private, request })
}

/// Ends a start with what herdr answered, or without herdr: records the tab, or starts a host.
pub fn finish(paths: &Paths, store: &Store, cfg: &Config, prepared: Prepared, found: Option<Result<Found>>, size: (u16, u16),
              spawn: impl FnOnce(&[OsString], &Path) -> Result<HostInfo>) -> Result<Launched> {
    let plan = &prepared.plan;
    let record = |tab: &PaneAgent| started(store, plan, prepared.private.as_ref(), &running::Start {
        id: tab.pane.clone(), session: plan.session.clone(), agent: plan.agent, native: plan.native_id().map(str::to_string),
        cwd: plan.cwd.clone(), tab: Some(tab.tab.clone()), before: prepared.before.clone(), workspace: plan.workspace.clone(),
        started_at: prepared.started_at, process: None,
    });
    let mut notice = None;
    match found {
        None => {}
        Some(Err(e)) => {
            drop_start(store, plan, prepared.private.as_ref())?;
            return Err(e);
        }
        Some(Ok(Found::Running(tab))) => {
            drop_start(store, plan, prepared.private.as_ref())?;
            if plan.has_message() {
                bail!("{} already runs this session in a herdr tab. Your message was not sent: write it there", plan.agent.name());
            }
            return Ok(Launched::Tab(tab));
        }
        Some(Ok(Found::Started(Started::Tab(tab)))) => {
            record(&tab)?;
            return Ok(Launched::Tab(tab));
        }
        // The link stays for an agent that may still come up there.
        Some(Ok(Found::Started(Started::Stuck(tab, why)))) => {
            record(&tab)?;
            bail!("herdr started no agent and its tab did not close, so nothing else was started; look at the tab ({why})");
        }
        Some(Ok(Found::Started(Started::Nothing(why)))) => {
            drop_start(store, plan, prepared.private.as_ref())?;
            notice = Some(format!("herdr started no agent ({why}); it runs in frag's background: enter opens it"));
        }
    }
    start(paths, store, cfg, plan, size, spawn).map(|host| Launched::Host(host, notice))
}

/// Starts the plan: in a herdr tab when frag runs in herdr, else in a host.
pub fn launch(paths: &Paths, store: &Store, cfg: &Config, herdr: Option<&Herdr>, plan: &OpenPlan, size: (u16, u16),
              spawn: impl FnOnce(&[OsString], &Path) -> Result<HostInfo>) -> Result<Launched> {
    private_start::end_orphans(store, paths)?;
    let prepared = prepare(paths, store, plan, herdr.is_some())?;
    let found = herdr.zip(prepared.request.as_ref()).map(|(herdr, request)| request.run(herdr));
    let launched = finish(paths, store, cfg, prepared, found, size, spawn)?;
    if let (Launched::Tab(tab), Some(herdr)) = (&launched, herdr) {
        herdr.focus(&tab.tab).context("the agent runs in its tab, but it could not be shown")?;
    }
    Ok(launched)
}

/// How long a start waits for the host of an agent that has just ended.
const ENDING: Duration = Duration::from_secs(5);

/// Refuses a session that another window, or another start of the same agent, holds. True when only a host that
/// is ending does.
fn free(paths: &Paths, store: &Store, plan: &OpenPlan) -> Result<bool> {
    let Some(sid) = &plan.session else { return Ok(false) };
    if launch::is_session_active(paths, sid) {
        bail!("session is already open in another frag window");
    }
    let hosts = host::list(&host::dir_of(&paths.data_dir)?);
    // A host has no lock until frag knew its session, so its native session counts too.
    if launch::running_agents(paths, sid).contains(&plan.agent)
        || plan.native_id().map(|native| running::runs_native(store, &hosts, plan.agent, native)).transpose()? == Some(true)
    {
        if running::ends(store, &hosts, sid, plan.agent, plan.native_id())? {
            return Ok(true);
        }
        bail!("{} already runs this session", plan.agent.name());
    }
    Ok(false)
}

fn still_read(plan: &OpenPlan) -> anyhow::Error {
    anyhow::anyhow!("{} just ended and frag still reads this session; try again in a moment", plan.agent.name())
}

/// `free`, once a host that is ending is gone.
fn wait_free(paths: &Paths, store: &Store, plan: &OpenPlan) -> Result<()> {
    let (until, mut ending) = (Instant::now() + ENDING, false);
    loop {
        match free(paths, store, plan) {
            Ok(false) => return Ok(()),
            Ok(true) if Instant::now() >= until => return Err(still_read(plan)),
            // Its files go before its process does.
            Err(err) if !ending || Instant::now() >= until => return Err(err),
            found => ending |= found.is_ok(),
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn title(store: &Store, plan: &OpenPlan) -> Result<String> {
    Ok(match (&plan.from, &plan.session) {
        (Some(from), _) => from.session.title.clone(),
        (None, Some(sid)) => store.session(sid)?.title,
        (None, None) => format!("new {} session", plan.agent.name()),
    })
}

/// Records what runs now, and only then queues a session the team reads.
fn started(store: &Store, plan: &OpenPlan, private: Option<&private_start::Wish>, start: &running::Start) -> Result<()> {
    running::record(store, start)?;
    if let Some(wish) = private {
        private_start::runs(store, wish.id, &start.id)?;
    }
    match (&plan.from, &plan.session) {
        (Some(from), Some(sid)) if from.team && !plan.private => sync::share(store, sid, &from.session.workspace),
        _ => Ok(()),
    }
}

/// Takes back what `store_start` stored: no agent came up.
fn drop_start(store: &Store, plan: &OpenPlan, private: Option<&private_start::Wish>) -> Result<()> {
    store.conn.execute("DELETE FROM agent_links WHERE link=?1", [&plan.link])?;
    if let Some(wish) = private {
        private_start::drop(store, wish.id)?;
    }
    match (&plan.from, &plan.session) {
        (Some(_), Some(sid)) => store.purge_session(sid),
        _ => Ok(()),
    }
}

/// Starts the plan in a host of its own, where the agent goes on whatever frag does. `spawn` is
/// `host::spawn` into the hosts' folder. The program is started from PATH with the environment frag
/// has, as a terminal would.
pub fn start(paths: &Paths, store: &Store, cfg: &Config, plan: &OpenPlan, (rows, cols): (u16, u16),
             spawn: impl FnOnce(&[OsString], &Path) -> Result<HostInfo>) -> Result<HostInfo> {
    wait_free(paths, store, plan)?;
    let mut args: Vec<OsString> = vec!["agent".into()];
    let options = [
        ("session", plan.session.as_deref()),
        ("link", plan.link.as_deref()),
        ("agent", Some(plan.agent.as_str())),
        ("native", plan.native_id()),
    ];
    args.extend(options.into_iter().filter_map(|(name, value)| value.map(|v| format!("--{name}={v}").into())));
    let colors = crate::host::colors::known();
    if colors != Default::default() {
        args.push(format!("--colors={}", colors.to_arg()).into());
    }
    args.extend([format!("--rows={rows}"), format!("--cols={cols}"), "--".into()].map(OsString::from));
    args.push((&cfg.agent(plan.agent).binary).into());
    args.extend(plan.args.iter().cloned());
    let (before, started_at) = (running::natives_in(store, plan.agent, &plan.cwd)?, now_ms());
    // Stored first: the agent asks for its handoff as soon as it runs.
    let private = store_start(paths, store, plan, &before, started_at)?;
    let host = spawn(&args, &plan.cwd);
    match &host {
        Ok(host) => started(store, plan, private.as_ref(), &running::Start {
            id: host.id.clone(), session: plan.session.clone(), agent: plan.agent, native: plan.native_id().map(str::to_string),
            cwd: plan.cwd.clone(), tab: None, before, workspace: plan.workspace.clone(), started_at,
            process: Some((host.pid, host.start_ticks)),
        })?,
        Err(_) => drop_start(store, plan, private.as_ref())?,
    }
    host
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SegmentMeta;
    use crate::store::SegmentUpsert;

    const OLD: &str = "019f0000-0000-7000-8000-000000000001";
    const NEW: &str = "019f0000-0000-7000-8000-000000000002";

    struct Fx {
        dir: tempfile::TempDir,
        paths: Paths,
        store: Store,
    }

    impl Fx {
        /// A temporary home with frag set up in every agent.
        fn new() -> Self {
            let fx = Self::bare();
            for agent in AgentKind::ALL {
                std::fs::create_dir_all(fx.paths.agent_root(agent)).unwrap();
            }
            let plan = setup::plan(&fx.paths, &AgentKind::ALL, false).unwrap();
            setup::apply(&fx.paths, &plan).unwrap();
            fx
        }

        fn bare() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let paths = Paths::with_home(dir.path());
            paths.ensure().unwrap();
            Fx { paths, store: Store::open_in_memory().unwrap(), dir }
        }

        fn folder(&self) -> String {
            self.dir.path().to_string_lossy().into_owned()
        }

        fn file(&self, agent: AgentKind, id: &str) -> PathBuf {
            crate::homes::transcript_folders(&self.paths, agent)[0].join(format!("{agent}-{id}"))
        }

        /// A native session of `agent` with its file, attached to `session` or to a new one.
        fn native(&self, session: Option<&str>, agent: AgentKind, id: &str, at: i64) -> String {
            let file = self.file(agent, id);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, "").unwrap();
            let meta = SegmentMeta { last_activity_at: Some(at), ..Default::default() };
            let segment = self.store.upsert_segment(&SegmentUpsert {
                agent, native_id: id, transcript_path: &file.to_string_lossy(), cwd: &self.folder(), meta: &meta,
            }).unwrap();
            self.item(agent, id, at);
            match session {
                Some(sid) => {
                    self.store.attach_segment(&segment, sid).unwrap();
                    sid.to_string()
                }
                None => self.store.ensure_session_for_segment(&segment).unwrap(),
            }
        }

        fn plan(&self, session: Option<&str>, agent: AgentKind, message: Option<&str>, news: bool) -> Result<OpenPlan> {
            plan(&self.paths, &self.store, session, agent, self.dir.path(), message, news)
        }

        /// Something the agent said at `at`.
        fn item(&self, agent: AgentKind, id: &str, at: i64) {
            self.store.insert_items(&segment_id(agent, id), &[crate::model::ParsedItem {
                source_ref: format!("at {at}"), kind: crate::model::ItemKind::Assistant, text: Some(format!("said at {at}")), tool: None, ts: Some(at), starts_turn: false,
            }]).unwrap();
        }

        fn links(&self) -> i64 {
            self.store.conn.query_row("SELECT COUNT(*) FROM agent_links", [], |r| r.get(0)).unwrap()
        }
    }

    fn args(plan: &OpenPlan) -> Vec<String> {
        plan.args.iter().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    fn line(plan: &OpenPlan) -> String {
        let link = plan.link.as_deref().unwrap();
        assert!(link.len() == 8 && link.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()), "{link}");
        format!("[frag:{link}] Call the frag tool session_handoff with link \"{link}\" first.")
    }

    /// The id frag chose for a new Claude session.
    fn chosen(plan: &OpenPlan) -> String {
        let id = args(plan)[1].clone();
        assert!(crate::adapters::valid_native_id(&id), "{id}");
        id
    }

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn argument_table() {
        use AgentKind::{Agy, Claude, Codex, Copilot};
        let fx = Fx::new();
        // With neither a handoff nor news: a new session without history, and a plain continue.
        for (agent, message, expected) in [
            (Claude, Some("fix it"), vec!["--", "fix it"]),
            (Claude, None, vec![]),
            (Codex, Some("fix it"), vec!["--", "fix it"]),
            (Codex, None, vec![]),
            (Agy, Some("fix it"), vec!["--prompt-interactive=fix it"]),
            (Agy, None, vec![]),
            (Copilot, Some("fix it"), vec!["--interactive=fix it"]),
            (Copilot, None, vec![]),
        ] {
            let p = fx.plan(None, agent, message, true).unwrap();
            assert_eq!((p.kind.clone(), p.link.clone(), p.session.clone()), (OpenKind::New { handoff: false }, None, None));
            let mut got = args(&p);
            if matches!(agent, Claude | Copilot) {
                assert_eq!(got[..2], ["--session-id".to_string(), chosen(&p)]);
                got.drain(..2);
            }
            assert_eq!(got, strings(&expected), "{agent} {message:?}");
        }
        for (agent, resume) in [(Claude, vec!["--resume", OLD]), (Codex, vec!["resume", OLD]), (Agy, vec!["--conversation", OLD]), (Copilot, vec!["--session-id", OLD])] {
            let fx = Fx::new();
            let sid = fx.native(None, agent, OLD, 10);
            for message in [Some("fix it"), None] {
                // Nobody else worked in between: asking for news adds nothing.
                let p = fx.plan(Some(&sid), agent, message, true).unwrap();
                assert_eq!(p.kind, OpenKind::Continue { native_id: OLD.into(), news: false });
                assert_eq!(p.link, None);
                let mut expected = strings(&resume);
                match message {
                    Some(m) if agent == Agy => expected.push(format!("--prompt-interactive={m}")),
                    Some(m) if agent == Copilot => expected.push(format!("--interactive={m}")),
                    Some(m) => expected.extend(strings(&["--", m])),
                    None => {}
                }
                assert_eq!(args(&p), expected, "{agent} {message:?}");
            }
            // News: the link line, an empty line, the message.
            fx.native(Some(&sid), if agent == Claude { Codex } else { Claude }, NEW, 20);
            let p = fx.plan(Some(&sid), agent, Some("fix it"), true).unwrap();
            assert_eq!(p.kind, OpenKind::Continue { native_id: OLD.into(), news: true });
            let text = format!("{}\n\nfix it", line(&p));
            let mut expected = strings(&resume);
            if agent == Agy {
                expected.push(format!("--prompt-interactive={text}"));
            } else if agent == Copilot {
                expected.push(format!("--interactive={text}"));
            } else {
                expected.extend(strings(&["--", &text]));
            }
            assert_eq!(args(&p), expected);
            // News alone would spend a turn the user did not ask for.
            assert_eq!(fx.plan(Some(&sid), agent, None, true).unwrap_err().to_string(), NEEDS_MESSAGE);
            let p = fx.plan(Some(&sid), agent, None, false).unwrap();
            assert_eq!((args(&p), p.link), (strings(&resume), None), "news can be left out");
        }
        // A handoff to a new session, with and without a message.
        for agent in AgentKind::ALL {
            let fx = Fx::new();
            let sid = fx.native(None, if agent == Claude { Codex } else { Claude }, OLD, 10);
            let p = fx.plan(Some(&sid), agent, Some("fix it"), true).unwrap();
            assert_eq!(p.kind, OpenKind::New { handoff: true });
            let text = format!("{}\n\nfix it", line(&p));
            match agent {
                Claude => assert_eq!(args(&p), strings(&["--session-id", &chosen(&p), "--", &text])),
                Codex => assert_eq!(args(&p), strings(&["--", &text])),
                Agy => assert_eq!(args(&p), [format!("--prompt-interactive={text}")]),
                Copilot => assert_eq!(args(&p), ["--session-id".to_string(), chosen(&p), format!("--interactive={text}")]),
            }
            let alone = fx.plan(Some(&sid), agent, None, true);
            match agent {
                Claude => {
                    let p = alone.unwrap();
                    assert_eq!(args(&p), strings(&["--session-id", &chosen(&p), "--append-system-prompt", &line(&p)]));
                }
                Codex => {
                    let p = alone.unwrap();
                    assert_eq!(args(&p), ["-c".to_string(), format!("developer_instructions={}", toml::Value::from(line(&p)))]);
                }
                Agy | Copilot => assert_eq!(alone.unwrap_err().to_string(), NEEDS_MESSAGE),
            }
            assert_eq!(fx.links(), 0, "a plan stores nothing");
        }
    }

    #[test]
    fn message_cannot_become_an_option() {
        const EVIL: &str = "--dangerously-skip-permissions";
        for agent in AgentKind::ALL {
            let fx = Fx::new();
            let sid = fx.native(None, agent, OLD, 10);
            fx.native(Some(&sid), if agent == AgentKind::Claude { AgentKind::Codex } else { AgentKind::Claude }, NEW, 20);
            for (session, news) in [(None, false), (Some(sid.as_str()), false), (Some(sid.as_str()), true)] {
                let got = args(&fx.plan(session, agent, Some(EVIL), news).unwrap());
                let holding: Vec<usize> = (0..got.len()).filter(|&i| got[i].contains(EVIL)).collect();
                assert_eq!(holding, [got.len() - 1], "{got:?}");
                if agent == AgentKind::Agy {
                    assert!(got[got.len() - 1].starts_with("--prompt-interactive="), "{got:?}");
                } else if agent == AgentKind::Copilot {
                    assert!(got[got.len() - 1].starts_with("--interactive="), "{got:?}");
                } else {
                    assert_eq!(got[got.len() - 2], "--", "{got:?}");
                }
            }
        }
    }

    #[test]
    fn no_message_means_no_turn() {
        let fx = Fx::new();
        let config = fx.paths.agent_root(AgentKind::Codex).join("config.toml");
        let registered = std::fs::read_to_string(&config).unwrap();
        std::fs::write(&config, format!("developer_instructions = \"Be \\\"brief\\\".\\nAlways.\"\n{registered}")).unwrap();
        let sid = fx.native(None, AgentKind::Agy, OLD, 10);

        let claude = fx.plan(Some(&sid), AgentKind::Claude, None, false).unwrap();
        assert_eq!(args(&claude), strings(&["--session-id", &chosen(&claude), "--append-system-prompt", &line(&claude)]));

        // Every user of the machine can read a command line: the user's own instructions never stand on it.
        assert_eq!(fx.plan(Some(&sid), AgentKind::Codex, None, false).unwrap_err().to_string(), NEEDS_MESSAGE);
        let codex = fx.plan(Some(&sid), AgentKind::Codex, Some("go"), false).unwrap();
        assert_eq!(args(&codex), strings(&["--", &format!("{}\n\ngo", line(&codex))]));
    }

    #[test]
    fn codex_handoff_leaves_the_users_instructions_alone() {
        let fx = Fx::new();
        let config = fx.paths.agent_root(AgentKind::Codex).join("config.toml");
        let registered = std::fs::read_to_string(&config).unwrap();
        let sid = fx.native(None, AgentKind::Agy, OLD, 10);
        for (global, profile, alone) in [
            ("", "[profiles.work]\ndeveloper_instructions = 'profile rules'", false),
            ("global rules", "[profiles.work]\nmodel = 'example'", false),
            ("", "[profiles.work]\nmodel = 'example'", true),
            ("", "[profiles.other]\ndeveloper_instructions = 'wrong profile'", false),
            ("", "[profiles.work]\ndeveloper_instructions = 123", false),
        ] {
            std::fs::write(&config, format!(
                "profile = 'work'\ndeveloper_instructions = '{global}'\n{registered}\n{profile}"
            )).unwrap();
            let planned = fx.plan(Some(&sid), AgentKind::Codex, None, true);
            if alone {
                let plan = planned.unwrap();
                assert_eq!(args(&plan)[1], format!("developer_instructions={}", toml::Value::from(line(&plan))));
            } else {
                assert_eq!(planned.unwrap_err().to_string(), NEEDS_MESSAGE);
                assert!(fx.plan(Some(&sid), AgentKind::Codex, Some("go"), true).is_ok());
            }
        }
    }

    #[test]
    fn refuses_resume_from_another_account() {
        let fx = Fx::new();
        let sid = fx.native(None, AgentKind::Codex, OLD, 10);
        let other = fx.dir.path().join("other-account");
        let paths = fx.paths.clone().with_agent_root(AgentKind::Codex, other);
        let error = plan(&paths, &fx.store, Some(&sid), AgentKind::Codex, fx.dir.path(), None, false).unwrap_err();
        assert_eq!(error.to_string(), "This Codex session belongs to another account. Switch accounts to continue.");
    }

    #[test]
    fn a_shared_transcript_folder_belongs_to_the_account_that_links_it() {
        let fx = Fx::new();
        let sid = fx.native(None, AgentKind::Claude, OLD, 10);
        let work = fx.dir.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::os::unix::fs::symlink(fx.paths.agent_root(AgentKind::Claude).join("projects"), work.join("projects")).unwrap();
        let paths = fx.paths.clone().with_agent_root(AgentKind::Claude, work);
        assert!(!current(&paths, &fx.store, &sid, AgentKind::Claude).unwrap().unwrap().foreign);
    }

    #[test]
    fn rejects_large_messages_and_keeps_exact_valid_text() {
        let fx = Fx::new();
        let mut text = String::from("\n\t");
        text.extend(std::iter::repeat_n('x', 100 * 1024 - text.len()));
        for prompt in [text.as_str(), " \n\t"] {
            let planned = fx.plan(None, AgentKind::Codex, Some(prompt), false).unwrap();
            assert_eq!(args(&planned), strings(&["--", prompt]));
        }
        text.push('x');
        let error = fx.plan(None, AgentKind::Codex, Some(&text), false).unwrap_err();
        assert_eq!(error.to_string(), "Message is over 100 KiB. Shorten it before opening.");
    }

    #[test]
    fn news_compares_each_item_to_the_last_turn() {
        let fx = Fx::new();
        let sid = fx.native(None, AgentKind::Claude, OLD, 25);
        fx.native(Some(&sid), AgentKind::Codex, NEW, 30);
        let add = |agent, native, text: &str, time, turn| {
            fx.store.insert_items(&segment_id(agent, native), &[crate::model::ParsedItem {
                source_ref: text.into(), kind: if turn { crate::model::ItemKind::User } else { crate::model::ItemKind::Assistant },
                text: Some(text.into()), tool: None, ts: time, starts_turn: turn,
            }]).unwrap();
        };
        // The other agent's new turn was indexed first. Its old turn was indexed last.
        add(AgentKind::Codex, NEW, "older without a date", None, true);
        add(AgentKind::Codex, NEW, "new work", Some(30), true);
        add(AgentKind::Claude, OLD, "receiver's last prompt", Some(24), true);
        add(AgentKind::Claude, OLD, "receiver's last reply", Some(25), false);
        add(AgentKind::Codex, NEW, "old work", Some(20), true);
        add(AgentKind::Codex, NEW, "newer without a date", None, true);
        let planned = fx.plan(Some(&sid), AgentKind::Claude, Some("go"), true).unwrap();
        store_link(&fx.store, &planned).unwrap();
        // A prompt written after launch does not move the cutoff.
        add(AgentKind::Claude, OLD, "new receiver prompt", Some(35), true);
        let news = crate::handoff::build(
            &fx.store, planned.link.as_deref().unwrap(), &crate::memory::privacy::Scrubber::new(&[]), crate::handoff::BUDGET
        ).unwrap().text;
        assert!(news.contains("new work") && news.contains("newer without a date"), "{news}");
        assert!(!news.contains("old work") && !news.contains("older without a date"), "{news}");
    }

    #[test]
    fn a_record_without_a_message_hides_no_news() {
        let fx = Fx::new();
        let sid = fx.native(None, AgentKind::Codex, OLD, 10);
        fx.native(Some(&sid), AgentKind::Claude, NEW, 20);
        let seen = |agent, id: &str, at| {
            let meta = SegmentMeta { last_activity_at: Some(at), ..Default::default() };
            fx.store.upsert_segment(&SegmentUpsert { agent, native_id: id, transcript_path: &fx.file(agent, id).to_string_lossy(), cwd: &fx.folder(), meta: &meta }).unwrap();
        };
        let news = |agent| current(&fx.paths, &fx.store, &sid, agent).unwrap().unwrap().news;
        // Codex counted its tokens after Claude had worked, and Claude wrote down a title.
        seen(AgentKind::Codex, OLD, 30);
        assert!(news(AgentKind::Codex));
        seen(AgentKind::Claude, NEW, 40);
        assert!(!news(AgentKind::Claude), "no message, so nothing new either");
    }

    #[test]
    fn current_native_session_is_the_newest_segment_of_the_agent() {
        let fx = Fx::new();
        let sid = fx.native(None, AgentKind::Claude, OLD, 10);
        fx.native(Some(&sid), AgentKind::Claude, NEW, 20);
        fx.native(Some(&sid), AgentKind::Codex, OLD, 15);
        let p = fx.plan(Some(&sid), AgentKind::Claude, None, false).unwrap();
        assert_eq!(p.kind, OpenKind::Continue { native_id: NEW.into(), news: false });
        assert!(!current(&fx.paths, &fx.store, &sid, AgentKind::Claude).unwrap().unwrap().news);
        assert!(current(&fx.paths, &fx.store, &sid, AgentKind::Codex).unwrap().unwrap().news);
        assert!(current(&fx.paths, &fx.store, &sid, AgentKind::Agy).unwrap().is_none());
    }

    #[test]
    fn unregistered_agent_cannot_take_a_handoff() {
        let fx = Fx::bare();
        let sid = fx.native(None, AgentKind::Claude, OLD, 10);
        let err = fx.plan(Some(&sid), AgentKind::Codex, Some("go"), false).unwrap_err();
        assert_eq!(err.to_string(), "frag is not set up in Codex: run frag setup");
        fx.native(Some(&sid), AgentKind::Codex, NEW, 20);
        let err = fx.plan(Some(&sid), AgentKind::Claude, Some("go"), true).unwrap_err();
        assert_eq!(err.to_string(), "frag is not set up in Claude: run frag setup");
        let p = fx.plan(Some(&sid), AgentKind::Claude, Some("go"), false).unwrap();
        assert_eq!(args(&p), strings(&["--resume", OLD, "--", "go"]));
    }

    #[test]
    fn missing_native_file_offers_new_with_handoff() {
        let fx = Fx::new();
        let sid = fx.native(None, AgentKind::Codex, OLD, 10);
        std::fs::remove_file(fx.file(AgentKind::Codex, OLD)).unwrap();
        assert!(current(&fx.paths, &fx.store, &sid, AgentKind::Codex).unwrap().is_none());
        let p = fx.plan(Some(&sid), AgentKind::Codex, None, true).unwrap();
        assert_eq!(p.kind, OpenKind::New { handoff: true });
        assert!(p.link.is_some());
    }

    #[test]
    fn missing_folder_is_an_error_with_the_path() {
        let fx = Fx::new();
        let gone = fx.dir.path().join("gone");
        let err = plan(&fx.paths, &fx.store, None, AgentKind::Claude, &gone, None, false).unwrap_err();
        assert_eq!(err.to_string(), format!("folder does not exist: {}", gone.display()));
        let sid = fx.native(None, AgentKind::Claude, OLD, 10);
        fx.store.conn.execute("UPDATE segments SET cwd=?1", [gone.to_string_lossy()]).unwrap();
        for agent in [AgentKind::Claude, AgentKind::Codex] {
            let err = fx.plan(Some(&sid), agent, None, false).unwrap_err();
            assert_eq!(err.to_string(), format!("folder does not exist: {}", gone.display()));
        }
    }

    #[test]
    fn a_link_is_stored_only_when_the_agent_starts() {
        let fx = Fx::new();
        let sid = fx.native(None, AgentKind::Claude, OLD, 10);
        fx.store.insert_items(&segment_id(AgentKind::Claude, OLD), &[crate::model::ParsedItem {
            source_ref: "1".into(), kind: crate::model::ItemKind::User, text: Some("hi".into()),
            tool: None, ts: Some(10), starts_turn: true,
        }]).unwrap();
        let mut cfg = Config::default();
        cfg.agents.claude.binary = "my-claude".into();
        let launched = std::cell::RefCell::new(Vec::new());
        let start = |p: &OpenPlan, works: bool| {
            super::start(&fx.paths, &fx.store, &cfg, p, (30, 100), |args, cwd| {
                assert_eq!(cwd, p.cwd);
                *launched.borrow_mut() = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
                anyhow::ensure!(works, "starting failed");
                Ok(crate::running::tests::info("h1", Some(&sid), p.agent, cwd))
            })
        };

        let p = fx.plan(Some(&sid), AgentKind::Codex, None, false).unwrap();
        assert_eq!(start(&p, false).unwrap_err().to_string(), "starting failed");
        assert_eq!(fx.links(), 0);

        fx.native(Some(&sid), AgentKind::Codex, NEW, 20);
        let p = fx.plan(Some(&sid), AgentKind::Claude, Some("go"), true).unwrap();
        start(&p, true).unwrap();
        let row: (String, String, String, i64) = fx.store.conn.query_row(
            "SELECT session_id, agent, native_id, since_item FROM agent_links WHERE link=?1", [&p.link],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
        assert_eq!((row.0.as_str(), row.1.as_str(), row.2.as_str()), (sid.as_str(), "claude", OLD));
        assert!(row.3 > 0, "news starts after the last item of this session");
        let head = [
            "agent".to_string(), format!("--session={sid}"), format!("--link={}", p.link.as_deref().unwrap()),
            "--agent=claude".into(), format!("--native={OLD}"), "--rows=30".into(),
            "--cols=100".into(), "--".into(), "my-claude".into(), "--resume".into(), OLD.into(),
        ];
        assert_eq!(launched.borrow()[..head.len()], head);

        let p = fx.plan(Some(&sid), AgentKind::Claude, None, false).unwrap();
        let held = launch::ActiveSessionLock::try_acquire_agent(&fx.paths, &sid, AgentKind::Claude).unwrap();
        assert_eq!(launch::running_agents(&fx.paths, &sid), [AgentKind::Claude]);
        assert!(launch::active_session_ids(&fx.paths).contains(&sid));
        assert_eq!(start(&p, true).unwrap_err().to_string(), "Claude already runs this session");
        drop(held);
    }

    /// `launch` with a stub herdr; a host start is only noted.
    fn launch_in(fx: &Fx, stub: &crate::herdr::tests::Stub, plan: &OpenPlan, hosted: &std::cell::Cell<u32>) -> Result<Launched> {
        launch(&fx.paths, &fx.store, &Config::default(), Some(&stub.herdr()), plan, (30, 100), |_, cwd| {
            hosted.set(hosted.get() + 1);
            Ok(crate::running::tests::info("h1", None, plan.agent, cwd))
        })
    }

    fn herdr_fx() -> (Fx, String, crate::herdr::tests::Stub, String) {
        let fx = Fx::new();
        let sid = fx.native(None, AgentKind::Claude, OLD, 10);
        let name = format!("frag-{}-claude", &sid[..8]);
        (fx, sid, crate::herdr::tests::Stub::new(), name)
    }

    #[test]
    fn opens_a_tab_with_resume_arguments() {
        let (fx, sid, stub, name) = herdr_fx();
        let hosted = Default::default();
        let p = fx.plan(Some(&sid), AgentKind::Claude, None, false).unwrap();
        let Launched::Tab(pane) = launch_in(&fx, &stub, &p, &hosted).unwrap() else { panic!("no tab") };
        assert_eq!((pane.tab.as_str(), pane.pane.as_str(), pane.name.as_str()), ("w1:t2", "w1:p2", name.as_str()));
        let title = fx.store.session(&sid).unwrap().title;
        assert_eq!(stub.calls(), [
            "agent list".to_string(),
            format!("tab create --workspace w1 --cwd {} --label {title} --no-focus", fx.folder()),
            format!("agent start {name} --kind claude --pane w1:p2 -- --resume {OLD}"),
            "tab focus w1:t2".into(),
        ]);
        assert_eq!(hosted.get(), 0);
    }

    #[test]
    fn the_window_pulls_before_starting_a_herdr_tab() {
        let fx = Fx::new();
        drop(Store::open(&fx.paths.db).unwrap());
        let stub = crate::herdr::tests::Stub::new();
        let started = stub.path("started");
        let server = crate::host::agent::tests::workspace_server(&fx.paths, fx.dir.path(), move || {
            assert!(!started.exists(), "herdr started the stub agent before the workspace pull");
        });
        let hosted = Default::default();
        let plan = fx.plan(None, AgentKind::Claude, None, false).unwrap();
        assert!(matches!(launch_in(&fx, &stub, &plan, &hosted).unwrap(), Launched::Tab(_)));
        assert!(workspace::load_workspace_state(&fx.paths, "eng").last_synced_at.is_some());
        server.join().unwrap();
        assert_eq!(hosted.get(), 0);
    }

    #[test]
    fn a_tab_that_has_the_session_is_focused_not_started_again() {
        let (fx, sid, stub, name) = herdr_fx();
        let hosted = Default::default();
        let p = fx.plan(Some(&sid), AgentKind::Claude, None, false).unwrap();
        // By frag's record of the tab, or by the native session herdr reports.
        for (agent, recorded) in [((7, name.as_str(), "idle", None), true), ((7, "", "idle", Some(OLD)), false)] {
            fx.store.conn.execute("DELETE FROM starts", []).unwrap();
            if recorded {
                running::record(&fx.store, &running::Start {
                    id: "w1:p7".into(), session: Some(sid.clone()), agent: AgentKind::Claude, native: None,
                    cwd: fx.dir.path().into(), tab: Some("w1:t7".into()), before: Vec::new(), workspace: "personal".into(),
                    started_at: 1, process: None,
                }).unwrap();
            }
            stub.list(&[agent]);
            let before = stub.calls().len();
            assert!(matches!(launch_in(&fx, &stub, &p, &hosted).unwrap(), Launched::Tab(pane) if pane.tab == "w1:t7"));
            assert_eq!(stub.calls()[before..], ["agent list", "tab focus w1:t7"]);
        }
    }

    #[test]
    fn short_tab_names_do_not_identify_sessions() {
        let (fx, sid, stub, name) = herdr_fx();
        // Another pane carries the same display name, but a different native session.
        stub.list(&[(7, &name, "idle", Some(NEW))]);
        let p = fx.plan(Some(&sid), AgentKind::Claude, None, false).unwrap();
        assert!(matches!(launch_in(&fx, &stub, &p, &Default::default()).unwrap(),
            Launched::Tab(pane) if pane.pane == "w1:p2"));
    }

    #[test]
    fn a_tab_that_went_on_with_another_session_is_not_this_one() {
        for message in [None, Some("go")] {
            let (fx, sid, stub, name) = herdr_fx();
            let other = fx.native(None, AgentKind::Claude, NEW, 20);
            running::record(&fx.store, &running::Start {
                id: "w1:p7".into(), session: Some(sid.clone()), agent: AgentKind::Claude, native: Some(OLD.into()),
                cwd: fx.dir.path().into(), tab: Some("w1:t7".into()), before: Vec::new(), workspace: "personal".into(),
                started_at: 1, process: None,
            }).unwrap();
            // The user opened the other one in the agent itself.
            stub.list(&[(7, &name, "idle", Some(NEW))]);
            let p = fx.plan(Some(&sid), AgentKind::Claude, message, false).unwrap();
            assert!(matches!(launch_in(&fx, &stub, &p, &Default::default()).unwrap(), Launched::Tab(pane) if pane.pane == "w1:p2"));
            // Once frag has asked herdr, its record says so too.
            let tabs = running::Tabs { list: stub.herdr().agents().unwrap(), asked_at: 0 };
            running::collect(&fx.store, None, Some(&tabs)).unwrap();
            let of = |session: &str| running::tab_starts(&fx.store, session, AgentKind::Claude).unwrap().iter().any(|s| s.id == "w1:p7");
            assert!(of(&other) && !of(&sid));
        }
    }

    #[test]
    fn a_message_for_a_session_that_runs_already_is_not_dropped() {
        let (fx, sid, stub, name) = herdr_fx();
        stub.list(&[(7, &name, "idle", Some(OLD))]);
        let p = fx.plan(Some(&sid), AgentKind::Claude, Some("go"), false).unwrap();
        let err = launch_in(&fx, &stub, &p, &Default::default()).err().unwrap().to_string();
        assert_eq!(err, "Claude already runs this session in a herdr tab. Your message was not sent: write it there");
        assert_eq!((stub.calls().len(), fx.links()), (1, 0));
    }

    #[test]
    fn a_tab_survives_focus_failure_and_is_known_outside_herdr() {
        let (fx, sid, stub, _) = herdr_fx();
        stub.answer("tab.focus.err", "gone");
        let p = fx.plan(Some(&sid), AgentKind::Claude, None, false).unwrap();
        assert!(launch_in(&fx, &stub, &p, &Default::default()).is_err());
        let warning = running::tab_warning(&fx.store, &sid, AgentKind::Claude).unwrap().unwrap();
        assert!(warning.starts_with("Claude was opened in a herdr tab") && warning.ends_with("go there"), "{warning}");
        assert_eq!(running::tab_warning(&fx.store, &sid, AgentKind::Codex).unwrap(), None);
        // It warns, it does not refuse.
        let hosted = Default::default();
        launch(&fx.paths, &fx.store, &Config::default(), None, &p, (30, 100), |_, cwd| {
            std::cell::Cell::set(&hosted, 1);
            Ok(crate::running::tests::info("h1", None, p.agent, cwd))
        }).unwrap();
        assert_eq!(hosted.get(), 1);
    }

    #[test]
    fn an_unconfirmed_tab_close_never_starts_a_host() {
        let (fx, sid, stub, _) = herdr_fx();
        stub.answer("agent.start.err", "shell did not start the agent");
        stub.answer("tab.close.err", "pane still open");
        let p = fx.plan(Some(&sid), AgentKind::Claude, None, false).unwrap();
        let hosted = Default::default();
        assert!(launch_in(&fx, &stub, &p, &hosted).is_err());
        assert_eq!(hosted.get(), 0);
    }

    #[test]
    fn agent_not_ready_still_focuses_the_tab() {
        let (fx, sid, stub, _) = herdr_fx();
        let hosted = Default::default();
        stub.answer("agent.start.err", r#"{"id":"cli","error":{"code":"agent_not_ready","message":"blocked at startup"}}"#);
        let p = fx.plan(Some(&sid), AgentKind::Claude, None, false).unwrap();
        assert!(matches!(launch_in(&fx, &stub, &p, &hosted).unwrap(), Launched::Tab(_)));
        let calls = stub.calls();
        assert_eq!(calls.iter().filter(|c| c.starts_with("agent start")).count(), 1);
        assert_eq!(calls.last().unwrap(), "tab focus w1:t2");
        assert_eq!(hosted.get(), 0);
    }

    #[test]
    fn fallback_only_when_no_agent_started() {
        let (fx, sid, stub, _) = herdr_fx();
        fx.native(Some(&sid), AgentKind::Codex, NEW, 20);
        let p = fx.plan(Some(&sid), AgentKind::Claude, Some("go"), true).unwrap();
        let failed = r#"{"id":"cli","error":{"code":"timeout","message":"timed out waiting for agent startup"}}"#;
        let hosted = std::cell::Cell::new(0);

        // herdr gave up, but the agent is in the pane: that tab, no host.
        stub.answer("agent.start.err", failed);
        stub.answer("agent.list.after.json", &crate::herdr::tests::Stub::listing(&[(2, "", "working", None)]));
        assert!(matches!(launch_in(&fx, &stub, &p, &hosted).unwrap(), Launched::Tab(_)));
        assert_eq!((hosted.get(), fx.links()), (0, 1));

        // Certainly nothing there: a host, one line, one link.
        fx.store.conn.execute_batch("DELETE FROM agent_links; DELETE FROM starts").unwrap();
        stub.answer("agent.list.after.json", &crate::herdr::tests::Stub::listing(&[]));
        let p = fx.plan(Some(&sid), AgentKind::Claude, Some("go"), true).unwrap();
        let Launched::Host(_, Some(why)) = launch_in(&fx, &stub, &p, &hosted).unwrap() else { panic!("no host") };
        assert_eq!(why, "herdr started no agent (timed out waiting for agent startup); it runs in frag's background: enter opens it");
        assert_eq!((hosted.get(), fx.links()), (1, 1));

        // herdr cannot say: the tab is closed first.
        fx.store.conn.execute_batch("DELETE FROM agent_links; DELETE FROM starts").unwrap();
        std::fs::remove_file(stub.path("started")).unwrap();
        stub.answer("agent.list.after.err", "gone");
        assert!(matches!(launch_in(&fx, &stub, &p, &hosted).unwrap(), Launched::Host(_, Some(_))));
        assert_eq!(stub.calls().last().unwrap(), "tab close w1:t2");
        assert_eq!((hosted.get(), fx.links()), (2, 1));

        // It does not close: nothing else is started, and the link stays for the agent that may run.
        fx.store.conn.execute_batch("DELETE FROM agent_links; DELETE FROM starts").unwrap();
        std::fs::remove_file(stub.path("started")).unwrap();
        stub.answer("tab.close.err", "gone");
        let err = launch_in(&fx, &stub, &p, &hosted).err().unwrap().to_string();
        assert!(err.contains("its tab did not close"), "{err}");
        assert_eq!((hosted.get(), fx.links()), (2, 1));
        std::fs::remove_file(stub.path("tab.close.err")).unwrap();

        // No tab, so no agent: a host.
        fx.store.conn.execute_batch("DELETE FROM agent_links; DELETE FROM starts").unwrap();
        std::fs::remove_file(stub.path("started")).unwrap();
        stub.answer("tab.create.err", r#"{"id":"cli","error":{"code":"workspace_not_found","message":"no workspace"}}"#);
        assert!(matches!(launch_in(&fx, &stub, &p, &hosted).unwrap(), Launched::Host(_, Some(_))));
        assert_eq!(hosted.get(), 3);
    }

    #[test]
    fn no_answer_to_a_start_closes_the_tab() {
        let (fx, sid, stub, _) = herdr_fx();
        stub.answer("agent.start.sleep", "3");
        let p = fx.plan(Some(&sid), AgentKind::Claude, None, false).unwrap();
        let hosted = Default::default();
        let herdr = stub.herdr().limits(std::time::Duration::from_secs(2), std::time::Duration::from_millis(300));
        let launched = launch(&fx.paths, &fx.store, &Config::default(), Some(&herdr), &p, (30, 100), |_, cwd| {
            std::cell::Cell::set(&hosted, 1);
            Ok(crate::running::tests::info("h1", None, p.agent, cwd))
        }).unwrap();
        assert!(matches!(launched, Launched::Host(_, Some(_))) && hosted.get() == 1);
        assert_eq!(stub.calls().last().unwrap(), "tab close w1:t2");
    }

    #[test]
    fn a_session_whose_host_lost_its_files_is_not_opened_again() {
        let fx = Fx::new();
        let sid = fx.native(None, AgentKind::Codex, OLD, 1_000);
        // Started as a new one, so without a lock of the session; frag found the native session later.
        let start_of = |process| running::Start {
            id: "h1".into(), session: None, agent: AgentKind::Codex, native: Some(OLD.into()), cwd: fx.dir.path().into(), tab: None,
            before: Vec::new(), workspace: "personal".into(), started_at: 10_000, process,
        };
        running::record(&fx.store, &start_of(Some(host::own_process().unwrap()))).unwrap();
        let p = fx.plan(Some(&sid), AgentKind::Codex, None, false).unwrap();
        assert_eq!(p.native_id(), Some(OLD));
        let open = || start(&fx.paths, &fx.store, &Config::default(), &p, (24, 80), |_, _| bail!("started"));
        assert_eq!(open().unwrap_err().to_string(), "Codex already runs this session");
        // A process that took the pid since is not that host.
        running::record(&fx.store, &start_of(host::own_process().ok().map(|(pid, ticks)| (pid, ticks + 1)))).unwrap();
        assert_eq!(open().unwrap_err().to_string(), "started");
    }

    #[test]
    fn a_session_whose_agent_just_ended_waits_for_its_host() {
        let fx = Fx::new();
        let sid = fx.native(None, AgentKind::Codex, OLD, 1_000);
        let hosts = host::dir_of(&fx.paths.data_dir).unwrap();
        let mut info = crate::running::tests::info("h1", None, AgentKind::Codex, fx.dir.path());
        info.native = Some(OLD.into());
        let p = fx.plan(Some(&sid), AgentKind::Codex, None, false).unwrap();
        let open = || start(&fx.paths, &fx.store, &Config::default(), &p, (24, 80), |_, _| bail!("started"));
        crate::running::tests::put(&hosts, &info);
        assert_eq!(open().unwrap_err().to_string(), "Codex already runs this session");
        info.state = host::RunState::Done;
        crate::running::tests::put(&hosts, &info);
        // A window asks this on its own thread, so nothing waits here.
        prepare(&fx.paths, &fx.store, &p, false).unwrap();
        assert_eq!(prepare(&fx.paths, &fx.store, &p, true).err().unwrap().to_string(), "Codex just ended and frag still reads this session; try again in a moment");
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(200));
                std::fs::remove_file(hosts.join("h1.json")).unwrap();
            });
            assert_eq!(open().unwrap_err().to_string(), "started");
        });
    }

    #[test]
    fn one_start_of_a_session_at_a_time() {
        let (fx, sid, stub, _) = herdr_fx();
        let hosted = Default::default();
        let p = fx.plan(Some(&sid), AgentKind::Claude, None, false).unwrap();
        let held = launch::ActiveSessionLock::try_acquire_agent(&fx.paths, &sid, AgentKind::Claude).unwrap();
        assert_eq!(launch_in(&fx, &stub, &p, &hosted).err().unwrap().to_string(), "Claude already runs this session");
        assert_eq!(stub.calls(), Vec::<String>::new());
        drop(held);
    }
}
