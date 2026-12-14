//! Shared live picker for role changes in crew dialogs and the console.

use super::mouse::{self, Target};
use super::{crew_input::{self, Input}, crew_quota::{self, Quotas}, theme, ui};
use crate::{live::{ModelInfo, State}, model::AgentKind};
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{Frame, layout::Rect, style::Style, text::{Line, Span}, widgets::{Clear, Paragraph}};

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
    pub quotas: &'a Quotas,
    /// What the console knows about the agents; empty in the dialogs.
    pub hints: &'a [AgentHint],
}

pub(super) struct AgentHint {
    pub agent: AgentKind,
    /// The model and effort the role gets with this agent.
    pub profile: String,
    /// A Tester or Reviewer with this agent has the Executor's vendor.
    pub same_vendor: bool,
    /// The agent's usage limit stops a role now.
    pub limit: Option<String>,
}

pub(super) struct Picker {
    label: String,
    agent: AgentKind,
    model: String,
    effort: String,
    kind: Kind,
    /// Choosing a model with efforts opens a second step before applying either value.
    pending: Option<String>,
    filter: Input,
    selected: std::cell::RefCell<Option<(String, String)>>,
    /// Why the list opened by itself: the typed value is not offered.
    notice: Option<String>,
    generation: std::cell::Cell<Option<Option<i64>>>,
    details: Option<usize>,
    detail_end: std::cell::Cell<usize>,
}

enum Row<'a> { Agent(AgentKind), Model(&'a ModelInfo), Effort(&'a str, &'a str) }

impl Row<'_> {
    fn key(&self) -> (&str, &str) {
        match self {
            Self::Agent(agent) => (agent.as_str(), ""),
            Self::Model(model) => (&model.id, ""),
            Self::Effort(model, effort) => (model, effort),
        }
    }

    fn selection(&self) -> (String, String) {
        let (id, effort) = self.key();
        (id.to_owned(), effort.to_owned())
    }
}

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

/// The model as the agent names it now, the effort it takes, and how to show the model.
pub(super) fn shown_model(catalog: &State<Vec<ModelInfo>>, model: &str, effort: &str) -> (String, String, Style) {
    match catalog {
        State::Ready(models, _) => match find_model(models, model) {
            Some(m) => (model_name(m).into(), valid_effort(m, effort).into(), theme::plain()),
            None => (format!("{} not offered", if model.is_empty() { "default" } else { model }), effort.into(), theme::warn()),
        },
        _ => (model.into(), effort.into(), theme::plain()),
    }
}

pub(super) fn asking(agent: AgentKind) -> String { format!("asking {}…", agent.name()) }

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

fn generation(catalog: &State<Vec<ModelInfo>>) -> Option<i64> {
    match catalog { State::Ready(_, at) => Some(*at), _ => None }
}

pub(super) fn can_retry(catalog: &State<Vec<ModelInfo>>) -> bool {
    matches!(catalog, State::Unavailable(_)) || matches!(catalog, State::Ready(models, _) if models.is_empty())
}

impl Picker {
    pub(super) fn new(kind: Kind, label: &str, agent: AgentKind, model: &str, effort: &str) -> Self {
        Self {
            label: label.into(), agent, model: model.into(), effort: effort.into(), kind,
            pending: None, filter: Input::default(), selected: Default::default(), notice: None, generation: Default::default(), details: None, detail_end: Default::default(),
        }
    }

    pub(super) fn with_catalog(self, catalog: &State<Vec<ModelInfo>>) -> Self {
        self.generation.set(Some(generation(catalog)));
        self
    }

    pub(super) fn filtered(mut self, value: &str, notice: Option<String>) -> Self {
        self.filter = value.into();
        self.notice = notice;
        self
    }

    pub(super) fn filtering(&self) -> bool { self.details.is_none() }

    pub(super) fn agent(&self) -> AgentKind { self.agent }

    fn kind(&self) -> Kind {
        if self.pending.is_some() { Kind::Effort } else { self.kind }
    }

