//! Private questions about a crew. Only an explicit send goes through the runner.

use super::{db, def::{Access, COORDINATOR, Mode, RoleDef, RunRule}, driver::{self, Decision, Driver, DriverEvent, RoleStart}, policy};
use crate::{config::{Config, Paths, CREWS_OFF}, memory::privacy::Scrubber, model::{AgentKind, now_ms}, store::Store};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use std::fs::{File, TryLockError};
use std::os::unix::{fs::OpenOptionsExt, process::CommandExt};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(test)]
mod tests;

/// The agent waits this long for one more question. A reset or an upgrade of the database has to wait for it.
const IDLE: Duration = Duration::from_secs(120);
/// An agent that says nothing at all for so long will not answer.
const SILENT: Duration = Duration::from_secs(600);

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct Settings {
    pub agent: AgentKind,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub effort: String,
}

impl From<&RoleDef> for Settings {
    fn from(role: &RoleDef) -> Self {
        Self { agent: role.agent, model: role.model.clone(), effort: role.effort.clone() }
    }
}

impl Settings {
    pub fn role(&self) -> RoleDef {
        RoleDef { agent: self.agent, model: self.model.clone(), effort: self.effort.clone(), access: Access::Read, run: RunRule::OnRequest,
            job: String::new(), subagents: self.agent == AgentKind::Agy, lean: Some(true) }
    }
}

pub struct Conversation {
    pub id: i64,
    pub agent: AgentKind,
    pub first: String,
    pub at: i64,
}

pub struct Message {
    pub question: bool,
    pub text: String,
    pub at: i64,
    pub state: String,
    pub error: String,
}

fn installed(conn: &Connection) -> Result<bool> {
    Ok(conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='asides' AND type='table')")?.query_row([], |r| r.get(0))?)
}

pub(crate) fn native(conn: &Connection, agent: AgentKind, native: &str) -> Result<bool> {
    Ok(installed(conn)? && conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM asides WHERE agent=?1 AND native_id=?2)")?
        .query_row([agent.as_str(), native], |r| r.get(0))?)
}

/// Codex can write its header before thread/start tells us the id. Defer empty new transcripts until registration.
pub(crate) fn starting(conn: &Connection, agent: AgentKind) -> Result<bool> {
    Ok(installed(conn)? && conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM asides a JOIN aside_messages m ON m.aside_id=a.id
        WHERE a.agent=?1 AND a.native_id IS NULL AND m.state='running')")?.query_row([agent.as_str()], |r| r.get(0))?)
}

fn agent(row: &rusqlite::Row, at: usize) -> rusqlite::Result<AgentKind> {
    AgentKind::parse(&row.get::<_, String>(at)?).ok_or(rusqlite::Error::InvalidQuery)
}

