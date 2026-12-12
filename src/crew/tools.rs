use super::{changes::Tracker, db, model::Role};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::path::Path;

const COORDINATOR: &[&str] = &["crew_run", "crew_set_tasks", "crew_task", "crew_ask_user", "crew_answer"];
const COMMON: &[&str] = &["crew_status"];

pub fn names(role: Role) -> impl Iterator<Item = &'static str> {
    let own: &[&str] = match role {
        Role::Coordinator => COORDINATOR,
        Role::Planner => &["crew_submit_plan", "crew_ask"],
        Role::Executor => &["crew_done", "crew_ask"],
        Role::Tester => &["crew_diff", "crew_test", "crew_ask"],
        Role::Reviewer => &["crew_diff", "crew_review", "crew_ask"],
    };
    COMMON.iter().chain(own).copied()
}

fn fields(name: &str) -> &'static [(&'static str, &'static str, bool)] {
    match name {
        "crew_run" => &[("role", "string", true), ("instruction", "string", true), ("task", "integer", false)],
        "crew_set_tasks" | "crew_submit_plan" => &[("tasks", "array", true)],
        "crew_task" => &[("id", "integer", true), ("status", "string", true), ("note", "string", true)],
        "crew_ask" => &[("question", "string", true), ("options", "array", false), ("scope", "string", false)],
        "crew_ask_user" => &[("question", "string", true), ("options", "array", false), ("for", "integer", false)],
        "crew_answer" => &[("question_id", "integer", true), ("text", "string", true)],
        "crew_done" => &[("summary", "string", true), ("verification", "string", true)],
        "crew_test" => &[("result", "string", true), ("evidence", "string", true), ("failures", "array", false)],
        "crew_review" => &[("verdict", "string", true), ("findings", "array", true)],
        "crew_diff" => &[("task", "integer", true), ("path", "string", false)],
        _ => &[],
    }
}

pub fn schema(name: &str) -> Value {
    let properties: serde_json::Map<String, Value> = fields(name).iter().map(|(field, kind, _)| {
        let mut property = json!({"type":kind});
        if *field == "tasks" {
            property["items"] = json!({"type":"object","required":["title","verify_md"],"additionalProperties":false,
                "properties":{"title":{"type":"string"},"details_md":{"type":"string"},"verify_md":{"type":"string"}}});
        }
        let choices: &[&str] = match (*field, name) {
            ("role", _) => &["planner", "executor", "tester", "reviewer"],
            ("status", _) => &["pending", "skipped"],
            ("scope", _) => &["ordinary", "sensitive"],
            ("result" | "verdict", _) => &["pass", "fail"],
            _ => &[],
        };
        if !choices.is_empty() {
            property["enum"] = json!(choices);
        }
        (field.to_string(), property)
    }).collect();
    let required: Vec<_> = fields(name).iter().filter_map(|(field, _, required)| required.then_some(field)).collect();
    json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
}

pub fn definitions(role: Role) -> impl Iterator<Item = Value> {
    names(role).map(|name| json!({"name":name, "inputSchema":schema(name), "description":match name {
        "crew_run" => "Assign one role its next turn. For the Executor, queue crew_set_tasks first if there is no pending task, then end your turn after dispatch.",
        "crew_set_tasks" => "Add verified tasks to the crew plan.",
        "crew_task" => "Skip a pending task or reopen a skipped task.",
        "crew_ask_user" => "Pause for the user's answer. Forward a role's question using its inbox ID in for.",
        "crew_answer" => "Answer the current role question from known context.",
        "crew_submit_plan" => "Submit tasks with verification steps.",
        "crew_done" => "Finish the active executor task with summary and verification. The task ID is implicit.",
        "crew_test" => "Report test result and evidence.",
        "crew_review" => "Report review verdict and findings.",
        "crew_ask" => "Ask the Coordinator a question and end this turn. Mark scope, deletion, outside files and public actions sensitive.",
        "crew_diff" => "Read a crew task's recorded diff.",
        _ => "Read crew status, tasks and diff statistics.",
    }}))
}

