//! The rows of a crew: what it is, what happened in it and what waits for an answer.

use super::def::{CrewDef, Mode, RoleDef};
use super::flow::{Flow, NewJob};
use super::policy::OwnedRequest;
use super::record::Recorder;
use super::report::{Facts, JobResult, Outcome, Report};
use super::{JobId, TaskId, Tokens};
use crate::model::{AgentKind, now_ms};
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// What a crew does now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Works,
    /// Only the user can go on.
    NeedsYou,
    /// So it is read when an agent waits for a permission: without its process nobody waits.
    Asks,
    /// A quota is used up.
    Waits,
    Idle,
    Paused,
    Done,
}

/// What an event tells.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A message of the user, and one that Stop dropped before anybody read it.
    User,
    NotSent,
    /// The start of a role's turn with its text, and its end with the tokens.
    Turn,
    TurnEnd,
    /// The steps an agent plans for its work, all of them, each time one changes.
    Plan,
    /// What a role wrote besides the answer.
    Said,
    /// What it thought before the next step. Only the window shows it.
    Thinking,
    /// The one answer of the Coordinator's turn.
    Answer,
    Question,
    /// A job was given.
    Job,
    Result,
    Tool,
    ToolEnd,
    Command,
    File,
    Subagent,
    Changes,
    Undo,
    /// A question of frag to the user, and its end.
    Card,
    Settled,
    Refused,
    Notice,
    Error,
}

/// An enum of this module as the text its column holds.
fn word<T: Serialize>(value: T) -> Result<String> {
    Ok(serde_json::to_value(value)?.as_str().context("not a word")?.to_owned())
}

fn from_word<T: DeserializeOwned>(word: String) -> rusqlite::Result<T> {
    serde_json::from_value(Value::String(word)).map_err(broken)
}

fn from_json<T: DeserializeOwned>(text: String) -> rusqlite::Result<T> { serde_json::from_str(&text).map_err(broken) }

fn broken(error: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
}

pub struct Saved {
    pub state: State,
    pub def: CrewDef,
    pub flow: Flow,
    pub recorder: Recorder,
    pub runtime: Value,
}

pub fn create(conn: &Connection, session: &str, name: &str, def: &CrewDef, flow: &Flow, recorder: &Recorder) -> Result<()> {
    let mut prefix = crate::workspace::dialog(crate::store::Store::own_items_from(conn, session, false)?);
    let firewall = crate::workspace::build_firewall(&[], &[]);
    for turn in &mut prefix {
        turn.text = firewall.scan(&turn.text, frag_privacy::ScanPolicy::Redact).sanitized;
    }
    let title: String = conn.query_row("SELECT title FROM sessions WHERE id=?1", [session], |r| r.get(0))?;
    let title = firewall.scan(&title, frag_privacy::ScanPolicy::Redact).sanitized;
    conn.execute("INSERT INTO crews(session_id,name,def_json,mode,status,flow_json,recorder_json,created_at,updated_at,before_dialog,before_title)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?8,?9,?10)", params![session, name, serde_json::to_string(def)?,
        def.mode.as_str(), word(State::Idle)?, serde_json::to_string(flow)?, serde_json::to_string(recorder)?,
        now_ms(), serde_json::to_string(&prefix)?, title])?;
    Ok(())
}

pub fn load(conn: &Connection, session: &str) -> Result<Saved> {
    conn.query_row("SELECT status,def_json,flow_json,recorder_json,runtime_json FROM crews WHERE session_id=?1", [session],
        |row| Ok(Saved { state: from_word(row.get(0)?)?, def: from_json(row.get(1)?)?, flow: from_json(row.get(2)?)?,
        recorder: from_json(row.get(3)?)?, runtime: from_json(row.get(4)?)? }))
        .optional()?.with_context(|| format!("session {session} has no window of frag's own"))
}

/// Saves runner state in the transaction that wrote the corresponding log, job and inbox rows.
pub fn checkpoint(conn: &Connection, session: &str, saved: &SavedState<'_>) -> Result<()> {
    conn.execute("UPDATE crews SET def_json=?2, mode=?3, status=?4, flow_json=?5,
        recorder_json=COALESCE(?6,recorder_json), runtime_json=?7, updated_at=?8 WHERE session_id=?1
        AND (def_json<>?2 OR status<>?4 OR flow_json<>?5 OR (?6 IS NOT NULL AND recorder_json<>?6) OR runtime_json<>?7)",
        params![session, serde_json::to_string(saved.def)?, saved.def.mode.as_str(), word(saved.state)?,
            serde_json::to_string(saved.flow)?, saved.recorder.map(serde_json::to_string).transpose()?,
            saved.runtime.to_string(), now_ms()])?;
    Ok(())
}

pub struct SavedState<'a> {
    pub state: State,
    pub def: &'a CrewDef,
    pub flow: &'a Flow,
    pub recorder: Option<&'a Recorder>,
    pub runtime: Value,
}

#[cfg(test)]
pub fn set_state(conn: &Connection, session: &str, state: State) -> Result<()> {
    conn.execute("UPDATE crews SET status=?2 WHERE session_id=?1", params![session, word(state)?])?;
    Ok(())
}

pub fn state(conn: &Connection, session: &str) -> Result<State> {
    Ok(conn.query_row(&format!("SELECT {STATE} FROM crews c WHERE c.session_id=?1"), [session], |row| from_word(row.get(0)?))?)
}

const STATE: &str = "CASE WHEN c.status='needs_you' AND EXISTS(SELECT 1 FROM crew_inbox i WHERE i.session_id=c.session_id AND i.kind='card'
    AND i.status IN ('open','answering') AND json_extract(i.payload_json,'$.card')='permission') THEN 'asks' ELSE c.status END";

