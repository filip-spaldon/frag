use super::{crew_state::role_name, theme};
use crate::crew::{engine::{Command, HeadChoice}, model::{Approvals, Role}};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{style::Style, text::{Line, Span}};
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;
use std::path::Path;

/// What the crew waits for: a question for you or a permission to write, or a choice the console
/// offers (rate limit, git HEAD moved, approvals picker).
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Card {
    pub id: i64,
    /// The role that waits for the answer.
    pub role: Role,
    kind: Kind,
    pub title: String,
    pub note: String,
    text: String,
    options: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind { Answer, Permission, Rate, Head, Approvals }

/// Ids of the cards the console builds itself: they answer no inbox request.
const RATE_ID: i64 = -1;
/// HEAD cards take `HEAD_ID - 4 * pause event id`, so they never meet the other ids.
const HEAD_ID: i64 = -2;
const APPROVALS_ID: i64 = -3;

/// A choice on a console card (digit keys).
pub(super) enum Choice {
    /// Send this command to the engine.
    Command(Command),
    /// Rate limit: keep waiting for the reset, hide the card.
    Wait,
    /// Rate limit: open the model or agent prompt for the role.
    Model(Role),
    Agent(Role),
    /// Approvals picker: bypass needs the typed confirmation.
    Bypass,
}

impl Card {
    pub fn load(db: &Connection, sid: &str, status: &str, cwd: &Path, runtime: &Value) -> rusqlite::Result<Option<Self>> {
        let Some((kind, waiting)) = (status == "waiting").then(|| runtime["waiting"].as_object()).flatten()
            .and_then(|map| map.iter().next()) else { return Ok(None) };
        let Some(id) = waiting["id"].as_i64() else { return Ok(None) };
        let event = |kind: &str| -> rusqlite::Result<(String, Value, Option<i64>, Option<String>)> {
            Ok(db.query_row("SELECT e.text,e.payload_json,t.ord,e.role FROM crew_events e
                LEFT JOIN crew_tasks t ON t.id=e.task_id AND t.session_id=e.session_id
                WHERE e.session_id=?1 AND e.kind=?2 ORDER BY e.id DESC LIMIT 1", (sid, kind), |row| {
                Ok((row.get(0)?, serde_json::from_str(&row.get::<_, String>(1)?).unwrap_or(Value::Null), row.get(2)?, row.get(3)?))
            }).optional()?.unwrap_or_default())
        };
        let strings = |value: &Value| value.as_array().map(|list| list.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()).unwrap_or_default();
        let role = |value: &Value| value.as_str().and_then(|name| name.parse::<Role>().ok());
        let task_note = |tool: &str, task: Option<i64>| task.map_or_else(|| tool.into(), |n| format!("{tool} · task {n}"));
        let answer = |role, title, note, text, options| Self { id, role, kind: Kind::Answer, title, note, text, options };
        Ok(Some(match kind.as_str() {
            "Question" => {
                let asker = role(&waiting["asking"]["role"]).unwrap_or(Role::Executor);
                let via = if asker == Role::Coordinator { "" } else { " · via Coordinator" };
                answer(asker, format!("{} asks{via}", role_name(asker)), task_note("crew_ask", event("question")?.2),
                    waiting["text"].as_str().unwrap_or_default().into(), strings(&waiting["options"]))
            }
            "User" => {
                let (text, payload, task, _) = event("ask_user")?;
                answer(Role::Coordinator, "Coordinator asks".into(), task_note("crew_ask_user", task), text, strings(&payload["options"]))
            }
            "Permission" => {
                let (text, _, task, event_role) = event("permission")?;
                let path = waiting["path"].as_str();
                let outside = path.is_some_and(|path| Path::new(path).is_absolute() && !Path::new(path).starts_with(cwd));
                let note = match (task, outside) {
                    (Some(n), true) => format!("task {n} · outside the folder"),
                    (Some(n), false) => format!("task {n}"),
                    (None, true) => "outside the folder".into(),
                    (None, false) => String::new(),
                };
                let text = match path {
                    Some(path) if !text.contains(path) => format!("{text} · {path}"),
                    _ => text,
                };
                let role = event_role.and_then(|name| name.parse().ok()).or_else(|| role(&runtime["active"]["role"]))
                    .or_else(|| role(&runtime["active"]["assignment"]["role"])).unwrap_or(Role::Executor);
                let approvals = runtime["approvals"].as_str().unwrap_or("ask");
                Self { id, role, kind: Kind::Permission, title: format!("Approval · {} · approvals: {approvals}", role_name(role)),
                    note, text, options: Vec::new() }
            }
            "Retry" => {
                let (text, _, task, _) = event("ask_user")?;
                answer(Role::Coordinator, "Crew asks".into(), task_note("", task).trim_start_matches(" · ").into(),
                    text, ["retry", "skip", "stop"].map(String::from).into())
            }
            _ => return Ok(None),
        }))
    }

    /// A paused crew the console asks about: git HEAD moved outside frag, or a role hit a rate limit.
    /// `pause` is the id of the latest `paused` event: each HEAD pause is its own card.
    pub fn paused(status: &str, runtime: &Value, pause: i64) -> Option<Self> {
        if status != "paused" { return None; }
        let head_id = HEAD_ID - pause.max(0) * 4;
        if runtime["head_moved"].as_bool() == Some(true) && runtime["head_rewritten"].as_bool() == Some(true) {
            return Some(Self { id: head_id, role: Role::Coordinator, kind: Kind::Head, title: "Git HEAD moved outside frag".into(), note: String::new(),
                text: "The crew branch no longer contains the crew's last commit (reset or rebase), so adopting it \
                    would lose crew work. Switch back to the crew branch (clean tree only) or stop the crew.".into(),
                options: ["switch back", "stop"].map(String::from).into() });
        }
        if runtime["head_moved"].as_bool() == Some(true) {
            return Some(Self { id: head_id, role: Role::Coordinator, kind: Kind::Head, title: "Git HEAD moved outside frag".into(), note: String::new(),
                text: "You committed or switched branches. Adopt the new HEAD of the crew branch and continue, \
                    switch back to the crew branch (clean tree only), or stop the crew.".into(),
                options: ["adopt", "switch back", "stop"].map(String::from).into() });
        }
        let limits = runtime["limits"].as_object().filter(|limits| runtime["limit_pause"].as_bool() == Some(true) && !limits.is_empty())?;
        let role = limits.keys().find_map(|name| name.parse::<Role>().ok())?;
        let resets: Option<Vec<i64>> = limits.values().map(Value::as_i64).collect();
        let reset = resets.and_then(|resets| resets.into_iter().max());
        let text = match reset {
            Some(at) => format!("The agent hit its limit. It resets at {} and the crew resumes by itself.",
                crate::crew::engine::clock_text(at)),
            None => "Reset time unknown: /resume when it is over. Or switch the role to another model or agent.".into(),
        };
        Some(Self { id: RATE_ID, role, kind: Kind::Rate, title: format!("{} paused · rate limit", role_name(role)),
            note: reset.map_or_else(String::new, |at| format!("resets {}", crate::crew::engine::clock_text(at))), text,
            options: ["Wait for the reset", "Another model", "Another agent"].map(String::from).into() })
    }

    /// The `/approvals` picker.
    pub fn approvals(current: &str) -> Self {
        Self { id: APPROVALS_ID, role: Role::Coordinator, kind: Kind::Approvals, title: format!("/approvals · now {current}"),
            note: "applies from each role’s next turn".into(), text: String::new(),
            options: ["auto", "ask", "bypass"].map(String::from).into() }
    }

    pub fn description(&self) -> &str { &self.text }

    pub fn is_permission(&self) -> bool { self.kind == Kind::Permission }

    /// The card waits for an answer to an inbox request: typed text answers it.
    pub fn takes_answer(&self) -> bool { self.kind == Kind::Answer }

    pub fn is_approvals(&self) -> bool { self.kind == Kind::Approvals }

    pub fn style(&self) -> Style {
        match self.kind {
            Kind::Approvals => theme::accent(),
            Kind::Head => theme::err(),
            _ => theme::warn(),
        }
    }

    pub fn approval_choice(&self, index: usize) -> Choice {
        match index {
            0 => Choice::Command(Command::Approvals(Approvals::Auto, None)),
            1 => Choice::Command(Command::Approvals(Approvals::Ask, None)),
            _ => Choice::Bypass,
        }
    }

    /// A key typed while the input is empty. Digits pick a question option. Approvals never take letters.
    pub fn key(&self, key: KeyEvent) -> Option<Command> {
        if self.kind != Kind::Answer { return None; }
        self.pick(key).map(|index| Command::Answer(self.options[index].clone()))
    }

    /// A digit on a console card: what the chosen option does.
    pub fn choice(&self, key: KeyEvent) -> Option<Choice> {
        let index = self.pick(key)?;
        Some(match (self.kind, index) {
            (Kind::Rate, 0) => Choice::Wait,
            (Kind::Rate, 1) => Choice::Model(self.role),
            (Kind::Rate, _) => Choice::Agent(self.role),
            (Kind::Head, _) => match self.options[index].as_str() {
                "adopt" => Choice::Command(Command::Head(HeadChoice::Adopt)),
                "switch back" => Choice::Command(Command::Head(HeadChoice::SwitchBack)),
                _ => Choice::Command(Command::Stop),
            },
            (Kind::Approvals, _) => self.approval_choice(index),
            (Kind::Answer | Kind::Permission, _) => return None,
        })
    }

    /// The option a digit picks when it needs a second press first: switch back and stop on the
    /// HEAD card, so one stray digit never stops the crew.
    pub fn confirms(&self, key: KeyEvent) -> Option<&str> {
        let index = self.pick(key)?;
        Some(self.options[index].as_str()).filter(|option| self.kind == Kind::Head && *option != "adopt")
    }

    fn pick(&self, key: KeyEvent) -> Option<usize> {
        if self.is_permission() || key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) { return None; }
        let KeyCode::Char(c) = key.code else { return None };
        let index = c.to_digit(10)?.checked_sub(1)? as usize;
        (index < self.options.len()).then_some(index)
    }

    pub fn footer(&self) -> Vec<(&str, &str, u8)> {
        const DIGITS: [&str; 9] = ["1", "2", "3", "4", "5", "6", "7", "8", "9"];
        match self.kind {
            Kind::Permission => vec![("←→", "Choose", 0), ("enter", "Confirm", 0), ("tab", "Input", 0), ("esc", "Back (keeps waiting)", 1)],
            Kind::Rate => vec![("1", "Wait", 0), ("2", "Model", 0), ("3", "Agent", 0), ("tab", "Input", 1), ("esc", "Back", 0)],
            Kind::Approvals => vec![("↑↓", "Choose", 0), ("enter", "Apply", 0), ("esc", "Close", 0)],
            Kind::Head | Kind::Answer => {
                let mut keys = DIGITS.iter().zip(&self.options).map(|(key, value)| (*key, value.as_str(), 2)).collect::<Vec<_>>();
                keys.push(("enter", if self.takes_answer() { "Send answer" } else { "Send message" }, 1));
                keys.push(("esc", "Back (keeps running)", 0));
                keys
            }
        }
    }

    /// Content rows, leaving space for the choices even in a short pane.
    pub fn lines(&self, width: u16, cap: usize, allow: bool, selected: usize) -> Vec<Line<'static>> {
        let width = usize::from(width).max(1);
        let mut choices = Vec::new();
        if self.is_permission() {
            choices.extend([
                Span::styled(" Deny ", if allow { theme::plain() } else { theme::selected() }),
                Span::raw("  "),
                Span::styled(" Allow ", if allow { theme::selected() } else { theme::plain() }),
                Span::styled("   ←→ ", theme::key()),
                Span::raw("Choose   "),
                Span::styled("enter ", theme::key()),
                Span::raw("Confirm"),
            ]);
        } else {
            for (i, option) in self.options.iter().take(9).enumerate() {
                if i > 0 { choices.push(Span::raw("   ")); }
                choices.push(Span::styled(format!("{} ", i + 1), theme::key()));
                let label = if self.kind == Kind::Rate && i == 0 && width < 62 { "Wait" } else { option };
                choices.push(Span::raw(label.to_owned()));
            }
        }
        let mut options = if choices.is_empty() { Vec::new() }
            else { super::ui::wrap_line(&Line::from(choices), width) };
        if self.is_approvals() && cap >= 3 {
            let descriptions = [
                "agents work inside their sandbox and ask nothing",
                "frag asks you before edits outside the folder and risky commands",
                "Bypass skips write approvals. Type bypass to confirm.",
            ];
            let descriptions = self.options.iter().zip(descriptions).enumerate().map(|(i, (name, description))| {
                let style = if i == selected { theme::selected() } else { theme::plain() };
                Line::from(vec![Span::styled(format!("{} ", i + 1), theme::key()),
                    Span::styled(format!("{:<7}  {description}", name), style)])
            }).collect::<Vec<_>>();
            let wrapped = descriptions.iter().flat_map(|line| super::ui::wrap_line(line, width)).collect::<Vec<_>>();
            options = if wrapped.len() <= cap { wrapped } else {
                descriptions.into_iter().map(|mut line| {
                    let label = &mut line.spans[1].content;
                    *label = super::ui::head_fit(label, width.saturating_sub(2)).into();
                    line
                }).collect()
            };
        }
        let text = self.text.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut rows = if text.is_empty() { Vec::new() } else {
            super::ui::wrap_line(&Line::raw(text), width)
        };
        let room = cap.saturating_sub(options.len());
        rows.truncate(room);
        rows.extend(options.into_iter().take(cap.saturating_sub(rows.len())));
        if self.takes_answer() && rows.len() < cap {
            rows.push(Line::styled(super::ui::head_fit("or type another answer below", width), theme::dim()));
        }
        rows
    }

}

