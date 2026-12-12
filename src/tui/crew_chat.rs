use super::{crew_state::role_name, theme};
use crate::cli::{Ctx, truncate};
use crate::crew::{db, model::{Event, Role}};
use anyhow::Result;
use crossterm::event::KeyCode;
use ratatui::{Frame, layout::Rect, text::Line, widgets::Paragraph};
use rusqlite::{OptionalExtension, params};
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct Chat {
    cursor: i64,
    selected: Option<i64>,
    expanded: Option<(i64, String)>,
    filter: Filter,
    rows: Vec<ChatRow>,
    tools: HashMap<i64, usize>,
    questions: HashMap<i64, Role>,
    turn_keys: HashMap<i64, String>,
}

/// What `f` narrows the Chat to: one role, or one subagent (its line and what runs under it).
#[derive(Clone, Default, PartialEq)]
enum Filter {
    #[default]
    All,
    Role(Role),
    Subagent(String),
}

struct ChatRow {
    event: Event,
    label: String,
    depth: usize,
    output: String,
    /// The subagent this line belongs to (its own name on the subagent line).
    sub: Option<String>,
}

impl Chat {
    pub fn refresh(&mut self, ctx: &Ctx, sid: &str) -> Result<()> {
        for event in db::events_after(&ctx.store.conn, sid, self.cursor)? {
            self.cursor = event.id;
            let role = event.role.map_or("Crew", role_name);
            let request = event.payload["question_id"].as_i64().or_else(|| event.payload.as_i64());
            let asker = request.and_then(|id| self.questions.get(&id)).copied().map(role_name);
            let parent = event.parent_id.and_then(|id| self.tools.get(&id)).copied();
            let depth = parent.map_or(0, |index| self.rows[index].depth + 1).min(8);
            let name = event.payload["name"].as_str().unwrap_or("Tool");
            let sub = if event.kind == "subagent_start" { Some(name.to_owned()) }
                else { parent.and_then(|index| self.rows[index].sub.clone()) };
            let label = match event.kind.as_str() {
                "turn" => {
                    if let Some(key) = event.payload["turn_key"].as_str() { self.turn_keys.insert(event.id, key.to_owned()); }
                    continue;
                }
                "tool_result" | "tool_output" => {
                    if let Some(index) = parent {
                        let output = &mut self.rows[index].output;
                        if output.len() < 32_000 {
                            if event.kind == "tool_result" && !output.is_empty() { output.push('\n'); }
                            output.push_str(&event.text);
                        }
                    }
                    continue;
                }
                "cost" | "before_edit" | "file_change" | "snapshot_result" | "snapshot_diff" => continue,
                "plan" if event.payload["snapshot"] == true => continue,
                "snapshot_tool" => format!("{role} · Tool"),
                "tool_start" | "subagent_start" => {
                    self.tools.insert(event.id, self.rows.len());
                    format!("{role} · {name}")
                }
                "user" => "You".into(),
                "memory_pass" | "memory_error" => "Crew".into(),
                "message" => role.into(),
                "question" | "permission" => {
                    if let Some((id, role)) = request.zip(event.role) { self.questions.insert(id, role); }
                    format!("{role} asks")
                }
                "ask_user" => match asker.filter(|name| *name != "Coordinator") {
                    Some(name) => format!("{name} asks · via Coordinator"),
                    None => "Coordinator asks".into(),
                },
                "answer" if event.payload["answered_by"] == "coordinator" =>
                    format!("Coordinator answered {} (without you)", asker.unwrap_or("the question")),
                "answer" | "permission_answer" => format!("You answered {}", asker.unwrap_or("the crew")),
                "handoff" => format!("{role} · tool"),
                kind => format!("{role} · {}", kind.replace('_', " ")),
            };
            self.rows.push(ChatRow { event, label, depth, output: String::new(), sub });
        }
        Ok(())
    }

    fn visible(&self) -> impl DoubleEndedIterator<Item = &ChatRow> {
        self.rows.iter().filter(|row| match &self.filter {
            Filter::All => true,
            Filter::Role(role) => row.event.role == Some(*role),
            Filter::Subagent(name) => row.sub.as_ref() == Some(name),
        })
    }

    pub fn label(&self) -> String {
        match &self.filter {
            Filter::All => "1 Chat".into(),
            Filter::Role(role) => format!("1 Chat ({})", role_name(*role)),
            Filter::Subagent(name) => format!("1 Chat (▸ {name})"),
        }
    }

    /// The next filter: all, each role, each subagent seen so far, all.
    fn next_filter(&self) -> Filter {
        let mut names = self.rows.iter().filter_map(|row| row.sub.clone()).collect::<Vec<_>>();
        names.sort();
        names.dedup();
        match &self.filter {
            Filter::All => Filter::Role(Role::Coordinator),
            Filter::Role(role) => match Role::ALL.iter().position(|candidate| candidate == role).and_then(|i| Role::ALL.get(i + 1)) {
                Some(next) => Filter::Role(*next),
                None => names.into_iter().next().map_or(Filter::All, Filter::Subagent),
            },
            Filter::Subagent(name) => names.into_iter().find(|candidate| candidate > name).map_or(Filter::All, Filter::Subagent),
        }
    }

