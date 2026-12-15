use crate::tui::mouse::{self, Target};
use crate::tui::selection::{self, Document, Region};
use super::{Pane, Pointer, Console, Overview, RoleState, aligned, handoff_text, home_path, line_stat, plural};
use crate::cli::Ctx;
use crate::crew::{changes::DiffStat, engine::clock_text, model::{Access, Check, Role, Routing, Task}};
use crate::model::AgentKind;
use crate::tui::{crew_chat::Chat, crew_state::{role_name, task_icon}, theme, ui::{head_fit, tail_fit, wrap_line}};
use crossterm::event::KeyCode;
use ratatui::{Frame, layout::Rect, style::Style, text::{Line, Span}, widgets::Paragraph};
use serde_json::Value;
use std::{cell::{Cell, RefCell}, collections::{BTreeMap, BTreeSet}};

const DASH: &str = "—";

#[derive(Default)]
pub(super) struct PlanView {
    scroll: usize,
    bounds: Cell<(usize, usize)>,
    height: Cell<usize>,
    headings: RefCell<Vec<(i64, usize)>>,
    selected: Cell<Option<(i64, usize)>>,
    collapsed: BTreeSet<i64>,
}

impl PlanView {
    pub(super) fn click(&mut self, id: i64, row: usize) {
        self.selected.set(Some((id, row)));
        self.key(KeyCode::Enter);
    }

    pub(super) fn key(&mut self, key: KeyCode) {
        let (scroll, max) = self.bounds.get();
        let page = self.height.get().saturating_sub(2).max(1);
        let headings = self.headings.borrow();
        self.scroll = match key {
            KeyCode::Up | KeyCode::Char('k') => scroll.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => scroll.saturating_add(1).min(max),
            KeyCode::PageUp | KeyCode::Char('b') => scroll.saturating_sub(page),
            KeyCode::PageDown | KeyCode::Char(' ') => scroll.saturating_add(page).min(max),
            KeyCode::Home | KeyCode::Char('g') => 0,
            KeyCode::End | KeyCode::Char('G') => max,
            KeyCode::Char(']' | 'n') | KeyCode::Right => {
                headings.iter().find(|(_, row)| *row > scroll).map_or(max, |(_, row)| (*row).min(max))
            }
            KeyCode::Char('[' | 'N') | KeyCode::Left => {
                headings.iter().rev().find(|(_, row)| *row < scroll).map_or(0, |(_, row)| *row)
            }
            KeyCode::Enter => {
                let Some((id, row)) = self.selected.get() else { return };
                if !self.collapsed.remove(&id) { self.collapsed.insert(id); }
                row
            }
            KeyCode::Char('c') => {
                if self.collapsed.is_empty() {
                    self.collapsed.extend(headings.iter().map(|(id, _)| *id));
                } else {
                    self.collapsed.clear();
                }
                scroll.min(max)
            }
            _ => return,
        };
        self.bounds.set((self.scroll, max));
    }

