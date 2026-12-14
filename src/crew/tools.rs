use super::{changes::{DiffStat, Tracker}, db, model::{Role, TaskStatus}, snapshot::{DIFF_LIMIT, clip_diff}};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::path::Path;

const COORDINATOR: &[&str] = &["crew_run", "crew_set_tasks", "crew_task", "crew_ask_user", "crew_answer"];
const LEVELS: [&str; 3] = ["simple", "normal", "hard"];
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
        "crew_run" => &[("role", "string", true), ("instruction", "string", true), ("task", "integer", false),
            ("level", "string", false), ("test", "boolean", false), ("review", "boolean", false), ("requested", "boolean", false)],
        "crew_set_tasks" | "crew_submit_plan" => &[("tasks", "array", true)],
        "crew_task" => &[("id", "integer", true), ("status", "string", true), ("note", "string", true)],
        "crew_ask" => &[("question", "string", true), ("options", "array", false), ("scope", "string", false),
            ("harder", "boolean", false)],
        "crew_ask_user" => &[("question", "string", true), ("options", "array", false), ("for", "integer", false), ("reason", "string", false)],
        "crew_answer" => &[("question_id", "integer", true), ("text", "string", true),
            ("source", "string", false), ("reason", "string", false)],
        "crew_done" => &[("summary", "string", true), ("verification", "string", true)],
        "crew_test" => &[("result", "string", true), ("evidence", "string", true), ("failures", "array", false)],
        "crew_review" => &[("verdict", "string", true), ("findings", "array", true), ("notes", "string", false)],
        "crew_status" => &[("task", "integer", false)],
        "crew_diff" => &[("task", "integer", false), ("path", "string", false)],
        _ => &[],
    }
}

pub fn schema(name: &str) -> Value {
    let properties: serde_json::Map<String, Value> = fields(name).iter().map(|(field, kind, _)| {
        let mut property = json!({"type":kind});
        if *field == "tasks" {
            property["items"] = json!({"type":"object","required":["title","verify_md"],"additionalProperties":false,
                "properties":{"title":{"type":"string"},"details_md":{"type":"string"},"verify_md":{"type":"string"},
                    "level":{"type":"string","enum":LEVELS},"test":{"type":"boolean"},"review":{"type":"boolean"}}});
        }
        let choices: &[&str] = match (*field, name) {
            ("role", _) => &["planner", "executor", "tester", "reviewer"],
            ("status", _) => &["pending", "skipped"],
            ("scope", _) => &["ordinary", "sensitive"],
            ("level", _) => &LEVELS,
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
        "crew_run" => "Assign one role its next turn. For the Executor it runs the next task, or creates one from the instruction when none is runnable. level: simple is one clear step, normal (default) is clear work in a few files, hard has several parts, an unclear approach or risk. Only for explicit user requests, set test or review on Executor work, or requested for a standalone Tester or Reviewer. End your turn after dispatch.",
        "crew_set_tasks" => "Add tasks to the crew plan, each with a verification step and a level.",
        "crew_task" => "Skip a pending task or reopen a skipped task.",
        "crew_ask_user" => "Pause for the user's answer. Forward a role's question using its inbox ID in for and say why in reason.",
        "crew_answer" => "Answer the current role question from known context. Give the reason if useful and set source to memory if the answer came from memory.",
        "crew_submit_plan" => "Submit tasks, each with a verification step and a level.",
        "crew_done" => "Finish the active Executor task. Send exactly two strings: summary and verification. The task ID is implicit.",
        "crew_test" => "Report test result and evidence.",
        "crew_review" => "Report the verdict and all findings together. Put minor nits in notes.",
        "crew_ask" => "Ask the Coordinator a question and end this turn. Mark scope, deletion, outside files and public actions sensitive. The Executor sets harder to true when the task is harder than its level: it runs again one level up.",
        "crew_diff" => "Read one Plan task's diff, or omit task for the combined goal review diff or all accepted changes.",
        _ => "Read crew status, tasks and diff statistics. With a task number: its details, full reports and findings, and the user's messages.",
    }}))
}

