use super::{crew_state::role_name, theme};
use crate::crew::{engine::{Command, HeadChoice}, model::{Approvals, Role}};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::text::Line;
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;

/// What the crew waits for: a question for you or a permission to write, or a choice the console
/// offers (rate limit, git HEAD moved, approvals picker).
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Card {
    pub id: i64,
    /// The role that waits for the answer.
    pub role: Role,
    kind: Kind,
    title: String,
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
        let answer = |id, role, title: String, text: String, options: Vec<String>| Self { id, role, kind: Kind::Answer, title, text, options };
        Ok(Some(match kind.as_str() {
            "Question" => {
                let asker = role(&waiting["asking"]["role"]).unwrap_or(Role::Executor);
                let via = if asker == Role::Coordinator { "" } else { " · via Coordinator" };
                answer(id, asker, format!("{} asks{via}", role_name(asker)),
                    waiting["text"].as_str().unwrap_or_default().into(), strings(&waiting["options"]))
            }
            "User" => {
                let (text, payload) = event("'ask_user'")?;
                answer(id, Role::Coordinator, "Coordinator asks".into(), text, strings(&payload["options"]))
            }
            "Permission" => {
                let (text, _) = event("'permission'")?;
                let path = waiting["path"].as_str().map(|path| format!(" · {path}")).unwrap_or_default();
                let role = role(&runtime["active"]["assignment"]["role"]).unwrap_or(Role::Executor);
                Self { id, role, kind: Kind::Permission, title: format!("Approval needed · {}", role_name(role)), text: format!("{text}{path}"), options: Vec::new() }
            }
            "Retry" => {
                let (text, _) = event("'ask_user'")?;
                answer(id, Role::Coordinator, "Crew asks".into(), text, ["retry", "skip", "stop"].map(String::from).into())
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
            return Some(Self { id: head_id, role: Role::Coordinator, kind: Kind::Head, title: "Git HEAD moved outside frag".into(),
                text: "The crew branch no longer contains the crew's last commit (reset or rebase), so adopting it \
                    would lose crew work. Switch back to the crew branch (clean tree only) or stop the crew.".into(),
                options: ["switch back", "stop"].map(String::from).into() });
        }
        if runtime["head_moved"].as_bool() == Some(true) {
            return Some(Self { id: head_id, role: Role::Coordinator, kind: Kind::Head, title: "Git HEAD moved outside frag".into(),
                text: "You committed or switched branches. Adopt the new HEAD of the crew branch and continue, \
                    switch back to the crew branch (clean tree only), or stop the crew.".into(),
                options: ["adopt", "switch back", "stop"].map(String::from).into() });
        }
        let limits = runtime["limits"].as_object().filter(|limits| runtime["limit_pause"].as_bool() == Some(true) && !limits.is_empty())?;
        let role = limits.keys().find_map(|name| name.parse::<Role>().ok())?;
        let resets: Option<Vec<i64>> = limits.values().map(Value::as_i64).collect();
        let text = match resets.and_then(|resets| resets.into_iter().max()) {
            Some(at) => format!("Resets at {}, the crew resumes by itself. Or switch the role to another model or agent.",
                crate::crew::engine::clock_text(at)),
            None => "Reset time unknown: /resume when it is over. Or switch the role to another model or agent.".into(),
        };
        Some(Self { id: RATE_ID, role, kind: Kind::Rate, title: format!("{} hit a rate limit", role_name(role)), text,
            options: ["wait", "another model", "another agent"].map(String::from).into() })
    }

    /// The `/approvals` picker.
    pub fn approvals(current: &str) -> Self {
        Self { id: APPROVALS_ID, role: Role::Coordinator, kind: Kind::Approvals, title: "Approvals".into(),
            text: format!("Now {current}. Applies from each role's next turn. Bypass skips write approvals and needs a typed confirmation."),
            options: ["auto", "ask", "bypass"].map(String::from).into() }
    }

    pub fn is_permission(&self) -> bool { self.kind == Kind::Permission }

    /// The card waits for an answer to an inbox request: typed text answers it.
    pub fn takes_answer(&self) -> bool { self.kind == Kind::Answer }

    pub fn is_approvals(&self) -> bool { self.kind == Kind::Approvals }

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
            (Kind::Approvals, 0) => Choice::Command(Command::Approvals(Approvals::Auto, None)),
            (Kind::Approvals, 1) => Choice::Command(Command::Approvals(Approvals::Ask, None)),
            (Kind::Approvals, _) => Choice::Bypass,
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

    pub fn hint(&self, allow: bool) -> String {
        if self.is_permission() {
            let (deny, allow) = if allow { ("Deny", "[Allow]") } else { ("[Deny]", "Allow") };
            format!("{deny}  {allow} · ←→ Select · enter Confirm")
        }
        else if self.options.is_empty() { "Type your answer · enter Send".into() }
        else {
            let options = self.options.iter().enumerate().map(|(i, option)| format!("{} {option}", i + 1)).collect::<Vec<_>>();
            match self.kind {
                Kind::Answer => format!("{} · or type", options.join(" · ")),
                Kind::Approvals => format!("{} · esc Close", options.join(" · ")),
                _ => options.join(" · "),
            }
        }
    }

    /// Card lines for `width` columns, at most `cap` of them.
    pub fn lines(&self, width: u16, cap: usize, allow: bool) -> Vec<Line<'static>> {
        let width = usize::from(width).max(8);
        let fit = |text: &str| super::ui::head_fit(&text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>(), width);
        let title = Line::styled(fit(&self.title), theme::warn());
        let hint = Line::styled(fit(&self.hint(allow)), theme::key());
        let text = self.text.split_whitespace().collect::<Vec<_>>().join(" ");
        if cap < 3 {
            let merged = fit(&format!("{} · {text}", self.title));
            return [Line::styled(merged, theme::warn()), hint].into_iter().take(cap.max(1)).collect();
        }
        // Grapheme clusters by display width, breaking at spaces, as the chat wraps.
        let mut rows: Vec<String> = super::ui::wrap_line(&Line::from(text), width).into_iter()
            .map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>().trim_end().to_owned())
            .collect();
        if rows.len() > cap - 2 {
            rows.truncate(cap - 2);
            if let Some(last) = rows.last_mut() { *last = super::ui::head_fit(&format!("{last}…"), width); }
        }
        std::iter::once(title).chain(rows.into_iter().map(Line::from)).chain(std::iter::once(hint)).collect()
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
            text, options: Vec::new() };
        for width in [8u16, 13, 20] {
            for line in card.lines(width, 6, false) {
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