#[cfg(test)]
mod tests {
    use super::{Card, Kind};
    use crate::crew::model::Role;

    #[test]
    fn card_rows_keep_grapheme_clusters_and_fit_display_cells() {
        let text = format!("{} 👩\u{200d}💻 日本語 {}", "#\u{fe0f}".repeat(9), "#\u{fe0f}".repeat(30));
        let card = Card { id: 1, role: Role::Coordinator, kind: Kind::Answer, title: "Title 👩\u{200d}💻 #\u{fe0f}".into(),
            note: String::new(), text, options: Vec::new() };
        for width in [8u16, 13, 20] {
            for line in card.lines(width, 6, false, 0) {
                let row = line.to_string();
                assert!(unicode_width::UnicodeWidthStr::width(row.as_str()) <= usize::from(width), "{width}: {row:?}");
                assert!(!row.starts_with('\u{fe0f}') && !row.starts_with('\u{200d}') && !row.ends_with('\u{200d}'), "{width}: {row:?}");
            }
        }
    }

    #[test]
    fn each_head_pause_is_its_own_card() {
        let runtime = serde_json::json!({"head_moved": true});
        let first = Card::paused("paused", &runtime, 7).map(|card| card.id);
        let second = Card::paused("paused", &runtime, 9).map(|card| card.id);
        assert!(first.is_some() && first != second);
        assert!(first.into_iter().chain(second).all(|id| ![super::RATE_ID, super::APPROVALS_ID].contains(&id) && id < 0));
    }
}