/// What every crew does now, by its session.
pub fn states(conn: &Connection) -> Result<HashMap<String, State>> {
    let mut query = conn.prepare_cached(&format!("SELECT c.session_id,{STATE} FROM crews c"))?;
    Ok(query.query_map([], |row| Ok((row.get(0)?, from_word(row.get(1)?)?)))?.collect::<rusqlite::Result<_>>()?)
}

/// Whether a session of frag's own window is Solo. No such session is none.
pub fn is_solo(conn: &Connection, session: &str) -> Result<bool> {
    Ok(conn.prepare_cached("SELECT COALESCE(json_extract(def_json,'$.solo'),0) FROM crews WHERE session_id=?1")?
        .query_row([session], |row| row.get(0)).optional()?.unwrap_or(false))
}

/// The sessions that are Solo.
pub fn solos(conn: &Connection) -> Result<HashSet<String>> {
    let mut query = conn.prepare_cached("SELECT session_id FROM crews WHERE json_extract(def_json,'$.solo')=1")?;
    Ok(query.query_map([], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?)
}

/// The sessions that have been a crew and Solo.
pub fn turned(conn: &Connection) -> Result<HashSet<String>> {
    let text = super::view::TURNED;
    let mut query = conn.prepare_cached("SELECT DISTINCT session_id FROM crew_events WHERE kind='notice' AND role IS NULL AND (text GLOB ?1 OR text GLOB ?2)")?;
    Ok(query.query_map([format!("{text} this is Solo: *"), format!("{text} the crew * works in this session: *")], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?)
}

/// The definition alone, for one who only shows it.
pub fn definition(conn: &Connection, session: &str) -> Result<CrewDef> {
    Ok(conn.query_row("SELECT def_json FROM crews WHERE session_id=?1", [session], |row| from_json(row.get(0)?))?)
}

pub fn set_name(conn: &Connection, session: &str, name: &str) -> Result<()> {
    conn.execute("UPDATE crews SET name=?2 WHERE session_id=?1", params![session, name])?;
    Ok(())
}

/// The names of the crews, by their session.
pub fn names(conn: &Connection) -> Result<HashMap<String, String>> {
    let mut query = conn.prepare_cached("SELECT session_id,name FROM crews")?;
    Ok(query.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
}

pub struct Summary {
    pub session: String,
    pub title: String,
    pub name: String,
    pub cwd: String,
    pub state: State,
    pub updated_at: i64,
}

/// All crews outside the trash, the last used first.
pub fn crews(conn: &Connection) -> Result<Vec<Summary>> {
    let mut query = conn.prepare(&format!("SELECT s.id,s.title,c.name,s.cwd,{STATE},c.updated_at FROM crews c JOIN sessions s ON s.id=c.session_id
        WHERE s.status<>'trashed' ORDER BY c.updated_at DESC, s.id"))?;
    let rows = query.query_map([], |row| Ok(Summary { session: row.get(0)?, title: row.get(1)?, name: row.get(2)?, cwd: row.get(3)?,
        state: from_word(row.get(4)?)?, updated_at: row.get(5)? }))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

// ---------- roles ----------

/// The native session a role goes on with.
pub fn native(conn: &Connection, session: &str, role: &str) -> Result<Option<String>> {
    Ok(conn.query_row("SELECT native_id FROM crew_roles WHERE session_id=?1 AND role=?2", [session, role], |row| row.get(0)).optional()?.flatten())
}

pub fn set_native(conn: &Connection, session: &str, role: &str, native: Option<&str>) -> Result<()> {
    conn.execute("INSERT INTO crew_roles(session_id,role,native_id) VALUES(?1,?2,?3)
        ON CONFLICT(session_id,role) DO UPDATE SET native_id=excluded.native_id", params![session, role, native])?;
    Ok(())
}

pub fn add_tokens(conn: &Connection, session: &str, role: &str, tokens: Tokens) -> Result<()> {
    conn.execute("UPDATE crew_roles SET tokens_new=tokens_new+?3, tokens_cached=tokens_cached+?4, tokens_out=tokens_out+?5
        WHERE session_id=?1 AND role=?2", params![session, role, tokens.new as i64, tokens.cached as i64, tokens.out as i64])?;
    Ok(())
}

/// Keeps a role's native session out of the user's list. The Coordinator's one is the user's session.
pub fn hide_native(conn: &Connection, session: &str, role: &str, agent: AgentKind, native: &str) -> Result<()> {
    conn.execute("INSERT OR IGNORE INTO crew_native_sessions(agent,native_id,crew_session_id,role) VALUES(?1,?2,?3,?4)",
        [agent.as_str(), native, session, role])?;
    Ok(())
}

// ---------- events ----------

#[derive(Clone, Debug)]
pub struct Event {
    pub id: i64,
    pub at: i64,
    pub kind: Kind,
    pub role: Option<String>,
    pub job: Option<JobId>,
    /// The turn it belongs to, or the event it ends.
    pub parent: Option<i64>,
    pub text: String,
    pub payload: Value,
}

/// An event to write.
pub struct Entry<'a> {
    kind: Kind,
    role: Option<&'a str>,
    job: Option<JobId>,
    parent: Option<i64>,
    text: &'a str,
    payload: Value,
}

impl<'a> Entry<'a> {
    pub fn new(kind: Kind, text: &'a str) -> Self { Self { kind, role: None, job: None, parent: None, text, payload: json!({}) } }
    pub fn role(self, role: &'a str) -> Self { Self { role: Some(role), ..self } }
    pub fn job(self, job: Option<JobId>) -> Self { Self { job, ..self } }
    pub fn parent(self, parent: i64) -> Self { Self { parent: Some(parent), ..self } }
    pub fn with(self, payload: Value) -> Self { Self { payload, ..self } }
}

pub fn event(conn: &Connection, session: &str, new: Entry) -> Result<i64> {
    conn.execute("INSERT INTO crew_events(session_id,ts,kind,role,task_id,parent_id,text,payload_json) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
        params![session, now_ms(), word(new.kind)?, new.role, new.job, new.parent, new.text, new.payload.to_string()])?;
    Ok(conn.last_insert_rowid())
}

const EVENT: &str = "SELECT id,ts,kind,role,task_id,parent_id,text,payload_json FROM crew_events";

fn read_event(row: &Row) -> rusqlite::Result<Event> {
    let mut event = Event { id: row.get(0)?, at: row.get(1)?, kind: from_word(row.get(2)?)?, role: row.get(3)?, job: row.get(4)?,
        parent: row.get(5)?, text: row.get(6)?, payload: from_json(row.get(7)?)? };
    // Older undo notices named the path in their text and did not store the turn.
    if event.kind == Kind::Notice && event.role.is_none() && event.job.is_none() && event.parent.is_none()
        && let Some(path) = event.text.strip_prefix("The user brought back ").and_then(|text| text.strip_suffix(" as it was before."))
    {
        event.payload = json!({"path": path});
        event.kind = Kind::Undo;
    }
    Ok(event)
}

/// The events after `after`, oldest first. A newer frag can have written kinds this one does not know: it leaves them out.
pub fn events(conn: &Connection, session: &str, after: i64) -> Result<Vec<Event>> {
    let mut query = conn.prepare_cached(&format!("{EVENT} WHERE session_id=?1 AND id>?2 ORDER BY id"))?;
    let known = |row: &Row| from_word::<Kind>(row.get(2)?).is_ok().then(|| read_event(row)).transpose();
    Ok(query.query_map(params![session, after], known)?.filter_map(rusqlite::Result::transpose).collect::<rusqlite::Result<_>>()?)
}

/// Takes back what a role said: the same words stand in its answer or its result.
pub(super) fn unsay(conn: &Connection, session: &str, said: i64) -> Result<()> {
    conn.execute("DELETE FROM crew_events WHERE session_id=?1 AND id=?2 AND kind='said'", params![session, said])?;
    Ok(())
}

/// The job and turn that started a native subagent.
pub(super) fn subagent_origin(conn: &Connection, session: &str, role: &str, native_id: &str) -> Result<(Option<JobId>, Option<i64>)> {
    let mut query = conn.prepare_cached("SELECT task_id,parent_id FROM crew_events WHERE session_id=?1 AND role=?2
        AND kind='subagent' AND json_extract(payload_json,'$.native_id')=?3
        AND json_extract(payload_json,'$.ended') IS NULL ORDER BY id DESC LIMIT 1")?;
    Ok(query.query_row(params![session, role, native_id], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?.unwrap_or_default())
}

/// State of an agent command in the crew's task list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskState { Works, Done, Failed, Unknown }

impl TaskState {
    pub fn as_str(self) -> &'static str {
        match self { Self::Works => "works", Self::Done => "done", Self::Failed => "failed", Self::Unknown => "unknown" }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Task {
    pub role: String,
    pub native_id: TaskId,
    pub job: Option<JobId>,
    pub line: String,
    pub started: i64,
    pub ended: Option<i64>,
    pub state: TaskState,
    pub tail: String,
    /// It ended in the turn that started it.
    pub(crate) in_turn: bool,
    /// frag could not stop it before its agent ended.
    pub(crate) may_run: bool,
}

/// The name of a task that its agent tells later, with what is known of its command since.
pub(crate) fn update_task_line(conn: &Connection, session: &str, start: i64, line: &str, command: &Value) -> Result<()> {
    conn.execute("UPDATE crew_events SET payload_json=json_set(payload_json,'$.task_line',?3,'$.background_task.command',json(?4))
        WHERE session_id=?1 AND id=?2", params![session, start, line, command.to_string()])?;
    Ok(())
}

pub(crate) fn update_task_tail(conn: &Connection, session: &str, start: i64, tail: &str) -> Result<()> {
    conn.execute("UPDATE crew_events SET payload_json=json_set(payload_json,'$.task_tail',?3) WHERE session_id=?1 AND id=?2",
        params![session, start, tail])?;
    Ok(())
}

pub(crate) fn task_tail(text: &str) -> &str {
    let mut start = text.len().saturating_sub(16 * 1024);
    while !text.is_char_boundary(start) { start += 1; }
    &text[start..]
}

/// The background tasks of the crew for the user, oldest first. A command that ended in the turn that started it was none.
pub fn tasks(conn: &Connection, session: &str) -> Result<Vec<Task>> {
    Ok(all_tasks(conn, session)?.into_iter().filter(|task| !task.in_turn).collect())
}

/// One list for the crew, oldest first. Times are Unix milliseconds. The runner writes its
/// starts, output and ends to the same log transaction as the job to which they belong.
pub(crate) fn all_tasks(conn: &Connection, session: &str) -> Result<Vec<Task>> {
    let mut query = conn.prepare_cached(&format!("{EVENT} WHERE session_id=?1 AND kind IN ('tool','tool_end','command')
        AND (json_type(payload_json,'$.background_task') IS NOT NULL OR json_type(payload_json,'$.background_ended') IS NOT NULL
            OR json_type(payload_json,'$.background_start') IS NOT NULL) ORDER BY id"))?;
    let mut tasks: Vec<Task> = Vec::new();
    let mut by_native = HashMap::new();
    let mut by_event = HashMap::new();
    for event in query.query_map([session], read_event)? {
        let event = event?;
        let Some(role) = event.role else { continue };
        if let Some(id) = event.payload["background_task"]["id"].as_str() {
            by_native.insert((role.clone(), id.to_owned()), tasks.len());
            by_event.insert(event.id, tasks.len());
            let line = event.payload["task_line"].as_str().or_else(|| event.payload["background_task"]["command"]["line"].as_str())
                .unwrap_or(&event.text);
            tasks.push(Task { role, native_id: id.into(), job: event.job, line: line.into(),
                started: event.at, ended: None, state: TaskState::Works,
                tail: task_tail(event.payload["task_tail"].as_str().unwrap_or_default()).into(), in_turn: false, may_run: false });
        } else {
            let at = event.payload["background_start"].as_i64().and_then(|start| by_event.get(&start))
                .or_else(|| event.payload["background_ended"].as_str().and_then(|id| by_native.get(&(role, id.to_owned()))));
            let Some(task) = at.and_then(|&at| tasks.get_mut(at)) else { continue };
            if let Some(tail) = event.payload["background_output"].as_str() {
                task.tail = task_tail(tail).into();
            }
            if event.payload["background_ended"].is_string() {
                task.ended = Some(event.at);
                task.in_turn = event.payload["in_turn"] == true;
                task.may_run = event.payload["may_run"] == true;
                task.state = match event.payload["ok"].as_bool() {
                    Some(true) => TaskState::Done, Some(false) => TaskState::Failed, None => TaskState::Unknown,
                };
            }
            // The result of its command can come after its end.
            if task.state == TaskState::Unknown && let Some(exit) = event.payload["exit"].as_i64() {
                task.state = if exit == 0 { TaskState::Done } else { TaskState::Failed };
            }
        }
    }
    Ok(tasks)
}

/// Whether the last thing the crew wrote for the user is of this kind.
pub fn last_is(conn: &Connection, session: &str, kind: Kind) -> Result<bool> {
    let last: Option<String> = conn.query_row("SELECT kind FROM crew_events WHERE session_id=?1 AND kind IN ('user','not_sent','answer','error','notice','undo')
        ORDER BY id DESC LIMIT 1", [session], |row| row.get(0)).optional()?;
    Ok(last == Some(word(kind)?))
}

/// Turn events `e` whose agent got its text. One that the agent's own turn came before went back to the queue.
const SENT: &str = "NOT EXISTS (SELECT 1 FROM crew_events d WHERE d.session_id=?1 AND d.kind='turn_end' AND d.parent_id=e.id
    AND json_extract(d.payload_json,'$.unsent'))";

/// The last turn of a role, or of one of its jobs.
pub fn last_turn(conn: &Connection, session: &str, role: &str, job: Option<JobId>) -> Result<Option<Event>> {
    Ok(conn.query_row(&format!("{EVENT} e WHERE session_id=?1 AND kind='turn' AND role=?2 AND (?3 IS NULL OR task_id=?3) AND {SENT} ORDER BY id DESC LIMIT 1"),
        params![session, role, job], read_event).optional()?)
}

/// When the agent of a role read its session last. A turn that failed before that used no tokens.
pub fn last_use(conn: &Connection, session: &str, role: &str) -> Result<Option<i64>> {
    Ok(conn.query_row("SELECT MAX(ts) FROM crew_events WHERE session_id=?1 AND kind='turn_end' AND role=?2
        AND json_extract(payload_json,'$.tokens.new')+json_extract(payload_json,'$.tokens.cached')>0", [session, role], |row| row.get(0))?)
}

/// The job a role worked on last.
pub(crate) fn last_job(conn: &Connection, session: &str, role: &str) -> Result<Option<JobId>> {
    Ok(conn.query_row(&format!("SELECT task_id FROM crew_events e WHERE session_id=?1 AND kind='turn' AND role=?2 AND task_id IS NOT NULL
        AND {SENT} ORDER BY id DESC LIMIT 1"), [session, role], |row| row.get(0)).optional()?)
}

/// Whether an agent did or said anything in a turn. Its errors do not count.
pub fn worked(conn: &Connection, session: &str, turn: i64) -> Result<bool> { worked_since(conn, session, turn, 0) }

pub(super) fn worked_since(conn: &Connection, session: &str, turn: i64, after: i64) -> Result<bool> {
    Ok(conn.query_row("SELECT EXISTS(SELECT 1 FROM crew_events WHERE session_id=?1 AND parent_id=?2 AND id>?3
        AND kind NOT IN ('turn_end','error','notice','changes'))", params![session, turn, after], |row| row.get(0))?)
}

pub(super) fn last_event(conn: &Connection, session: &str) -> Result<i64> {
    Ok(conn.query_row("SELECT COALESCE(MAX(id),0) FROM crew_events WHERE session_id=?1", [session], |row| row.get(0))?)
}

/// Whether an agent did more in a turn than write.
pub fn acted(conn: &Connection, session: &str, turn: i64) -> Result<bool> {
    Ok(conn.query_row("SELECT EXISTS(SELECT 1 FROM crew_events WHERE session_id=?1 AND parent_id=?2
        AND kind IN ('tool','command','file','subagent','changes'))", params![session, turn], |row| row.get(0))?)
}

/// The turns that have no end: frag was killed in them.
pub fn open_turns(conn: &Connection, session: &str) -> Result<Vec<Event>> {
    let mut query = conn.prepare(&format!("{EVENT} e WHERE session_id=?1 AND kind='turn'
        AND NOT EXISTS (SELECT 1 FROM crew_events d WHERE d.session_id=?1 AND d.kind='turn_end' AND d.parent_id=e.id) ORDER BY id"))?;
    Ok(query.query_map([session], read_event)?.collect::<rusqlite::Result<_>>()?)
}

/// Writes down that a turn, and what comes of it, is also about this message: the text of the turn for whoever has to go on
/// with it (`given`) and its images, the message for its job and for the jobs the Coordinator still gives.
pub(super) fn add_message(conn: &Connection, session: &str, turn: i64, job: Option<JobId>, given: &str, text: &str, images: &[PathBuf]) -> Result<()> {
    let (mut now, bare): (String, Option<i64>) = conn.query_row("SELECT text,json_extract(payload_json,'$.bare') FROM crew_events WHERE id=?1", [turn], |row| Ok((row.get(0)?, row.get(1)?)))?;
    let bare = insert(&mut now, bare.map(usize::try_from).transpose()?, given).map(i64::try_from).transpose()?;
    conn.execute("UPDATE crew_events SET text=?2,payload_json=CASE WHEN ?3 IS NULL THEN payload_json ELSE json_set(payload_json,'$.bare',?3) END WHERE id=?1", params![turn, now, bare])?;
    for image in images {
        conn.execute("UPDATE crew_events SET payload_json=json_insert(payload_json,'$.images[#]',?2) WHERE id=?1", params![turn, image.to_string_lossy()])?;
    }
    conn.execute("UPDATE crew_events SET payload_json=json_set(payload_json,'$.message',json_extract(payload_json,'$.message')||char(10,10)||?4)
        WHERE session_id=?1 AND json_type(payload_json,'$.message')='text' AND (id=?2 OR kind='job' AND task_id=?3
            OR id=(SELECT MAX(id) FROM crew_events WHERE session_id=?1 AND kind='turn' AND json_extract(payload_json,'$.takes')))",
        params![session, turn, job, text])?;
    Ok(())
}

/// Adds to the text of a turn, before the open items that begin at `bare`, and says where these begin now.
pub(super) fn insert(text: &mut String, bare: Option<usize>, given: &str) -> Option<usize> {
    let more = format!("\n\n{given}");
    text.insert_str(bare.unwrap_or(text.len()), &more);
    bare.map(|bare| bare + more.len())
}

/// The user's messages that no turn has taken and Stop has not dropped.
pub fn waiting_messages(conn: &Connection, session: &str) -> Result<Vec<Event>> {
    let mut query = conn.prepare_cached(&format!("{EVENT} e WHERE session_id=?1 AND kind='user' AND json_extract(payload_json,'$.added') IS NULL
        AND id > COALESCE((SELECT MAX(json_extract(e.payload_json,'$.takes')) FROM crew_events e WHERE session_id=?1 AND kind='turn' AND {SENT}), 0)
        AND NOT EXISTS (SELECT 1 FROM crew_events d WHERE d.session_id=?1 AND d.kind='not_sent' AND d.parent_id=e.id) ORDER BY id"))?;
    Ok(query.query_map([session], read_event)?.collect::<rusqlite::Result<_>>()?)
}

/// What the user wrote for a job; without one what they wrote last to the Coordinator.
pub fn message(conn: &Connection, session: &str, job: Option<JobId>) -> Result<String> {
    Ok(conn.query_row("SELECT json_extract(payload_json,'$.message') FROM crew_events WHERE session_id=?1
        AND CASE WHEN ?2 IS NULL THEN kind='turn' AND json_extract(payload_json,'$.takes') ELSE kind='job' AND task_id=?2 END
        ORDER BY id DESC LIMIT 1", params![session, job], |row| row.get(0)).optional()?.unwrap_or_default())
}

/// The Coordinator asked something, and since then the user has neither written nor stopped the crew.
pub fn asked(conn: &Connection, session: &str) -> Result<bool> {
    let last: Option<String> = conn.query_row("SELECT kind FROM crew_events WHERE session_id=?1
        AND (kind IN ('question','user') OR kind='notice' AND json_extract(payload_json,'$.closes')) ORDER BY id DESC LIMIT 1", [session], |row| row.get(0)).optional()?;
    Ok(last.as_deref() == Some("question"))
}

// ---------- jobs ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState { Queued, Runs, Waits, Done, Partial, Blocked, Stopped }

impl From<Outcome> for JobState {
    fn from(outcome: Outcome) -> Self {
        match outcome { Outcome::Done => Self::Done, Outcome::Partial => Self::Partial, Outcome::Blocked => Self::Blocked }
    }
}

#[derive(Clone, Debug)]
pub struct Job {
    pub id: JobId,
    pub role: String,
    pub state: JobState,
    pub report: Option<Report>,
    pub seen: Seen,
    pub dismissed: bool,
}

/// What frag knows of a job itself, over all its turns.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Seen {
    pub facts: Facts,
    pub tokens: Tokens,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub interrupted: String,
    #[serde(default)]
    pub background_failures: std::collections::BTreeMap<String, String>,
    /// The open items the user has dismissed. What comes later is open again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dismissed: Vec<String>,
}

impl Seen {
    pub fn coordinator_items(&self) -> Vec<String> {
        self.result(super::def::COORDINATOR, &no_report()).open_items()
    }

    /// The same for a team: facts only.
    pub(crate) fn coordinator_facts(&self, clean: &mut dyn FnMut(&str) -> String) -> Vec<String> {
        let result = self.result(super::def::COORDINATOR, &no_report());
        let partial = (result.report.status != Outcome::Done).then(|| "partial".to_owned());
        partial.into_iter().chain(result.open_facts(clean)).collect()
    }

    fn result(&self, role: &str, declared: &Report) -> JobResult {
        let mut result = JobResult { role: role.to_owned(), report: declared.clone(), facts: self.facts.clone(), tokens: self.tokens };
        result.report.not_done.extend(self.background_failures.values().cloned());
        if !self.interrupted.is_empty() {
            result.report.status = Outcome::Partial;
            if !result.report.why.is_empty() { result.report.why.push_str(". "); }
            result.report.why.push_str(&self.interrupted);
        }
        result
    }
}

/// Stands for the report of who gave none (yet): only what frag saw is open then.
fn no_report() -> Report { Report { status: Outcome::Done, ..Report::from_last_message("") } }

impl Job {
    /// The observed result, with the original declaration kept in report_json.
    pub fn result(&self) -> Option<JobResult> {
        let mut result = self.seen.result(&self.role, self.report.as_ref()?);
        if result.report.status == Outcome::Done && !result.finished() { result.report.status = Outcome::Partial; }
        Some(result)
    }

    /// What frag saw, with the report if there is one. A job that has not begun has nothing.
    fn so_far(&self) -> Option<JobResult> {
        (self.state != JobState::Queued).then(|| self.seen.result(&self.role, self.report.as_ref().unwrap_or(&no_report())))
    }

    /// What is open for the user, with or without a report.
    pub fn open_items(&self) -> Vec<String> {
        if self.dismissed { return Vec::new(); }
        let mut open = self.so_far().map(|result| result.open_items()).unwrap_or_default();
        for known in &self.seen.dismissed {
            if let Some(at) = open.iter().position(|item| item == known) { open.remove(at); }
        }
        open
    }

    /// What is solved is no longer dismissed: when it fails again, it is open again.
    pub(crate) fn forget_solved(&mut self) {
        let mut open = self.so_far().map(|result| result.open_items()).unwrap_or_default();
        self.seen.dismissed.retain(|item| open.iter().position(|known| known == item).map(|at| open.remove(at)).is_some());
    }

    /// The open items for a team, as long as anything of the job is open.
    pub(crate) fn open_facts(&self, clean: &mut dyn FnMut(&str) -> String) -> Vec<String> {
        if self.open_items().is_empty() { return Vec::new(); }
        self.so_far().map(|result| result.open_facts(clean)).unwrap_or_default()
    }

    pub fn result_payload(&self) -> Option<Value> {
        let result = self.result()?;
        Some(json!({"status": result.report.status, "declared_status": self.report.as_ref()?.status, "open": self.so_far()?.open_items()}))
    }
}

pub fn refresh_job_result(conn: &Connection, session: &str, id: JobId) -> Result<()> {
    let job = job(conn, session, id)?;
    if matches!(job.state, JobState::Done | JobState::Partial | JobState::Blocked)
        && let (Some(result), Some(payload)) = (job.result(), job.result_payload())
    {
        if job.state != JobState::from(result.report.status) { set_job(conn, session, id, result.report.status.into())?; }
        conn.execute("UPDATE crew_events SET payload_json=?3 WHERE session_id=?1 AND task_id=?2 AND kind='result'",
            params![session, id, payload.to_string()])?;
    }
    Ok(())
}

/// A round ends when the Coordinator gets results.
pub fn add_job(conn: &Connection, session: &str, id: JobId, job: &NewJob) -> Result<()> {
    conn.execute("INSERT INTO crew_jobs(session_id,ord,round,role,instruction,files_json,status,facts_json) VALUES(?1,?2,
        1+(SELECT COUNT(DISTINCT json_extract(payload_json,'$.results')) FROM crew_events WHERE session_id=?1 AND kind='turn'),?3,?4,?5,?6,?7)",
        params![session, id, job.role, job.instruction, serde_json::to_string(&job.files)?, word(JobState::Queued)?,
        serde_json::to_string(&Seen::default())?])?;
    Ok(())
}

const JOB: &str = "SELECT ord,role,status,report_json,facts_json,dismissed FROM crew_jobs";

fn read_job(row: &Row) -> rusqlite::Result<Job> {
    Ok(Job { id: row.get(0)?, role: row.get(1)?, state: from_word(row.get(2)?)?,
        report: row.get::<_, Option<String>>(3)?.map(from_json).transpose()?, seen: from_json(row.get(4)?)?, dismissed: row.get(5)? })
}

pub fn find_job(conn: &Connection, session: &str, id: JobId) -> Result<Option<Job>> {
    Ok(conn.query_row(&format!("{JOB} WHERE session_id=?1 AND ord=?2"), params![session, id], read_job).optional()?)
}

pub fn job(conn: &Connection, session: &str, id: JobId) -> Result<Job> {
    find_job(conn, session, id)?.with_context(|| format!("no job {id}"))
}

pub fn jobs(conn: &Connection, session: &str) -> Result<Vec<Job>> {
    let mut query = conn.prepare_cached(&format!("{JOB} WHERE session_id=?1 ORDER BY ord"))?;
    Ok(query.query_map([session], read_job)?.collect::<rusqlite::Result<_>>()?)
}

/// The files the crew wrote outside the project's git, for those who check its work.
pub fn written_outside(conn: &Connection, session: &str) -> Result<Vec<PathBuf>> {
    let mut all = Vec::new();
    for path in jobs(conn, session)?.into_iter().flat_map(|job| job.seen.facts.outside) { if !all.contains(&path) { all.push(path); } }
    Ok(all)
}

pub fn set_job(conn: &Connection, session: &str, id: JobId, state: JobState) -> Result<()> {
    let started = (state == JobState::Runs).then(now_ms);
    let ended = (!matches!(state, JobState::Queued | JobState::Runs | JobState::Waits)).then(now_ms);
    conn.execute("UPDATE crew_jobs SET status=?3, started_at=COALESCE(started_at,?4), ended_at=?5 WHERE session_id=?1 AND ord=?2",
        params![session, id, word(state)?, started, ended])?;
    Ok(())
}

pub fn set_report(conn: &Connection, session: &str, id: JobId, report: &Report) -> Result<()> {
    conn.execute("UPDATE crew_jobs SET report_json=?3 WHERE session_id=?1 AND ord=?2", params![session, id, serde_json::to_string(report)?])?;
    Ok(())
}

pub fn set_seen(conn: &Connection, session: &str, id: JobId, seen: &Seen) -> Result<()> {
    conn.execute("UPDATE crew_jobs SET facts_json=?3 WHERE session_id=?1 AND ord=?2", params![session, id, serde_json::to_string(seen)?])?;
    Ok(())
}

/// The user has seen what is open of a job now. Gives what is known of it with that.
pub fn dismiss(conn: &Connection, session: &str, id: JobId) -> Result<Seen> {
    let mut job = job(conn, session, id)?;
    job.seen.dismissed = job.so_far().with_context(|| format!("job {id} has no open items"))?.open_items();
    set_seen(conn, session, id, &job.seen)?;
    Ok(job.seen)
}

/// What the jobs and Coordinator left open. Zero identifies the Coordinator.
pub(crate) fn coordinator_seen(conn: &Connection, session: &str) -> Result<Option<Seen>> {
    let lead: Option<String> = conn.query_row("SELECT json_extract(runtime_json,'$.coordinator') FROM crews WHERE session_id=?1",
        [session], |row| row.get(0))?;
    lead.map(|json| serde_json::from_str::<Seen>(&json).map_err(anyhow::Error::from)).transpose()
}

pub fn open_items(conn: &Connection, session: &str) -> Result<Vec<(JobId, Vec<String>)>> {
    let lead: Option<String> = conn.query_row("SELECT json_extract(runtime_json,'$.coordinator') FROM crews WHERE session_id=?1",
        [session], |row| row.get(0))?;
    let mut items = Vec::new();
    if let Some(lead) = lead {
        let open = serde_json::from_str::<Seen>(&lead)?.coordinator_items();
        if !open.is_empty() { items.push((0, open)); }
    }
    items.extend(jobs(conn, session)?.into_iter()
        .map(|job| (job.id, job.open_items())).filter(|(_, items)| !items.is_empty()));
    Ok(items)
}

// ---------- what waits for the user ----------

/// A question of frag, kept in the inbox until it has an answer.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "card", rename_all = "snake_case")]
pub enum Card {
    /// A role wants to do `what`. `lasting`: the answer can hold until the crew ends.
    /// `summary`: what the command does, in plain words. It comes later, and not always.
    Permission { what: String, request: OwnedRequest, lasting: bool, #[serde(default, skip_serializing_if = "Option::is_none")] summary: Option<String> },
    /// Three rounds of jobs are over: go on?
    Rounds,
    /// The goal is not met after its rounds or tokens: go on?
    Goal { rounds: u32, tokens: u64 },
    /// The quota of a role is used up: try again now? `agent`: the one that hit it; older cards do not name it.
    Quota { until: Option<i64>, hits: u32, #[serde(default)] agent: Option<AgentKind> },
    /// Without another agent that is turned on, or without the time of the reset, that choice is not there.
    QuotaWarning { job: JobId, agent: AgentKind, alternative: Option<AgentKind>, label: String, percent: f64, reset: Option<i64> },
}

pub fn add_card(conn: &Connection, session: &str, role: &str, turn: i64, card: &Card) -> Result<i64> {
    conn.execute("INSERT INTO crew_inbox(session_id,role,turn_id,kind,payload_json,status,created_at) VALUES(?1,?2,?3,'card',?4,'open',?5)",
        params![session, role, turn.to_string(), serde_json::to_string(card)?, now_ms()])?;
    Ok(conn.last_insert_rowid())
}

/// The open cards with their ids and roles, oldest first.
pub fn cards(conn: &Connection, session: &str) -> Result<Vec<(i64, String, Card)>> {
    let mut query = conn.prepare_cached("SELECT id,role,payload_json FROM crew_inbox WHERE session_id=?1 AND kind='card' AND status='open' ORDER BY id")?;
    Ok(query.query_map([session], |row| Ok((row.get(0)?, row.get(1)?, from_json(row.get(2)?)?)))?.collect::<rusqlite::Result<_>>()?)
}

/// Adds to an open card what its command does.
pub fn explain_card(conn: &Connection, card: i64, summary: &str) -> Result<()> {
    conn.execute("UPDATE crew_inbox SET payload_json=json_set(payload_json,'$.summary',?2) WHERE id=?1 AND kind='card' AND status='open'", params![card, summary])?;
    Ok(())
}

/// The agent is told the answer to a card now. Until it confirms that, nobody knows what came of it.
pub fn answering(conn: &Connection, card: i64) -> Result<()> {
    conn.execute("UPDATE crew_inbox SET status='answering' WHERE id=?1 AND kind='card' AND status='open'", [card])?;
    Ok(())
}

/// The cards whose answer no agent has confirmed.
pub fn unconfirmed(conn: &Connection, session: &str) -> Result<Vec<i64>> {
    let mut query = conn.prepare_cached("SELECT id FROM crew_inbox WHERE session_id=?1 AND kind='card' AND status='answering' ORDER BY id")?;
    Ok(query.query_map([session], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?)
}

/// Ends a card with the answer it got, or with none.
pub fn settle(conn: &Connection, card: i64, answer: Option<&Decision>) -> Result<()> {
    conn.execute("UPDATE crew_inbox SET status=?2, answer_json=?3, answered_by=?4, answered_at=?5 WHERE id=?1 AND kind='card' AND status IN ('open','answering')",
        params![card, if answer.is_some() { "answered" } else { "withdrawn" }, answer.map(serde_json::to_string).transpose()?,
        answer.map(|_| "user"), now_ms()])?;
    Ok(())
}

// ---------- commands of the user ----------

/// The user's answer to a card.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    UseAlternative,
    WaitForQuota,
    Deny { reason: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Once,
    /// The same command, or files in the same folder, until the crew ends.
    Crew,
}

/// What the user can tell a crew. Windows and the command line leave it in the inbox for the runner.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Command {
    Message(String),
    /// `numbers` are those of the images' marks in the text; none from the command line.
    Images { text: String, images: Vec<PathBuf>, #[serde(default)] numbers: Vec<usize> },
    Stop,
    /// CLI stop requires a decision for live tasks. The window uses StopTask for individual rows.
    StopWithTasks { stop_tasks: Option<bool> },
    /// Ends the agents and keeps the work, or goes on with it.
    Pause(bool),
    Mode(Mode),
    Decide { request: i64, decision: Decision, scope: Scope },
    /// The user has seen what a job left open.
    Dismiss(JobId),
    /// A slash command of the Coordinator's agent.
    RunCommand {
        name: String,
        args: String,
        /// Exact text the user typed (kept verbatim in the log, e.g. `/skill:stop`).
        #[serde(default)]
        typed: Option<String>,
    },
    StopTask { role: String, task: TaskId },
    /// Starts the Coordinator's agent without a message, so that it tells its commands. Not while the crew works.
    Wake,
    /// Lets the agent of a role that rests sum up its session.
    MakeRoom { role: String },
    /// The same for every role that has a session, one after another.
    MakeRoomAll,
    /// Works until this is done. None ends the goal.
    Goal(Option<String>),
    /// Sends a message or runs a command at its time.
    Later(Box<super::later::Timer>),
    /// Puts a message behind the work and all that waits.
    Next { text: String, #[serde(default)] images: Vec<PathBuf>, #[serde(default)] numbers: Vec<usize> },
    /// Changes what waits.
    Queue(Queued),
    /// Takes back the timer with this number.
    DropLater { made: i64 },
    /// Changes a role, or turns it off.
    SetRole { name: String, role: Option<RoleDef> },
    /// Goes on as Solo or as this crew, while nothing runs.
    Become { name: String, def: Box<CrewDef> },
    Finish,
}

/// What the user does with a task of the queue, by its number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Queued {
    /// It belongs to the present work after all.
    Add(i64),
    Drop(i64),
    Shift { id: i64, up: bool },
    /// The queue goes on after a stop or a failure.
    Go,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fate {
    /// No runner has taken it.
    Waits,
    Taken,
    Applied,
    Refused(String),
    /// A runner took the command but ended before recording its result.
    UnknownOutcome,
    Cancelled,
}

const LEGACY_UNKNOWN_OUTCOME: &str = "the crew runner is gone; unknown outcome";

pub fn send(conn: &Connection, session: &str, command: &Command) -> Result<i64> {
    conn.execute("INSERT INTO crew_inbox(session_id,role,turn_id,kind,payload_json,status,created_at) VALUES(?1,'user','','command',?2,'waits',?3)",
        params![session, serde_json::to_string(command)?, now_ms()])?;
    Ok(conn.last_insert_rowid())
}

/// The next command for the runner. It is taken once, whatever happens to the runner. One of a newer frag that this one
/// does not know is refused.
pub fn take(conn: &Connection, session: &str) -> Result<Option<(i64, Command)>> {
    loop {
        let row: Option<(i64, String)> = conn.query_row("UPDATE crew_inbox SET status='taken' WHERE id=(SELECT id FROM crew_inbox WHERE session_id=?1 AND kind='command'
            AND status='waits' ORDER BY id LIMIT 1) AND status='waits' RETURNING id,payload_json", [session],
            |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
        let Some((id, text)) = row else { return Ok(None) };
        match serde_json::from_str(&text) {
            Ok(command) => return Ok(Some((id, command))),
            Err(_) => finish(conn, id, &Err(anyhow::anyhow!("the process of this session is of another version of frag and does not know this command; it does once it has started again")))?,
        }
    }
}

pub fn finish(conn: &Connection, command: i64, outcome: &Result<()>) -> Result<()> {
    let (status, answer) = match outcome { Ok(()) => ("applied", None), Err(error) => ("refused", Some(json!(format!("{error:#}")).to_string())) };
    conn.execute("UPDATE crew_inbox SET status=?2, answer_json=?3, answered_at=?4 WHERE id=?1", params![command, status, answer, now_ms()])?;
    Ok(())
}

pub fn fate(conn: &Connection, command: i64) -> Result<Fate> {
    let (status, answer): (String, Option<String>) = conn.query_row("SELECT status,answer_json FROM crew_inbox WHERE id=?1", [command],
        |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(match status.as_str() {
        "waits" => Fate::Waits,
        "taken" => Fate::Taken,
        "applied" => Fate::Applied,
        "unknown_outcome" => Fate::UnknownOutcome,
        "refused" => {
            let why: String = answer.map(|text| serde_json::from_str(&text)).transpose()?.unwrap_or_default();
            if why == LEGACY_UNKNOWN_OUTCOME { Fate::UnknownOutcome } else { Fate::Refused(why) }
        }
        _ => Fate::Cancelled,
    })
}

/// Takes a command back that no runner has taken. False when one has.
pub fn cancel(conn: &Connection, command: i64) -> Result<bool> {
    Ok(conn.execute("UPDATE crew_inbox SET status='cancelled' WHERE id=?1 AND status='waits'", [command])? > 0)
}

/// Commands that an earlier runner did not finish mean nothing to a new one.
pub fn cancel_old(conn: &Connection, session: &str) -> Result<()> {
    conn.execute("UPDATE crew_inbox SET status='cancelled' WHERE session_id=?1 AND kind='command' AND status='waits'", [session])?;
    conn.execute("UPDATE crew_inbox SET status='unknown_outcome',answer_json=NULL,answered_at=?2
        WHERE session_id=?1 AND kind='command' AND status='taken'",
        params![session, now_ms()])?;
    Ok(())
}

/// When a role last called a tool of the crew.
pub fn last_call(conn: &Connection, session: &str) -> Result<i64> {
    Ok(conn.query_row("SELECT COALESCE(MAX(created_at),0) FROM crew_inbox WHERE session_id=?1 AND kind='call'", [session], |row| row.get(0))?)
}

/// The images of a message with the numbers it gives them.
pub fn numbered_images(event: &Event) -> Vec<(usize, PathBuf)> { images_of(&event.payload, &event.text) }

/// The images `info` names for a message, with the numbers its text gives them.
pub fn images_of(info: &Value, text: &str) -> Vec<(usize, PathBuf)> { super::images::numbered(text, &paths_in(info), &numbers_in(info)) }

pub fn image_numbers(event: &Event) -> Vec<usize> { numbers_in(&event.payload) }

pub fn numbers_in(info: &Value) -> Vec<usize> {
    info["numbers"].as_array().into_iter().flatten().filter_map(Value::as_u64).filter_map(|n| n.try_into().ok()).collect()
}

/// Where the images of a message lie.
pub fn images(event: &Event) -> Vec<PathBuf> { paths_in(&event.payload) }

pub fn paths_in(info: &Value) -> Vec<PathBuf> {
    info["images"].as_array().into_iter().flatten().filter_map(Value::as_str).map(|path| Path::new(path).to_owned()).collect()
}
