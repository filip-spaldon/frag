use super::config::{RoleConfig, Roles};
use super::model::{Event, InboxItem, Role, Task, TaskId, TaskInput, TaskStatus};
use crate::model::now_ms;
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::path::Path;

pub struct CrewRow {
    pub cwd: String,
    pub status: String,
    pub preset: String,
    pub roles: Roles,
    pub approvals: String,
    pub changes: String,
    pub tracker: String,
    pub runtime: String,
}

pub fn crew(db: &Connection, sid: &str) -> Result<CrewRow> {
    let (cwd, status, preset, roles, approvals, changes, tracker, runtime): (_, _, _, String, _, _, _, _) = db.query_row(
        "SELECT s.cwd,c.status,c.preset,c.roles_json,c.approvals,c.changes_mode,c.tracked_json,c.runtime_json
         FROM crews c JOIN sessions s ON s.id=c.session_id WHERE c.session_id=?1 AND s.status<>'trashed'",
        [sid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)),
    ).optional()?.context("crew not found")?;
    Ok(CrewRow { cwd, status, preset, roles: serde_json::from_str(&roles)?, approvals, changes, tracker, runtime })
}

/// One line of `frag crew ls`.
#[derive(Debug, Serialize)]
pub struct CrewSummary {
    pub id: String,
    pub title: String,
    pub status: String,
    pub session_status: String,
    pub current_task: Option<String>,
    pub tasks_done: i64,
    pub tasks_total: i64,
    pub approvals: String,
    pub changes: String,
    pub last_activity_at: i64,
}

