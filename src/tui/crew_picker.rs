//! Shared live picker for role changes in crew dialogs and the console.

use super::{app::text_edit, theme, ui};
use crate::{live::{ModelInfo, State}, model::AgentKind};
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{Frame, layout::Rect, text::{Line, Span}, widgets::{Clear, Paragraph}};

#[derive(Clone, Copy)]
pub(super) enum Kind { Agent, Model, Effort }

pub(super) enum Choice {
    Agent(AgentKind),
    Model { id: String, effort: String },
    Effort(String),
}

pub(super) enum Action { Keep, Cancel, Retry(AgentKind), Apply(Choice) }

pub(super) struct Data<'a> {
    pub catalog: &'a State<Vec<ModelInfo>>,
    pub agents: &'a [AgentKind],
    pub quotas: &'a [(AgentKind, String)],
}

pub(super) struct Picker {
    label: String,
    agent: AgentKind,
    model: String,
    effort: String,
    kind: Kind,
    /// Choosing a model with efforts opens a second step before applying either value.
    pending: Option<String>,
    filter: String,
    index: Option<usize>,
}

enum Row<'a> { Agent(AgentKind), Model(&'a ModelInfo), Effort(&'a str) }

pub(super) fn find_model<'a>(models: &'a [ModelInfo], value: &str) -> Option<&'a ModelInfo> {
    let default = || models.iter().find(|model| model.default);
    if value.is_empty() { return default(); }
    models.iter().find(|model| model.id == value)
        .or_else(|| models.iter().find(|model| model.resolved == value))
        .or_else(|| (value == "default").then(default).flatten())
}

pub(super) fn model_name(model: &ModelInfo) -> &str {
    if model.resolved.is_empty() { &model.id } else { &model.resolved }
}

pub(super) fn valid_effort<'a>(model: &'a ModelInfo, current: &'a str) -> &'a str {
    if model.efforts.iter().any(|effort| effort == current) { return current; }
    model.default_effort.as_deref().filter(|effort| model.efforts.iter().any(|e| e == effort))
        .or_else(|| model.efforts.first().map(String::as_str)).unwrap_or_default()
}

pub(super) fn quota_spans(agent: AgentKind, quotas: &[(AgentKind, String)]) -> Vec<Span<'static>> {
    let value = quotas.iter().find(|(kind, _)| *kind == agent).map_or("unavailable", |(_, value)| value);
    let mut spans = theme::agent_codes(&[agent]);
    spans.push(Span::styled(format!(" {value}"), if value.ends_with('%') { theme::plain() } else { theme::dim() }));
    spans
}

pub(super) fn keys(pairs: &[(&str, &str)]) -> Line<'static> {
    key_line(pairs, "   ")
}

