//! Server-side checks of a shared crew snapshot (format 1) and of turn timestamps. The crew
//! object is written by frag clients; the hub validates what a supported client must be able
//! to read, after the firewall has redacted it.

use crate::model::{SessionTurn, TurnTimestamp};
use chrono::{DateTime, SecondsFormat};
use serde_json::{Map, Value};
use std::collections::BTreeSet;

/// Aggregate budget of all task diffs in one snapshot, measured on the stored text.
pub const DIFF_BUDGET: usize = 256 * 1024;

const ROLES: [&str; 5] = ["coordinator", "planner", "executor", "tester", "reviewer"];
const STATUS: [&str; 6] = ["idle", "running", "paused", "waiting", "done", "stopped"];
const CHANGES: [&str; 3] = ["snapshots", "git", "off"];
const TASK_STATUS: [&str; 7] =
    ["pending", "running", "testing", "reviewing", "accepted", "blocked", "skipped"];
const AGENTS: [&str; 4] = ["claude", "codex", "agy", "copilot"];

/// The error text for a failed check; the API turns it into a 422.
pub type CrewError = String;

pub fn has_nul(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains('\0'),
        Value::Array(values) => values.iter().any(has_nul),
        Value::Object(values) => values.iter().any(|(key, value)| key.contains('\0') || has_nul(value)),
        _ => false,
    }
}

/// Parses and canonicalizes one timestamp: an ISO string becomes UTC RFC 3339, an epoch value
/// must convert to a real instant (seconds below 1e10, milliseconds above, as clients read it).
pub fn canonical_ts(ts: &TurnTimestamp) -> Result<TurnTimestamp, CrewError> {
    match ts {
        TurnTimestamp::Epoch(value) => {
            let millis = if *value < 10_000_000_000 { value.checked_mul(1000) } else { Some(*value) };
            match millis.and_then(DateTime::from_timestamp_millis) {
                Some(_) => Ok(TurnTimestamp::Epoch(*value)),
                None => Err("turn timestamp is out of range".into()),
            }
        }
        TurnTimestamp::Iso(text) => DateTime::parse_from_rfc3339(text.trim())
            .map(|date| TurnTimestamp::Iso(date.to_utc().to_rfc3339_opts(SecondsFormat::AutoSi, true)))
            .map_err(|_| "turn timestamp must be an RFC 3339 time or epoch number".into()),
    }
}

/// Rejects NUL in turn text and canonicalizes every timestamp.
pub fn canonical_turns(turns: &[SessionTurn]) -> Result<Vec<SessionTurn>, CrewError> {
    turns.iter().map(|turn| {
        if turn.role.contains('\0') || turn.text.contains('\0') {
            return Err("text cannot contain U+0000".to_string());
        }
        let ts = turn.ts.as_ref().map(canonical_ts).transpose()?;
        Ok(SessionTurn { role: turn.role.clone(), text: turn.text.clone(), ts })
    }).collect()
}

fn object<'a>(value: &'a Value, what: &str) -> Result<&'a Map<String, Value>, CrewError> {
    value.as_object().ok_or_else(|| format!("{what} must be an object"))
}

fn text<'a>(map: &'a Map<String, Value>, key: &str, what: &str) -> Result<&'a str, CrewError> {
    map.get(key).and_then(Value::as_str).ok_or_else(|| format!("{what}.{key} must be a string"))
}

fn one_of(map: &Map<String, Value>, key: &str, what: &str, allowed: &[&str]) -> Result<(), CrewError> {
    let value = text(map, key, what)?;
    allowed.contains(&value).then_some(()).ok_or_else(|| format!("{what}.{key} has an unknown value"))
}

fn optional_text(map: &Map<String, Value>, key: &str, what: &str) -> Result<(), CrewError> {
    match map.get(key) {
        None | Some(Value::Null | Value::String(_)) => Ok(()),
        Some(_) => Err(format!("{what}.{key} must be a string or null")),
    }
}