/// Crews, newest activity first. Without `all` only crews whose session is active (as `frag ls`).
pub fn list(db: &Connection, all: bool) -> Result<Vec<CrewSummary>> {
    let mut statement = db.prepare_cached("SELECT c.session_id,s.title,c.status,s.status,
            (SELECT title FROM crew_tasks t WHERE t.session_id=c.session_id
               AND t.status IN ('running','testing','reviewing') ORDER BY ord LIMIT 1),
            (SELECT COUNT(*) FROM crew_tasks t WHERE t.session_id=c.session_id AND t.status IN ('accepted','skipped')),
            (SELECT COUNT(*) FROM crew_tasks t WHERE t.session_id=c.session_id),
            c.approvals,c.changes_mode,
            MAX(c.updated_at,COALESCE((SELECT MAX(ts) FROM crew_events e WHERE e.session_id=c.session_id),0)) AS last
         FROM crews c JOIN sessions s ON s.id=c.session_id
         WHERE s.status<>'trashed' AND (?1 OR s.status='active') ORDER BY last DESC, c.session_id")?;
    let rows = statement.query_map([all], |r| Ok(CrewSummary {
        id: r.get(0)?, title: r.get(1)?, status: r.get(2)?, session_status: r.get(3)?, current_task: r.get(4)?,
        tasks_done: r.get(5)?, tasks_total: r.get(6)?, approvals: r.get(7)?, changes: r.get(8)?, last_activity_at: r.get(9)?,
    }))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn init_roles(db: &Connection, sid: &str, cwd: &Path, roles: &Roles) -> Result<()> {
    for (&role, config) in roles {
        let child = if config.is_some() {
            let child = crate::store::new_session_id();
            db.execute("INSERT INTO sessions(id,title,cwd,origin,created_at,updated_at,kind,parent_id,role,hidden)
                VALUES(?1,?2,?3,'frag',?4,?4,'role',?5,?2,'crew-role')",
                params![child, role.to_string(), cwd.to_str().context("non-UTF-8 crew folder")?, now_ms(), sid])?;
            Some(child)
        } else {
            None
        };
        db.execute("INSERT INTO crew_roles(session_id,role,agent,model,effort,enabled,role_session_id,status)
            VALUES(?1,?2,?3,?4,?5,?6,?7,'idle')", params![sid, role.to_string(),
            config.as_ref().map(|r| r.agent.as_str()), config.as_ref().map(|r| &r.model),
            config.as_ref().map(|r| &r.effort), config.is_some(), child])?;
    }
    Ok(())
}

pub fn set_role(db: &Connection, sid: &str, cwd: &Path, role: Role, spec: Option<&RoleConfig>) -> Result<()> {
    let (mut child, previous_agent): (Option<String>, Option<String>) = db.query_row(
        "SELECT role_session_id,agent FROM crew_roles WHERE session_id=?1 AND role=?2",
        params![sid, role.to_string()], |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if spec.is_some() && child.is_none() {
        let id = crate::store::new_session_id();
        db.execute("INSERT INTO sessions(id,title,cwd,origin,created_at,updated_at,kind,parent_id,role,hidden)
            VALUES(?1,?2,?3,'frag',?4,?4,'role',?5,?2,'crew-role')",
            params![id, role.to_string(), cwd.to_str().context("non-UTF-8 crew folder")?, now_ms(), sid])?;
        child = Some(id);
    }
    let agent = spec.map(|spec| spec.agent.as_str());
    db.execute("UPDATE crew_roles SET agent=?3,model=?4,effort=?5,enabled=?6,role_session_id=?7,
        native_id=CASE WHEN ?8 THEN NULL ELSE native_id END,
        status=CASE WHEN NOT ?6 THEN 'off' WHEN status='off' THEN 'idle' ELSE status END
        WHERE session_id=?1 AND role=?2",
        params![sid, role.to_string(), agent, spec.map(|spec| &spec.model), spec.map(|spec| &spec.effort),
            spec.is_some(), child, agent != previous_agent.as_deref()])?;
    Ok(())
}

pub(super) fn validate_tasks(inputs: &[TaskInput]) -> Result<()> {
    ensure!(!inputs.is_empty() && inputs.len() <= 100, "expected 1 to 100 tasks");
    ensure!(inputs.iter().all(|t| !t.title.trim().is_empty() && t.title.len() <= 250
        && !t.title.chars().any(char::is_control) && !t.verify_md.trim().is_empty()
        && t.details_md.len() <= 16_000 && t.verify_md.len() <= 4_000), "invalid task title, details, or verification");
    Ok(())
}

pub fn add_tasks(db: &Connection, sid: &str, inputs: &[TaskInput]) -> Result<()> {
    validate_tasks(inputs)?;
    let last: i64 = db.query_row("SELECT COALESCE(MAX(ord),0) FROM crew_tasks WHERE session_id=?1", [sid], |r| r.get(0))?;
    for (index, task) in inputs.iter().enumerate() {
        db.execute("INSERT INTO crew_tasks(session_id,ord,title,details_md,verify_md,status)
            VALUES(?1,?2,?3,?4,?5,'pending')", params![sid, last + index as i64 + 1, task.title, task.details_md, task.verify_md])?;
    }
    Ok(())
}

pub fn tasks(db: &Connection, sid: &str) -> Result<Vec<Task>> {
    let mut statement = db.prepare("SELECT id,ord,title,details_md,verify_md,status,tries,before_ref,
        after_ref,diff_stat,test_json,review_json FROM crew_tasks WHERE session_id=?1 ORDER BY ord")?;
    let mut rows = statement.query([sid])?;
    let mut tasks = Vec::new();
    while let Some(row) = rows.next()? {
        tasks.push(Task {
            id: row.get(0)?, ord: row.get(1)?, input: TaskInput { title: row.get(2)?, details_md: row.get(3)?, verify_md: row.get(4)? },
            status: row.get::<_, String>(5)?.parse()?, tries: row.get(6)?,
            before_ref: row.get(7)?, after_ref: row.get(8)?, diff_stat: row.get(9)?,
            test: decode(row.get(10)?)?, review: decode(row.get(11)?)?,
        });
    }
    Ok(tasks)
}

pub fn status(db: &Connection, sid: &str, id: TaskId, status: TaskStatus) -> Result<()> {
    ensure!(db.execute("UPDATE crew_tasks SET status=?3 WHERE session_id=?1 AND id=?2",
        params![sid, id, status.to_string()])? == 1, "task does not belong to this crew");
    Ok(())
}

pub struct EventInput<'a> {
    pub kind: &'a str,
    pub role: Option<Role>,
    pub task: Option<TaskId>,
    pub parent: Option<i64>,
    pub text: &'a str,
    pub payload: Value,
}

pub fn event(db: &Connection, sid: &str, input: EventInput<'_>) -> Result<i64> {
    db.execute("INSERT INTO crew_events(session_id,ts,kind,role,task_id,parent_id,text,payload_json)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?8)", params![sid, now_ms(), input.kind, input.role.map(|r| r.to_string()),
        input.task, input.parent, input.text, input.payload.to_string()])?;
    Ok(db.last_insert_rowid())
}

pub struct PauseEvent {
    pub id: i64,
    pub role: Option<Role>,
    pub reason: String,
}

pub fn current_pause(db: &Connection, sid: &str) -> Result<Option<PauseEvent>> {
    let row: Option<(i64, Option<String>, String)> = db.query_row(
        "SELECT id,role,CASE WHEN kind='paused' AND json_extract(payload_json,'$.cause')='budget'
            THEN 'Paused. Resume to continue.' ELSE text END
         FROM crew_events WHERE session_id=?1 AND kind IN ('paused','driver_exit')
         AND id > COALESCE((SELECT MAX(id) FROM crew_events WHERE session_id=?1 AND kind='resumed'),0)
         ORDER BY id DESC LIMIT 1",
        [sid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
    Ok(row.map(|(id, role, reason)| PauseEvent { id, role: role.and_then(|role| role.parse().ok()), reason }))
}

/// A role's finished report (`crew_done`, `crew_test`, `crew_review`, `crew_submit_plan`), whole.
pub struct Report {
    /// Its `handoff` event.
    pub event: i64,
    pub role: Role,
    pub task: Option<TaskId>,
    pub kind: String,
    pub body: Value,
}

/// The accepted reports of a crew, oldest first.
pub fn reports(db: &Connection, sid: &str) -> Result<Vec<Report>> {
    let mut statement = db.prepare_cached("SELECT e.id,e.role,e.task_id,e.text,i.payload_json
        FROM crew_events e JOIN crew_inbox i ON i.id=json_extract(e.payload_json,'$') AND i.session_id=e.session_id
        WHERE e.session_id=?1 AND e.kind='handoff' AND i.status='handled'
          AND e.text IN ('crew_done','crew_test','crew_review','crew_submit_plan') ORDER BY e.id")?;
    let mut rows = statement.query([sid])?;
    let mut reports = Vec::new();
    while let Some(row) = rows.next()? {
        reports.push(Report { event: row.get(0)?, role: row.get::<_, String>(1)?.parse()?, task: row.get(2)?,
            kind: row.get(3)?, body: serde_json::from_str(&row.get::<_, String>(4)?)? });
    }
    Ok(reports)
}

/// User text from a message event. Older continuations recorded their synthetic seed as a goal.
pub(super) fn user_words<'a>(event: &'a Event, context: &str) -> Option<&'a str> {
    if event.kind != "user" || !context.is_empty() && event.text.starts_with("Continue the earlier session ")
        && event.text.ends_with(context) { return None; }
    Some(event.text.strip_prefix("/steer ").filter(|_| event.payload.get("live").is_some()).unwrap_or(&event.text))
}

pub(super) fn has_turn_calls(db: &Connection, sid: &str, key: &str) -> Result<bool> {
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM crew_inbox WHERE session_id=?1 AND turn_id=?2)",
        params![sid, key], |row| row.get(0))?)
}

pub fn events(db: &Connection, sid: &str) -> Result<Vec<Event>> {
    events_after(db, sid, 0)
}

/// Scheduling writes the marker and its turn consecutively in the same transaction, including
/// in older runtimes. Later events can refer to the turn by ID or the transcript by key.
pub fn memory_turns(db: &Connection, sid: &str) -> Result<Vec<(i64, String)>> {
    let mut statement = db.prepare_cached("SELECT turn.id,json_extract(turn.payload_json,'$.turn_key')
        FROM crew_events marker JOIN crew_events turn ON turn.id=(
            SELECT id FROM crew_events WHERE session_id=?1 AND id>marker.id ORDER BY id LIMIT 1
        ) WHERE marker.session_id=?1 AND marker.kind='memory_pass' AND turn.kind='turn'")?;
    Ok(statement.query_map([sid], |row| Ok((row.get(0)?, row.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
}

pub fn events_after(db: &Connection, sid: &str, after: i64) -> Result<Vec<Event>> {
    let mut statement = db.prepare_cached("SELECT id,ts,kind,role,task_id,parent_id,text,payload_json
        FROM crew_events WHERE session_id=?1 AND id>?2 ORDER BY id")?;
    let mut rows = statement.query(params![sid, after])?;
    let mut events = Vec::new();
    while let Some(row) = rows.next()? {
        events.push(Event {
            id: row.get(0)?, ts: row.get(1)?, kind: row.get(2)?,
            role: row.get::<_, Option<String>>(3)?.map(|s| s.parse()).transpose()?,
            task_id: row.get(4)?, parent_id: row.get(5)?, text: row.get(6)?,
            payload: serde_json::from_str(&row.get::<_, String>(7)?)?,
        });
    }
    Ok(events)
}

/// Commands another process left for the running engine (`frag crew pause`, `message`, ...).
pub fn user_commands(db: &Connection, sid: &str) -> Result<Vec<InboxItem>> {
    let mut statement = db.prepare("SELECT id,kind,payload_json FROM crew_inbox WHERE session_id=?1
        AND turn_id='user' AND kind='user_cmd' AND status='pending' ORDER BY id")?;
    let mut rows = statement.query([sid])?;
    let mut items = Vec::new();
    while let Some(row) = rows.next()? {
        items.push(InboxItem { id: row.get(0)?, kind: row.get(1)?, payload: serde_json::from_str(&row.get::<_, String>(2)?)? });
    }
    Ok(items)
}

/// Stop and pause can interrupt a driver while its closed turn drains.
pub fn has_drain_interrupt(db: &Connection, sid: &str) -> Result<bool> {
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM crew_inbox WHERE session_id=?1
        AND turn_id='user' AND kind='user_cmd' AND status='pending'
        AND json_extract(payload_json, '$.cmd') IN ('stop','pause'))", [sid], |r| r.get(0))?)
}

/// Status and answer of one inbox item, for a sender waiting to see what the engine did with it.
pub fn inbox_result(db: &Connection, sid: &str, id: i64) -> Result<(String, Option<String>)> {
    Ok(db.query_row("SELECT status,answer_json FROM crew_inbox WHERE session_id=?1 AND id=?2",
        params![sid, id], |r| Ok((r.get(0)?, r.get(1)?)))?)
}

/// Claims a user command before it is applied, so a crash between apply and resolve cannot
/// apply it twice. False when somebody cancelled it first.
pub fn take_user(db: &Connection, sid: &str, id: i64) -> Result<bool> {
    Ok(db.execute("UPDATE crew_inbox SET status='taken' WHERE session_id=?1 AND id=?2 AND status='pending'", params![sid, id])? == 1)
}

/// Records the outcome of a command taken with `take_user`.
pub fn finish_user(db: &Connection, sid: &str, id: i64, status: &str, answer: &Value) -> Result<()> {
    db.execute("UPDATE crew_inbox SET status=?3, answer_json=?4, answered_by='user', answered_at=?5
        WHERE session_id=?1 AND id=?2 AND status='taken'", params![sid, id, status, answer.to_string(), now_ms()])?;
    Ok(())
}

/// Cancels a user command nobody took; false when the engine already took or finished it.
pub fn cancel_pending_user(db: &Connection, sid: &str, id: i64, reason: &str) -> Result<bool> {
    Ok(db.execute("UPDATE crew_inbox SET status='cancelled', answer_json=?3, answered_by='user', answered_at=?4
        WHERE session_id=?1 AND id=?2 AND status='pending'", params![sid, id, json!(reason).to_string(), now_ms()])? == 1)
}

/// Cancels every user command still pending (or taken by an engine that died) for a crew.
pub fn cancel_stale_user(db: &Connection, sid: &str, reason: &str) -> Result<usize> {
    Ok(db.execute("UPDATE crew_inbox SET status='cancelled', answer_json=?2, answered_by='engine', answered_at=?3
        WHERE session_id=?1 AND turn_id='user' AND kind='user_cmd' AND status IN ('pending','taken')",
        params![sid, json!(reason).to_string(), now_ms()])?)
}

pub fn enqueue(db: &Connection, sid: &str, role: Role, turn: &str, kind: &str, args: &Value) -> Result<i64> {
    db.execute("INSERT INTO crew_inbox(session_id,role,turn_id,kind,payload_json,status,created_at)
        VALUES(?1,?2,?3,?4,?5,'pending',?6)", params![sid, role.to_string(), turn, kind, args.to_string(), now_ms()])?;
    Ok(db.last_insert_rowid())
}

pub fn has_pending_edit(db: &Connection, sid: &str, turn: &str) -> Result<bool> {
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM crew_inbox WHERE session_id=?1 AND turn_id=?2
        AND kind=?3 AND status='pending')", params![sid, turn, super::hook::BEFORE_EDIT], |r| r.get(0))?)
}

pub fn inbox(db: &Connection, sid: &str, turn: &str) -> Result<Vec<InboxItem>> {
    let mut statement = db.prepare("SELECT id,kind,payload_json FROM crew_inbox WHERE session_id=?1
        AND turn_id=?2 AND status='pending' ORDER BY id")?;
    let mut rows = statement.query(params![sid, turn])?;
    let mut items = Vec::new();
    while let Some(row) = rows.next()? {
        items.push(InboxItem { id: row.get(0)?, kind: row.get(1)?, payload: serde_json::from_str(&row.get::<_, String>(2)?)? });
    }
    Ok(items)
}

pub fn resolve(db: &Connection, sid: &str, id: i64, status: &str, answer: &Value, by: &str) -> Result<()> {
    ensure!(db.execute("UPDATE crew_inbox SET status=?3, answer_json=?4, answered_by=?5, answered_at=?6
        WHERE session_id=?1 AND id=?2 AND status IN ('pending','waiting')",
        params![sid, id, status, answer.to_string(), by, now_ms()])? == 1, "inbox item is no longer pending");
    Ok(())
}

pub fn encode(value: &impl Serialize) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}

fn decode<T: DeserializeOwned>(value: Option<String>) -> Result<Option<T>> {
    Ok(value.map(|s| serde_json::from_str(&s)).transpose()?)
}