pub(super) fn key_line(pairs: &[(&str, &str)], gap: &'static str) -> Line<'static> {
    let mut spans = Vec::new();
    for (key, label) in pairs {
        if !spans.is_empty() { spans.push(Span::raw(gap)); }
        spans.push(Span::styled((*key).to_owned(), theme::key()));
        spans.push(Span::raw(format!(" {label}")));
    }
    Line::from(spans)
}

impl Picker {
    pub(super) fn new(kind: Kind, label: &str, agent: AgentKind, model: &str, effort: &str) -> Self {
        Self {
            label: label.into(), agent, model: model.into(), effort: effort.into(), kind,
            pending: None, filter: String::new(), index: None,
        }
    }

    pub(super) fn agent(&self) -> AgentKind { self.agent }

    fn kind(&self) -> Kind {
        if self.pending.is_some() { Kind::Effort } else { self.kind }
    }

    fn rows<'a>(&self, data: &'a Data<'a>) -> (Vec<Row<'a>>, usize) {
        let filter = self.filter.to_lowercase();
        let mut selected = 0;
        let mut rows = Vec::new();
        if matches!(self.kind(), Kind::Agent) {
            for &agent in data.agents.iter().filter(|agent| agent.name().to_lowercase().contains(&filter)) {
                if agent == self.agent { selected = rows.len(); }
                rows.push(Row::Agent(agent));
            }
        } else if let State::Ready(models, _) = data.catalog {
            let model = find_model(models, self.pending.as_deref().unwrap_or(&self.model));
            if matches!(self.kind(), Kind::Model) {
                for offered in models.iter().filter(|m| [&m.id, &m.resolved, &m.name, &m.description]
                    .iter().any(|value| value.to_lowercase().contains(&filter))) {
                    if model.is_some_and(|m| m.id == offered.id) { selected = rows.len(); }
                    rows.push(Row::Model(offered));
                }
            } else if let Some(model) = model {
                let current = valid_effort(model, &self.effort);
                for effort in model.efforts.iter().filter(|effort| effort.to_lowercase().contains(&filter)) {
                    if effort == current { selected = rows.len(); }
                    rows.push(Row::Effort(effort));
                }
            }
        }
        let selected = self.index.unwrap_or(selected).min(rows.len().saturating_sub(1));
        (rows, selected)
    }

    pub(super) fn key(&mut self, key: KeyEvent, data: Data<'_>) -> Action {
        match key.code {
            KeyCode::Esc => return Action::Cancel,
            KeyCode::Char('r') if !matches!(self.kind(), Kind::Agent) && matches!(data.catalog, State::Unavailable(_)) =>
                return Action::Retry(self.agent),
            _ => {}
        }
        let (rows, at) = self.rows(&data);
        match key.code {
            KeyCode::Down | KeyCode::Tab if !rows.is_empty() => self.index = Some((at + 1) % rows.len()),
            KeyCode::Up | KeyCode::BackTab if !rows.is_empty() => self.index = Some((at + rows.len() - 1) % rows.len()),
            KeyCode::PageDown => self.index = Some((at + 5).min(rows.len().saturating_sub(1))),
            KeyCode::PageUp => self.index = Some(at.saturating_sub(5)),
            KeyCode::Enter => match rows.get(at) {
                Some(Row::Agent(agent)) => return Action::Apply(Choice::Agent(*agent)),
                Some(Row::Model(model)) if model.efforts.is_empty() =>
                    return Action::Apply(Choice::Model { id: model.id.clone(), effort: String::new() }),
                Some(Row::Model(model)) => {
                    // Preserve the current effort only when reselecting the same model.
                    self.effort = self.preview_effort(model, data.catalog).to_owned();
                    self.pending = Some(model.id.clone());
                    self.filter.clear();
                    self.index = model.efforts.iter().position(|effort| effort == &self.effort);
                }
                Some(Row::Effort(effort)) => return Action::Apply(match &self.pending {
                    Some(model) => Choice::Model { id: model.clone(), effort: (*effort).into() },
                    None => Choice::Effort((*effort).into()),
                }),
                None => {}
            },
            _ => if text_edit(&mut self.filter, key) { self.index = None; },
        }
        Action::Keep
    }

    fn preview_effort<'a>(&'a self, model: &'a ModelInfo, catalog: &State<Vec<ModelInfo>>) -> &'a str {
        let current = match catalog {
            State::Ready(models, _) if find_model(models, &self.model).is_some_and(|m| m.id == model.id) => &self.effort,
            _ => "",
        };
        valid_effort(model, current)
    }

    /// Draw within the given layout region. A dialog can pass the whole terminal, while a
    /// console can pass just its card area.
    pub(super) fn draw(&self, frame: &mut Frame, area: Rect, data: Data<'_>) {
        let (rows, selected) = self.rows(&data);
        let width = area.width.min(102);
        let mut note = match (self.kind(), data.catalog) {
            (Kind::Agent, _) => "enabled agents · 5h quota".into(),
            (_, State::Loading) => format!("asking {}…", self.agent.name()),
            (_, State::Unavailable(reason)) => format!("unavailable · {reason}"),
            (Kind::Model, _) => "effort follows the model · type to narrow".into(),
            (Kind::Effort, _) => match data.catalog {
                State::Ready(models, _) => find_model(models, self.pending.as_deref().unwrap_or(&self.model))
                    .map_or_else(|| "model not offered".into(), |model| if model.efforts.is_empty() {
                        format!("{} · no effort setting", model_name(model))
                    } else { model_name(model).into() }),
                _ => String::new(),
            },
        };
        if !self.filter.is_empty() { note = format!("Filter › {}▏   {note}", self.filter); }
        let width_inside = usize::from(width.saturating_sub(4));
        let note = ui::wrap_line(&Line::styled(note, theme::dim()), width_inside.max(1));
        let shown_note = note.len().min(usize::from(area.height.saturating_sub(4)));
        let height = area.height.min((3 + shown_note + rows.len().clamp(1, 12)) as u16);
        let rect = Rect::new(area.x + (area.width - width) / 2, area.y + (area.height - height) / 2, width, height);
        let title = match self.kind() {
            Kind::Agent => format!("Agent for {}", self.label),
            Kind::Model => format!("Model for {} · {}", self.label, self.agent.name()),
            Kind::Effort => format!("Effort for {} · {}", self.label, self.agent.name()),
        };
        let block = ui::pane(&title, true);
        let inner = block.inner(rect);
        frame.render_widget(Clear, rect);
        frame.render_widget(block, rect);

        let mut lines: Vec<_> = note.into_iter().take(shown_note).collect();
        let room = usize::from(inner.height.saturating_sub(1)).saturating_sub(lines.len());
        let start = selected.saturating_sub(room.saturating_sub(1));
        for (i, row) in rows.iter().enumerate().skip(start).take(room) {
            let mut spans = vec![Span::raw(if i == selected { "▌ " } else { "  " })];
            match row {
                Row::Agent(agent) => {
                    spans.push(Span::styled(format!("{:<10}", agent.name()), theme::agent(*agent)));
                    spans.extend(quota_spans(*agent, data.quotas));
                }
                Row::Model(model) => {
                    let effort = self.preview_effort(model, data.catalog);
                    spans.push(Span::raw(model_name(model).to_owned()));
                    if !effort.is_empty() {
                        spans.push(Span::raw(" · "));
                        spans.push(Span::styled(effort.to_owned(), theme::effort(effort)));
                    }
                    if model.default { spans.push(Span::styled("   default", theme::dim())); }
                    if !model.description.is_empty() { spans.push(Span::styled(format!("   {}", model.description), theme::dim())); }
                }
                Row::Effort(effort) => spans.push(Span::styled((*effort).to_owned(), theme::effort(effort))),
            }
            let mut line = Line::from(spans);
            if i == selected {
                for span in &mut line.spans { span.style = span.style.patch(theme::selected()); }
            }
            lines.push(line);
        }
        if rows.is_empty() && room > 0 && !self.filter.is_empty() {
            lines.push(Line::styled("No matches", theme::dim()));
        }
        if inner.height == 0 { return; }
        frame.render_widget(Paragraph::new(lines), Rect { height: inner.height - 1, ..inner });
        let footer = if matches!(data.catalog, State::Unavailable(_)) && !matches!(self.kind(), Kind::Agent) {
            keys(&[("r", "Retry"), ("esc", "Cancel")])
        } else if rows.is_empty() {
            keys(&[("esc", "Cancel")])
        } else {
            let enter = if matches!(rows.get(selected), Some(Row::Model(model)) if !model.efforts.is_empty()) {
                "Choose effort"
            } else { "Apply" };
            keys(&[("↑↓", "Choose"), ("enter", enter), ("esc", "Cancel")])
        };
        frame.render_widget(Paragraph::new(footer), Rect { y: inner.bottom() - 1, height: 1, ..inner });
    }
}
