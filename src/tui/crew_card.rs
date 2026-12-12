use super::{crew_state::role_name, theme};
use crate::crew::{engine::Command, model::Role};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::text::Line;
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;

/// What the crew waits for: a question for you or a permission to write.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Card {
    pub id: i64,
    /// The role that waits for the answer.
    pub role: Role,
    permission: bool,
    title: String,
    text: String,
    options: Vec<String>,
}

impl Card {
    pub fn load(db: &Connection, sid: &str, status: &str, runtime: &Value) -> rusqlite::Result<Option<Self>> {
        let Some((kind, waiting)) = (status == "waiting").then(|| runtime["waiting"].as_object()).flatten()
            .and_then(|map| map.iter().next()) else { return Ok(None) };
        let Some(id) = waiting["id"].as_i64() else { return Ok(None) };
        let event = |kinds: &str| -> rusqlite::Result<(String, Value)> {
            Ok(db.query_row(&format!("SELECT text,payload_json FROM crew_events WHERE session_id=?1 AND kind IN ({kinds})
                ORDER BY id DESC LIMIT 1"), [sid], |row| {
                Ok((row.get(0)?, serde_json::from_str(&row.get::<_, String>(1)?).unwrap_or(Value::Null)))
            }).optional()?.unwrap_or_default())
        };
        let strings = |value: &Value| value.as_array().map(|list| list.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()).unwrap_or_default();
        let role = |value: &Value| value.as_str().and_then(|name| name.parse::<Role>().ok());
        Ok(Some(match kind.as_str() {
            "Question" => {
                let asker = role(&waiting["asking"]["role"]).unwrap_or(Role::Executor);
                let via = if asker == Role::Coordinator { "" } else { " · via Coordinator" };
                Self { id, role: asker, permission: false, title: format!("{} asks{via}", role_name(asker)),
                    text: waiting["text"].as_str().unwrap_or_default().into(), options: strings(&waiting["options"]) }
            }
            "User" => {
                let (text, payload) = event("'ask_user'")?;
                Self { id, role: Role::Coordinator, permission: false, title: "Coordinator asks".into(), text, options: strings(&payload["options"]) }
            }
            "Permission" => {
                let (text, _) = event("'permission'")?;
                let path = waiting["path"].as_str().map(|path| format!(" · {path}")).unwrap_or_default();
                let role = role(&runtime["active"]["assignment"]["role"]).unwrap_or(Role::Executor);
                Self { id, role, permission: true, title: "Approval needed".into(), text: format!("{text}{path}"), options: Vec::new() }
            }
            "Retry" => {
                let (text, _) = event("'ask_user'")?;
                Self { id, role: Role::Coordinator, permission: false, title: "Crew asks".into(), text, options: ["retry", "skip", "stop"].map(String::from).into() }
            }
            _ => return Ok(None),
        }))
    }

    pub fn is_permission(&self) -> bool { self.permission }

    /// A key typed while the input is empty. Digits pick a question option. Approvals never take letters.
    pub fn key(&self, key: KeyEvent) -> Option<Command> {
        if self.permission || key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) { return None; }
        let KeyCode::Char(c) = key.code else { return None };
        let index = c.to_digit(10)?.checked_sub(1)? as usize;
        self.options.get(index).map(|option| Command::Answer(option.clone()))
    }

    pub fn hint(&self, allow: bool) -> String {
        if self.permission {
            let (deny, allow) = if allow { ("Deny", "[Allow]") } else { ("[Deny]", "Allow") };
            format!("{deny}  {allow} · ←→ Select · enter Confirm")
        }
        else if self.options.is_empty() { "Type your answer · enter Send".into() }
        else {
            let options = self.options.iter().enumerate().map(|(i, option)| format!("{} {option}", i + 1)).collect::<Vec<_>>();
            format!("{} · or type", options.join(" · "))
        }
    }

    /// Card lines for `width` columns, at most `cap` of them.
    pub fn lines(&self, width: u16, cap: usize, allow: bool) -> Vec<Line<'static>> {
        let width = usize::from(width).max(8);
        let title = Line::styled(crate::cli::truncate(&self.title, width), theme::warn());
        let hint = Line::styled(crate::cli::truncate(&self.hint(allow), width), theme::key());
        let text = self.text.split_whitespace().collect::<Vec<_>>().join(" ");
        if cap < 3 {
            let merged = crate::cli::truncate(&format!("{} · {text}", self.title), width);
            return [Line::styled(merged, theme::warn()), hint].into_iter().take(cap.max(1)).collect();
        }
        let chars = text.chars().collect::<Vec<_>>();
        let mut rows = chars.chunks(width).map(|chunk| chunk.iter().collect::<String>()).collect::<Vec<_>>();
        if rows.len() > cap - 2 {
            rows.truncate(cap - 2);
            if let Some(last) = rows.last_mut() { *last = crate::cli::truncate(&format!("{last}…"), width); }
        }
        std::iter::once(title).chain(rows.into_iter().map(Line::from)).chain(std::iter::once(hint)).collect()
    }
}