    /// `resolve` names a stored model as its agent does now.
    pub(super) fn draw(&self, frame: &mut Frame, area: Rect, data: &Overview, chat: &Chat, resolve: impl Fn(AgentKind, &str) -> String) {
        let width = usize::from(area.width);
        let dim = theme::dim();
        let Some(plan) = &data.plan else {
            frame.render_widget(Paragraph::new(Line::styled(head_fit(
                "The Coordinator asks the Planner when the work needs a plan.", width), dim)), area);
            return;
        };
        let tasks = data.tasks.iter().filter(|task| (plan.first..=plan.last).contains(&task.ord))
            .collect::<Vec<_>>();
        let current = data.roles.iter().find(|state| state.role == Role::Planner);
        let agent = plan.agent.or_else(|| current.and_then(|state| state.agent));
        let model = plan.model.as_deref().or_else(|| current.map(|state| state.model.as_str()));
        let model = model.map(|model| agent.map_or_else(|| model.to_owned(), |agent| resolve(agent, model)));
        let model = model.as_deref();
        let effort = plan.effort.as_deref().or_else(|| current.map(|state| state.effort.as_str()));
        let mut metadata = vec!["Planner".to_owned()];
        metadata.extend([model, effort].into_iter().flatten().filter(|value| !value.is_empty()).map(str::to_owned));
        metadata.extend([plan_time(plan.ts), format!("{} {}", tasks.len(), plural(tasks.len(), "task", "tasks"))]);
        if let Some(agent) = agent && (model.is_none_or(str::is_empty) || Some(agent) != current.and_then(|state| state.agent)) {
            metadata.push(agent.name().into());
        }
        let (context, subagents) = plan.turn.map_or_else(Default::default, |turn| chat.plan_context(turn, plan.id));
        let memory = context.iter().any(|(source, _)| *source == "memory");
        let history = context.iter().any(|(source, _)| *source == "history");
        match (memory, history) {
            (true, true) => metadata.push("used memory and history".into()),
            (true, false) => metadata.push("used memory".into()),
            (false, true) => metadata.push("used history".into()),
            _ => {}
        }
        let mut lines = wrap_line(&Line::from(vec![
            Span::styled(format!("Plan v{}", plan.version), theme::bold()),
            Span::styled(format!("  {}", metadata.join(" · ")), dim),
        ]), width);
        if !data.runtime.goal.trim().is_empty() {
            lines.push(Line::raw(""));
            let mut spans = vec![Span::styled("Goal  ", dim)];
            spans.extend(crate::tui::markdown::inline(&data.runtime.goal.lines().map(str::trim).collect::<Vec<_>>().join(" "), theme::plain()));
            lines.extend(wrap_line(&Line::from(spans), width));
        }
        if let Some(snapshot) = &data.snapshot {
            append_text(&mut lines, &snapshot.plan, "", width, dim);
        }
        let mut headings = Vec::new();
        for task in tasks {
            lines.push(Line::raw(""));
            headings.push((task.id, lines.len()));
            lines.push(task_heading(task, width));
            let mut details = Vec::new();
            if data.snapshot.as_ref().is_none_or(|snapshot| snapshot.plan.is_empty())
                && !task.input.details_md.trim().is_empty()
            {
                details.extend(crate::tui::markdown::render(&task.input.details_md, "   ", width, theme::plain()));
            }
            if !details.is_empty() && self.collapsed.contains(&task.id) {
                details.clear();
                details.push(Line::styled(head_fit("   … folded · enter to expand", width), dim));
            }
            lines.extend(details);
            if !task.input.verify_md.trim().is_empty() {
                let mut spans = vec![Span::styled("   Verify ", dim)];
                spans.extend(crate::tui::markdown::inline(&task.input.verify_md.lines().map(str::trim).collect::<Vec<_>>().join(" "), theme::plain()));
                lines.extend(wrap_line(&Line::from(spans), width));
            }
            let checks = [
                data.runtime.levels.get(&task.id).map(ToString::to_string),
                chat.ran_on(task.id),
                (task.tries > 0).then(|| format!("{} {}", task.tries, plural(task.tries as usize, "try", "tries"))),
                verdict("Test", task.test.as_ref(), "result"),
                verdict("Review", task.review.as_ref(), "verdict"),
            ].into_iter().flatten().collect::<Vec<_>>();
            if !checks.is_empty() {
                lines.extend(wrap_line(&Line::styled(format!("   {}", checks.join(" · ")), dim), width));
            }
            if let Some(usage) = data.usage.tasks.get(&Some(task.id)) {
                append_text(&mut lines, &task_usage(usage), "   Usage  ", width, dim);
            }
            if let Some(snapshot) = &data.snapshot {
                for (_, role, text) in snapshot.results.iter().filter(|(id, role, _)| *id == task.id
                    && !matches!((role, &task.test, &task.review),
                        (Role::Tester, Some(_), _) | (Role::Reviewer, _, Some(_)))) {
                    append_text(&mut lines, text, &format!("   {} · ", role_name(*role)), width, dim);
                }
            }
        }
        if !context.is_empty() || !subagents.is_empty() || plan.checks.is_some() {
            lines.push(Line::default());
        }
        for (index, (source, query)) in context.into_iter().enumerate() {
            append_text(&mut lines, &format!("{source}: {query}"), if index == 0 { "Context  " } else { "         " }, width, dim);
        }
        for subagent in subagents {
            append_text(&mut lines, &subagent, "Subagent  ", width, dim);
        }
        if let Some((test, review)) = plan.checks {
            let auto = data.runtime.routing == Routing::Auto;
            let mut workflow = "Each task: Executor".to_owned();
            if test {
                workflow.push_str(", then Tester (verification) when the task changes files");
                if auto && data.runtime.config.test == Check::Auto { workflow.push_str(" (except simple tasks)"); }
            }
            workflow.push('.');
            if review {
                workflow.push_str(if auto && data.runtime.config.review == Check::Auto {
                    " One final review covers hard tasks with changes."
                } else {
                    " Reviewer checks every task with changes."
                });
            }
            append_text(&mut lines, &workflow, "", width, dim);
        }
        // Every task heading can reach the top, even when the last task is short.
        let max = lines.len().saturating_sub(usize::from(area.height))
            .max(headings.last().filter(|_| headings.len() > 1).map_or(0, |entry| entry.1));
        let scroll = self.scroll.min(max);
        selection::register(Region::Plan, area, scroll, Document::lines(&lines).into());
        self.bounds.set((scroll, max));
        self.height.set(usize::from(area.height));
        let selected = headings.iter().rev().find(|(_, row)| *row <= scroll).or(headings.first()).copied();
        for &(id, row) in &headings {
            if row >= scroll {
                mouse::hit(mouse::row(area, row - scroll), Target::Console(Pointer::Plan(id, row)));
            }
        }
        *self.headings.borrow_mut() = headings;
        self.selected.set(selected);
        if let Some((_, row)) = selected {
            lines[row].spans[0] = Span::styled("▌ ", theme::accent());
        }
        frame.render_widget(Paragraph::new(lines.into_iter().skip(scroll).collect::<Vec<_>>()), area);
    }
}