    pub fn key(&mut self, ctx: &Ctx, sid: &str, key: KeyCode) -> Result<()> {
        match key {
            KeyCode::Char('f') => {
                self.filter = self.next_filter();
                self.selected = None;
                self.expanded = None;
            }
            KeyCode::Up | KeyCode::PageUp | KeyCode::Down | KeyCode::PageDown | KeyCode::Home | KeyCode::End => {
                let rows = self.visible().map(|row| row.event.id).collect::<Vec<_>>();
                let last = rows.len().saturating_sub(1);
                let current = self.selected.and_then(|id| rows.iter().position(|row| *row == id)).unwrap_or(last);
                let index = match key {
                    KeyCode::Up => current.saturating_sub(1),
                    KeyCode::PageUp => current.saturating_sub(10),
                    KeyCode::Down => (current + 1).min(last),
                    KeyCode::PageDown => (current + 10).min(last),
                    KeyCode::Home => 0,
                    _ => last,
                };
                self.selected = (index < last).then(|| rows[index]);
                self.expanded = None;
            }
            KeyCode::Enter => {
                let row = self.selected.and_then(|id| self.visible().find(|row| row.event.id == id)).or_else(|| self.visible().next_back());
                self.expanded = match row {
                    Some(row) if self.expanded.as_ref().is_none_or(|(id, _)| *id != row.event.id) => {
                        let detail = self.full_text(ctx, sid, row)?;
                        Some((row.event.id, detail))
                    }
                    _ => None,
                };
            }
            _ => {}
        }
        Ok(())
    }

    fn full_text(&self, ctx: &Ctx, sid: &str, row: &ChatRow) -> Result<String> {
        let event = &row.event;
        let mut detail = event.text.clone();
        if event.kind == "message" && detail.len() >= 15_997
            && let Some(key) = event.parent_id.and_then(|id| self.turn_keys.get(&id))
            && let Some(role) = event.role
        {
            // Long messages keep their complete bounded text in the role's transcript.
            let prefix = format!("{key}:%");
            let visible = detail.strip_suffix('…').unwrap_or(&detail);
            detail = ctx.store.conn.query_row(
                "SELECT i.text FROM crew_roles r JOIN segments g ON g.session_id=r.role_session_id
                 JOIN items i ON i.segment_id=g.id WHERE r.session_id=?1 AND r.role=?2
                 AND i.kind='assistant' AND i.source_ref LIKE ?3 AND substr(i.text,1,length(?4))=?4 ORDER BY i.ord LIMIT 1",
                params![sid, role.to_string(), prefix, visible], |r| r.get(0),
            ).optional()?.unwrap_or(detail);
        }
        if event.kind == "handoff" && let Some(id) = event.payload.as_i64() {
            let args: Option<String> = ctx.store.conn.query_row(
                "SELECT payload_json FROM crew_inbox WHERE session_id=?1 AND id=?2",
                params![sid, id], |r| r.get(0),
            ).optional()?;
            if let Some(args) = args { detail.push_str(&format!("\n{args}")); }
        }
        Ok(detail)
    }

    pub fn draw(&self, frame: &mut Frame, area: Rect, panel: bool) {
        let height = usize::from(area.height);
        let rows: Vec<_> = self.visible().collect();
        if rows.is_empty() {
            let text = if self.filter == Filter::All { "Send a message to start." } else { "No messages for this filter." };
            frame.render_widget(Paragraph::new(text), area);
            return;
        }
        let current = self.selected.and_then(|id| rows.iter().position(|r| r.event.id == id)).unwrap_or(rows.len() - 1);
        let width = usize::from(area.width);
        let expanded = self.expanded.as_ref().and_then(|(id, detail)| {
            let row = rows.iter().find(|row| row.event.id == *id)?;
            let detail = if row.output.is_empty() { detail.clone() } else { format!("{detail}\n{}", row.output) };
            Some(detail.lines().flat_map(|line| super::ui::wrap_line(&Line::raw(line.to_owned()), width.max(1))).take(height.saturating_sub(1)).collect::<Vec<_>>())
        }).unwrap_or_default();
        let room = height.saturating_sub(expanded.len().min(height.saturating_sub(1))).max(1);
        let end = (current + 1).max(room.min(rows.len()));
        let mut lines = Vec::new();
        for (i, row) in rows.iter().enumerate().take(end).skip(end.saturating_sub(room)) {
            let text = format!("{}{}  {}", "  ".repeat(row.depth), row.label, row.event.text);
            lines.push(Line::styled(truncate(&text, width),
                if panel && i == current { theme::selected() } else { theme::plain() }));
            if self.expanded.as_ref().is_some_and(|(id, _)| row.event.id == *id) {
                lines.extend(expanded.iter().take(height.saturating_sub(1)).cloned());
            }
        }
        frame.render_widget(Paragraph::new(lines), area);
    }
}