pub fn validate(role: Role, name: &str, args: &Value) -> Result<()> {
    ensure!(names(role).any(|allowed| allowed == name), "{role} cannot use {name}");
    ensure!(args.to_string().len() <= 64 * 1024, "crew tool arguments exceed 64 KiB");
    let object = args.as_object().context("crew tool arguments must be an object")?;
    let fields = fields(name);
    ensure!(object.keys().all(|key| fields.iter().any(|(field, _, _)| field == key)),
        "unknown crew tool argument");
    for &(key, kind, required) in fields {
        let Some(value) = object.get(key) else {
            ensure!(!required, "missing {key}");
            continue;
        };
        let valid = match kind {
            "string" => value.as_str().is_some_and(|s| !s.trim().is_empty() && s.len() <= 16_000 && !s.contains('\0')),
            "integer" => value.as_i64().is_some_and(|i| i > 0),
            "array" => value.as_array().is_some_and(|values| values.len() <= 100),
            _ => false,
        };
        ensure!(valid, "invalid {key}");
    }
    if let Some(options) = args.get("options").and_then(Value::as_array) {
        ensure!(options.len() <= 10 && options.iter().all(|v| v.as_str().is_some_and(|s| !s.trim().is_empty() && s.len() <= 250)),
            "expected up to ten short text options");
    }
    if let Some(scope) = args.get("scope") {
        ensure!(matches!(scope.as_str(), Some("ordinary" | "sensitive")), "invalid question scope");
    }
    for field in ["result", "verdict"] {
        if let Some(value) = args.get(field) {
            ensure!(matches!(value.as_str(), Some("pass" | "fail")), "expected pass or fail");
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct Scope {
    pub sid: String,
    pub role: Role,
    pub role_session: String,
    pub turn: String,
    pub(super) driver_id: Option<String>,
}

impl Scope {
    // Capture the active turn on initialization so an old connection cannot submit to a new one.
    pub fn bind(db: &Connection, sid: &str, role: Role, session: Option<&str>) -> Result<Self> {
        let (role_session, turn, _) = active(db, sid, role)?;
        ensure!(session.is_none_or(|session| session == role_session), "crew role session mismatch");
        Ok(Self { sid: sid.into(), role, role_session, turn, driver_id: None })
    }

    pub fn bind_driver(db: &Connection, sid: &str, role: Role, session: &str, driver_id: &str) -> Result<Self> {
        let mut scope = Self::bind(db, sid, role, Some(session))?;
        scope.driver_id = Some(driver_id.into());
        scope.check(db)?;
        Ok(scope)
    }

    pub fn check(&self, db: &Connection) -> Result<()> { self.current_turn(db).map(|_| ()) }

    pub(super) fn current_turn(&self, db: &Connection) -> Result<String> {
        let (role_session, turn, active_driver) = active(db, &self.sid, self.role)?;
        let same_binding = match self.driver_id.as_deref() {
            Some(id) => active_driver.as_deref() == Some(id),
            None => self.turn == turn,
        };
        ensure!(self.role_session == role_session && same_binding, "crew turn or driver has ended");
        Ok(turn)
    }

    pub fn call(&self, db: &Connection, name: &str, args: &Value) -> Result<String> {
        validate(self.role, name, args)?;
        let turn = self.current_turn(db)?;
        let id = db::enqueue(db, &self.sid, self.role, &turn, name, args)?;
        match name {
            "crew_status" => {
                let crew = db::crew(db, &self.sid)?;
                let tasks = db::tasks(db, &self.sid)?;
                let tasks: Vec<_> = tasks.iter().map(|task| json!({
                    "id":task.id, "title":task.input.title, "status":task.status,
                    "tries":task.tries, "diff_stat":task.diff_stat,
                })).collect();
                db::resolve(db, &self.sid, id, "handled", &Value::Null, "engine")?;
                Ok(json!({"session":self.sid,"status":crew.status,"approvals":crew.approvals,
                    "changes":crew.changes,"tasks":tasks}).to_string())
            }
            "crew_diff" => {
                let diff = (|| {
                    let crew = db::crew(db, &self.sid)?;
                    let tracker: Tracker = serde_json::from_str(&crew.tracker)?;
                    let task = args["task"].as_i64().context("missing task")?;
                    tracker.diff(task, args.get("path").and_then(Value::as_str).map(Path::new))
                })();
                match diff {
                    Ok(text) => {
                        db::resolve(db, &self.sid, id, "handled", &Value::Null, "engine")?;
                        Ok(text)
                    }
                    Err(error) => {
                        db::resolve(db, &self.sid, id, "rejected", &json!(error.to_string()), "engine")?;
                        Err(error)
                    }
                }
            }
            "crew_ask" => Ok(format!("Question {id} queued. End your turn now and wait for an answer.")),
            _ => Ok(format!("Crew action {id} queued.")),
        }
    }
}

fn active(db: &Connection, sid: &str, role: Role) -> Result<(String, String, Option<String>)> {
    let active = db.query_row("SELECT r.role_session_id,json_extract(c.runtime_json,'$.active.key'),json_extract(c.runtime_json,'$.active.driver_id')
        FROM crew_roles r JOIN crews c USING(session_id) JOIN sessions s ON s.id=c.session_id
        WHERE r.session_id=?1 AND r.role=?2 AND r.enabled=1 AND c.status='running' AND s.status='active'
          AND json_extract(c.runtime_json,'$.active.role')=?2",
        params![sid, role.to_string()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
    match active {
        Some(scope) => Ok(scope),
        None => bail!("no active crew turn for {role}"),
    }
}