fn plan_time(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).map_or_else(|| "?".into(),
        |time| time.with_timezone(&chrono::Local).format("%H:%M").to_string())
}

fn task_heading(task: &Task, width: usize) -> Line<'static> {
    let (icon, style) = task_icon(task.status);
    let status = task.diff_stat.as_deref().and_then(|json| serde_json::from_str::<DiffStat>(json).ok())
        .and_then(|diff| line_stat(&diff.stat)).map_or_else(
            || vec![Span::styled(task.status.to_string(), style)],
            |(added, removed)| vec![Span::styled(format!("+{added}"), theme::ok()),
                Span::raw(" "), Span::styled(format!("−{removed}"), theme::err())],
        );
    let prefix = format!("{icon} {}  ", task.ord);
    let room = width.saturating_sub(3 + Span::raw(&prefix).width());
    let status = if status.iter().map(Span::width).sum::<usize>() + 4 <= room { status } else { Vec::new() };
    aligned(vec![Span::raw("  "),
        Span::styled(prefix, style.patch(theme::bold())), Span::styled(plain_markdown(&task.input.title), theme::bold())],
        status, width)
}

fn plain_markdown(text: &str) -> String {
    text.lines().map(|line| {
        let line = line.trim();
        line.strip_prefix("- ").map_or_else(|| line.to_owned(), |item| format!("• {item}"))
            .replace("**", "")
    }).collect::<Vec<_>>().join(" ")
}

fn append_text(lines: &mut Vec<Line<'static>>, text: &str, prefix: &str, width: usize, style: Style) {
    for line in text.trim().lines() {
        let indent = Span::raw(prefix).width().min(width / 2);
        let label = head_fit(prefix, indent);
        for (i, wrapped) in wrap_line(&Line::styled(plain_markdown(line), style), width - indent).into_iter().enumerate() {
            let pad = if i == 0 { label.clone() } else { " ".repeat(indent) };
            lines.push(Line::from(std::iter::once(Span::styled(pad, style)).chain(wrapped.spans).collect::<Vec<_>>()));
        }
    }
}