pub fn validate(role: Role, name: &str, args: &Value) -> Result<()> {
    ensure!(names(role).any(|allowed| allowed == name), "{role} cannot use {name}");
    ensure!(args.to_string().len() <= 64 * 1024, "crew tool arguments exceed 64 KiB");
    let object = args.as_object().context("crew tool arguments must be an object")?;
    let fields = fields(name);
    if let Some(key) = object.keys().find(|key| !fields.iter().any(|(field, _, _)| field == *key)) {
        let allowed = fields.iter().map(|(field, _, _)| *field).collect::<Vec<_>>().join(", ");
        bail!("unknown crew tool argument {key:?} for {name}; allowed fields: {allowed}");
    }
    for &(key, kind, required) in fields {
        let Some(value) = object.get(key) else {
            ensure!(!required, "missing {key}");
            continue;
        };
        let valid = match kind {
            "string" => value.as_str().is_some_and(|s| !s.trim().is_empty() && s.len() <= 16_000 && !s.contains('\0')),
            "integer" => value.as_i64().is_some_and(|i| i > 0),
            "boolean" => value.is_boolean(),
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
    if let Some(level) = args.get("level") {
        ensure!(level.as_str().is_some_and(|level| LEVELS.contains(&level)), "expected level simple, normal or hard");
    }
    for task in args["tasks"].as_array().into_iter().flatten() {
        for field in ["test", "review"] {
            ensure!(task.get(field).is_none_or(Value::is_boolean), "invalid task {field}");
        }
        if let Some(level) = task.get("level") {
            ensure!(level.as_str().is_some_and(|level| LEVELS.contains(&level)), "expected task level simple, normal or hard");
        }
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
    binding: Binding,
}

#[derive(Clone, Debug)]
enum Binding {
    FixtureTurn(String),
    Driver(String),
}

impl Scope {
    // Fixture connections are pinned to one turn. Real crews require a driver ID.
    pub fn bind(db: &Connection, sid: &str, role: Role, session: Option<&str>) -> Result<Self> {
        let fixture: Option<String> = db.query_row(
            "SELECT json_extract(runtime_json,'$.fixture') FROM crews WHERE session_id=?1", [sid], |r| r.get(0))?;
        ensure!(fixture.is_some(), "FRAG_CREW_DRIVER is required for a real crew");
        let (role_session, turn, driver, _) = active(db, sid, role)?;
        ensure!(driver.is_none(), "FRAG_CREW_DRIVER is required for this turn");
        ensure!(session.is_none_or(|session| session == role_session), "crew role session mismatch");
        Ok(Self { sid: sid.into(), role, role_session, binding: Binding::FixtureTurn(turn) })
    }

    pub fn bind_driver(db: &Connection, sid: &str, role: Role, session: &str, driver_id: &str) -> Result<Self> {
        ensure!(!driver_id.is_empty(), "missing crew driver ID");
        let role_session: String = db.query_row("SELECT r.role_session_id
            FROM crew_roles r JOIN sessions s ON s.id=r.session_id
            WHERE r.session_id=?1 AND r.role=?2 AND r.enabled=1 AND s.status='active' AND s.workspace='personal'",
            params![sid, role.to_string()], |r| r.get(0)).optional()?.context("no enabled crew role")?;
        ensure!(session == role_session, "crew role session mismatch");
        // MCP discovery can happen between turns. Every tool call checks the active driver.
        Ok(Self { sid: sid.into(), role, role_session, binding: Binding::Driver(driver_id.into()) })
    }

    pub fn check(&self, db: &Connection, paths: &crate::config::Paths) -> Result<()> {
        let (_, memory_pass) = self.bound_turn(db)?;
        ensure!(!memory_pass || crate::launch::is_memory_pass_live(paths, &self.sid), "memory pass owner has ended");
        Ok(())
    }

    pub(super) fn current_turn(&self, db: &Connection) -> Result<String> {
        self.bound_turn(db).map(|(key, _)| key)
    }

    pub fn memory_pass(&self, db: &Connection, paths: &crate::config::Paths) -> bool {
        self.role == Role::Coordinator && self.bound_turn(db).is_ok_and(|(_, memory_pass)| memory_pass)
            && crate::launch::is_memory_pass_live(paths, &self.sid)
    }

    fn bound_turn(&self, db: &Connection) -> Result<(String, bool)> {
        let (role_session, turn, active_driver, memory_pass) = active(db, &self.sid, self.role)?;
        let same_binding = match (&self.binding, active_driver.as_deref()) {
            (Binding::Driver(id), Some(active)) => id == active,
            (Binding::FixtureTurn(key), None) => *key == turn,
            _ => false,
        };
        ensure!(self.role_session == role_session && same_binding, "crew turn or driver has ended");
        Ok((turn, memory_pass))
    }

    pub fn call(&self, db: &Connection, name: &str, args: &Value) -> Result<String> {
        let (turn, memory_pass) = self.bound_turn(db)?;
        ensure!(!memory_pass, "crew tools are unavailable during the memory pass");
        call_active(db, &self.sid, self.role, &turn, name, args)
    }
}

pub(super) fn call_active(db: &Connection, sid: &str, role: Role, turn: &str, name: &str, args: &Value) -> Result<String> {
    validate(role, name, args)?;
    let id = db::enqueue(db, sid, role, turn, name, args)?;
    match name {
        "crew_status" => {
            let crew = db::crew(db, sid)?;
            let tasks = db::tasks(db, sid)?;
            let runtime: Value = serde_json::from_str(&crew.runtime)?;
            let level = |task: i64| runtime["levels"][task.to_string()].as_str().unwrap_or("normal");
            let context = runtime["context"].as_str().unwrap_or_default();
            let events = db::events(db, sid)?;
            let user: Vec<_> = events.iter().filter_map(|event| db::user_words(event, context)).collect();
            let decisions: Vec<_> = events.iter().filter(|event| matches!(event.kind.as_str(),
                "answer" | "question" | "ask_user" | "assumption_requested" | "handback"))
                .map(|event| json!({"kind":event.kind,"text":event.text,"details":event.payload})).collect();
            if let Some(number) = args["task"].as_i64() {
                let Some(task) = tasks.iter().find(|task| task.ord == number)
                    .or_else(|| tasks.iter().find(|task| task.id == number)) else {
                    let error = "task does not belong to this crew";
                    db::resolve(db, sid, id, "rejected", &json!(error), "engine")?;
                    bail!(error);
                };
                let reports: Vec<_> = db::reports(db, sid)?.into_iter().filter(|report| report.task == Some(task.id)
                    || report.task.is_none() && report.kind == "crew_submit_plan")
                    .map(|report| json!({"role":report.role,"tool":report.kind,"report":report.body})).collect();
                let instructions: Vec<_> = events.iter().filter(|event| event.kind == "task_dispatched" && event.payload["task"] == task.id)
                    .filter_map(|event| event.payload["instruction"].as_str()).collect();
                db::resolve(db, sid, id, "handled", &Value::Null, "engine")?;
                return Ok(json!({"session":sid,"task":task,"level":level(task.id),"reports":reports,
                    "instructions":instructions,"user_messages":user,"decisions":decisions}).to_string());
            }
            let tasks: Vec<_> = tasks.iter().map(|task| json!({
                "id":task.id, "number":task.ord, "title":task.input.title, "status":task.status,
                "tries":task.tries, "diff_stat":task.diff_stat, "level":level(task.id),
            })).collect();
            let plans: Vec<_> = db::reports(db, sid)?.into_iter().filter(|report| report.kind == "crew_submit_plan")
                .map(|report| report.body).collect();
            db::resolve(db, sid, id, "handled", &Value::Null, "engine")?;
            Ok(json!({"session":sid,"status":crew.status,"approvals":crew.approvals,
                "changes":crew.changes,"tasks":tasks,"user_messages":user,"decisions":decisions,"plans":plans}).to_string())
        }
        "crew_diff" => {
            let diff = (|| {
                let crew = db::crew(db, sid)?;
                let tracker: Tracker = serde_json::from_str(&crew.tracker)?;
                let tasks = db::tasks(db, sid)?;
                let path = args["path"].as_str().map(Path::new);
                if let Some(number) = args["task"].as_i64() {
                    let task = tasks.iter().find(|t| t.ord == number)
                        .or_else(|| tasks.iter().find(|t| t.id == number))
                        .context("task does not belong to this crew")?;
                    return tracker.diff(task.id, path);
                }
                let runtime: Value = serde_json::from_str(&crew.runtime)?;
                let covered = runtime["goal_review"]["tasks"].as_array();
                let mut candidates = Vec::new();
                for task in &tasks {
                    if task.status != TaskStatus::Accepted || covered.is_some_and(|ids| !ids.iter().any(|id| id == task.id)) {
                        continue;
                    }
                    let Some(stat) = task.diff_stat.as_deref() else { continue };
                    if serde_json::from_str::<DiffStat>(stat)?.files.is_empty() { continue; }
                    candidates.push(task);
                }
                let mut combined = String::new();
                for (index, task) in candidates.iter().enumerate() {
                    let diff = tracker.diff(task.id, path)?;
                    if diff.is_empty() { continue; }
                    let header = format!("=== Task {}: {} ===\n", task.ord, task.input.title);
                    let fits = combined.len() + header.len() + diff.len() + usize::from(!diff.ends_with('\n')) <= DIFF_LIMIT;
                    if fits {
                        combined.push_str(&header);
                        combined.push_str(&diff);
                        if !combined.ends_with('\n') { combined.push('\n'); }
                    } else {
                        let missing: Vec<_> = candidates[index..].iter().map(|t| t.ord.to_string()).collect();
                        let label = if missing.len() == 1 { "task" } else { "tasks" };
                        let note = format!("\n[Diff truncated. Call crew_diff with {label} {} for the full diff.]", missing.join(", "));
                        let budget = DIFF_LIMIT.saturating_sub(note.len());
                        if combined.len() + header.len() < budget {
                            combined.push_str(&header);
                            let remaining = budget.saturating_sub(combined.len());
                            combined.push_str(clip_diff(&diff, remaining));
                        } else {
                            combined.truncate(clip_diff(&combined, budget).len());
                        }
                        combined.push_str(&note);
                        break;
                    }
                }
                Ok(combined)
            })();
            match diff {
                Ok(text) => {
                    db::resolve(db, sid, id, "handled", &Value::Null, "engine")?;
                    Ok(text)
                }
                Err(error) => {
                    db::resolve(db, sid, id, "rejected", &json!(error.to_string()), "engine")?;
                    Err(error)
                }
            }
        }
        "crew_ask" => Ok(format!("Question {id} queued. End your turn now and wait for an answer.")),
        // Action ids are not task ids: a model that reads one as a task id picks the wrong task.
        "crew_set_tasks" => Ok("Tasks queued; the crew numbers them when your turn ends. \
            crew_run without `task` runs the next pending task.".into()),
        "crew_submit_plan" => Ok("Plan queued. The crew applies it when your turn ends.".into()),
        _ => Ok("Action queued. The crew applies it when your turn ends.".into()),
    }
}

fn active(db: &Connection, sid: &str, role: Role) -> Result<(String, String, Option<String>, bool)> {
    let active = db.query_row("SELECT r.role_session_id,json_extract(c.runtime_json,'$.active.key'),json_extract(c.runtime_json,'$.active.driver_id'),
        c.status='done'
        FROM crew_roles r JOIN crews c USING(session_id) JOIN sessions s ON s.id=c.session_id
        WHERE r.session_id=?1 AND r.role=?2 AND r.enabled=1 AND s.status='active' AND s.workspace='personal'
          AND (c.status='running' OR (c.status='done' AND r.role='coordinator' AND json_extract(c.runtime_json,'$.active.memory_pass')=1))
          AND json_extract(c.runtime_json,'$.active.role')=?2",
        params![sid, role.to_string()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).optional()?;
    match active {
        Some(scope) => Ok(scope),
        None => bail!("no active crew turn for {role}"),
    }
}