    fn rows<'a>(&self, data: &'a Data<'a>) -> (Vec<Row<'a>>, Option<usize>) {
        let filter = self.filter.to_lowercase();
        let mut selected = 0;
        let mut rows = Vec::new();
        if matches!(self.kind(), Kind::Agent) {
            for &agent in data.agents.iter().filter(|agent| agent.name().to_lowercase().contains(&filter) || agent.as_str().contains(&filter)) {
                if agent == self.agent { selected = rows.len(); }
                rows.push(Row::Agent(agent));
            }
            // An agent at its limit is the one to leave: start on the best other one.
            let hint = |agent: AgentKind| data.hints.iter().find(|hint| hint.agent == agent);
            if hint(self.agent).is_some_and(|hint| hint.limit.is_some()) {
                selected = (0..rows.len()).min_by_key(|&i| {
                    let Row::Agent(agent) = rows[i] else { return (true, true) };
                    hint(agent).map_or((false, false), |hint| (hint.limit.is_some(), hint.same_vendor))
                }).unwrap_or(0);
            }
        } else if let State::Ready(models, _) = data.catalog {
            let model = match &self.pending {
                Some(id) => models.iter().find(|model| model.id == *id),
                None => find_model(models, &self.model),
            };
            if matches!(self.kind(), Kind::Model) {
                let exact = (!filter.is_empty()).then(|| find_model(models, &self.filter)).flatten();
                for offered in models.iter().filter(|m| exact.is_some_and(|exact| exact.id == m.id)
                    || [&m.id, &m.resolved, &m.name, &m.description].iter().any(|value| value.to_lowercase().contains(&filter))) {
                    if exact.or(model).is_some_and(|m| m.id == offered.id) { selected = rows.len(); }
                    rows.push(Row::Model(offered));
                }
            } else if let Some(model) = model {
                let current = valid_effort(model, &self.effort);
                for effort in model.efforts.iter().filter(|effort| effort.to_lowercase().contains(&filter)) {
                    if effort == current { selected = rows.len(); }
                    rows.push(Row::Effort(&model.id, effort));
                }
            }
        }
        let selected = match self.selected.borrow().as_ref() {
            Some((id, effort)) => rows.iter().position(|row| row.key() == (id.as_str(), effort.as_str())),
            None => (!rows.is_empty()).then_some(selected),
        };
        (rows, selected)
    }

    pub(super) fn key(&mut self, key: KeyEvent, data: Data<'_>) -> Action {
        match key.code {
            KeyCode::Esc => return Action::Cancel,
            KeyCode::F(2) => {
                self.details = self.details.is_none().then_some(0);
                return Action::Keep;
            }
            KeyCode::Char('r') if !matches!(self.kind(), Kind::Agent) && can_retry(data.catalog) =>
                return Action::Retry(self.agent),
            _ => {}
        }
        let next = generation(data.catalog);
        let refreshed = self.generation.replace(Some(next)).is_some_and(|previous| previous != next);
        if let Some(at) = self.details.as_mut() {
            match key.code {
                KeyCode::Up | KeyCode::PageUp => *at = at.saturating_sub(1),
                KeyCode::Down | KeyCode::PageDown => *at = at.saturating_add(1).min(self.detail_end.get()),
                _ => {}
            }
            return Action::Keep;
        }
        if refreshed && !matches!(self.kind(), Kind::Agent) && key.code == KeyCode::Enter {
            self.notice = Some("Catalog updated · confirm a live row".into());
            return Action::Keep;
        }
        let (rows, at) = self.rows(&data);
        match key.code {
            KeyCode::Down | KeyCode::Tab if !rows.is_empty() =>
                *self.selected.get_mut() = Some(rows[at.map_or(0, |at| (at + 1) % rows.len())].selection()),
            KeyCode::Up | KeyCode::BackTab if !rows.is_empty() =>
                *self.selected.get_mut() = Some(rows[at.map_or(rows.len() - 1, |at| (at + rows.len() - 1) % rows.len())].selection()),
            KeyCode::PageDown if !rows.is_empty() =>
                *self.selected.get_mut() = Some(rows[at.map_or(0, |at| (at + 5).min(rows.len() - 1))].selection()),
            KeyCode::PageUp if !rows.is_empty() =>
                *self.selected.get_mut() = Some(rows[at.map_or(0, |at| at.saturating_sub(5))].selection()),
            KeyCode::Enter => match at.and_then(|at| rows.get(at)) {
                Some(Row::Agent(agent)) => return Action::Apply(Choice::Agent(*agent)),
                Some(Row::Model(model)) if model.efforts.is_empty() =>
                    return Action::Apply(Choice::Model { id: model.id.clone(), effort: String::new() }),
                Some(Row::Model(model)) => {
                    // Preserve the current effort only when reselecting the same model.
                    self.effort = self.preview_effort(model, data.catalog).to_owned();
                    self.pending = Some(model.id.clone());
                    self.filter.clear();
                    self.notice = None;
                    *self.selected.get_mut() = Some((model.id.clone(), self.effort.clone()));
                }
                Some(Row::Effort(_, effort)) => return Action::Apply(match &self.pending {
                    Some(model) => Choice::Model { id: model.clone(), effort: (*effort).into() },
                    None => Choice::Effort((*effort).into()),
                }),
                None => {}
            },
            _ => if self.filter.key_line(key) { *self.selected.get_mut() = None; self.notice = None; },
        }
        Action::Keep
    }

    pub(super) fn paste(&mut self, text: &str) {
        if self.details.is_none() && self.filter.paste(text, false) {
            *self.selected.get_mut() = None;
            self.notice = None;
        }
    }

    pub(super) fn select(&mut self, selection: (String, String)) {
        *self.selected.get_mut() = Some(selection);
    }

    pub(super) fn place(&mut self, at: usize) { self.filter.place(at); }

    pub(super) fn controls(&self, area: Rect, data: &Data<'_>, lines: &[Line], cursor: Option<usize>) {
        if self.details.is_some() {
            mouse::hit(area, Target::Wheel);
            return;
        }
        let (rows, selected) = self.rows(data);
        let at = selected.unwrap_or(0);
        mouse::hit(area, Target::Step((at > 0).then_some(KeyCode::Up), (at + 1 < rows.len()).then_some(KeyCode::Down)));
        if let Some(col) = cursor { self.filter.mouse_line(mouse::row(area, 0), col); }
        let first = lines.iter().position(|line| line.spans.first().is_some_and(|s| matches!(s.content.as_ref(), "▌ " | "  ")));
        if let Some(y) = first {
            let count = lines.len() - y;
            let start = (at + 1).saturating_sub(count);
            for (i, entry) in rows.iter().skip(start).take(count).enumerate() {
                mouse::hit(mouse::row(area, y + i), Target::Pick(entry.selection()));
            }
        }
    }

    fn filter_line(&self, width: usize) -> (Line<'static>, Option<usize>) {
        self.filter.line(Line::styled("Filter › ", theme::key()), width, theme::plain(), true)
    }

    fn preview_effort<'a>(&'a self, model: &'a ModelInfo, catalog: &State<Vec<ModelInfo>>) -> &'a str {
        let current = match catalog {
            State::Ready(models, _) if find_model(models, &self.model).is_some_and(|m| m.id == model.id) => &self.effort,
            _ => "",
        };
        valid_effort(model, current)
    }

    /// What the rows need explained: a refused value, the typed filter, the catalog's state.
    fn status(&self, data: &Data<'_>) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        if let Some(notice) = &self.notice { lines.push(Line::styled(notice.clone(), theme::warn())); }
        if !matches!(self.kind(), Kind::Agent) {
            match data.catalog {
                State::Loading => lines.push(Line::styled(asking(self.agent), theme::dim())),
                State::Unavailable(reason) => lines.push(Line::styled(format!("unavailable · {reason}"), theme::dim())),
                State::Ready(models, _) if models.is_empty() => lines.push(Line::styled("unavailable · agent offers no models", theme::dim())),
                State::Ready(..) => {}
            }
        }
        lines
    }

    /// What the list holds, for the edge of its pane with `room` cells.
    fn note(&self, data: &Data<'_>, room: usize) -> String {
        match (self.kind(), data.catalog) {
            (Kind::Agent, _) if data.hints.iter().any(|hint| hint.same_vendor) => "a different vendor than the Executor".into(),
            (Kind::Agent, _) => "enabled agents · live quota".into(),
            (Kind::Model, State::Ready(..)) => {
                let hint = "effort follows the model · type to narrow";
                let quota = crew_quota::short(self.agent, data.quotas, room).iter().map(|span| span.content.as_ref()).collect::<String>();
                let full = format!("{quota} · {hint}");
                if quota.is_empty() { hint.into() } else if Line::raw(&full).width() <= room { full } else { quota }
            }
            (Kind::Effort, State::Ready(models, _)) => find_model(models, self.pending.as_deref().unwrap_or(&self.model))
                .map_or_else(|| "model not offered".into(), |model| if model.efforts.is_empty() {
                    format!("{} · no effort setting", model_name(model))
                } else { model_name(model).into() }),
            _ => String::new(),
        }
    }

    fn title(&self) -> String {
        match self.kind() {
            Kind::Agent => format!("Agent for {}", self.label),
            Kind::Model => format!("Model for {} · {}", self.label, self.agent.name()),
            Kind::Effort => format!("Effort for {} · {}", self.label, self.agent.name()),
        }
    }

    fn detail_rows(&self, data: &Data<'_>, width: usize, room: usize, at: usize) -> Vec<Line<'static>> {
        let (rows, selected) = self.rows(data);
        let mut lines = self.status(data);
        match selected.and_then(|i| rows.get(i)) {
            Some(Row::Agent(agent)) => {
                lines.push(Line::styled(agent.name(), theme::agent(*agent)));
                lines.extend(crew_quota::details(*agent, data.quotas));
                if let Some(hint) = data.hints.iter().find(|hint| hint.agent == *agent) {
                    if hint.same_vendor {
                        lines.push(Line::raw("Same vendor as the Executor. A different vendor gives an independent check."));
                    }
                    if !hint.profile.is_empty() { lines.push(Line::raw(hint.profile.clone())); }
                    if let Some(limit) = &hint.limit { lines.push(Line::raw(limit.clone())); }
                }
            }
            Some(Row::Model(model)) => {
                lines.push(Line::raw(model_name(model).to_owned()));
                lines.push(Line::raw(model.description.clone()));
            }
            Some(Row::Effort(_, effort)) => lines.push(Line::raw((*effort).to_owned())),
            None if lines.is_empty() => lines.push(Line::raw(self.note(data, width))),
            None => {}
        }
        let lines: Vec<_> = lines.iter().flat_map(|line| ui::wrap_line(line, width)).collect();
        let end = lines.len().saturating_sub(room.max(1));
        self.detail_end.set(end);
        lines.into_iter().skip(at.min(end)).take(room).collect()
    }

    /// The choices around the selected one, at most `room` of them.
    fn choices(&self, data: &Data<'_>, rows: &[Row<'_>], selected: Option<usize>, width: usize, room: usize) -> Vec<Line<'static>> {
        let profile = data.hints.iter().map(|hint| Line::raw(&hint.profile).width()).max().unwrap_or(0);
        let model_column = rows.iter().filter_map(|row| match row {
            Row::Model(model) => {
                let effort = self.preview_effort(model, data.catalog);
                let name = Line::raw(model_name(model)).width();
                Some(name + if effort.is_empty() { 0 } else { 3 + Line::raw(effort).width() }
                    + if model.default { 10 } else { 0 })
            }
            _ => None,
        }).max().unwrap_or(0);
        let start = selected.unwrap_or(0).saturating_sub(room.saturating_sub(1));
        let mut lines = Vec::new();
        for (i, row) in rows.iter().enumerate().skip(start).take(room) {
            let mut spans = vec![Span::raw(if Some(i) == selected { "▌ " } else { "  " })];
            match row {
                Row::Agent(agent) => {
                    spans.push(Span::styled(format!("{:<10}", agent.name()), theme::agent(*agent)));
                    let hint = data.hints.iter().find(|hint| hint.agent == *agent);
                    if let Some(limit) = hint.and_then(|hint| hint.limit.as_ref()) {
                        spans.push(Span::styled(limit.clone(), theme::dim()));
                        let quota = crew_quota::short(*agent, data.quotas, width.saturating_sub(15 + Line::raw(limit).width()));
                        if !quota.is_empty() { spans.push(Span::raw("   ")); spans.extend(quota); }
                    } else {
                        let same_vendor = hint.is_some_and(|hint| hint.same_vendor);
                        let short = if same_vendor { "  Executor’s vendor" } else { "" };
                        let quota = crew_quota::short(*agent, data.quotas, width.saturating_sub(12 + Line::raw(short).width()));
                        let room = width.saturating_sub(spans.iter().chain(&quota).map(Span::width).sum());
                        let suffix = if same_vendor && room >= 30 { "   same vendor as the Executor" } else { short };
                        // Keep the quota and vendor hint intact before allocating room for the profile.
                        if let Some(hint) = hint.filter(|_| profile > 0 && room >= profile + 3 + Line::raw(suffix).width()) {
                            let pad = profile + 3 - Line::raw(&hint.profile).width();
                            spans.push(Span::raw(format!("{}{}", hint.profile, " ".repeat(pad))));
                        }
                        spans.extend(quota);
                        spans.push(Span::styled(suffix, theme::dim()));
                    }
                }
                Row::Model(model) => {
                    let effort = self.preview_effort(model, data.catalog);
                    spans.push(Span::raw(model_name(model).to_owned()));
                    if !effort.is_empty() {
                        spans.push(Span::raw(" · "));
                        spans.push(Span::styled(effort.to_owned(), theme::effort(effort)));
                    }
                    if model.default { spans.push(Span::styled("   default", theme::dim())); }
                    let used = spans.iter().map(Span::width).sum::<usize>();
                    spans.push(Span::raw(" ".repeat((model_column + 5).saturating_sub(used))));
                    if !model.description.is_empty() { spans.push(Span::styled(model.description.clone(), theme::dim())); }
                }
                Row::Effort(_, effort) => spans.push(Span::styled((*effort).to_owned(), theme::effort(effort))),
            }
            let mut line = Line::from(spans);
            if Some(i) == selected {
                // An exhausted quota stays red on the selected row.
                for span in &mut line.spans {
                    let own = span.style;
                    span.style = own.patch(theme::selected());
                    if own == theme::err() { span.style = span.style.patch(own); }
                }
            }
            lines.push(line);
        }
        if rows.is_empty() && room > 0 && !self.filter.is_empty() && (matches!(self.kind(), Kind::Agent) || matches!(data.catalog, State::Ready(..))) {
            lines.push(Line::styled("No matches", theme::dim()));
        }
        lines
    }

    /// Title, edge note and at most `cap` rows for a card of the console. With one row the status
    /// goes to the note, so a choice stays visible.
    fn hold_selection(&self, rows: &[Row<'_>], selected: Option<usize>) {
        if let Some(row) = selected.and_then(|i| rows.get(i)) {
            self.selected.borrow_mut().get_or_insert_with(|| row.selection());
        }
    }

    pub(super) fn card(&self, data: &Data<'_>, width: usize, cap: usize)
        -> (String, String, Vec<Line<'static>>, Option<usize>)
    {
        if let Some(at) = self.details {
            return (self.title(), "Details".into(), self.detail_rows(data, width, cap, at), None);
        }
        let (rows, selected) = self.rows(data);
        self.hold_selection(&rows, selected);
        let status = self.status(data);
        let mut note = self.note(data, width.saturating_sub(Line::raw(self.title()).width() + 4));
        let (filter, mut cursor) = self.filter_line(width);
        let mut lines = vec![filter];
        if cap > 2 || cap == 2 && rows.is_empty() {
            lines.extend(status.iter().flat_map(|line| ui::wrap_line(line, width.max(1))).take(if rows.is_empty() { cap - 1 } else { cap - 2 }));
        } else if !status.is_empty() && rows.is_empty() {
            lines = status.iter().rev().flat_map(|line| ui::wrap_line(line, width.max(1))).take(cap).collect();
            cursor = None;
        } else if !status.is_empty() {
            note = status.iter().map(Line::to_string).collect::<Vec<_>>().join(" · ");
        }
        lines.extend(self.choices(data, &rows, selected, width, cap.saturating_sub(lines.len())));
        (self.title(), note, lines, cursor)
    }

    pub(super) fn hints(&self, data: &Data<'_>) -> Vec<(&'static str, &'static str)> {
        let (rows, selected) = self.rows(data);
        if self.details.is_some() {
            vec![("↑↓", "Scroll"), ("F2", "List"), ("esc", "Cancel")]
        } else if can_retry(data.catalog) && !matches!(self.kind(), Kind::Agent) {
            vec![("r", "Retry"), ("F2", "Details"), ("esc", "Cancel")]
        } else if rows.is_empty() {
            vec![("esc", "Cancel")]
        } else {
            let mut keys = vec![("↑↓", "Choose")];
            if let Some(selected) = selected {
                let enter = if matches!(rows.get(selected), Some(Row::Model(model)) if !model.efforts.is_empty()) {
                    "Choose effort"
                } else { "Apply" };
                keys.push(("enter", enter));
            }
            keys.push(("F2", "Details"));
            keys.push(("esc", "Cancel"));
            keys
        }
    }

    /// Draw as a dialog in the middle of `area`.
    pub(super) fn draw(&self, frame: &mut Frame, area: Rect, data: Data<'_>) {
        if self.generation.get().is_none() { self.generation.set(Some(generation(data.catalog))); }
        let (rows, selected) = self.rows(&data);
        self.hold_selection(&rows, selected);
        let width = area.width.min(102);
        let note = match (self.kind(), data.catalog) {
            (Kind::Model | Kind::Effort, State::Loading) => asking(self.agent),
            (Kind::Model | Kind::Effort, State::Unavailable(reason)) => format!("unavailable · {reason}"),
            _ => self.note(&data, usize::from(width.saturating_sub(4))),
        };
        let width_inside = usize::from(width.saturating_sub(4));
        let note = ui::wrap_line(&Line::styled(note, theme::dim()), width_inside.max(1));
        let shown_note = note.len().min(usize::from(area.height.saturating_sub(5)));
        let height = if self.details.is_some() { area.height.min(16) }
            else { area.height.min((4 + shown_note + rows.len().clamp(1, 12)) as u16) };
        let rect = Rect::new(area.x + (area.width - width) / 2, area.y + (area.height - height) / 2, width, height);
        let block = ui::pane(&self.title(), true);
        let inner = block.inner(rect);
        super::mouse::modal();
        frame.render_widget(Clear, rect);
        frame.render_widget(block, rect);
        let body = usize::from(inner.height.saturating_sub(1));
        let mut cursor = None;
        let lines = if let Some(at) = self.details {
            self.detail_rows(&data, width_inside, body, at)
        } else {
            let (filter, column) = self.filter_line(width_inside);
            cursor = column;
            let mut lines = vec![filter];
            lines.extend(note.into_iter().take(shown_note));
            let room = body.saturating_sub(lines.len());
            lines.extend(self.choices(&data, &rows, selected, width_inside, room));
            lines
        };
        if inner.height == 0 { return; }
        let body = Rect { height: inner.height - 1, ..inner };
        self.controls(body, &data, &lines, cursor);
        frame.render_widget(Paragraph::new(lines), body);
        crew_input::place_cursor(frame, body, cursor, 0);
        let footer = Rect { y: inner.bottom() - 1, height: 1, ..inner };
        let line = keys(&self.hints(&data));
        mouse::hints(footer, &line);
        frame.render_widget(Paragraph::new(line), footer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    #[test]
    fn catalog_refresh_cannot_substitute_a_different_model_or_effort_at_enter() {
        let model = |id: &str, efforts: &[&str]| ModelInfo {
            id: id.into(), efforts: efforts.iter().map(|effort| (*effort).into()).collect(), ..Default::default()
        };
        let original = State::Ready(vec![model("first", &[]), model("second", &["low", "high"])], 1);
        let mut picker = Picker::new(Kind::Model, "Executor", AgentKind::Agy, "first", "");
        let key = |picker: &mut Picker, code, catalog| picker.key(KeyEvent::new(code, KeyModifiers::NONE),
            Data { catalog, agents: &[], quotas: &Vec::new(), hints: &[] });
        key(&mut picker, KeyCode::Down, &original);
        let removed = State::Ready(vec![model("first", &[]), model("replacement", &[])], 2);
        assert!(matches!(key(&mut picker, KeyCode::Enter, &removed), Action::Keep));

        assert!(matches!(key(&mut picker, KeyCode::Enter, &original), Action::Keep));
        assert!(matches!(key(&mut picker, KeyCode::Enter, &original), Action::Keep));
        assert!(picker.pending.is_some());
        let changed = State::Ready(vec![model("second", &["high"])], 3);
        assert!(matches!(key(&mut picker, KeyCode::Enter, &changed), Action::Keep));
        key(&mut picker, KeyCode::Down, &changed);
        assert!(matches!(key(&mut picker, KeyCode::Enter, &changed),
            Action::Apply(Choice::Model { id, effort }) if id == "second" && effort == "high"));
    }
}