fn amount(value: Option<u64>) -> String {
    match value {
        None => DASH.into(),
        Some(n) if n < 1000 => n.to_string(),
        Some(n) => crate::usage::fmt_tokens(n.min(i64::MAX as u64) as i64),
    }
}

fn task_usage(task: &super::TaskUsage) -> String {
    let total = |usage: &super::TurnUsage| amount(usage.input.into_iter().chain(usage.output).reduce(u64::saturating_add));
    let mut parts = vec![format!("{} tok", total(&task.tokens))];
    if let Some(cache) = task.tokens.cache_read { parts.push(format!("{} cache", amount(Some(cache)))); }
    for (role, tokens) in &task.roles {
        parts.push(format!("{} {}", role_name(*role), total(tokens)));
    }
    parts.join(" · ")
}

fn verdict(label: &str, value: Option<&Value>, key: &str) -> Option<String> {
    let value = value?;
    let verdict = value.get(key).or_else(|| value.get("snapshot"))?.as_str()?;
    let text = match verdict {
        "pass" => "✓ passed",
        "accept" => "✓ accepted",
        "fail" => "✗ failed",
        "revise" => "↩ revise",
        text => text,
    };
    Some(format!("{label} {}", plain_markdown(text)))
}

#[derive(Default)]
pub(super) struct RolesView {
    subagents: BTreeMap<AgentKind, Vec<String>>,
    last_tasks: BTreeMap<Role, String>,
    /// The additions file of each role, or why there is none. Read on refresh, not on every draw.
    prompts: BTreeMap<Role, String>,
    scroll: usize,
    max: Cell<usize>,
}

impl RolesView {
    pub(super) fn load(&mut self, ctx: &Ctx, sid: &str, team: bool) -> anyhow::Result<()> {
        self.subagents.clear();
        self.prompts.clear();
        if !team {
            let config = &ctx.paths.config_dir;
            for role in Role::ALL {
                let source = match crate::crew::prompts::additions(config, role) {
                    Ok(Some(_)) => home_path(&config.join("roles").join(format!("{role}.md"))),
                    Ok(None) => "built-in".into(),
                    Err(_) => "unavailable".into(),
                };
                self.prompts.insert(role, source);
            }
            for (name, _) in crate::settings::subagents(&ctx.paths) {
                for agent in AgentKind::ALL {
                    if ctx.cfg.subagent_enabled(&name, agent) {
                        self.subagents.entry(agent).or_default().push(name.clone());
                    }
                }
            }
        }
        let mut stmt = ctx.store.conn.prepare(
            "SELECT r.role,t.ord,COALESCE(json_extract(turn.payload_json,'$.try'),t.tries),t.title,
                e.kind,e.text,i.payload_json
             FROM crew_roles r
             JOIN crew_events e ON e.id=(SELECT id FROM crew_events WHERE session_id=r.session_id AND role=r.role
                AND kind IN ('turn','message','handoff','check_failed','accepted','snapshot_result')
                AND (task_id IS NOT NULL OR kind='handoff') ORDER BY (task_id IS NOT NULL) DESC,id DESC LIMIT 1)
             LEFT JOIN crew_tasks t ON t.id=e.task_id AND t.session_id=e.session_id
             LEFT JOIN crew_events turn ON turn.id=COALESCE(e.parent_id,e.id) AND turn.kind='turn'
             LEFT JOIN crew_inbox i ON i.id=json_extract(e.payload_json,'$') AND i.session_id=e.session_id AND e.kind='handoff'
             WHERE r.session_id=?1")?;
        self.last_tasks.clear();
        let mut rows = stmt.query([sid])?;
        while let Some(row) = rows.next()? {
            let role = row.get::<_, String>(0)?.parse()?;
            let ord: Option<i64> = row.get(1)?;
            let tries: Option<u32> = row.get(2)?;
            let title: Option<String> = row.get(3)?;
            let kind: String = row.get(4)?;
            let text: String = row.get(5)?;
            let input: Option<String> = row.get(6)?;
            let description = match kind.as_str() {
                "handoff" => input.as_deref().and_then(readable).or_else(|| {
                    let summary = handoff_text(&text);
                    (summary != text).then(|| summary.to_owned())
                }),
                "turn" if ord.is_some() => None,
                _ => readable(&text),
            };
            let description = description.or(title).unwrap_or_else(|| DASH.into());
            let task = ord.map_or(description.clone(), |ord| {
                let attempt = tries.filter(|tries| *tries > 0).map_or_else(String::new, |tries| format!(", try {tries}"));
                format!("task {ord}{attempt} · {description}")
            });
            self.last_tasks.insert(role, task);
        }
        Ok(())
    }

    pub(super) fn reset_scroll(&mut self) { self.scroll = 0; }

    pub(super) fn can_scroll(&self) -> bool { self.max.get() > 0 }

    pub(super) fn scroll(&mut self, key: KeyCode) {
        let scroll = self.scroll.min(self.max.get());
        self.scroll = if key == KeyCode::PageUp { scroll.saturating_sub(1) } else { (scroll + 1).min(self.max.get()) };
    }

    fn enabled_subagents<'a>(&'a self, data: &Overview, role: &RoleState) -> Vec<&'a str> {
        if role.role.access() == Access::ToolsOnly { return Vec::new(); }
        let Some(spec) = data.row.roles.get(&role.role).and_then(Option::as_ref) else { return Vec::new() };
        self.subagents.get(&spec.agent).into_iter().flatten().map(String::as_str)
            .filter(|name| spec.allows_subagent(name)).collect()
    }
}

