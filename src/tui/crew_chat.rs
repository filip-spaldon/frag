use super::{crew_state::role_name, theme};
use crate::cli::{Ctx, truncate};
use crate::crew::{db, model::{Event, Role}};
use anyhow::Result;
use crossterm::event::KeyCode;
use ratatui::{Frame, layout::Rect, text::{Line, Span}, widgets::Paragraph};
use rusqlite::{OptionalExtension, params};
use std::{cell::RefCell, collections::HashMap};

/// Lines a long paste or report of the engine shows before `enter` opens the rest.
const FOLD: usize = 12;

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
    view: RefCell<View>,
}

/// What the last draw put where, in lines: the keys scroll by it.
#[derive(Default)]
struct View {
    /// Event ID, first line and line after the last one of each visible row.
    rows: Vec<(i64, usize, usize)>,
    height: usize,
    top: usize,
    /// Bring the selected row into view on the next draw (it was just expanded).
    reveal: bool,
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
    /// Row of the subagent run this line is nested in (itself on the subagent line).
    run: Option<usize>,
    /// On a subagent line: tool calls nested under it and the tokens it reported at its end.
    tools: usize,
    tokens: Option<u64>,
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
            let run = if event.kind == "subagent_start" { Some(self.rows.len()) }
                else { parent.and_then(|index| self.rows[index].run) };
            let label = match event.kind.as_str() {
                "turn" => {
                    if let Some(key) = event.payload["turn_key"].as_str() { self.turn_keys.insert(event.id, key.to_owned()); }
                    continue;
                }
                "tool_result" | "tool_output" => {
                    if let Some(index) = parent.filter(|&index| self.rows[index].event.kind == "subagent_start")
                        && let Some(tokens) = event.payload["tokens"].as_u64() { self.rows[index].tokens = Some(tokens); }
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
                    if event.kind == "tool_start" && let Some(index) = run { self.rows[index].tools += 1; }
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
            self.rows.push(ChatRow { event, label, depth, output: String::new(), sub, run, tools: 0, tokens: None });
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
            KeyCode::Up | KeyCode::PageUp | KeyCode::Down | KeyCode::PageDown | KeyCode::Home | KeyCode::End => self.scroll(key),
            KeyCode::Enter => {
                let row = self.selected.and_then(|id| self.visible().find(|row| row.event.id == id)).or_else(|| self.visible().next_back());
                self.expanded = match row {
                    Some(row) if self.expanded.as_ref().is_none_or(|(id, _)| *id != row.event.id) => {
                        let detail = self.full_text(ctx, sid, row)?;
                        Some((row.event.id, detail))
                    }
                    _ => None,
                };
                if let Some((id, _)) = &self.expanded {
                    self.selected = Some(*id);
                    self.view.get_mut().reveal = true;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Up and down go from row to row, and line by line through a row taller than the view.
    /// At the end the selection is dropped, so the Chat follows new rows again.
    fn scroll(&mut self, key: KeyCode) {
        let View { rows, height, top, .. } = self.view.get_mut();
        let Some(last) = rows.len().checked_sub(1) else { return };
        let (height, end) = (*height, rows[last].2);
        let bottom = end.saturating_sub(height);
        let at = self.selected.and_then(|id| rows.iter().position(|row| row.0 == id)).unwrap_or(last);
        let next = match key {
            KeyCode::Up if rows[at].1 < *top => { *top -= 1; at }
            KeyCode::Up => {
                let next = at.saturating_sub(1);
                if rows[next].1 < *top { *top = rows[next].1.max(rows[next].2.saturating_sub(height)); }
                next
            }
            KeyCode::Down if rows[at].2 > *top + height => { *top += 1; at }
            KeyCode::Down => {
                let next = (at + 1).min(last);
                if rows[next].2 > *top + height { *top = rows[next].1.min(rows[next].2.saturating_sub(height)); }
                next
            }
            KeyCode::PageUp => {
                *top = top.saturating_sub(height.saturating_sub(1).max(1));
                if *top == 0 { 0 } else { rows.iter().position(|row| row.2 > *top).unwrap_or(last) }
            }
            KeyCode::PageDown => {
                *top = (*top + height.saturating_sub(1).max(1)).min(bottom);
                rows.iter().rposition(|row| row.1 < *top + height).unwrap_or(last)
            }
            KeyCode::Home => { *top = 0; 0 }
            _ => { *top = bottom; last }
        };
        self.selected = (next < last || *top < bottom).then(|| rows[next].0);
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
        let width = usize::from(area.width).max(1);
        let mut view = self.view.borrow_mut();
        let mut lines = Vec::new();
        view.rows.clear();
        for (i, row) in rows.iter().enumerate() {
            let start = lines.len();
            lines.extend(self.row_lines(row, width, panel && i == current));
            view.rows.push((row.event.id, start, lines.len()));
        }
        let bottom = lines.len().saturating_sub(height);
        let (_, start, end) = view.rows[current];
        if self.selected.is_none() {
            view.top = bottom;
        } else if (view.reveal && end > view.top + height) || start >= view.top + height || end <= view.top {
            view.top = start.min(end.saturating_sub(height));
        }
        view.top = view.top.min(bottom);
        view.height = height;
        view.reveal = false;
        frame.render_widget(Paragraph::new(lines.into_iter().skip(view.top).take(height).collect::<Vec<_>>()), area);
    }

    /// One row: messages as whole text, a tool call as one line until `enter` opens it.
    fn row_lines(&self, row: &ChatRow, width: usize, selected: bool) -> Vec<Line<'static>> {
        let kind = row.event.kind.as_str();
        let indent = "  ".repeat(row.depth);
        let detail = self.expanded.as_ref().filter(|(id, _)| *id == row.event.id).map(|(_, detail)| detail.as_str());
        let detail = detail.map(|text| if row.output.is_empty() { text.to_owned() } else { format!("{text}\n{}", row.output) });
        let wrap = |text: &str, width: usize| text.lines()
            .flat_map(|line| super::ui::wrap_line(&Line::raw(line.to_owned()), width.max(1))).collect::<Vec<_>>();
        if matches!(kind, "tool_start" | "subagent_start" | "snapshot_tool" | "handoff") {
            let text = if kind == "subagent_start" {
                // "▸ Explore · what it does · 9 tools · 31k tok"
                let mut text = format!("{indent}▸ {}", row.label);
                if !row.event.text.is_empty() { text.push_str(&format!(" · {}", row.event.text)); }
                text.push_str(&format!(" · {} tool{}", row.tools, if row.tools == 1 { "" } else { "s" }));
                if let Some(tokens) = row.tokens {
                    text.push_str(&format!(" · {} tok", crate::usage::fmt_tokens(tokens.min(i64::MAX as u64) as i64)));
                }
                truncate(&text, width)
            } else { truncate(&format!("{indent}{}  {}", row.label, row.event.text), width) };
            let mut lines = vec![Line::styled(text, if selected { theme::selected() } else { theme::dim() })];
            if let Some(detail) = &detail { lines.extend(wrap(detail, width)); }
            return lines;
        }
        let style = if selected { theme::selected() } else {
            match kind {
                "user" => theme::you(),
                "message" => theme::key(),
                "question" | "permission" | "ask_user" | "paused" => theme::warn(),
                _ => theme::bold(),
            }
        };
        let mut lines = vec![Line::from(vec![Span::raw(indent), Span::styled(truncate(&row.label, width), style)])];
        // The text stands under its label, so every line of it has the full width.
        let mut text = wrap(detail.as_deref().unwrap_or(&row.event.text), width.saturating_sub(2));
        if detail.is_none() && text.len() > FOLD + 1 && !matches!(kind, "message" | "question" | "permission" | "ask_user") {
            let more = text.len() - FOLD;
            text.truncate(FOLD);
            text.push(Line::styled(format!("… {more} more lines · enter opens them"), theme::dim()));
        }
        // A short text goes on the line of its label.
        if let [only] = &text[..] && row.label.chars().count() + only.width() + 4 <= width {
            lines[0].spans.push(Span::raw("  "));
            lines[0].spans.extend(text.remove(0).spans);
        }
        lines.extend(text.into_iter().map(|mut line| { line.spans.insert(0, Span::raw("  ")); line }));
        lines
    }
}
