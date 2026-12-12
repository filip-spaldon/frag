use super::theme;
use crate::crew::model::{Role, TaskStatus};
use anyhow::Result;
use rusqlite::Connection;
use std::collections::HashMap;

pub(super) fn role_name(role: Role) -> &'static str {
    match role {
        Role::Coordinator => "Coordinator",
        Role::Planner => "Planner",
        Role::Executor => "Executor",
        Role::Tester => "Tester",
        Role::Reviewer => "Reviewer",
    }
}

pub(super) fn role_abbreviation(role: Role, short: bool) -> &'static str {
    let (shortest, abbreviation) = match role {
        Role::Coordinator => ("Co", "Coord"),
        Role::Planner => ("Pl", "Plan"),
        Role::Executor => ("Ex", "Exec"),
        Role::Tester => ("Te", "Test"),
        Role::Reviewer => ("Re", "Rev"),
    };
    if short { shortest } else { abbreviation }
}

pub(super) fn task_icon(status: TaskStatus) -> (&'static str, ratatui::style::Style) {
    match status {
        TaskStatus::Accepted => ("✓", theme::ok()),
        TaskStatus::Running | TaskStatus::Testing | TaskStatus::Reviewing => ("◐", theme::key()),
        TaskStatus::Blocked => ("✗", theme::err()),
        TaskStatus::Skipped => ("■", theme::dim()),
        _ => ("○", theme::dim()),
    }
}

pub(super) struct CrewState {
    pub label: String,
    pub rank: u8,
}

impl CrewState {
    pub fn style(&self) -> ratatui::style::Style {
        match self.rank {
            0 | 2 => theme::warn(),
            1 => theme::accent(),
            3 if self.label.ends_with("merge?") => theme::warn(),
            3 => theme::ok(),
            _ => theme::dim(),
        }
    }
}

pub(super) fn load(db: &Connection) -> Result<HashMap<String, CrewState>> {
    let mut statement = db.prepare(
        "SELECT c.session_id,c.status,json_extract(c.runtime_json,'$.active.role'),
            json_type(c.runtime_json,'$.waiting.Permission'),
            (SELECT COUNT(*) FROM crew_tasks t WHERE t.session_id=c.session_id),
            CASE WHEN c.status='stopped' THEN (SELECT COUNT(*) FROM crew_tasks WHERE session_id=c.session_id AND status IN ('accepted','skipped'))
            ELSE COALESCE(
                (SELECT ord FROM crew_tasks WHERE id=json_extract(c.runtime_json,'$.active.task') AND session_id=c.session_id),
                (SELECT MIN(ord) FROM crew_tasks WHERE session_id=c.session_id AND status NOT IN ('accepted','skipped')),
                (SELECT MAX(ord) FROM crew_tasks WHERE session_id=c.session_id),0) END,
            COALESCE(json_extract(c.runtime_json,'$.limit_pause'),0),
            (SELECT MAX(value) FROM json_each(c.runtime_json,'$.limits')),
            (SELECT COUNT(*) FROM json_each(c.runtime_json,'$.limits') WHERE value IS NULL),
            c.git_branch IS NOT NULL AND NOT EXISTS(
                SELECT 1 FROM crew_events WHERE session_id=c.session_id AND kind='branch_finished')
         FROM crews c")?;
    let rows = statement.query_map([], |row| {
        let sid: String = row.get(0)?;
        let status: String = row.get(1)?;
        let role = row.get::<_, Option<String>>(2)?.and_then(|role| role.parse().ok()).map(role_name);
        let permission = row.get::<_, Option<String>>(3)?.is_some();
        let total: u32 = row.get(4)?;
        let task: u32 = row.get(5)?;
        let limited: bool = row.get(6)?;
        let reset: Option<i64> = row.get(7)?;
        let unknown: u32 = row.get(8)?;
        let branch_open: bool = row.get(9)?;
        let limit = if unknown > 0 || reset.is_none() { "rate limit ?".to_owned() }
            else { format!("rate limit {}", crate::crew::engine::clock_text(reset.unwrap_or_default())) };
        let (rank, glyph, state) = match status.as_str() {
            "waiting" => (0, "!", if permission { "approval" } else { "question" }),
            "running" => (1, "◐", role.unwrap_or("running")),
            "paused" => (2, "⏸", if limited { limit.as_str() } else { "paused" }),
            "done" => (3, "✓", if branch_open { "merge?" } else { "done" }),
            "stopped" => (4, "■", "stopped"),
            _ => (5, "○", "idle"),
        };
        Ok((sid, CrewState { label: format!("{glyph} {task}/{total} {state}"), rank }))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub(super) fn roles_label(db: &Connection, sid: &str) -> Result<String> {
    let mut statement = db.prepare("SELECT role,agent FROM crew_roles WHERE session_id=?1")?;
    let rows = statement.query_map([sid], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)))?;
    let roles: HashMap<_, _> = rows.collect::<rusqlite::Result<_>>()?;
    Ok(Role::ALL.iter().filter_map(|role| {
        let agent = roles.get(&role.to_string())?.as_deref().and_then(crate::model::AgentKind::parse);
        Some(format!("{} {}", role_name(*role), agent.map_or("off", crate::model::AgentKind::name)))
    }).collect::<Vec<_>>().join(" · "))
}