fn readable(text: &str) -> Option<String> {
    let text = text.trim();
    let line = match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(fields)) => ["summary", "evidence", "instruction"].into_iter()
            .find_map(|key| fields.get(key).and_then(Value::as_str)).and_then(readable)?,
        Ok(Value::String(text)) => return readable(&text),
        _ if text.starts_with(['{', '[']) => return None,
        _ => plain_markdown(text),
    };
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    (!line.is_empty() && !line.starts_with("crew_")).then_some(line)
}

const COLUMNS: [(&str, usize); 9] = [
    ("Role", 12), ("Agent", 7), ("Model", 19), ("Effort", 7), ("Access", 12),
    ("Subagents", 9), ("Context", 7), ("Tokens", 6), ("State", 13),
];

/// `model`: cells of the longest model name, which gets the cells that are left.
fn columns(width: usize, model: usize) -> Vec<(usize, usize)> {
    let mut columns = COLUMNS.iter().enumerate().map(|(i, (_, cells))| (i, *cells)).collect::<Vec<_>>();
    let used = |columns: &[(usize, usize)]| 1 + columns.iter().map(|(_, cells)| cells + 1).sum::<usize>();
    for drop in [5, 4, 6, 7, 3, 1, 2, 8] {
        if used(&columns) <= width { break; }
        // Preserve the model column where a shorter display name fits.
        if drop == 7 {
            let excess = used(&columns) - width;
            columns[2].1 -= excess.min(columns[2].1 - 12);
            if used(&columns) <= width { break; }
        }
        columns.retain(|(index, _)| *index != drop);
    }
    let excess = used(&columns).saturating_sub(width);
    columns[0].1 = columns[0].1.saturating_sub(excess);
    let spare = width.saturating_sub(used(&columns));
    if let Some((_, cells)) = columns.iter_mut().find(|(index, _)| *index == 2) {
        *cells += model.saturating_sub(*cells).min(spare);
    }
    columns
}