fn optional_flag(map: &Map<String, Value>, key: &str) -> Result<bool, CrewError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(flag)) => Ok(*flag),
        Some(_) => Err(format!("crew.{key} must be a boolean")),
    }
}

/// Total bytes of the task diffs as stored (call after redaction).
pub fn diff_bytes(crew: &Value) -> usize {
    crew["tasks"].as_array().map_or(0, |tasks| {
        tasks.iter().filter_map(|task| task["diff"].as_str()).map(str::len).sum()
    })
}

/// Role label of a crew chat turn: `user`, `crew`, a role, `tool` or `tool:<role>`.
fn valid_turn_role(role: &str) -> bool {
    matches!(role, "user" | "crew" | "tool") || ROLES.contains(&role)
        || role.strip_prefix("tool:").is_some_and(|rest| ROLES.contains(&rest))
}

/// Format check of a redacted crew object and its turns. Unknown format versions get their own
/// message so an older hub client can say what to update.
pub fn validate_snapshot(crew: &Value, turns: &[SessionTurn]) -> Result<(), CrewError> {
    let crew_map = object(crew, "crew snapshot")?;
    match crew_map.get("format").and_then(Value::as_u64) {
        Some(1) => {}
        Some(other) => return Err(format!("unsupported crew snapshot format {other}: this hub reads format 1")),
        None => return Err("crew.format must be the number 1".into()),
    }
    one_of(crew_map, "status", "crew", &STATUS)?;
    one_of(crew_map, "changes", "crew", &CHANGES)?;
    optional_text(crew_map, "plan", "crew")?;
    let diffs_included = optional_flag(crew_map, "diffs_included")?;
    optional_flag(crew_map, "diffs_truncated")?;

    let roles = crew_map.get("roles").and_then(Value::as_array).ok_or("crew.roles must be an array")?;
    let mut seen = BTreeSet::new();
    for role in roles {
        let role = object(role, "crew.roles[]")?;
        one_of(role, "role", "crew.roles[]", &ROLES)?;
        if !seen.insert(text(role, "role", "crew.roles[]")?) {
            return Err("crew.roles has a duplicate role".into());
        }
        match role.get("agent") {
            None | Some(Value::Null) => {}
            Some(Value::String(agent)) if AGENTS.contains(&agent.as_str()) => {}
            Some(_) => return Err("crew.roles[].agent has an unknown value".into()),
        }
        optional_text(role, "model", "crew.roles[]")?;
        optional_text(role, "effort", "crew.roles[]")?;
    }

    let tasks = crew_map.get("tasks").and_then(Value::as_array).ok_or("crew.tasks must be an array")?;
    let mut numbers = BTreeSet::new();
    for task in tasks {
        let task = object(task, "crew.tasks[]")?;
        let number = task.get("number").and_then(Value::as_i64)
            .filter(|number| (1..=i64::from(u32::MAX)).contains(number))
            .ok_or("crew.tasks[].number must be an integer from 1 to 4294967295")?;
        if !numbers.insert(number) {
            return Err("crew.tasks has a duplicate number".into());
        }
        for key in ["title", "description", "verification"] {
            text(task, key, "crew.tasks[]")?;
        }
        one_of(task, "status", "crew.tasks[]", &TASK_STATUS)?;
        task.get("tries").and_then(Value::as_u64).filter(|tries| *tries <= u64::from(u32::MAX))
            .ok_or("crew.tasks[].tries must be a non-negative integer")?;
        for key in ["executor_summary", "tester_verdict", "reviewer_verdict", "diff"] {
            optional_text(task, key, "crew.tasks[]")?;
        }
        if task.get("diff").is_some_and(Value::is_string) && !diffs_included {
            return Err("crew.tasks[].diff requires diffs_included".into());
        }
    }
    if let Some(turn) = turns.iter().find(|turn| !valid_turn_role(&turn.role)) {
        return Err(format!("crew turn has an unknown role label ({} bytes)", turn.role.len()));
    }
    Ok(())
}
