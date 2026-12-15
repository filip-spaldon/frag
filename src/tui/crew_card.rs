use super::{crew_state::role_name, theme};
use crate::model::AgentKind;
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
    pub forward_reason: Option<String>,
    remember: Remember,
    scope_unknown: bool,
    has_patch: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Remember { None, Path, ReadFolder, Commands }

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

#[derive(Clone, Copy, Default)]
pub(super) struct View {
    pub id: i64,
    pub width: usize,
    pub offset: usize,
    pub end: usize,
    pub visible_end: usize,
    pub total: usize,
    pub options: u16,
    pub option_rows: [Option<(usize, usize)>; 10],
    pub permission_choice: Option<usize>,
    /// Visible button column, row and width, relative to the card body.
    pub buttons: [Option<(usize, usize, usize)>; 10],
}

impl Card {
    pub fn load(db: &Connection, sid: &str, status: &str, cwd: &Path, home: &Path, runtime: &Value) -> rusqlite::Result<Option<Self>> {
        let Some((kind, waiting)) = (status == "waiting").then(|| runtime["waiting"].as_object()).flatten()
            .and_then(|map| map.iter().next()) else { return Ok(None) };
        let Some(id) = waiting["id"].as_i64() else { return Ok(None) };
        let event = |kind: &str| -> rusqlite::Result<(String, Value, Option<i64>, Option<String>)> {
            Ok(db.query_row("SELECT e.text,e.payload_json,t.ord,e.role FROM crew_events e
                LEFT JOIN crew_tasks t ON t.id=e.task_id AND t.session_id=e.session_id
                WHERE e.session_id=?1 AND e.kind=?2
                AND (e.payload_json=json(?3) OR json_extract(e.payload_json,'$.question_id')=?3 OR ?4)
                ORDER BY e.id DESC LIMIT 1", (sid, kind, id, waiting.get("task").is_some() || waiting.get("continuation").is_some() || kind == "permission" && waiting["description"].is_null()), |row| {
                Ok((row.get(0)?, serde_json::from_str(&row.get::<_, String>(1)?).unwrap_or(Value::Null), row.get(2)?, row.get(3)?))
            }).optional()?.unwrap_or_default())
        };
        let strings = |value: &Value| value.as_array().map(|list| list.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()).unwrap_or_default();
        let role = |value: &Value| value.as_str().and_then(|name| name.parse::<Role>().ok());
        let task_note = |tool: &str, task: Option<i64>| task.map_or_else(|| tool.into(), |n| format!("{tool} · task {n}"));
        let answer = |role, title, note, text, options| Self { id, role, kind: Kind::Answer, title, note, text, options,
            forward_reason: None, remember: Remember::None, scope_unknown: false, has_patch: false };
        Ok(Some(match kind.as_str() {
            "Question" => {
                let asker = role(&waiting["asking"]["role"]).unwrap_or(Role::Executor);
                let via = if asker == Role::Coordinator { "" } else { " · via Coordinator" };
                let question = waiting["text"].as_str().unwrap_or_default();
                let (forwarded, payload, _, _) = event("ask_user")?;
                let mut card = answer(asker, format!("{} asks{via}", role_name(asker)), task_note("crew_ask", event("question")?.2),
                    question.into(), strings(&waiting["options"]));
                if asker != Role::Coordinator {
                    let reason = payload["reason"].as_str().unwrap_or(&forwarded);
                    card.forward_reason = Some(if reason.is_empty() || reason == question { String::new() } else { reason.into() });
                }
                card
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
                let description = waiting["description"].as_str().unwrap_or(&text);
                let edit = &waiting["edit"];
                let patch = edit["patch"].as_str().map(unified_preview).or_else(||
                    edit["text_edit"]["old"].as_str().zip(edit["text_edit"]["new"].as_str()).map(|(old, new)| {
                        [('-', old), ('+', new)].into_iter().flat_map(|(mark, text)|
                            text.split_terminator('\n').map(move |line| format!("{mark}{line}"))).collect()
                    }));
                let scope_unknown = waiting["scope_unknown"] == true;
                let tracked = waiting["tracked"].as_bool() == Some(true);
                let has_patch = patch.is_some();
                let mut text = if let Some(raw) = path {
                    let label = Path::new(raw).strip_prefix(home).map_or_else(|_| raw.to_owned(),
                        |relative| format!("~/{}", relative.display()));
                    if let Some(patch) = &patch {
                        let tool = edit["tool"].as_str().unwrap_or("Edit");
                        let mut counts = String::new();
                        let added = patch.iter().filter(|line| line.starts_with('+')).count();
                        let removed = patch.iter().filter(|line| line.starts_with('-')).count();
                        if added > 0 { counts.push_str(&format!("  +{added}")); }
                        if removed > 0 { counts.push_str(&format!("  −{removed}")); }
                        let mut text = format!("{tool} {label}{counts}{}", if tracked { " · tracked by snapshots" } else { "" });
                        if !matches!(description, "" | "Edit" | "item/fileChange/requestApproval") && description != tool {
                            text.push_str(&format!("\n{description}"));
                        }
                        text.push_str(&format!("\n{}", patch.join("\n")));
                        text
                    } else if description.contains(raw) || description.contains(&label) {
                        description.replace(raw, &label)
                    } else {
                        format!("{description} · {label}")
                    }
                } else { shorten_home_in_lines(description, home) };
                if scope_unknown {
                    text = if text.is_empty() { "the agent did not say what it wants to change".into() }
                        else { format!("the agent did not say what it wants to change\n{text}") };
                }
                if !has_patch && tracked { text.push_str("\ntracked by snapshots"); }
                let role = event_role.and_then(|name| name.parse().ok()).or_else(|| role(&runtime["active"]["role"]))
                    .or_else(|| role(&runtime["active"]["assignment"]["role"])).unwrap_or(Role::Executor);
                let approvals = runtime["approvals"].as_str().unwrap_or("ask");
                let remember = if waiting["remember_path"].as_bool() == Some(true) {
                    Remember::Path
                } else if waiting["remember_read_dir"].as_str().is_some() {
                    Remember::ReadFolder
                } else if waiting["remember_commands"].as_bool() == Some(true) {
                    Remember::Commands
                } else {
                    Remember::None
                };
                Self { id, role, kind: Kind::Permission, title: format!("Approval · {} · approvals: {approvals}", role_name(role)),
                    note, text, options: Vec::new(), forward_reason: None, remember, scope_unknown, has_patch }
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
        let head_id = HEAD_ID.saturating_sub(pause.max(0).saturating_mul(4));
        if runtime["head_moved"].as_bool() == Some(true) && runtime["head_rewritten"].as_bool() == Some(true) {
            return Some(Self { id: head_id, role: Role::Coordinator, kind: Kind::Head, title: "Git HEAD moved outside frag".into(), note: String::new(),
                text: "The crew branch no longer contains the crew's last commit (reset or rebase), so adopting it \
                    would lose crew work. Switch back to the crew branch (clean tree only) or stop the crew.".into(),
                options: ["switch back", "stop"].map(String::from).into(), forward_reason: None, remember: Remember::None, scope_unknown: false, has_patch: false });
        }
        if runtime["head_moved"].as_bool() == Some(true) {
            return Some(Self { id: head_id, role: Role::Coordinator, kind: Kind::Head, title: "Git HEAD moved outside frag".into(), note: String::new(),
                text: "You committed or switched branches. Adopt the new HEAD of the crew branch and continue, \
                    switch back to the crew branch (clean tree only), or stop the crew.".into(),
                options: ["adopt", "switch back", "stop"].map(String::from).into(), forward_reason: None, remember: Remember::None, scope_unknown: false, has_patch: false });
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
            options: ["Wait for the reset", "Another model", "Another agent"].map(String::from).into(), forward_reason: None, remember: Remember::None, scope_unknown: false, has_patch: false })
    }

    /// The `/approvals` picker.
    pub fn approvals(current: &str) -> Self {
        Self { id: APPROVALS_ID, role: Role::Coordinator, kind: Kind::Approvals, title: format!("/approvals · now {current}"),
            note: "applies from each role’s next turn".into(), text: String::new(),
            options: ["auto", "ask", "bypass"].map(String::from).into(), forward_reason: None, remember: Remember::None, scope_unknown: false, has_patch: false }
    }

    pub fn description(&self) -> &str { &self.text }

    pub fn is_permission(&self) -> bool { self.kind == Kind::Permission }

    /// The card waits for an answer to an inbox request: typed text answers it.
    pub fn takes_answer(&self) -> bool { self.kind == Kind::Answer }

    pub fn permission_choices(&self) -> &[&'static str] {
        if self.scope_unknown { return &["Deny"]; }
        match self.remember {
            Remember::None => &["Deny", "Allow"],
            Remember::Path => &["Deny", "Allow", "Always for this path"],
            Remember::ReadFolder => &["Deny", "Allow", "Always read folder"],
            Remember::Commands => &["Deny", "Allow", "Always for session"],
        }
    }

    pub fn is_rate(&self) -> bool { self.kind == Kind::Rate }

    pub fn with_rate_context(&self, agent: Option<AgentKind>, quota: Option<&str>, task: Option<(i64, u32)>) -> Self {
        let mut card = self.clone();
        let quota = quota.map_or_else(String::new, |window| format!(" · {window}"));
        let task = task.map_or_else(String::new, |(ord, attempt)| if attempt > 1 {
            format!(" · task {ord}, try {attempt}")
        } else { format!(" · task {ord}") });
        if let Some(agent) = agent {
            card.text = card.text.replace("The agent", agent.name());
            card.note = [format!("{}{quota}{task}", agent.name()), card.note].into_iter()
                .filter(|text| !text.is_empty()).collect::<Vec<_>>().join(" · ");
        } else {
            card.note.push_str(&task);
        }
        card
    }

    pub fn with_rate_summary_in_body(&self) -> Self {
        let mut card = self.clone();
        card.text = format!("{}\n{}", card.note, card.text);
        card.note.clear();
        card
    }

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
    pub fn key(&self, key: KeyEvent, visible: u16) -> Option<Command> {
        if self.kind != Kind::Answer { return None; }
        self.pick(key).filter(|index| visible & (1 << index) != 0).map(|index| Command::Answer(self.options[index].clone()))
    }

    /// A digit on a console card: what the chosen option does.
    pub fn choice(&self, key: KeyEvent) -> Option<Choice> {
        let index = self.pick(key)?;
        Some(match (self.kind, index) {
            (Kind::Rate, 0) => Choice::Wait,
            (Kind::Rate, 1) => Choice::Model(self.role),
            (Kind::Rate, _) => Choice::Agent(self.role),
            (Kind::Head, _) => Choice::Command(Command::Head(match self.options[index].as_str() {
                "adopt" => HeadChoice::Adopt,
                "switch back" => HeadChoice::SwitchBack,
                _ => HeadChoice::Stop,
            }, HEAD_ID.saturating_sub(self.id) / 4)),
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
        let index = (c.to_digit(10)? + 9) as usize % 10;
        (index < self.options.len()).then_some(index)
    }

    pub fn footer(&self) -> Vec<(&str, &str, u8)> {
        let digits = ["", "1", "1-2", "1-3", "1-4", "1-5", "1-6", "1-7", "1-8", "1-9", "1-0"][self.options.len().min(10)];
        match self.kind {
            Kind::Permission => vec![("↑↓", "Scroll", 0), ("←→", "Choose", 0), ("enter", "Confirm", 0), ("tab", "Input", 2)],
            Kind::Rate => vec![("1", "Wait", 0), ("2", "Model", 0), ("3", "Agent", 0), ("tab", "Input", 1), ("esc", "Back", 0)],
            Kind::Approvals => vec![("↑↓", "Choose", 0), ("enter", "Apply", 0), ("pgup/dn", "Read", 0), ("esc", "Close", 0)],
            Kind::Answer => {
                let mut keys = vec![("pgup/dn", "Read", 0), ("enter", "Send answer", 0), ("F4", "Command", 0)];
                if !digits.is_empty() { keys.push((digits, "Option", 2)); }
                keys.push(("tab", "Panel", 2));
                keys
            }
            Kind::Head => vec![(digits, "Choose", 0), ("pgup/dn", "Read", 1)],
        }
    }

    pub fn lines(&self, width: u16, cap: usize, offset: usize, choice: usize) -> (Vec<Line<'static>>, View, super::selection::Document) {
        let width = usize::from(width).max(1);
        let wrap = |line: Line<'static>| super::ui::wrap_line(&line, width);
        let request = |text: &str| text.split('\n').filter(|_| !text.is_empty()).flat_map(|line| {
            wrap(Line::styled(escape_controls(line), theme::plain()))
        }).collect::<Vec<_>>();
        let mut view = View { id: self.id, width, ..View::default() };
        if self.is_permission() {
            let rows = permission_rows(&self.text, width, self.scope_unknown, self.has_patch);
            // Keep a dedicated row for the choices when there is room.
            let room = if cap >= 2 { cap - 1 } else { cap };
            view.total = rows.len();
            view.end = rows.len().saturating_sub(room.max(1));
            view.offset = offset.min(view.end);
            view.visible_end = (view.offset + room).min(rows.len());
            let document = super::selection::Document::lines(&rows);
            let mut shown = rows.into_iter().skip(view.offset).take(room).collect::<Vec<_>>();
            if cap >= 2 {
                let choices = self.permission_choices();
                let labels = choices.iter().enumerate().map(|(i, label)| Span::styled(format!(" {label} "),
                    if i == choice { theme::selected() } else { theme::plain() })).collect::<Vec<_>>();
                let line = Line::from(labels);
                shown.push(if line.width() <= width {
                    let mut x = 0;
                    for (i, span) in line.spans.iter().enumerate() {
                        view.buttons[i] = Some((x, shown.len(), span.width()));
                        x += span.width();
                    }
                    line
                } else {
                    if choices[choice].len() <= width { view.buttons[choice] = Some((0, shown.len(), choices[choice].len())); }
                    Line::styled(super::ui::head_fit(choices[choice], width), theme::selected())
                });
            }
            return (shown, view, document);
        }
        let mut rows = Vec::new();
        let mut options = Vec::new();
        let mut document = super::selection::Document::default();
        if self.is_approvals() {
            let descriptions = [
                "agents work inside their sandbox and ask nothing",
                "frag asks you before edits outside the folder and risky commands",
                "Bypass skips write approvals. Type bypass to confirm.",
            ];
            for (i, (name, description)) in self.options.iter().zip(descriptions).enumerate() {
                let start = rows.len();
                let style = if i == choice { theme::selected() } else { theme::plain() };
                rows.extend(wrap(Line::styled(format!("{} {} {name:<7}  {description}", if i == choice { "▌" } else { " " }, i + 1), style))
                    .into_iter().map(|mut line| {
                        line.spans.push(Span::styled(" ".repeat(width.saturating_sub(line.width())), style));
                        line
                    }));
                options.push((i, start, rows.len()));
            }
            let (_, start, next) = options[choice];
            view.end = next - start - 1;
            view.offset = if offset == 0 {
                let first_full_row = rows.len().saturating_sub(cap.max(1));
                options.iter().map(|(_, row, _)| *row).find(|row| *row >= first_full_row).unwrap_or(start).min(start)
            } else {
                start + offset.min(view.end)
            };
        } else {
            let mut compact = Vec::new();
            let digit = |i| (i + 1) % 10;
            for (i, option) in self.options.iter().take(10).enumerate() {
                if i > 0 { compact.push(Span::raw("   ")); }
                compact.push(Span::styled(format!("{} ", digit(i)), theme::key()));
                let label = if self.kind == Kind::Rate && i == 0 && width < 62 { "Wait" } else { option };
                compact.push(Span::raw(escape_controls(label)));
            }
            let compact = Line::from(compact);
            let compact_buttons = |view: &mut View, y| {
                let mut x = 0;
                for (i, pair) in compact.spans.chunks(3).enumerate() {
                    let width = pair[0].width() + pair[1].width();
                    view.buttons[i] = Some((x, y, width));
                    x += width + 3;
                }
            };
            let text = request(&self.text);
            document.extend(&text, 0);
            if self.takes_answer() {
                rows.extend(text);
            } else if compact.width() <= width && !self.options.is_empty() && cap > 0 {
                let room = cap - 1;
                view.end = text.len().saturating_sub(room.max(1));
                view.offset = offset.min(view.end);
                view.visible_end = (view.offset + room).min(text.len());
                let mut shown = text.into_iter().skip(view.offset).take(room).collect::<Vec<_>>();
                compact_buttons(&mut view, shown.len());
                shown.push(compact);
                return (shown, view, document);
            } else {
                rows.extend(text);
            }
            if !self.options.is_empty() && self.options.len() <= 10 && compact.width() <= width {
                options.extend((0..self.options.len()).map(|i| (i, rows.len(), rows.len() + 1)));
                compact_buttons(&mut view, rows.len());
                rows.push(compact);
            } else {
                for (i, option) in self.options.iter().enumerate() {
                    if i < 10 {
                        let start = rows.len();
                        rows.extend(wrap(Line::raw(format!("{} {}", digit(i), escape_controls(option)))));
                        options.push((i, start, rows.len()));
                    } else {
                        rows.extend(wrap(Line::raw(format!("  {option}"))));
                    }
                }
            }
            if let Some(reason) = self.forward_reason.as_ref().filter(|reason| !reason.is_empty()) {
                    rows.extend(wrap(Line::raw(format!("Coordinator: {reason}"))));
                }
            view.end = rows.len().saturating_sub(cap.max(1));
            view.offset = offset.min(view.end);
        }
        view.visible_end = (view.offset + cap).min(rows.len());
        for (index, start, end) in options {
            if let Some((x, y, w)) = view.buttons[index] {
                view.buttons[index] = (view.offset..view.visible_end).contains(&y).then(|| (x, y - view.offset, w));
            } else if (view.offset..view.visible_end).contains(&start) {
                view.buttons[index] = Some((0, start - view.offset, width));
            }
            if self.takes_answer() {
                if start < view.visible_end && view.offset < end && rows[start..end].iter().all(|row| row.width() <= width) {
                    view.option_rows[index] = Some((start, end));
                }
            } else if (view.offset..view.visible_end).contains(&start) {
                view.options |= 1 << index;
            }
        }
        let mut shown = rows.into_iter().skip(view.offset).take(cap).collect::<Vec<_>>();
        if self.takes_answer() && shown.len() < cap {
            shown.push(Line::styled(super::ui::head_fit("or type another answer below", width), theme::dim()));
        }
        (shown, view, document)
    }

}

fn escape_controls(text: &str) -> String {
    text.chars().flat_map(|c| if c.is_control() { c.escape_default().collect::<Vec<_>>() } else { vec![c] }).collect()
}

fn shorten_home_in_lines(text: &str, home: &Path) -> String {
    let home = home.to_string_lossy();
    if home.is_empty() { return text.to_owned(); }
    let prefix = format!("in {home}");
    text.split('\n').map(|line| {
        if let Some(rest) = line.strip_prefix(&prefix) && (rest.is_empty() || rest.starts_with('/')) {
            format!("in ~{rest}")
        } else {
            line.to_owned()
        }
    }).collect::<Vec<_>>().join("\n")
}

fn permission_rows(text: &str, width: usize, scope_unknown: bool, has_patch: bool) -> Vec<Line<'static>> {
    if text.is_empty() { return Vec::new(); }
    let wrap = |line: Line<'static>, limit: usize| super::ui::wrap_line(&line, limit);
    let mut rows = Vec::new();
    let mut rest = text;
    if scope_unknown {
        if let Some((first, tail)) = rest.split_once('\n') {
            rows.extend(wrap(Line::styled(escape_controls(first), theme::warn()), width));
            rest = tail;
        } else {
            return wrap(Line::styled(escape_controls(rest), theme::warn()), width);
        }
    }
    if has_patch {
        for line in rest.split('\n') {
            let line = escape_controls(line);
            let style = if line.starts_with('+') { theme::ok() }
                else if line.starts_with('-') { theme::err() } else { theme::plain() };
            rows.extend(wrap(Line::styled(line, style), width));
        }
        return rows;
    }
    let (header, body) = match rest.split_once("\n\n") {
        Some((head, body)) if !head.is_empty() && body.contains('\n') => (Some(head), body),
        _ => (None, rest),
    };
    if let Some(head) = header {
        for (i, line) in head.split('\n').enumerate() {
            let line = escape_controls(line);
            let style = if line.starts_with("BypassSandbox:") { theme::warn() }
                else if i == 0 && !line.starts_with("in ") { theme::bold() }
                else { theme::dim() };
            rows.extend(wrap(Line::styled(line, style), width));
        }
    }
    let body_lines: Vec<&str> = body.split('\n').collect();
    if width >= 36 && (header.is_some() || body_lines.len() >= 4) {
        let digits = body_lines.len().to_string().len().max(2);
        let gutter_width = digits + 3;
        let code_width = width.saturating_sub(gutter_width).max(1);
        let cont = format!("{:digits$} │ ", "");
        for (i, line) in body_lines.into_iter().enumerate() {
            let first = format!("{:>digits$} │ ", i + 1);
            let wrapped = wrap(Line::styled(escape_controls(line), theme::plain()), code_width);
            if wrapped.is_empty() {
                rows.push(Line::from(vec![Span::styled(first, theme::dim())]));
            } else {
                for (part, mut line) in wrapped.into_iter().enumerate() {
                    let prefix = if part == 0 { first.clone() } else { cont.clone() };
                    line.spans.insert(0, Span::styled(prefix, theme::dim()));
                    rows.push(line);
                }
            }
        }
    } else {
        for line in body_lines {
            rows.extend(wrap(Line::styled(escape_controls(line), theme::plain()), width));
        }
    }
    rows
}

fn unified_preview(patch: &str) -> Vec<String> {
    let (mut old, mut new) = (0usize, 0usize);
    let count = |range: &str| range.split_once(',').map_or(1, |(_, count)| count.parse().unwrap_or(0));
    patch.split_terminator('\n').filter_map(|line| {
        if let Some(header) = line.strip_prefix("@@ -")
            && let Some((old_range, after)) = header.split_once(" +")
            && let Some((new_range, _)) = after.split_once(" @@")
        {
            (old, new) = (count(old_range), count(new_range));
        } else if old > 0 || new > 0 {
            if line.starts_with(['-', ' ']) { old = old.saturating_sub(1); }
            if line.starts_with(['+', ' ']) { new = new.saturating_sub(1); }
        } else if line.starts_with("--- ") || line.starts_with("+++ ") {
            return None;
        }
        Some(line.to_owned())
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::{Card, Kind, Remember};
    use crate::crew::model::Role;

    #[test]
    fn card_rows_keep_grapheme_clusters_and_fit_display_cells() {
        let text = format!("{} 👩\u{200d}💻 日本語 {}", "#\u{fe0f}".repeat(9), "#\u{fe0f}".repeat(30));
        let card = Card { id: 1, role: Role::Coordinator, kind: Kind::Answer, title: "Title 👩\u{200d}💻 #\u{fe0f}".into(),
            note: String::new(), text, options: Vec::new(), forward_reason: None, remember: Remember::None, scope_unknown: false, has_patch: false };
        for width in [8u16, 13, 20] {
            for line in card.lines(width, 6, 0, 0).0 {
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