fn table_row(mark: &str, values: &[Span<'static>], columns: &[(usize, usize)], width: usize, style: Style) -> Line<'static> {
    let mut spans = vec![Span::styled(mark.to_owned(), theme::accent())];
    let mut remaining = width.saturating_sub(2);
    for &(i, cells) in columns {
        let cell = head_fit(&values[i].content, cells);
        let padding = (cells + 1).min(remaining).saturating_sub(Span::raw(&cell).width());
        spans.push(Span::styled(cell, values[i].style));
        spans.push(Span::raw(" ".repeat(padding)));
        remaining = remaining.saturating_sub(cells + 1);
    }
    spans.push(Span::raw(" ".repeat(remaining)));
    Line::from(spans).style(style)
}

fn context(data: &Overview, role: Role) -> String {
    data.runtime.role_context.get(&role).map_or_else(|| DASH.into(), |usage| format!("{}%", usage.percent()))
}

pub(super) fn draw_roles(frame: &mut Frame, area: Rect, console: &Console) {
    let width = usize::from(area.width);
    let height = usize::from(area.height);
    let data = &console.data;
    let view = &console.roles_view;
    let selected = Role::ALL[console.role_index];
    let columns = columns(width, data.roles.iter().map(|role| Span::raw(console.role_model(role).0).width()).max().unwrap_or(0));
    let mut lines = Vec::new();
    let has_header = height >= 5;
    let header_rows = 2 * usize::from(has_header);
    let mut details = data.roles.iter().find(|role| role.role == selected)
        .map_or_else(Vec::new, |role| role_details(console, role, width, &columns));
    if !data.usage.tasks.is_empty() {
        details.push(Line::raw(""));
        details.push(Line::styled(head_fit("Usage by task", width), theme::bold()));
        let mut tasks: Vec<_> = data.usage.tasks.iter().collect();
        tasks.sort_by_key(|(id, usage)| usage.ord.or(**id));
        for (id, usage) in tasks {
            let label = id.map_or_else(|| "General".into(), |id| format!("Task {}", usage.ord.unwrap_or(id)));
            append_text(&mut details, &task_usage(usage), &format!("{label}  "), width, theme::dim());
        }
    }
    let picker_rows = if console.subs.is_some() { (console.sub_names.len() + 1).min(height) } else { 0 };
    let table_rows = (height - picker_rows).min(data.roles.len() + header_rows);
    let detail_room = height.saturating_sub(table_rows + 1);
    // When the table fills the pane, Page Down shows the details in the same viewport.
    let separate = detail_room < 2;
    let max = if separate { details.len().saturating_sub(height) + usize::from(!details.is_empty()) }
        else { details.len().saturating_sub(detail_room) };
    view.max.set(max);
    let scroll = view.scroll.min(max);

    if console.subs.is_none() { mouse::hit(area, Target::Scroll(Pane::RoleDetails)); }
    if console.subs.is_none() && separate && scroll > 0 {
        selection::register(Region::Role, area, scroll - 1, Document::lines(&details).into());
        lines.extend(details.into_iter().skip(scroll - 1));
    } else {
        if has_header && table_rows > header_rows {
            let headers = COLUMNS.map(|(label, _)| Span::styled(label, theme::bold()));
            lines.push(table_row("  ", &headers, &columns, width, theme::plain()));
            lines.push(Line::styled("─".repeat(width), theme::line()));
        }
        let role_room = table_rows.saturating_sub(lines.len());
        let index = data.roles.iter().position(|role| role.role == selected).unwrap_or(0);
        let start = (index + 1).saturating_sub(role_room);
        for role in data.roles.iter().skip(start).take(role_room) {
            if console.subs.is_none() && let Some(i) = Role::ALL.iter().position(|&r| r == role.role) {
                let row = mouse::row(area, lines.len());
                mouse::hit(row, Target::Scroll(Pane::Roles));
                mouse::hit(row, Target::Console(Pointer::Role(i)));
            }
            let enabled = view.enabled_subagents(data, role).len();
            let (state, style) = data.role_state(role);
            let on = role.agent.is_some();
            let (model, effort, model_style) = console.role_model(role);

            let values = [
                Span::raw(role_name(role.role)),
                role.agent.map_or(Span::raw(DASH), |agent| Span::styled(agent.name(), theme::agent(agent))),
                Span::styled(if model.is_empty() { DASH.into() } else { model }, model_style),
                Span::styled(if effort.is_empty() { DASH.into() } else { effort.clone() }, theme::effort(&effort)),
                Span::raw(if on { access_text(role.role) } else { DASH }),
                Span::raw(if enabled > 0 { format!("{enabled} on") } else { DASH.into() }),
                Span::raw(if on { context(data, role.role) } else { DASH.into() }),
                Span::raw(if role.tokens > 0 { crate::usage::fmt_tokens(role.tokens) } else { DASH.into() }),
                Span::styled(state, style),
            ];
            let selected = role.role == selected;
            let style = if selected { theme::selected() } else { theme::plain() };
            lines.push(table_row(if selected { "▌ " } else { "  " }, &values, &columns, width,
                if on { style } else { style.patch(theme::dim()) }));
        }
        if let Some(at) = console.subs {
            let spec = data.row.roles.get(&selected).and_then(Option::as_ref);
            let room = height.saturating_sub(lines.len());
            if room > 1 {
                lines.push(Line::styled(head_fit(&format!("Subagents of {selected} · space toggles · esc closes"), width), theme::bold()));
            }
            let room = height.saturating_sub(lines.len());
            let first = (at + 1).saturating_sub(room);
            for i in first..console.sub_names.len().min(first + room) {
                mouse::hit(mouse::row(area, lines.len() + i - first), Target::Console(Pointer::Sub(i)));
            }
            lines.extend(console.sub_names.iter().enumerate().skip(first).take(room).map(|(i, name)| {
                let on = spec.is_some_and(|spec| spec.allows_subagent(name));
                Line::styled(head_fit(&format!("[{}] {name}", if on { "x" } else { " " }), width),
                    if i == at { theme::selected() } else { theme::plain() })
            }));
        } else if !separate {
            lines.push(Line::raw(""));
            let top = lines.len() as u16;
            let body = Rect { y: area.y + top, height: area.height.saturating_sub(top), ..area };
            selection::register(Region::Role, body, scroll, Document::lines(&details).into());
            lines.extend(details.into_iter().skip(scroll));
        }
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn access_text(role: Role) -> &'static str {
    match role.access() {
        Access::ToolsOnly => "crew tools", Access::ReadOnly => "read-only",
        Access::Write => "write", Access::Tests => "write, tests",
    }
}

fn role_details(console: &Console, role: &RoleState, width: usize,
    columns: &[(usize, usize)]) -> Vec<Line<'static>> {
    let data = &console.data;
    let label_width = 14.min(width / 2);
    let editable = !console.read_only();
    let field = |label: &str, value: String, style, key: &str, hint: &str| {
        let hint_width = key.len() + hint.len() + 4;
        let has_hint = !key.is_empty() && width.saturating_sub(label_width) > hint_width + 5;
        let available = width - label_width - if has_hint { hint_width } else { 0 };
        let mut spans = vec![Span::styled(format!("{:<label_width$}", head_fit(label, label_width)), theme::dim()),
            Span::styled(head_fit(&value, available), style)];
        if has_hint {
            spans.extend([Span::styled(format!("   {key}"), theme::key()), Span::raw(format!(" {hint}"))]);
        }
        Line::from(spans)
    };
    let prompt = console.roles_view.prompts.get(&role.role).map_or(DASH, String::as_str);
    let room = width.saturating_sub(label_width);
    // The end of the path names the role: it stays readable in a narrow pane, before the key hint.
    let short = format!("roles/{}.md", role.role);
    let cells = Span::raw(prompt).width();
    let prompt = if cells <= room || !prompt.ends_with(&short) { prompt.to_owned() }
        else if Span::raw(&short).width() <= room { short } else { tail_fit(prompt, room) };
    let prompt_key = if editable && (Span::raw(&prompt).width() + 9 <= room) { "p" } else { "" };
    let threshold = data.fresh_context_pct;
    let native = role.native.as_deref().filter(|id| !id.is_empty());
    let session = role.agent.map_or_else(|| DASH.into(), |agent| {
        let mut value = native.map_or_else(|| DASH.into(), |id| format!("{} {}", agent.as_str(), id.chars().take(8).collect::<String>()));
        let turns = if native.is_some() { role.turns } else { 0 };
        value.push_str(&format!(" · {turns} {} · context {}", if turns == 1 { "turn" } else { "turns" }, context(data, role.role)));
        if threshold > 0 { value.push_str(&format!(" · a fresh one at {threshold}%")); }
        value
    });
    let enabled = console.roles_view.enabled_subagents(data, role);
    let names = if enabled.is_empty() { DASH.into() }
        else { enabled.into_iter().map(|name| format!("{name} ✓")).collect::<Vec<_>>().join("   ") };
    let (mut state, mut state_style) = data.role_state(role);
    if let Some(reset) = data.runtime.limits.get(&role.role) {
        let reason = reset.map_or_else(|| "reset time unknown".into(), |at| format!("resets {}", clock_text(at)));
        let agent = role.agent.map_or("", AgentKind::name);
        state = format!("⏸ paused: {agent} rate limit · {reason}");
    } else if data.row.status == "paused" && role.agent.is_some()
        && data.pause_role.or_else(|| data.assignment().map(|assignment| assignment.role)).unwrap_or(Role::Coordinator) == role.role {
        state = data.pause_reason.as_deref().and_then(readable).map_or_else(
            || "⏸ paused".into(), |why| format!("⏸ paused: {why}"));
        state_style = theme::warn();
    }
    let plain = theme::plain();
    let last = console.roles_view.last_tasks.get(&role.role).map(String::as_str).unwrap_or(DASH);
    let mut lines = vec![
        Line::styled(head_fit(role_name(role.role), width), theme::bold()),
        field("Role session", session, plain, "", ""),
        field("Prompt", prompt, plain, prompt_key, "Edit"),
        field("Subagents", names, plain, if editable && role.agent.is_some()
            && role.role.access() != Access::ToolsOnly { "s" } else { "" }, "Change"),
        field("Last task", last.into(), plain, "", ""),
        field("State", state, state_style, "", ""),
    ];
    let usage = data.usage.roles.get(&role.role);
    if let Some(usage) = usage {
        let tokens = usage.tokens;
        let value = format!("{} in · {} out · {} cache · {} {}", amount(tokens.input), amount(tokens.output),
            amount(tokens.cache_read), usage.turns, plural(usage.turns, "turn", "turns"));
        append_text(&mut lines, &value, &format!("{:<label_width$}", "Tokens"), width, plain);
    }
    if let Some(agent) = role.agent {
        let (model, effort, model_style) = console.role_model(role);
        let effort_style = theme::effort(&effort);
        let model_cells = Span::raw(&model).width();
        let missing = |index| !columns.iter().any(|&(i, cells)| i == index && (i != 2 || model_cells <= cells));
        for (index, value, style) in [
            (1, agent.name().into(), theme::agent(agent)),
            (2, model, model_style),
            (3, effort, effort_style),
            (4, access_text(role.role).into(), plain),
            (6, context(data, role.role), plain),
            (7, crate::usage::fmt_tokens(role.tokens), plain),
        ] {
            if missing(index) && (index != 7 || usage.is_none()) {
                lines.push(field(COLUMNS[index].0, if value.is_empty() { DASH.into() } else { value }, style, "", ""));
            }
        }
    }
    lines.push(Line::raw(""));
    for paragraph in [
        "A new agent gets a new role session with the crew card and a digest of the role’s work;",
        "the old role session stays in history. Model and effort apply from the next turn.",
    ] {
        lines.extend(wrap_line(&Line::styled(paragraph, theme::dim()), width));
    }
    lines
}

#[cfg(test)]
#[path = "crew_tabs_tests.rs"]
mod tests;