pub fn list(conn: &Connection, session: &str) -> Result<Vec<Conversation>> {
    if !installed(conn)? { return Ok(Vec::new()); }
    let mut query = conn.prepare("SELECT id,agent,created_at,COALESCE((SELECT text FROM aside_messages WHERE aside_id=a.id ORDER BY id LIMIT 1),'')
        FROM asides a WHERE session_id=?1 ORDER BY id DESC")?;
    Ok(query.query_map([session], |r| Ok(Conversation { id: r.get(0)?, agent: agent(r, 1)?, at: r.get(2)?, first: r.get(3)? }))?
        .collect::<rusqlite::Result<_>>()?)
}

pub fn messages(conn: &Connection, id: i64) -> Result<Vec<Message>> {
    if !installed(conn)? { return Ok(Vec::new()); }
    let mut query = conn.prepare_cached("SELECT kind='question',text,at,state,error FROM aside_messages WHERE aside_id=?1 ORDER BY id")?;
    Ok(query.query_map([id], |r| Ok(Message { question: r.get(0)?, text: r.get(1)?, at: r.get(2)?, state: r.get(3)?, error: r.get(4)? }))?
        .collect::<rusqlite::Result<_>>()?)
}

/// A draft becomes a conversation on the first question. The next id is reserved for its answer, even when more questions arrive first.
pub fn enqueue(store: &Store, session: &str, id: Option<i64>, text: &str, cfg: &Config) -> Result<i64> {
    ensure!(cfg.frag.crew || db::is_solo(&store.conn, session)?, CREWS_OFF);
    ensure!(!text.trim().is_empty(), "empty question");
    let tx = store.immediate_tx()?;
    if !installed(&tx)? {
        let sql = include_str!("../schema.sql").split_once("-- BEGIN btw").unwrap().1.split_once("-- END btw").unwrap().0;
        tx.execute_batch(sql)?;
    }
    let id = if let Some(id) = id {
        ensure!(tx.query_row("SELECT EXISTS(SELECT 1 FROM asides WHERE id=?1 AND session_id=?2)", params![id, session], |r| r.get::<_, bool>(0))?,
            "conversation gone");
        id
    } else {
        let json: String = tx.query_row("SELECT def_json FROM crews WHERE session_id=?1", [session], |r| r.get(0))?;
        let def: super::def::CrewDef = serde_json::from_str(&json)?;
        let choice = cfg.btw.clone().unwrap_or_else(|| Settings::from(&def.roles[COORDINATOR]));
        tx.execute("INSERT INTO asides(session_id,agent,model,effort,created_at) VALUES(?1,?2,?3,?4,?5)",
            params![session, choice.agent.as_str(), choice.model, choice.effort, now_ms()])?;
        tx.last_insert_rowid()
    };
    tx.execute("INSERT INTO aside_messages(id,aside_id,kind,text,at,state)
        VALUES((SELECT COALESCE(MAX(id),0)+2 FROM aside_messages),?1,'question',?2,?3,'waiting')", params![id, text, now_ms()])?;
    tx.commit()?;
    Ok(id)
}

fn owner(paths: &Paths, id: i64) -> Result<Option<File>> {
    let file = File::options().create(true).truncate(false).read(true).write(true).mode(0o600).custom_flags(libc::O_NOFOLLOW)
        .open(paths.data_dir.join(format!("btw-{id}.lock")))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

fn interrupted(conn: &Connection, id: i64) -> Result<()> {
    let stopped = conn.execute("UPDATE aside_messages SET state='failed',error='answer process stopped' WHERE aside_id=?1 AND state='running'", [id])?;
    if stopped > 0 && !answered(conn, id)? { forget(conn, id)?; }
    Ok(())
}

fn waiting(conn: &Connection, id: i64) -> Result<Option<(i64, String)>> {
    Ok(conn.prepare_cached("SELECT id,text FROM aside_messages WHERE aside_id=?1 AND state='waiting' ORDER BY id LIMIT 1")?
        .query_row([id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?)
}

/// The agent may keep the native session, but nothing of it counts: the next question begins a new one.
fn forget(conn: &Connection, id: i64) -> Result<()> {
    conn.execute("INSERT OR IGNORE INTO crew_native_sessions(agent,native_id,crew_session_id,role)
        SELECT agent,native_id,session_id,'btw' FROM asides WHERE id=?1 AND native_id IS NOT NULL", [id])?;
    conn.execute("UPDATE asides SET native_id=NULL,seen_event=0 WHERE id=?1", [id])?;
    Ok(())
}

fn answered(conn: &Connection, id: i64) -> Result<bool> {
    Ok(conn.query_row("SELECT EXISTS(SELECT 1 FROM aside_messages WHERE aside_id=?1 AND kind='answer')", [id], |r| r.get(0))?)
}

/// Says why nobody answers what waits, unless somebody does.
fn no_worker(paths: &Paths, id: i64, why: &str) -> Result<()> {
    let store = Store::open(&paths.db)?;
    let Some(_lock) = owner(paths, id)? else { return Ok(()) };
    let why = Scrubber::new(&Config::load(paths).unwrap_or_default().memory.redact_patterns).redact(why).0;
    store.conn.execute("UPDATE aside_messages SET state='failed',error=?2 WHERE aside_id=?1 AND state='waiting'", params![id, super::report::clip(&why, 300)])?;
    Ok(())
}

/// An unlocked conversation cannot still be answering. Only untouched questions may start automatically.
pub fn recover(store: &Store, paths: &Paths, id: i64) -> Result<bool> {
    if !installed(&store.conn)? { return Ok(false); }
    let Some(lock) = owner(paths, id)? else { return Ok(false) };
    interrupted(&store.conn, id)?;
    let queued = waiting(&store.conn, id)?.is_some();
    drop(lock);
    if queued {
        let mut cmd = Command::new(crate::launch::frag_exe()?);
        cmd.arg("aside").arg(id.to_string()).current_dir(&paths.data_dir).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
        // SAFETY: setsid is async-signal-safe. No terminal or host registry entry belongs to this process.
        unsafe { cmd.pre_exec(|| if libc::setsid() < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }); }
        match cmd.spawn() {
            Ok(child) => {
                let paths = paths.clone();
                std::thread::spawn(move || {
                    let Ok(out) = child.wait_with_output() else { return };
                    // One that was killed can be started again.
                    if out.status.code().is_none_or(|code| code == 0) { return; }
                    let said = String::from_utf8_lossy(&out.stderr);
                    let _ = no_worker(&paths, id, said.lines().rfind(|line| !line.trim().is_empty()).unwrap_or("the answer process ended"));
                });
            }
            Err(e) => {
                store.conn.execute("UPDATE aside_messages SET state='failed',error=?2 WHERE aside_id=?1 AND state='waiting'", params![id, e.to_string()])?;
                return Err(e.into());
            }
        }
    }
    Ok(true)
}

pub fn run(paths: &Paths, id: i64) -> Result<()> {
    let _guard = crate::host::upgrade_guard(&paths.data_dir)?;
    let store = Store::open(&paths.db)?;
    work(&store, paths, id, IDLE, driver::start)
}

fn work(store: &Store, paths: &Paths, id: i64, idle: Duration, start: impl Fn(RoleStart<'_>) -> Result<Box<dyn Driver>>) -> Result<()> {
    let Some(lock) = owner(paths, id)? else { return Ok(()) };
    let conn = &store.conn;
    if !installed(conn)? { return Ok(()); }
    interrupted(conn, id)?;
    let mut driver: Option<Box<dyn Driver>> = None;
    let mut since = Instant::now();
    let solo: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM asides a JOIN crews c ON c.session_id=a.session_id
        WHERE a.id=?1 AND json_extract(c.def_json,'$.solo')=1)", [id], |r| r.get(0))?;
    let gone = || -> Result<bool> {
        Ok(!solo && !Config::load(paths)?.frag.crew || !conn.query_row("SELECT EXISTS(SELECT 1 FROM asides WHERE id=?1)", [id], |r| r.get(0))?)
    };
    loop {
        let Some((question, text)) = waiting(conn, id)? else {
            if since.elapsed() >= idle || gone()? {
                if let Some(old) = driver.take() { let _ = old.shutdown(); }
                // A question arriving during shutdown saw the lock. Check once more before releasing it.
                let tx = store.immediate_tx()?;
                if waiting(&tx, id)?.is_none() {
                    drop(lock);
                    return Ok(());
                }
                continue;
            }
            // The agent may leave while we wait. Resume it before giving it the next question.
            if let Some(active) = &mut driver {
                match active.poll() {
                    Ok(Some(DriverEvent::Request { id, .. })) => {
                        let _ = active.decide(&id, Decision::Deny { reason: "btw is idle".into() });
                    }
                    Err(_) | Ok(Some(DriverEvent::Exited { .. } | DriverEvent::ProtocolError(_))) => {
                        if let Some(old) = driver.take() { let _ = old.shutdown(); }
                    }
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(200));
            continue;
        };
        let claimed = conn.execute("UPDATE aside_messages SET state='running' WHERE id=?1 AND aside_id=?2 AND state='waiting'", [question, id])?;
        ensure!(claimed == 1, "question gone");
        let answer = |driver: &mut Option<Box<dyn Driver>>| -> Result<_> {
            let cfg = Config::load(paths)?;
            ensure!(cfg.frag.crew || solo, CREWS_OFF);
            let scrubber = Scrubber::new(&cfg.memory.redact_patterns);
            let (session, choice, resume, seen): (String, Settings, Option<String>, i64) = conn.query_row(
                "SELECT session_id,agent,model,effort,native_id,seen_event FROM asides WHERE id=?1", [id], |r| Ok((r.get(0)?,
                    Settings { agent: agent(r, 1)?, model: r.get(2)?, effort: r.get(3)? }, r.get(4)?, r.get(5)?)))?;
            let json: String = conn.query_row("SELECT recorder_json FROM crews WHERE session_id=?1", [&session], |r| r.get(0))?;
            let recorder: super::record::Recorder = serde_json::from_str(&json)?;
            let cwd = recorder.cwd();
            let project = recorder.project();
            let group = format!("btw-{id}");
            if driver.is_none() {
                std::fs::create_dir_all(paths.active_sessions_dir())?;
                driver::wait_for_groups(paths, &group)?;
                let new = start(RoleStart { role: "btw", def: &choice.role(), mode: Mode::Ask, cwd, resume: resume.as_deref(),
                    prompt: super::prompts::BTW, driver_id: "", session: &group, solo: false })?;
                let native = new.native_id().context("agent gave no session id")?;
                ensure!(resume.as_deref().is_none_or(|old| old == native), "agent resumed another conversation");
                // Register before sending any text, including the first prompt.
                if conn.execute("UPDATE asides SET native_id=?2 WHERE id=?1", params![id, native])? != 1 {
                    // Its crew was deleted meanwhile, and with it what hides the transcript.
                    db::hide_native(conn, &session, "btw", choice.agent, native)?;
                    bail!("conversation gone");
                }
                *driver = Some(new);
            }
            let first = seen == 0 && !answered(conn, id)?;
            let (news, last) = context(store, &session, seen, first, &scrubber)?;
            let paths_note = super::mentions::files(paths, cwd, &text).map_or(String::new(), |note| {
                format!("{}\n\n", crate::noise::crew_note(&scrubber.redact(&note).0))
            });
            let input = format!("{}\n\n{paths_note}{text}", crate::noise::crew_note(&news));
            let (reply, tokens) = ask(driver.as_mut().unwrap().as_mut(), input, paths, project, &gone)?;
            Ok((scrubber.redact(&reply).0, tokens, last))
        };
        match answer(&mut driver) {
            Ok((reply, tokens, last)) => {
                let tx = store.immediate_tx()?;
                tx.execute("UPDATE asides SET seen_event=?2 WHERE id=?1", params![id, last])?;
                tx.execute("UPDATE aside_messages SET state='done' WHERE id=?1", [question])?;
                tx.execute("INSERT INTO aside_messages(id,aside_id,kind,text,at,state,tokens) VALUES(?1,?2,'answer',?3,?4,'done',?5)",
                    params![question + 1, id, reply, now_ms(), i64::try_from(tokens)?])?;
                tx.commit()?;
            }
            Err(e) => {
                let patterns = Config::load(paths).unwrap_or_default().memory.redact_patterns;
                let why = Scrubber::new(&patterns).redact(&format!("{e:#}")).0;
                conn.execute("UPDATE aside_messages SET state='failed',error=?2 WHERE id=?1 AND aside_id=?3",
                    params![question, super::report::clip(&why, 300), id])?;
                if let Some(old) = driver.take() { let _ = old.shutdown(); }
                // Claude has written no session yet when the first turn fails, and could never resume it.
                if !answered(conn, id)? { forget(conn, id)?; }
            }
        }
        since = Instant::now();
    }
}

fn ask(driver: &mut dyn Driver, input: String, paths: &Paths, project: &std::path::Path, gone: &dyn Fn() -> Result<bool>) -> Result<(String, u64)> {
    let closed = crate::fs_safe::closed_places(paths, project);
    driver.send(input.into())?;
    let mut tokens = 0;
    let (mut refusals, mut words) = (0, String::new());
    let (mut heard, mut looked) = (Instant::now(), Instant::now());
    loop {
        if looked.elapsed() >= Duration::from_secs(1) {
            ensure!(!gone()?, "conversation gone");
            looked = Instant::now();
        }
        let Some(event) = driver.poll()? else {
            ensure!(heard.elapsed() < SILENT, "the agent has been silent for {} minutes", SILENT.as_secs() / 60);
            std::thread::sleep(Duration::from_millis(20));
            continue;
        };
        heard = Instant::now();
        match event {
            DriverEvent::Request { id, request, escalated } => {
                let req = request.as_request(project, &closed);
                let deny = || Decision::Deny { reason: "btw only reads, no approvals".into() };
                // As for a role that only reads in `auto`: nobody could be asked here.
                let verdict = if policy::only_shows(&req) { policy::Verdict::Allow } else { policy::decide_request(Mode::Ask, Access::Read, false, &req) };
                let decision = match verdict {
                    policy::Verdict::Allow if !escalated && !matches!(req.kind, policy::Kind::Tool { server, .. } if super::calls::is_server(server)) => Decision::Allow,
                    _ => deny(),
                };
                if driver.decide(&id, decision)? == driver::Decided::Card { driver.decide(&id, deny())?; }
            }
            DriverEvent::Usage { new, cached, out } => tokens += new + cached + out,
            DriverEvent::TurnDone { text, cut, refused } => {
                ensure!(!cut, "answer interrupted");
                if !text.trim().is_empty() { words = text; }
                if refused && refusals < super::prompts::REFUSALS {
                    refusals += 1;
                    driver.send(crate::noise::crew_note(super::prompts::AFTER_REFUSAL).into())?;
                    continue;
                }
                ensure!(!words.trim().is_empty(), if refusals > 0 { "the agent gave no answer: btw only reads, and it wanted more" } else { "agent gave no answer" });
                return Ok((words, tokens));
            }
            DriverEvent::Exited { error, .. } => bail!("{}", error.unwrap_or_else(|| "agent exited".into())),
            DriverEvent::ProtocolError(why) => bail!("{why}"),
            DriverEvent::RateLimited { .. } => bail!("agent quota exhausted"),
            _ => {}
        }
    }
}

/// Read the events and the cursor from one snapshot. No transaction spans a driver call.
fn context(store: &Store, session: &str, seen: i64, first: bool, scrubber: &Scrubber) -> Result<(String, i64)> {
    let tx = store.read_tx()?;
    let limit: usize = if first { 12_000 } else { 6_000 };
    let last = db::last_event(&tx, session)?;
    let cwd: String = tx.query_row("SELECT cwd FROM sessions WHERE id=?1", [session], |r| r.get(0))?;
    let def = db::definition(&tx, session)?;
    let mut now = format!("The work: {:?}\n", db::state(&tx, session)?);
    for turn in db::open_turns(&tx, session)? {
        let Some(role) = turn.role else { continue };
        let events = db::events(&tx, session, turn.id)?;
        let doing = super::doing::doing(events.iter().filter(|e| e.parent == Some(turn.id)), &cwd, now_ms());
        now.push_str(&format!("{}: {}\n", def.called_first(&role), doing.words));
    }

    // Stop reading at the budget. A long crew can have megabytes of tool output and thoughts.
    let mut parts = vec![scrubber.redact(&now).0];
    let mut left = limit.saturating_sub(parts[0].chars().count());
    let mut query = tx.prepare("SELECT kind,COALESCE(role,'user'),task_id,text FROM crew_events WHERE session_id=?1 AND id>?2
        AND kind IN ('user','said','answer','question','job','result') ORDER BY id DESC")?;
    let mut rows = query.query(params![session, seen])?;
    while left > 0 && let Some(row) = rows.next()? {
        let role: String = row.get(1)?;
        let mut line = format!("{}: {}\n", if role == "user" { role.clone() } else { def.called_first(&role) }, row.get::<_, String>(3)?);
        if row.get::<_, String>(0)? == "result" && let Some(job) = row.get(2)?
            && let Some(result) = db::find_job(&tx, session, job)?.and_then(|job| job.result())
        {
            line = result.for_coordinator(limit);
        }
        let clean = scrubber.redact(&line).0;
        left = left.saturating_sub(clean.chars().count());
        parts.push(clean);
    }
    parts.reverse();
    let clean = parts.concat();
    let at = clean.char_indices().rev().nth(limit - 1).map_or(0, |(at, _)| at);
    Ok((clean[at..].to_owned(), last))
}
