use super::{
    changes::Tracker,
    config::{RoleConfig, Roles},
    db::{self, EventInput},
    model::{Changes, Event, Role, Status, TaskId, TaskStatus},
};
use crate::model::{AgentKind, now_ms};
use crate::store::{Store, new_session_id};
use crate::workspace::{RemoteSessionRecord, RemoteSessionTurn, TurnTimestamp};
use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub(crate) const DIFF_LIMIT: usize = 256 * 1024;
pub(crate) const DIFF_EVENT: &str = "snapshot_diff";

pub(crate) fn clip_diff(diff: &str, limit: usize) -> &str {
    if diff.len() <= limit { return diff; }
    // Prefer a whole line. A long first line is cut at a character boundary.
    let end = diff.as_bytes()[..limit].iter().rposition(|b| *b == b'\n')
        .map_or_else(|| diff.floor_char_boundary(limit), |index| index + 1);
    &diff[..end]
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Snapshot {
    pub format: u32,
    pub status: Status,
    pub changes: Changes,
    pub roles: Vec<SnapshotRole>,
    pub tasks: Vec<SnapshotTask>,
    pub plan: Option<String>,
    #[serde(default)]
    pub diffs_included: bool,
    #[serde(default)]
    pub diffs_truncated: bool,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct SnapshotRole {
    pub role: Role,
    pub agent: Option<AgentKind>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct SnapshotTask {
    pub number: i64,
    pub title: String,
    pub description: String,
    pub verification: String,
    pub status: TaskStatus,
    pub tries: u32,
    pub executor_summary: Option<String>,
    pub tester_verdict: Option<String>,
    pub reviewer_verdict: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
}

impl Snapshot {
    pub fn from_json(value: &Value) -> Result<Self> {
        let format = &value["format"];
        ensure!(format.as_u64() == Some(1),
            "unsupported crew snapshot format {format}: this frag reads format 1; update frag to read it");
        let mut snapshot: Self = serde_json::from_value(value.clone()).context("invalid crew snapshot (format 1)")?;
        ensure!(snapshot.roles.iter().map(|r| r.role).collect::<BTreeSet<_>>().len() == snapshot.roles.len(),
            "duplicate crew snapshot role");
        ensure!(snapshot.tasks.iter().all(|t| (1..=i64::from(u32::MAX)).contains(&t.number))
            && snapshot.tasks.iter().map(|t| t.number).collect::<BTreeSet<_>>().len() == snapshot.tasks.len(),
            "invalid crew snapshot task numbers");
        snapshot.cap_diffs();
        Ok(snapshot)
    }

    pub fn cap_diffs(&mut self) {
        let mut remaining = DIFF_LIMIT;
        for task in &mut self.tasks {
            let Some(diff) = task.diff.as_mut() else { continue };
            if diff.len() > remaining {
                diff.truncate(clip_diff(diff, remaining).len());
                self.diffs_truncated = true;
            }
            remaining -= diff.len();
            if diff.is_empty() {
                task.diff = None;
            }
        }
    }
}

pub(crate) fn build(store: &Store, sid: &str, include_tools: bool, include_diffs: bool)
    -> Result<(Snapshot, Vec<RemoteSessionTurn>, Vec<String>)>
{
    let db = &store.conn;
    // Keep chat, plan and task metadata on the same SQLite read snapshot during an active crew.
    let tx = db.unchecked_transaction()?;
    let row = db::crew(&tx, sid)?;
    let tracker: Tracker = serde_json::from_str(&row.tracker)?;
    let roles = row.roles.into_iter().map(|(role, spec)| SnapshotRole {
        role,
        agent: spec.as_ref().map(|r| r.agent),
        model: spec.as_ref().map(|r| r.model.clone()),
        effort: spec.map(|r| r.effort),
    }).collect();
    let events = db::events(&tx, sid)?;
    let mut summaries = BTreeMap::new();
    let mut query = tx.prepare(
        "SELECT e.task_id, json_extract(i.payload_json, '$.summary') FROM crew_events e
         JOIN crew_inbox i ON i.id=e.payload_json AND i.session_id=e.session_id
         WHERE e.session_id=?1 AND e.kind='handoff' AND e.task_id IS NOT NULL
           AND i.kind='crew_done' AND i.status='handled' ORDER BY e.id")?;
    for result in query.query_map([sid], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)))? {
        let (task, summary) = result?;
        summaries.insert(task, summary);
    }

    let mut tasks = Vec::new();
    for task in db::tasks(&tx, sid)? {
        let tracker = tracker.task_tracker(task.id);
        let diff = if include_diffs && tracker.mode != Changes::Off
            && tracker.tasks.get(&task.id).is_some_and(|change| change.after.is_some())
        {
            task_diff(tracker, task.id)?
        } else {
            None
        };
        tasks.push(SnapshotTask {
            number: task.ord,
            title: task.input.title,
            description: task.input.details_md,
            verification: task.input.verify_md,
            status: task.status,
            tries: task.tries,
            executor_summary: summaries.remove(&task.id).flatten(),
            tester_verdict: task.test.as_ref().map(|v| verdict(v, &["result", "evidence", "failures"])),
            reviewer_verdict: task.review.as_ref().map(|v| verdict(v, &["verdict", "findings"])),
            diff,
        });
    }
    let plan = events.iter().rev().find(|e| e.kind == "plan").map(|e| {
        let first = e.payload["first"].as_i64().unwrap_or(1);
        let last = e.payload["last"].as_i64().unwrap_or(i64::MAX);
        tasks.iter().filter(|task| (first..=last).contains(&task.number)).map(|task| {
            format!("{}. {}\n{}\nVerify · {}", task.number, task.title, task.description, task.verification)
        }).collect::<Vec<_>>().join("\n\n")
    });
    let private_turns = db::memory_turns(&tx, sid)?.into_iter().map(|(id, _)| id).collect();
    let turns = chat_turns(&events, include_tools, private_turns);
    let roots = tracker.roots.iter().map(|root| root.as_path()).chain(std::iter::once(tracker.cwd.as_path()))
        .chain(std::iter::once(Path::new(&row.cwd)))
        .filter(|root| root.is_absolute() && root.parent().is_some())
        .map(|root| root.to_string_lossy().into_owned()).collect::<Vec<_>>();

    // The Gate 1 scan sees complete strings before the wire diff cap is applied.
    let snapshot = Snapshot { format: 1, status: row.status.parse()?, changes: row.changes.parse()?,
        roles, tasks, plan, diffs_included: include_diffs, diffs_truncated: false };
    Ok((snapshot, turns, roots))
}

/// Renders a structured verdict as text. Object keys stay with their values (`key: "value"`), so
/// the Gate 1 scan sees credential context such as `password: "…"`.
fn verdict(value: &Value, fields: &[&str]) -> String {
    fn append(value: &Value, key: Option<&str>, lines: &mut Vec<String>) {
        match value {
            Value::Null => {}
            Value::Array(values) => {
                if let Some(key) = key { lines.push(format!("{key}:")); }
                values.iter().for_each(|value| append(value, None, lines));
            }
            Value::Object(values) => {
                if let Some(key) = key { lines.push(format!("{key}:")); }
                values.iter().for_each(|(key, value)| append(value, Some(key), lines));
            }
            Value::String(text) if key.is_none() => lines.push(text.clone()),
            scalar => if let Some(key) = key { lines.push(format!("{key}: {scalar}")); },
        }
    }
    let mut lines = Vec::new();
    for field in fields {
        append(&value[field], None, &mut lines);
    }
    lines.join("\n")
}

const CONTINUE_PREFIX: &str = "Continue the earlier session ";
const CONTINUE_MARKER: &str = "\") as a crew. It has no native resume";
const TOOL_TURN_LIMIT: usize = 2 * 1024;
const TOOL_TEXT_LIMIT: usize = 64 * 1024;

/// A crew continued from an older session starts with a goal that names the old session's local
/// id and carries its history seed (`continue_as_crew`). A snapshot shares only a public line.
fn public_goal(text: &str, continued: bool) -> Option<String> {
    let rest = text.strip_prefix(CONTINUE_PREFIX).filter(|rest| rest.contains(CONTINUE_MARKER));
    if !continued && rest.is_none() {
        return None;
    }
    let title = rest.and_then(|rest| rest.split_once(" (\"")).and_then(|(_, rest)| rest.split_once(CONTINUE_MARKER))
        .map(|(title, _)| title).filter(|title| !title.contains('\n'));
    Some(title.map_or_else(|| "Continue an earlier session as a crew.".into(),
        |title| format!("Continue the earlier session \"{title}\" as a crew.")))
}

/// The public part of a tool call: its name and the first line of an allowlisted summary. Raw
/// driver records (JSON items, Codex `changes`) and patches never go into a turn; patches are
/// shared only through the capped task diffs.
fn tool_text(event: &Event) -> String {
    const FIELDS: [&str; 7] = ["command", "description", "file_path", "path", "pattern", "query", "url"];
    let name = event.payload["name"].as_str().and_then(|name| name.lines().next())
        .map(str::trim).filter(|name| !name.is_empty()).unwrap_or("tool");
    let name = &name[..name.floor_char_boundary(128)];
    let text = event.text.trim_start();
    let summary = if matches!(name, "fileChange" | "apply_patch" | "patch") {
        None
    } else if text.starts_with(['{', '[']) {
        serde_json::from_str::<Value>(text).ok().and_then(|value| {
            FIELDS.iter().find_map(|field| value.get(field).and_then(Value::as_str).map(str::to_owned))
        })
    } else {
        Some(text.to_owned())
    };
    let line = summary.as_deref().and_then(|summary| summary.lines().map(str::trim).find(|line| !line.is_empty()))
        .filter(|line| !["diff --git", "*** Begin Patch", "--- ", "+++ ", "@@", "Index: "]
            .iter().any(|patch| line.starts_with(patch)));
    let text = line.map_or_else(|| name.to_owned(), |line| format!("{name}: {line}"));
    if text.len() <= TOOL_TURN_LIMIT { text } else { format!("{}…", &text[..text.floor_char_boundary(TOOL_TURN_LIMIT - 3)]) }
}

fn chat_turns(events: &[Event], include_tools: bool, mut private: BTreeSet<i64>) -> Vec<RemoteSessionTurn> {
    let continued = events.iter().any(|event| event.kind == "continued");
    let mut goal = true;
    let mut budget = TOOL_TEXT_LIMIT;
    let mut omitted = 0usize;
    let mut turns: Vec<RemoteSessionTurn> = Vec::new();
    for event in events {
        if event.parent_id.is_some_and(|parent| private.contains(&parent)) {
            private.insert(event.id);
        }
        if private.contains(&event.id) {
            continue;
        }
        let (role, text) = match event.kind.as_str() {
            "memory_pass" => ("crew".to_owned(), "Memory pass".to_owned()),
            "memory_error" => ("crew".to_owned(), "Memory pass ended early".to_owned()),
            "user" => {
                let first = std::mem::take(&mut goal);
                let public = first.then(|| public_goal(&event.text, continued)).flatten();
                ("user".to_owned(), public.unwrap_or_else(|| event.text.clone()))
            }
            "message" => (event.role.map_or_else(|| "crew".to_owned(), |r| r.to_string()), event.text.clone()),
            "tool_start" if include_tools => {
                let text = tool_text(event);
                if text.len() > budget {
                    omitted += 1;
                    continue;
                }
                budget -= text.len();
                (event.role.map_or_else(|| "tool".to_owned(), |r| format!("tool:{r}")), text)
            }
            _ => continue,
        };
        turns.push(RemoteSessionTurn {
            role, text, ts: chrono::DateTime::from_timestamp_millis(event.ts)
                .map(|date| TurnTimestamp::Iso(date.to_rfc3339())),
        });
    }
    if omitted != 0 {
        turns.push(RemoteSessionTurn { role: "tool".into(),
            text: format!("[{omitted} more tool rows omitted: tool text limit]"), ts: None });
    }
    turns
}

/// One task's patch for sharing. Files under a tracked root get headers relative to it (cwd
/// files plain, other roots as `<rootN>/…`), built from decoded paths; files outside every
/// tracked root are left out and counted.
fn task_diff(tracker: &Tracker, task: TaskId) -> Result<Option<String>> {
    use std::fmt::Write as _;
    let mut text = String::new();
    let mut outside = 0usize;
    for file in tracker.stat(task)?.files {
        let alias = if let Ok(relative) = file.strip_prefix(&tracker.cwd) {
            Some(relative.display().to_string())
        } else {
            tracker.roots.iter().enumerate().filter(|(_, root)| **root != tracker.cwd)
                .find_map(|(index, root)| file.strip_prefix(root).ok().map(|relative| {
                    if relative.as_os_str().is_empty() { format!("<root{index}>") }
                    else { format!("<root{index}>/{}", relative.display()) }
                }))
        };
        let Some(alias) = alias.filter(|alias| !alias.is_empty() && !alias.contains('\n')) else {
            outside += 1;
            continue;
        };
        text.push_str(&share_headers(&tracker.diff(task, Some(&file))?, &alias));
    }
    if outside != 0 {
        let _ = writeln!(text, "[{outside} file{} outside the tracked roots omitted]", if outside == 1 { "" } else { "s" });
    }
    Ok((!text.is_empty()).then_some(text))
}

/// Replaces every path in a one-file patch's headers with `alias`. Hunk lines stay as they are.
fn share_headers(diff: &str, alias: &str) -> String {
    const KEEP: [&str; 5] = ["index ", "new file mode ", "deleted file mode ", "old mode ", "new mode "];
    let mut out = String::with_capacity(diff.len());
    let mut hunk = false;
    for line in diff.split_inclusive('\n') {
        let body = line.trim_end_matches('\n');
        if body.starts_with("diff --git ") { hunk = false; }
        if body.starts_with("@@") { hunk = true; }
        let header = if body.starts_with("untracked edit (no undo) ") {
            format!("untracked edit (no undo) {alias}")
        } else if hunk || KEEP.iter().any(|keep| body.starts_with(keep)) || body == "--- /dev/null" || body == "+++ /dev/null" {
            out.push_str(line);
            continue;
        } else if body.starts_with("diff --git ") {
            format!("diff --git a/{alias} b/{alias}")
        } else if body.starts_with("--- ") {
            format!("--- a/{alias}")
        } else if body.starts_with("+++ ") {
            format!("+++ b/{alias}")
        } else if body.starts_with("Binary files ") {
            format!("Binary file {alias} differs")
        } else {
            // Any other header line (rename, copy, similarity) can name a path.
            continue;
        };
        out.push_str(&header);
        out.push('\n');
    }
    out
}

pub(crate) fn import(store: &Store, paths: &crate::config::Paths, ws: &str, cwd: &str,
                     rec: &RemoteSessionRecord, snapshot: Snapshot) -> Result<String> {
    ensure!(rec.access_mode == "ro", "crew snapshots must be read-only");
    ensure!(!ws.eq_ignore_ascii_case("personal"), "the workspace name 'personal' is reserved for local sessions");
    let sid = new_session_id();
    // An `off` tracker writes nothing on disk, so a failed import leaves no snapshot store behind.
    let tracker = Tracker::new(Changes::Off, Path::new(cwd), &paths.data_dir, &sid, &[], (0, 0))?;
    let tx = store.immediate_tx()?;
    // The validated record replaces the cache in the same transaction as the crew rows.
    crate::workspace::cache_remote_session_record(store, ws, rec)?;
    let previous: Option<(String, String, i64)> = tx.query_row(
        "SELECT id,kind,remote_version FROM sessions
         WHERE workspace=?1 AND remote_snap_id=?2 AND status<>'trashed' ORDER BY remote_version DESC LIMIT 1",
        params![ws, rec.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ).optional()?;
    if let Some((id, kind, version)) = &previous {
        ensure!(kind == "crew", "local session snapshot kind differs from remote crew");
        if *version >= rec.version {
            tx.commit()?;
            return Ok(id.clone());
        }
    }

    let roles: Roles = snapshot.roles.into_iter().map(|role| (role.role, role.agent.map(|agent| RoleConfig {
        agent, model: role.model.unwrap_or_default(), effort: role.effort.unwrap_or_default(), subagents: Vec::new(),
    }))).collect();
    let now = now_ms();
    tx.execute("INSERT INTO sessions(id,title,cwd,origin,created_at,updated_at,kind,named,workspace,
        share_mode,remote_snap_id,remote_version)
        VALUES(?1,?2,?3,'frag',?4,?4,'crew',1,?5,'ro',?6,?7)",
        params![sid, rec.title, cwd, now, ws, rec.id, rec.version])?;
    tx.execute("INSERT INTO crews(session_id,status,preset,roles_json,approvals,changes_mode,
        tracked_json,budget_json,runtime_json,created_at,updated_at)
        VALUES(?1,?2,'snapshot',?3,'read-only',?4,?5,'{}',?6,?7,?7)",
        params![sid, snapshot.status.to_string(), db::encode(&roles)?, snapshot.changes.to_string(),
            db::encode(&tracker)?, json!({"started_at":now,"tokens":0}).to_string(), now])?;
    db::init_roles(&tx, &sid, Path::new(cwd), &roles)?;

    for turn in &rec.turns {
        // A role label this frag does not know (another client's `assistant`) stays a plain message.
        let (kind, role) = match turn.role.as_str() {
            "user" => ("user", None),
            "crew" => ("message", None),
            "tool" => ("snapshot_tool", None),
            role if role.starts_with("tool:") => ("snapshot_tool", role[5..].parse::<Role>().ok()),
            role => ("message", role.parse::<Role>().ok()),
        };
        let id = db::event(&tx, &sid, EventInput {
            kind, role, task: None, parent: None, text: &turn.text, payload: Value::Null,
        })?;
        if let Some(timestamp) = turn.ts.as_ref().and_then(TurnTimestamp::millis) {
            tx.execute("UPDATE crew_events SET ts=?2 WHERE id=?1", params![id, timestamp])?;
        }
    }
    db::event(&tx, &sid, EventInput {
        kind: "plan", role: Some(Role::Planner), task: None, parent: None,
        text: snapshot.plan.as_deref().unwrap_or_default(), payload: json!({"snapshot":true}),
    })?;
    for task in snapshot.tasks {
        let test = task.tester_verdict.as_ref().map(|text| json!({"snapshot":text}));
        let review = task.reviewer_verdict.as_ref().map(|text| json!({"snapshot":text}));
        tx.execute("INSERT INTO crew_tasks(session_id,ord,title,details_md,verify_md,status,tries,test_json,review_json)
            VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)", params![sid, task.number, task.title,
                task.description, task.verification, task.status.to_string(), task.tries,
                test.map(|v| v.to_string()), review.map(|v| v.to_string())])?;
        let task_id = tx.last_insert_rowid();
        for (role, text) in [(Role::Executor, task.executor_summary), (Role::Tester, task.tester_verdict),
            (Role::Reviewer, task.reviewer_verdict)]
        {
            if let Some(text) = text {
                db::event(&tx, &sid, EventInput { kind: "snapshot_result", role: Some(role), task: Some(task_id),
                    parent: None, text: &text, payload: Value::Null })?;
            }
        }
        if let Some(diff) = task.diff {
            db::event(&tx, &sid, EventInput { kind: DIFF_EVENT, role: None, task: Some(task_id),
                parent: None, text: &diff, payload: Value::Null })?;
        }
    }
    if snapshot.diffs_truncated {
        db::event(&tx, &sid, EventInput { kind: DIFF_EVENT, role: None, task: None,
            parent: None, text: "[Snapshot diffs truncated at 256 KiB]", payload: Value::Null })?;
    }
    if let Some((old, _, _)) = previous {
        tx.execute("UPDATE sessions SET share_mode='private',remote_snap_id=NULL,status='archived' WHERE id=?1", [old])?;
    }
    tx.commit()?;
    Ok(sid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn event(id: i64, kind: &str, text: &str, payload: Value) -> Event {
        Event { id, ts: 1_700_000_000_000, kind: kind.into(), role: Some(Role::Executor), task_id: Some(1),
            parent_id: None, text: text.into(), payload }
    }

    #[test]
    fn tool_turns_keep_only_the_tool_name_and_a_short_public_summary() {
        let patch = "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1 @@\n-old\n+patched-secret-line\n";
        // Codex: ToolStart carries `string(item["changes"])` (here the patch text itself) and
        // ToolEnd the whole item; an item with no summary field falls back to `item.to_string()`.
        let item = json!({"type":"fileChange","id":"call_item_sentinel","status":"completed",
            "changes":[{"path":"/srv/private/src/lib.rs","kind":{"type":"update"},"diff":patch}]});
        let fallback = json!({"type":"webSearch","id":"call_search_sentinel","query":"rust floor_char_boundary",
            "raw":"patched-secret-line"});
        let events = vec![
            event(1, "user", "Fix the bug", Value::Null),
            event(2, "tool_start", patch, json!({"id":"call_item_sentinel","name":"fileChange"})),
            event(3, "tool_result", &item.to_string(), json!({"id":"call_item_sentinel"})),
            event(4, "tool_start", &item.to_string(), json!({"id":"call_item_sentinel","name":"fileChange"})),
            event(5, "tool_start", &fallback.to_string(), json!({"id":"call_search_sentinel","name":"webSearch"})),
            event(6, "tool_start", &json!({"command":"cargo test\nsecond line","content":"patched-secret-line"}).to_string(),
                json!({"id":"toolu_1","name":"Bash"})),
            event(7, "tool_start", patch, json!({"id":"call_2","name":"commandExecution"})),
            event(8, "tool_start", &format!("cargo {}", "x".repeat(5000)), json!({"id":"call_3","name":"commandExecution"})),
            event(9, "tool_output", "patched-secret-line", json!({"id":"call_3"})),
        ];
        let turns = chat_turns(&events, true, BTreeSet::new());
        let texts = turns.iter().map(|turn| turn.text.as_str()).collect::<Vec<_>>();
        assert_eq!(&texts[..6], ["Fix the bug", "fileChange", "fileChange", "webSearch: rust floor_char_boundary",
            "Bash: cargo test", "commandExecution"], "{texts:?}");
        assert!(texts[6].starts_with("commandExecution: cargo xxx") && texts[6].len() <= TOOL_TURN_LIMIT + 2);
        let wire = serde_json::to_string(&turns).unwrap();
        for private in ["patched-secret-line", "call_item_sentinel", "call_search_sentinel", "/srv/private", "@@", "diff --git"] {
            assert!(!wire.contains(private), "leaked {private}: {wire}");
        }
        assert!(chat_turns(&events, false, BTreeSet::new()).iter().all(|turn| !turn.role.starts_with("tool")));

        // The tool text of a whole snapshot has a ceiling.
        let many = (0..100).map(|id| event(id, "tool_start", &format!("run {}", "y".repeat(3000)),
            json!({"name":"commandExecution"}))).collect::<Vec<_>>();
        let turns = chat_turns(&many, true, BTreeSet::new());
        assert!(turns.iter().map(|turn| turn.text.len()).sum::<usize>() <= TOOL_TEXT_LIMIT + 64);
        assert!(turns.last().unwrap().text.contains("more tool rows omitted"), "{:?}", turns.last());
    }

    #[test]
    fn a_continued_crew_shares_only_a_public_goal() {
        let goal = "Continue the earlier session 0123abcd-old-id (\"Fix login\") as a crew. It has no native resume: its \
            history from frag's database follows. Read it, then continue the work; ask the user when the next step is unclear.\n\n\
            [user] earlier prompt\n[tool] Bash cat ~/.ssh/config\nprivate tool output";
        let events = vec![event(1, "user", goal, Value::Null),
            event(2, "continued", "Continues session 0123abcd-old-id", json!({"session":"0123abcd-old-id"})),
            event(3, "user", "Continue the earlier session plan please", Value::Null)];
        let turns = chat_turns(&events, false, BTreeSet::new());
        assert_eq!(turns[0].text, "Continue the earlier session \"Fix login\" as a crew.");
        assert_eq!(turns[1].text, "Continue the earlier session plan please");
        // Older crews are found by the goal alone; a `continued` event alone still hides the goal.
        assert_eq!(chat_turns(&events[..1], false, BTreeSet::new())[0].text, turns[0].text);
        let odd = [event(1, "user", "Pick up session 0123abcd-old-id", Value::Null), events[1].clone()];
        assert_eq!(chat_turns(&odd, false, BTreeSet::new())[0].text, "Continue an earlier session as a crew.");
        let plain = [event(1, "user", "Continue the earlier session work on the parser", Value::Null)];
        assert_eq!(chat_turns(&plain, false, BTreeSet::new())[0].text, "Continue the earlier session work on the parser");
    }

    #[test]
    fn structured_verdicts_keep_their_keys() {
        let test = json!({"result":"fail","evidence":["cargo test"],"failures":[{"name":"login","password":"hunter2-secret","line":3}]});
        assert_eq!(verdict(&test, &["result", "evidence", "failures"]),
            "fail\ncargo test\nline: 3\nname: \"login\"\npassword: \"hunter2-secret\"");
    }

    #[test]
    fn a_diff_without_a_newline_in_the_budget_is_cut_at_a_char_boundary() {
        let task = |number, diff: String| SnapshotTask { number, title: "T".into(), description: String::new(),
            verification: String::new(), status: TaskStatus::Accepted, tries: 1, executor_summary: None,
            tester_verdict: None, reviewer_verdict: None, diff: Some(diff) };
        let first = format!("{}\n", "a".repeat(DIFF_LIMIT - 10));
        let mut snapshot = Snapshot { format: 1, status: Status::Done, changes: Changes::Snapshots, roles: Vec::new(),
            tasks: vec![task(1, first.clone()), task(2, "é".repeat(100))], plan: None,
            diffs_included: true, diffs_truncated: false };
        snapshot.cap_diffs();
        assert_eq!(snapshot.tasks[0].diff.as_deref(), Some(first.as_str()));
        let cut = snapshot.tasks[1].diff.as_deref().expect("kept a cut patch");
        assert_eq!(cut, "é".repeat(4));
        assert!(snapshot.diffs_truncated);
    }

    #[test]
    fn shared_diffs_use_root_aliases_and_leave_out_files_outside_the_roots() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let cwd = base.join("wörk \"main\" dir");
        let extra = base.join("other root");
        fs::create_dir_all(cwd.join("src"))?;
        fs::create_dir(&extra)?;
        fs::write(cwd.join("src/lib.rs"), "old\n")?;
        fs::write(extra.join("notes.txt"), "before\n")?;
        let outside = base.join("private-project.txt");
        fs::write(&outside, "outside old\n")?;
        let mut tracker = Tracker::new(Changes::Snapshots, &cwd, &base.join("data"), "test", std::slice::from_ref(&extra), (50, 5))?;
        tracker.begin_task(1, "Edit")?;
        tracker.before_edit(1, &outside)?;
        fs::write(&outside, "outside new\n")?;
        fs::write(cwd.join("src/lib.rs"), "new\n")?;
        fs::write(extra.join("notes.txt"), "after\n")?;
        tracker.end_task(1, true)?;
        assert!(tracker.diff(1, None)?.contains('"'), "the fixture root needs git quoting");

        let diff = task_diff(&tracker, 1)?.expect("diff");
        assert!(diff.contains("diff --git a/src/lib.rs b/src/lib.rs\n") && diff.contains("--- a/src/lib.rs\n")
            && diff.contains("+++ b/src/lib.rs\n") && diff.contains("+new\n"), "{diff}");
        assert!(diff.contains("+++ b/<root1>/notes.txt\n") && diff.contains("+after\n"), "{diff}");
        assert!(diff.ends_with("[1 file outside the tracked roots omitted]\n"), "{diff}");
        let base = base.to_string_lossy();
        for private in [base.trim_start_matches('/'), "private-project", "outside new", "wörk", "other root"] {
            assert!(!diff.contains(private), "leaked {private}: {diff}");
        }
        Ok(())
    }

    fn record(version: i64, turns: Value) -> RemoteSessionRecord {
        serde_json::from_value(json!({"id":"snap-1","workspace_id":"eng","title":"Shared crew","access_mode":"ro",
            "version":version,"turns":turns,"updated_at":"2026-12-12T09:00:00Z"})).unwrap()
    }

    fn snapshot() -> Snapshot {
        Snapshot::from_json(&json!({"format":1,"status":"done","changes":"off",
            "roles":[{"role":"executor","agent":"codex","model":"m","effort":"low"}],
            "tasks":[{"number":1,"title":"Task","description":"","verification":"","status":"accepted","tries":1}],
            "plan":null})).unwrap()
    }

    #[test]
    fn import_keeps_unknown_turn_roles_as_plain_messages() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = crate::config::Paths::with_home(temp.path());
        paths.ensure()?;
        let store = Store::open(&paths.db)?;
        let rec = record(1, json!([{"role":"user","text":"Go"},{"role":"assistant","text":"From another client"},
            {"role":"tool:bogus","text":"Bash: ls"},{"role":"executor","text":"Done"}]));
        let sid = import(&store, &paths, "eng", temp.path().to_str().unwrap(), &rec, snapshot())?;
        let events = db::events(&store.conn, &sid)?;
        let find = |text: &str| events.iter().find(|event| event.text == text).unwrap();
        assert_eq!((find("From another client").kind.as_str(), find("From another client").role), ("message", None));
        assert_eq!((find("Bash: ls").kind.as_str(), find("Bash: ls").role), ("snapshot_tool", None));
        assert_eq!(find("Done").role, Some(Role::Executor));
        assert_eq!(store.get_shared_session_cache("snap-1")?.unwrap().version, 1);
        assert!(import(&store, &paths, "Personal", temp.path().to_str().unwrap(), &rec, snapshot())
            .unwrap_err().to_string().contains("reserved"));
        Ok(())
    }

    #[test]
    fn a_failed_import_leaves_no_rows_cache_or_snapshot_store() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let paths = crate::config::Paths::with_home(temp.path());
        paths.ensure()?;
        let store = Store::open(&paths.db)?;
        store.conn.execute_batch("CREATE TEMP TRIGGER fail_tasks BEFORE INSERT ON crew_tasks
            BEGIN SELECT RAISE(ABORT, 'task insert failed'); END;")?;
        let sessions = |store: &Store| -> Result<i64> {
            Ok(store.conn.query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))?)
        };
        let before = sessions(&store)?;
        let error = import(&store, &paths, "eng", temp.path().to_str().unwrap(), &record(1, json!([])), snapshot());
        assert!(format!("{:#}", error.unwrap_err()).contains("task insert failed"));
        assert_eq!(sessions(&store)?, before);
        assert_eq!(store.conn.query_row("SELECT COUNT(*) FROM crews", [], |r| r.get::<_, i64>(0))?, 0);
        assert!(store.get_shared_session_cache("snap-1")?.is_none());
        assert!(!paths.data_dir.join("snapshots").exists());
        Ok(())
    }
}
