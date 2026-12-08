//! Rendering. Styles and text formats come from `theme` (ANSI palette only, `NO_COLOR` aware).

use super::app::*;
use super::theme::{self, accent, bold, key, line, plain};
use crate::cli::{self, home_rel, truncate};
use crate::config::{AccessRole, KeyAction, Paths};
use crate::launch::PLACEHOLDER_TITLE;
use crate::model::{AgentKind, ItemKind, now_ms};
use crate::store::{SearchHit, SegmentRow, SessionRow};
use crate::settings;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Cell, Clear, Padding, Paragraph, Row, Table, Wrap};
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Below this height the screen drops its spacing: no gap under the tabs, panes without a
/// bottom border, no rule under column names, so a terminal docked as a strip still lists rows.
const COMPACT_H: u16 = 16;

fn compact(area: Rect) -> bool {
    area.height < COMPACT_H
}

pub fn draw(f: &mut Frame, app: &mut App) {
    let gap_h = u16::from(!compact(f.area()) || app.view == View::Hidden);
    let [top, gap, body, foot] =
        Layout::vertical([Constraint::Length(1), Constraint::Length(gap_h), Constraint::Min(1), Constraint::Length(1)]).areas(f.area());
    if matches!(app.screen, Screen::Detail(_)) {
        draw_detail(f, top, body, app);
    } else {
        draw_tabs(f, top, app);
        if let Some(s) = &app.search {
            let mut scroll = s.scroll;
            draw_search(f, body, app, &mut scroll);
            if let Some(s) = &mut app.search {
                s.scroll = scroll;
            }
        } else {
            if app.view == View::Hidden {
                draw_hidden_note(f, gap);
            }
            let mut table = app.table;
            draw_list(f, body, app, &mut table);
            app.table = table;
        }
    }
    draw_footer(f, foot, app);
    if let Some(d) = &app.dialog {
        // Dim everything behind the dialog.
        let all = f.area();
        f.buffer_mut().set_style(all, Style::new().add_modifier(Modifier::DIM));
        draw_dialog(f, d, app);
    }
}

/// Draws the current TUI state without mutating scroll caches (used during PTY handoff).
pub fn draw_snapshot(f: &mut Frame, app: &App) {
    let gap_h = u16::from(!compact(f.area()) || app.view == View::Hidden);
    let [top, gap, body, foot] =
        Layout::vertical([Constraint::Length(1), Constraint::Length(gap_h), Constraint::Min(1), Constraint::Length(1)]).areas(f.area());
    if matches!(app.screen, Screen::Detail(_)) {
        draw_detail_snapshot(f, top, body, app);
    } else {
        draw_tabs(f, top, app);
        if let Some(s) = &app.search {
            let mut scroll = s.scroll;
            draw_search(f, body, app, &mut scroll);
        } else {
            if app.view == View::Hidden {
                draw_hidden_note(f, gap);
            }
            let mut table = app.table;
            draw_list(f, body, app, &mut table);
        }
    }
    draw_footer(f, foot, app);
    if let Some(d) = &app.dialog {
        let all = f.area();
        f.buffer_mut().set_style(all, Style::new().add_modifier(Modifier::DIM));
        draw_dialog(f, d, app);
    }
}

// ---------- building blocks ----------

/// A rounded pane with its title on the top border.
fn pane(title: &str, focus: bool) -> Block<'static> {
    let st = if focus { accent() } else { line() };
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(st)
        .title(Line::from(vec![
            Span::styled("─ ", st),
            Span::styled(title.to_string(), if focus { key() } else { theme::on_border().add_modifier(Modifier::BOLD) }),
            Span::raw(" "),
        ]))
        .padding(Padding::horizontal(1))
}

/// Text at the right end of a border.
fn edge(text: impl Into<String>) -> Line<'static> {
    edge_spans(vec![Span::styled(text.into(), theme::on_border())])
}

fn edge_spans(spans: Vec<Span<'static>>) -> Line<'static> {
    let mut v = vec![Span::raw(" ")];
    v.extend(spans);
    v.push(Span::styled(" ─", line()));
    Line::from(v).right_aligned()
}

/// Key hints: the key highlighted, then what it does.
fn hints(pairs: &[(&str, &str)]) -> Vec<Span<'static>> {
    hints_gap(pairs, 3)
}

/// Key hints that fit `w` columns. Each has a rank, 0 = always shown: a long line first gets
/// narrower gaps, then loses its highest ranks, the rightmost first.
fn fit_hints(items: &[(&str, &str, u8)], w: usize) -> Vec<Span<'static>> {
    let mut keep = vec![true; items.len()];
    let mut gap = 3;
    loop {
        let shown: Vec<&(&str, &str, u8)> = items.iter().zip(&keep).filter(|(_, k)| **k).map(|(h, _)| h).collect();
        let len: usize = shown.iter().map(|(k, l, _)| k.chars().count() + 1 + l.chars().count()).sum::<usize>() + gap * shown.len().saturating_sub(1);
        if len <= w {
            break;
        }
        if gap == 3 {
            gap = 2;
            continue;
        }
        let worst = items.iter().enumerate().filter(|(i, h)| keep[*i] && h.2 > 0).max_by_key(|(i, h)| (h.2, *i)).map(|(i, _)| i);
        match worst {
            Some(i) => keep[i] = false,
            None => break,
        }
    }
    let shown: Vec<(&str, &str)> = items.iter().zip(&keep).filter(|(_, k)| **k).map(|(h, _)| (h.0, h.1)).collect();
    hints_gap(&shown, gap)
}

fn hints_gap(pairs: &[(&str, &str)], gap: usize) -> Vec<Span<'static>> {
    let mut v = Vec::new();
    for (i, (k, what)) in pairs.iter().enumerate() {
        if i > 0 {
            v.push(Span::raw(" ".repeat(gap)));
        }
        v.push(Span::styled(k.to_string(), key()));
        v.push(Span::raw(format!(" {what}")));
    }
    v
}

fn width(spans: &[Span]) -> usize {
    spans.iter().map(Span::width).sum()
}

/// `left` and `right` on one line of `w` columns; `right` is left out when both do not fit.
fn spread(left: Vec<Span<'static>>, right: Vec<Span<'static>>, w: usize) -> Line<'static> {
    let (lw, rw) = (width(&left), width(&right));
    let mut spans = left;
    if lw + rw + 2 <= w {
        spans.push(Span::raw(" ".repeat(w - lw - rw)));
        spans.extend(right);
    }
    Line::from(spans)
}

/// A list row: the marker, and for the selected row the selection color over the full width.
fn row_line(spans: Vec<Span<'static>>, on: bool, w: usize) -> Line<'static> {
    let mut v = vec![if on { Span::styled("▌ ", accent()) } else { Span::raw("  ") }];
    v.extend(spans);
    if !on {
        return Line::from(v);
    }
    let used = width(&v);
    v.push(Span::raw(" ".repeat(w.saturating_sub(used))));
    Line::from(v).style(theme::selected())
}

/// Shortens a path from the left: `…/Projects/menuland-bolt`.
fn truncate_left(s: &str, max: usize) -> String {
    let flat: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let n = flat.chars().count();
    if n <= max {
        return flat;
    }
    if max == 0 {
        return String::new();
    }
    let tail: String = flat.chars().skip(n - (max - 1)).collect();
    format!("…{tail}")
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// Tokens without the unit: `46k`, `<1k`.
fn k(n: i64) -> String {
    if n < 1000 { "<1k".into() } else { format!("{}k", (n + 500) / 1000) }
}

// ---------- top and bottom lines ----------

/// Brand, view tabs and filter; on a narrow screen the line drops words, then tabs.
fn draw_tabs(f: &mut Frame, area: Rect, app: &App) {
    let w = area.width as usize;
    let head = |full: bool, all_tabs: bool| {
        let mut v = vec![Span::styled(if full { "◆ frag" } else { "◆" }, theme::brand()), Span::raw(if full { "   " } else { " " })];
        for (i, view) in View::ALL.into_iter().enumerate() {
            if view != app.view && !all_tabs {
                continue;
            }
            if v.len() > 2 {
                v.push(Span::raw(" "));
            }
            let label = format!(" {} {} ", view.title(), app.counts[i]);
            v.push(if view == app.view { Span::styled(label, theme::pill()) } else { Span::raw(label) });
        }
        v
    };
    let filter = match app.filter {
        Filter::Cwd => format!("this folder {}", home_rel(&app.ctx.paths, &app.cwd)),
        other => other.label(),
    };
    // `? Keys` stays on every width: the key line at the bottom does not repeat it.
    let right = |label: bool, filter: Option<&str>, gap: usize| {
        let mut v = Vec::new();
        if let Some(x) = filter {
            if label {
                v.push(Span::raw("Filter: "));
            }
            v.push(Span::styled(x.to_string(), bold()));
            v.push(Span::raw(" ".repeat(gap)));
        }
        v.extend(hints(&[("?", "Keys")]));
        v
    };
    let tries = [
        (head(true, true), right(true, Some(&filter), 4)),
        (head(true, true), right(false, Some(&filter), 4)),
        (head(false, true), right(false, Some(&filter), 2)),
        (head(false, false), right(false, Some(&filter), 2)),
        (head(false, false), right(false, None, 0)),
    ];
    let fit = tries.iter().position(|(l, r)| width(l) + width(r) + 2 <= w).unwrap_or(tries.len() - 1);
    let (l, r) = tries.into_iter().nth(fit).unwrap();
    f.render_widget(Paragraph::new(spread(l, r, w)), area);
}

fn draw_hidden_note(f: &mut Frame, area: Rect) {
    let mut l = vec![Span::raw(
        "  Hidden automatically: subagents, one-shot runs (claude -p, codex exec), no task, no reply, test prompts, shorter copies.   ",
    )];
    l.extend(hints(&[("r", "Show again")]));
    f.render_widget(Paragraph::new(Line::from(l)), area);
}

fn draw_footer(f: &mut Frame, area: Rect, app: &App) {
    let w = area.width as usize;
    let l = if let Some(b) = &app.busy {
        Line::from(vec![Span::styled("… ", key()), Span::styled(b.clone(), bold())])
    } else if let Some(m) = &app.msg {
        let text: String = m.text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
        if m.err {
            Line::from(vec![Span::styled("✗ ", theme::err()), Span::styled(text, theme::err())])
        } else {
            Line::from(vec![Span::styled("✓ ", theme::ok()), Span::raw(text)])
        }
    } else if app.search.is_some() {
        let mut v = vec![Span::raw("type to search   ")];
        v.extend(fit_hints(&[("↑↓", "Move", 1), ("enter", "Continue", 0), ("tab", "Details at this prompt", 0), ("esc", "Close", 0)], w.saturating_sub(17)));
        Line::from(v)
    } else if matches!(app.screen, Screen::Detail(_)) {
        Line::from(fit_hints(
            &[
                ("↑↓", "Scroll", 1),
                ("PgUp PgDn", "Page", 3),
                ("g G", "Start/End", 4),
                ("o", "Tool outputs", 2),
                ("enter", "Continue", 0),
                ("t", "Transfer", 2),
                ("e", "Rename", 3),
                ("esc", "Back", 0),
            ],
            w,
        ))
    } else {
        let k = &app.ctx.cfg.keys;
        let status = match app.view {
            View::Active => (k.get(KeyAction::Archive), "Archive"),
            View::Archived => (k.get(KeyAction::Reopen), "Reopen"),
            View::Hidden => (k.get(KeyAction::Reopen), "Show again"),
            View::Trashed => (k.get(KeyAction::Reopen), "Restore"),
        };
        Line::from(fit_hints(
            &[
                ("enter", "Continue", 0),
                (k.get(KeyAction::Transfer), "Transfer", 2),
                (k.get(KeyAction::New), "New", 1),
                (k.get(KeyAction::Search), "Search", 1),
                (k.get(KeyAction::Details), "Details", 2),
                (k.get(KeyAction::Rename), "Rename", 5),
                (k.get(KeyAction::Sort), "Sort", 3),
                (k.get(KeyAction::Filter), "Filter", 3),
                (k.get(KeyAction::View), "View", 2),
                (status.0, status.1, 4),
                (k.get(KeyAction::Delete), "Delete", 4),
                (k.get(KeyAction::Usage), "Usage", 3),
                (k.get(KeyAction::Settings), "Settings", 4),
                (k.get(KeyAction::Quit), "Quit", 0),
            ],
            w,
        ))
    };
    f.render_widget(Paragraph::new(l), area);
}

// ---------- session list ----------

fn draw_list(f: &mut Frame, area: Rect, app: &App, table_state: &mut ratatui::widgets::TableState) {
    let hidden = app.view == View::Hidden;
    let tight = compact(f.area());
    let block = pane(if hidden { "Hidden sessions" } else { "Sessions" }, false);
    let block = if tight { block.borders(ratatui::widgets::Borders::TOP) } else { block };
    let inner = block.inner(area);
    let w = inner.width as usize;
    // Reserve room for the session title and give Folder a little over half the flexible space.
    // Keep room for each header's sort arrow, and drop optional columns on narrow screens.
    let min_title = 21;
    let min_folder = 8;
    let mut cols: Vec<SortCol> = [SortCol::Hidden, SortCol::Agent, SortCol::Folder, SortCol::Prompts, SortCol::Size, SortCol::LastActive]
        .into_iter()
        .filter(|c| *c != SortCol::Hidden || hidden)
        .collect();
    // Two letters per agent, one space between them, and room for "Agent ▲".
    let agent_w = (3 * AgentKind::ALL.len() - 1).max(7);
    let fixed = |c: SortCol| match c {
        SortCol::Hidden => 16,
        SortCol::Agent => agent_w,
        SortCol::Prompts => 7,
        SortCol::Size => 8,
        SortCol::LastActive => 13,
        _ => 0,
    };
    let layout = |cols: &[SortCol]| {
        let rest = w.saturating_sub(cols.iter().map(|c| fixed(*c) + 2).sum());
        let folder_w = if cols.contains(&SortCol::Folder) {
            (rest * 55 / 100).min(48).min(rest.saturating_sub(min_title))
        } else {
            0
        };
        (rest - folder_w, folder_w)
    };
    for drop in [SortCol::Size, SortCol::Prompts, SortCol::Agent, SortCol::Folder, SortCol::Hidden, SortCol::LastActive] {
        if drop == app.sort.col {
            continue;
        }
        let (session_w, folder_w) = layout(&cols);
        if session_w >= min_title && (folder_w >= min_folder || !cols.contains(&SortCol::Folder)) {
            break;
        }
        cols.retain(|c| *c != drop);
    }
    let (session_w, folder_w) = layout(&cols);
    let mut widths = vec![session_w];
    widths.extend(cols.iter().map(|c| if *c == SortCol::Folder { folder_w } else { fixed(*c) }));

    // The sorted column carries an arrow. Every column keeps the arrow's place, so no name moves:
    // after the name, or before it in the right-aligned number columns.
    let title = |c: SortCol| {
        let arrow = match (app.sort.col == c, app.sort.desc) {
            (false, _) => " ",
            (true, true) => "▼",
            (true, false) => "▲",
        };
        let name = if c == SortCol::Session { "  Session" } else { c.title() };
        let arrow = Span::styled(arrow, accent());
        Cell::from(if matches!(c, SortCol::Prompts | SortCol::Size) {
            Line::from(vec![arrow, Span::raw(" "), Span::raw(name)]).right_aligned()
        } else {
            Line::from(vec![Span::raw(name), Span::raw(" "), arrow])
        })
    };
    let mut head = vec![title(SortCol::Session)];
    head.extend(cols.iter().map(|c| title(*c)));
    let header = Row::new(head).style(bold()).bottom_margin(u16::from(!tight));

    let now = now_ms();
    let (paths, cfg) = (&app.ctx.paths, &app.ctx.cfg);
    let rows: Vec<Row> = app
        .sessions
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let on = i == app.sel;
            let placeholder = s.title == "untitled" || s.title == PLACEHOLDER_TITLE;
            let mut cells = vec![Cell::from(Line::from(vec![
                if on { Span::styled("▌ ", accent()) } else { Span::raw("  ") },
                Span::styled(truncate(&s.title, session_w.saturating_sub(2)), if placeholder { theme::italic() } else { plain() }),
            ]))];
            for c in &cols {
                cells.push(match c {
                    SortCol::Hidden => {
                        let reason = theme::hidden_label(s.hidden.as_deref().unwrap_or("")).to_string();
                        Cell::from(Span::styled(reason, theme::warn()))
                    }
                    SortCol::Agent => Cell::from(Line::from(theme::agent_codes(&s.chain))),
                    SortCol::Folder => Cell::from(truncate_left(&home_rel(paths, &s.cwd), folder_w)),
                    SortCol::Prompts => Cell::from(Line::from(s.turns.to_string()).right_aligned()),
                    SortCol::Size => Cell::from(Line::from(theme::token_amount(cli::size_tokens(cfg, s))).right_aligned()),
                    _ => Cell::from(theme::last_active(s.last_activity_at.or(Some(s.updated_at)), now)),
                });
            }
            let row = Row::new(cells);
            if on { row.style(theme::selected()) } else { row }
        })
        .collect();
    let table = Table::new(rows, widths.into_iter().map(|c| Constraint::Length(c as u16))).header(header).column_spacing(2);
    table_state.select(if app.sessions.is_empty() { None } else { Some(app.sel) });
    f.render_stateful_widget(table, inner, table_state);
    if inner.height > 1 && !tight {
        f.render_widget(Paragraph::new(Span::styled("─".repeat(w), line())), Rect { y: inner.y + 1, height: 1, ..inner });
    }

    let n = app.sessions.len();
    let visible = (inner.height as usize).saturating_sub(if tight { 1 } else { 2 });
    let first = table_state.offset();
    let range = format!("{}–{} of {n}", first + 1, (first + visible).min(n));
    // Without a bottom border the range goes to the right of the top one.
    let block = match (n > 0 && visible > 0, tight) {
        (false, _) => block,
        (true, false) => block.title_bottom(edge(range)),
        (true, true) => block.title(edge(range).right_aligned()),
    };
    f.render_widget(block, area);
    if n == 0 && inner.height > 0 {
        let y = inner.y + 3.min(inner.height - 1);
        let mut l = vec![Span::raw("No sessions in this view.   ")];
        l.extend(hints(&[("n", "New session"), ("tab", "Other views"), ("f", "Filter")]));
        f.render_widget(Paragraph::new(Line::from(l)), Rect { y, height: 1, ..inner });
    }
}

// ---------- search ----------

fn draw_search(f: &mut Frame, area: Rect, app: &App, scroll: &mut usize) {
    let now = now_ms();
    let view = app.view.title();
    let paths = app.ctx.paths.clone();
    let tight = compact(f.area());
    let Some(s) = &app.search else { return };
    let [input, list] = Layout::vertical([Constraint::Length(if tight { 1 } else { 3 }), Constraint::Min(1)]).areas(area);

    let mut counts: HashMap<&str, usize> = HashMap::new();
    for h in &s.hits {
        *counts.entry(h.session_id.as_str()).or_default() += 1;
    }
    let block = pane(&format!("Search in {view}"), true);
    let inner = if tight { input } else { block.inner(input) };
    if !tight {
        f.render_widget(block, input);
    }
    let status = match (s.query.is_empty(), s.hits.len()) {
        (true, _) => "type to search".to_string(),
        (false, 0) => "no matches".to_string(),
        (false, n) if n >= SEARCH_LIMIT => format!("newest {n} matches in {}", plural(counts.len(), "session", "sessions")),
        (false, n) => format!("{} in {}", plural(n, "match", "matches"), plural(counts.len(), "session", "sessions")),
    };
    let query = vec![Span::styled("/ ", key()), Span::raw(s.query.clone()), Span::raw("▏")];
    f.render_widget(Paragraph::new(spread(query, vec![Span::raw(status)], inner.width as usize)), inner);

    let block = pane("Matches by session", false);
    let block = if tight { block.borders(ratatui::widgets::Borders::TOP) } else { block };
    let inner = block.inner(list);
    let w = inner.width as usize;
    // Short screens: the matches only, no column names.
    let head_h = if tight { 0 } else { 2.min(inner.height) };
    if !tight {
        let head = Line::from(format!("{:>8}  {:<12}  Match", "Prompt", "Time")).style(bold());
        f.render_widget(Paragraph::new(head), Rect { height: 1.min(inner.height), ..inner });
        if inner.height > 1 {
            f.render_widget(Paragraph::new(Span::styled("─".repeat(w), line())), Rect { y: inner.y + 1, height: 1, ..inner });
        }
    }
    let body = Rect { y: inner.y + head_h, height: inner.height.saturating_sub(head_h), ..inner };

    let mut lines = Vec::new();
    let (mut sel_top, mut sel_line) = (0, 0);
    let mut prev: Option<&str> = None;
    for (i, h) in s.hits.iter().enumerate() {
        if prev != Some(h.session_id.as_str()) {
            if prev.is_some() {
                lines.push(Line::raw(""));
            }
            if i == s.sel {
                // Show the group header with its first hit.
                sel_top = lines.len();
            }
            lines.extend(group_head(h, s.sessions.get(&h.session_id), counts[h.session_id.as_str()], &paths, w, now));
            prev = Some(&h.session_id);
        } else if i == s.sel {
            sel_top = lines.len();
        }
        if i == s.sel {
            sel_line = lines.len();
        }
        lines.push(hit_line(h, i == s.sel, w, now));
    }
    let h = (body.height as usize).max(1);
    if sel_top < *scroll {
        *scroll = sel_top;
    }
    if sel_line >= *scroll + h {
        *scroll = sel_line + 1 - h;
    }
    f.render_widget(Paragraph::new(lines).scroll((*scroll as u16, 0)), body);
    let block = match (s.hits.is_empty(), tight) {
        (true, _) => block,
        (false, false) => block.title_bottom(edge(format!("match {} of {}", s.sel + 1, s.hits.len()))),
        (false, true) => block.title(edge(format!("match {} of {}", s.sel + 1, s.hits.len())).right_aligned()),
    };
    f.render_widget(block, list);
}

/// Session title, and on the right its agents, folder, number of matches and last activity; on
/// two lines when they do not fit one.
fn group_head(h: &SearchHit, s: Option<&SessionRow>, n: usize, paths: &Paths, w: usize, now: i64) -> Vec<Line<'static>> {
    let mut right = Vec::new();
    if let Some(s) = s {
        right.extend(theme::agents(&s.chain));
        right.push(Span::raw(format!(" · {} · ", home_rel(paths, &s.cwd))));
    }
    right.push(Span::raw(plural(n, "match", "matches")));
    if let Some(t) = s.and_then(|s| s.last_activity_at) {
        right.push(Span::raw(format!(" · {}", theme::last_active(Some(t), now))));
    }
    // Too narrow for both: the full title on its own line, the rest under it.
    if h.session_title.chars().count() + 2 + width(&right) <= w {
        return vec![spread(vec![Span::styled(h.session_title.clone(), bold())], right, w)];
    }
    let mut under = vec![Span::raw("  ")];
    under.extend(right);
    let mut v = wrap_line(&Line::from(Span::styled(h.session_title.clone(), bold())), w.max(1));
    v.extend(wrap_line(&Line::from(under), w.max(1)));
    v
}

/// Prompt, time, who wrote it, and the snippet with the matches highlighted.
fn hit_line(h: &SearchHit, on: bool, w: usize, now: i64) -> Line<'static> {
    let (from, from_style) = match h.kind {
        ItemKind::User => ("You".to_string(), theme::you()),
        ItemKind::Assistant => (h.agent.name().to_string(), theme::agent(h.agent)),
        ItemKind::Tool => (format!("▸ {}", h.tool_name.as_deref().unwrap_or("tool")), plain()),
        ItemKind::CompactSummary => ("summary".to_string(), plain()),
        ItemKind::Reasoning => ("thinking".to_string(), plain()),
        other => (other.as_str().to_string(), plain()),
    };
    let time = h.ts.map(|t| theme::stamp(t, now)).unwrap_or_default();
    let mut spans = vec![
        Span::raw(format!("{:>6}  {time:<12}  ", format!("#{}", h.turn))),
        Span::styled(format!("{:<10}", truncate(&from, 9)), from_style),
    ];
    let mut room = w.saturating_sub(2 + 6 + 2 + 12 + 2 + 10);
    for (i, part) in h.snippet.split(['«', '»']).enumerate() {
        let text: String = part.chars().map(|c| if c.is_control() { ' ' } else { c }).take(room).collect();
        room -= text.chars().count();
        spans.push(if i % 2 == 1 { Span::styled(text, theme::hit()) } else { Span::raw(text) });
        if room == 0 {
            break;
        }
    }
    row_line(spans, on, w)
}

// ---------- detail ----------

fn draw_detail(f: &mut Frame, top: Rect, body: Rect, app: &mut App) {
    let Screen::Detail(d) = &app.screen else { return };
    let (conv, block, tight) = draw_detail_chrome(f, top, body, app, d);
    let inner = block.inner(conv);
    let Screen::Detail(d) = &mut app.screen else { return };
    d.view_h = inner.height as usize;
    d.ensure_lines(inner.width as usize);
    d.scroll = d.scroll.min(d.lines.len().saturating_sub(d.view_h));
    draw_detail_conv(f, conv, block, tight, &d.lines, d.scroll, d.view_h);
}

fn draw_detail_snapshot(f: &mut Frame, top: Rect, body: Rect, app: &App) {
    let Screen::Detail(d) = &app.screen else { return };
    let (conv, block, tight) = draw_detail_chrome(f, top, body, app, d);
    let view_h = block.inner(conv).height as usize;
    let scroll = d.scroll.min(d.lines.len().saturating_sub(view_h));
    draw_detail_conv(f, conv, block, tight, &d.lines, scroll, view_h);
}

fn draw_detail_chrome(f: &mut Frame, top: Rect, body: Rect, app: &App, d: &Detail) -> (Rect, Block<'static>, bool) {
    let now = now_ms();
    let view = app.view.title();
    let paths = app.ctx.paths.clone();
    let (dialog, markers, io) = app.tokens(&d.session);
    let total = cli::size_tokens(&app.ctx.cfg, &d.session);
    let s = &d.session;
    let started = d.segs.iter().filter_map(|g| g.started_at).min().unwrap_or(s.created_at);

    let left = vec![
        Span::styled("◆ frag", theme::brand()),
        Span::raw(format!("   {view}  ›  ")),
        Span::styled(truncate(&s.title, (top.width as usize).saturating_sub(30)), bold()),
    ];
    f.render_widget(Paragraph::new(spread(left, hints(&[("esc", "Back")]), top.width as usize)), top);

    // Overview and segments give way to the conversation on short terminals.
    let seg_h = (d.segs.len().min(6) + 3 + usize::from(d.segs.len() > 6)) as u16;
    // Narrow: one label and value per line instead of two side by side.
    let one_col = body.width < 72;
    let over_h: u16 = if one_col { 10 } else { 6 };
    let (show_over, show_segs) = (body.height >= over_h + seg_h + 6, body.height >= seg_h + 6);
    let mut cons = Vec::new();
    if show_over {
        cons.push(Constraint::Length(over_h));
    }
    if show_segs {
        cons.push(Constraint::Length(seg_h));
    }
    cons.push(Constraint::Min(3));
    let areas = Layout::vertical(cons).split(body);
    let mut next = 0;
    if show_over {
        let block = pane("Overview", false);
        let inner = block.inner(areas[next]);
        f.render_widget(block, areas[next]);
        let half = inner.width as usize / 2;
        let v = |t: String| vec![Span::styled(t, bold())];
        let mut status = v(s.status.clone());
        if let Some(h) = &s.hidden {
            status.push(Span::raw(" · hidden: "));
            status.push(Span::styled(theme::hidden_label(h).to_string(), theme::warn()));
        }
        let agents = theme::agents(&s.chain).into_iter().map(|sp| sp.patch_style(bold())).collect();
        let mut size = v(theme::tokens(total));
        size.push(Span::raw(format!("  (text {} · tool markers {})", k(dialog), k(markers))));
        let pairs = [
            (("Agent", agents), ("Folder", v(home_rel(&paths, &s.cwd)))),
            (("Status", status), ("Last active", v(theme::last_active(s.last_activity_at.or(Some(s.updated_at)), now)))),
            (("Prompts", v(s.turns.to_string())), ("Started", v(theme::date_time(started)))),
            (("Dialog size", size), ("Tool I/O", v(theme::tokens(io)))),
        ];
        let lines: Vec<Line> = if one_col {
            let one = |(l, mut val): (&str, Vec<Span<'static>>)| {
                let mut spans = vec![Span::raw(format!("{l:<14}"))];
                spans.append(&mut val);
                wrap_line(&Line::from(spans), inner.width as usize)
            };
            // The size note goes last; it is the first to be cut on a small pane.
            let mut all: Vec<_> = pairs.into_iter().flat_map(|(a, b)| [a, b]).collect();
            let size = all.iter().position(|(l, _)| *l == "Dialog size").unwrap_or(0);
            let last = all.remove(size);
            all.push(last);
            all.into_iter().flat_map(one).collect()
        } else {
            pairs.into_iter().map(|(a, b)| pair_line(a, b, half)).collect()
        };
        f.render_widget(Paragraph::new(lines), inner);
        next += 1;
    }
    if show_segs {
        draw_segments(f, areas[next], &d.segs);
        next += 1;
    }

    let conv = areas[next];
    let (state, act) = if d.show_tools { ("shown", "hide") } else { ("hidden", "show") };
    let mut note = vec![Span::styled(format!("tool outputs {state} · "), theme::on_border())];
    // The key keeps its color; the rest must not take the border's.
    note.extend(hints(&[("o", act)]).into_iter().map(|s| if s.style.fg.is_none() { s.patch_style(theme::on_border()) } else { s }));
    let tight = compact(f.area());
    let block = pane("Conversation", false).title(edge_spans(note));
    let block = if tight { block.borders(ratatui::widgets::Borders::TOP) } else { block };
    (conv, block, tight)
}

fn draw_detail_conv(
    f: &mut Frame,
    conv: Rect,
    block: Block<'static>,
    tight: bool,
    lines: &[DLine],
    scroll: usize,
    view_h: usize,
) {
    let inner = block.inner(conv);
    let w = inner.width as usize;
    let shown: Vec<Line> = lines.iter().skip(scroll).take(view_h).map(|l| dialog_line(l, w)).collect();
    let block = match (lines.len() > view_h, tight) {
        (false, _) => block,
        (true, false) => block.title_bottom(edge(format!("{}%", scroll * 100 / (lines.len() - view_h)))),
        // No bottom border: the position goes to the top one.
        (true, true) => block.title(edge(format!("{}%", scroll * 100 / (lines.len() - view_h))).right_aligned()),
    };
    f.render_widget(block, conv);
    f.render_widget(Paragraph::new(shown), inner);
}

/// Two label/value pairs side by side; the second starts in the middle.
fn pair_line(a: (&str, Vec<Span<'static>>), b: (&str, Vec<Span<'static>>), half: usize) -> Line<'static> {
    let mut spans = vec![Span::raw(format!("{:<14}", a.0))];
    let used = 14 + width(&a.1);
    spans.extend(a.1);
    spans.push(Span::raw(" ".repeat(half.saturating_sub(used).max(2))));
    spans.push(Span::raw(format!("{:<14}", b.0)));
    spans.extend(b.1);
    Line::from(spans)
}

fn draw_segments(f: &mut Frame, area: Rect, segs: &[SegmentRow]) {
    let block = pane("Segments", false);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let header = Row::new(vec![
        Cell::from("#"),
        Cell::from("Agent"),
        Cell::from("Model"),
        Cell::from("Effort"),
        Cell::from(Line::from("Prompts").right_aligned()),
        Cell::from("Started as"),
    ])
    .style(bold());
    let mut rows: Vec<Row> = segs
        .iter()
        .take(6)
        .enumerate()
        .map(|(i, g)| {
            let started = match (g.origin.as_str(), g.transferred_from.as_ref().and_then(|f| segs.iter().position(|s| &s.id == f))) {
                ("transferred", Some(p)) => format!("transfer from #{}", p + 1),
                ("transferred", None) => "transfer".into(),
                _ => "native session".into(),
            };
            Row::new(vec![
                Cell::from((i + 1).to_string()),
                Cell::from(Span::styled(g.agent.name(), theme::agent(g.agent))),
                Cell::from(g.model.clone().unwrap_or_else(|| "?".into())),
                Cell::from(g.effort.clone().unwrap_or_else(|| "?".into())),
                Cell::from(Line::from(g.turns.to_string()).right_aligned()),
                Cell::from(started),
            ])
        })
        .collect();
    if segs.len() > 6 {
        rows.push(Row::new(vec![Cell::from(""), Cell::from(format!("… {} more segments", segs.len() - 6))]));
    }
    let widths = [
        Constraint::Length(2),
        Constraint::Length(8),
        Constraint::Length(20),
        Constraint::Length(8),
        Constraint::Length(7),
        Constraint::Fill(1),
    ];
    f.render_widget(Table::new(rows, widths).header(header).column_spacing(2), inner);
}

fn tone(t: Tone) -> Style {
    match t {
        Tone::Plain => plain(),
        Tone::Bold => bold(),
        Tone::Accent => accent(),
        Tone::Line => line(),
        Tone::Err => theme::err(),
        Tone::You => theme::you(),
        Tone::Agent(a) => theme::agent(a).add_modifier(Modifier::BOLD),
    }
}

fn dialog_line(l: &DLine, w: usize) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = l.parts.iter().map(|(t, k)| Span::styled(t.clone(), tone(*k))).collect();
    let used = width(&spans);
    if l.kind == LineKind::Rule {
        let side = w.saturating_sub(used + 2) / 2;
        let mut v = vec![Span::styled("─".repeat(side), line()), Span::raw(" ")];
        v.extend(spans);
        v.push(Span::raw(" "));
        v.push(Span::styled("─".repeat(w.saturating_sub(used + 2 + side)), line()));
        return Line::from(v);
    }
    if let Some(r) = &l.right {
        spans.push(Span::raw(" ".repeat(w.saturating_sub(used + r.chars().count()).max(1))));
        spans.push(Span::raw(r.clone()));
    }
    Line::from(spans)
}

// ---------- dialogs ----------

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect { x: area.x + (area.width - w) / 2, y: area.y + (area.height - h) / 2, width: w, height: h }
}

fn frame(title: &str, danger: bool) -> Block<'static> {
    let st = if danger { theme::err() } else { accent() };
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(st)
        .title(Line::from(vec![Span::styled("─ ", st), Span::styled(title.to_string(), st.add_modifier(Modifier::BOLD)), Span::raw(" ")]))
        .padding(Padding::new(2, 2, 1, 0))
}

/// The focus mark and the label of a form field, 12 columns.
fn field_head(label: &str, active: bool) -> Vec<Span<'static>> {
    vec![
        if active { Span::styled("▸ ", accent()) } else { Span::raw("  ") },
        Span::styled(format!("{label:<10}"), if active { bold() } else { plain() }),
    ]
}

/// A form field: choices as `‹ value ›`, text with a cursor when focused.
fn field(label: &str, value: String, active: bool, text: bool) -> Line<'static> {
    let v = match (text, active) {
        (true, true) => format!(" {value}▏ "),
        (true, false) => format!(" {value} "),
        _ => format!(" ‹ {value} › "),
    };
    let mut spans = field_head(label, active);
    spans.push(Span::styled(v, if active { theme::selected() } else { plain() }));
    Line::from(spans)
}

/// The folder of a new session: green when it exists, red when it does not.
fn folder_field(value: &str, state: FolderState, active: bool) -> Line<'static> {
    let mut l = field("Folder", value.to_string(), active, true);
    let (color, note) = match state {
        FolderState::Exists => (theme::ok(), "✓"),
        FolderState::Missing => (theme::err(), "✗ does not exist"),
        FolderState::NotDir => (theme::err(), "✗ not a folder"),
        FolderState::Empty => (theme::err(), "✗ enter a folder"),
    };
    if let Some(v) = l.spans.last_mut() {
        v.style = v.style.patch(color);
    }
    // The value already ends with a space.
    l.spans.push(Span::styled(note, color));
    l
}

fn hint_line(pairs: &[(&str, &str)]) -> Line<'static> {
    Line::from(hints(pairs))
}

fn draw_dialog(f: &mut Frame, d: &Dialog, app: &App) {
    let area = f.area();
    let (title, danger, lines, w, h): (&str, bool, Vec<Line>, u16, u16) = match d {
        Dialog::Transfer(t) => return draw_transfer(f, t, area),
        Dialog::Progress(p) => return draw_progress(f, p, area),
        Dialog::Settings(st) => return draw_settings(f, st, app, area),
        Dialog::Publish(p) => return draw_publish(f, p, area),
        Dialog::Usage(u) => return draw_usage(f, u, app, area),
        Dialog::Help => {
            let k = &app.ctx.cfg.keys;
            let sort_pair = format!("{}  {}", k.get(KeyAction::Sort), k.get(KeyAction::SortDir));
            let ar_pair = format!("{}  {}", k.get(KeyAction::Archive), k.get(KeyAction::Reopen));
            let quit_pair = format!("{}  esc", k.get(KeyAction::Quit));
            let view_pair = if k.get(KeyAction::View) == "tab" { "tab  A".into() } else { k.get(KeyAction::View).to_string() };
            let keys: Vec<(String, &'static str)> = vec![
                ("↑↓  j k".into(), "Move"),
                ("g  G".into(), "Top / bottom"),
                ("enter".into(), "Continue (asks which agent when it is in both)"),
                (k.get(KeyAction::Transfer).into(), "Continue in another agent"),
                (k.get(KeyAction::New).into(), "New session"),
                (k.get(KeyAction::Rename).into(), "Rename session"),
                (k.get(KeyAction::Search).into(), "Search, live: enter continues, tab shows details"),
                (k.get(KeyAction::Filter).into(), "Filter: all / agent / this folder"),
                (sort_pair, "Sort by the next column / reverse the order"),
                (k.get(KeyAction::Usage).into(), "Usage & live quotas for every agent"),
                (k.get(KeyAction::Settings).into(), "Settings: instructions, skills, subagents, memory, MCP, keys"),
                (view_pair, "Views: Active / Archived / Hidden / Trash"),
                (k.get(KeyAction::Details).into(), "Details (o shows tool outputs)"),
                (ar_pair, "Archive / reopen (reopen also restores trashed files"),
                (String::new(), "and shows a hidden session again)"),
                (k.get(KeyAction::Delete).into(), "Delete: move to the trash, optionally the native files"),
                (k.get(KeyAction::Pick).into(), "Attach a segment to another session"),
                (k.get(KeyAction::Refresh).into(), "Re-index"),
                (quit_pair, "Quit / back, close"),
            ];
            let n = keys.len() as u16;
            let lines = keys
                .into_iter()
                .map(|(k, what)| Line::from(vec![Span::styled(format!("{k:<12}"), key()), Span::raw(what)]))
                .collect();
            ("Keys", false, lines, 74, n + 3)
        }
        Dialog::New(n) => {
            let state = folder_state(&app.ctx.paths.home, &n.cwd);
            let iw = (76u16.min(area.width) as usize).saturating_sub(6);
            let mut v = vec![
                field("Agent", n.agent.name().to_string(), n.field == 0, false),
                folder_field(&n.cwd, state, n.field == 1),
                field("Title", n.title.clone(), n.field == 2, true),
                Line::raw(""),
            ];
            if n.create {
                let p = folder_path(&app.ctx.paths.home, &n.cwd).map(|p| p.display().to_string()).unwrap_or_default();
                v.push(Line::styled(format!("Folder {} does not exist. Create it?", truncate_left(&p, iw.saturating_sub(34).clamp(8, 50))), bold()));
                v.push(Line::from(fit_hints(&[("y enter", "Create and start", 0), ("n esc", "Back", 0)], iw)));
            } else {
                v.push(Line::from(fit_hints(&[("tab ↑↓", "Field", 1), ("←→", "Change", 2), ("enter", "Start", 0), ("esc", "Cancel", 0)], iw)));
            }
            if let Some(e) = &n.error {
                v.push(Line::raw(""));
                v.push(Line::styled(truncate(e, iw), theme::err()));
            }
            let h = v.len() as u16 + 3;
            ("New session", false, v, 76, h)
        }
        Dialog::Rename(r) => {
            let iw = (76u16.min(area.width) as usize).saturating_sub(6);
            let mut v = vec![
                field("Title", r.title.clone(), true, true),
                Line::raw(""),
                Line::from(fit_hints(&[("enter", "Save", 0), ("ctrl+u", "Clear", 1), ("esc", "Cancel", 0)], iw)),
            ];
            if let Some(e) = &r.error {
                v.push(Line::raw(""));
                v.push(Line::styled(truncate(e, iw), theme::err()));
            }
            let h = v.len() as u16 + 3;
            ("Rename session", false, v, 76, h)
        }
        Dialog::Continue(c) => {
            let w = (92u16.min(area.width) as usize).saturating_sub(6);
            let mut v = vec![Line::styled(format!("Continue “{}” in:", c.title), bold()), Line::raw("")];
            for (i, o) in c.opts.iter().enumerate() {
                let state = if !o.behind() {
                    "up to date · resumes its session".to_string()
                } else {
                    let missed = if o.prompts > 0 {
                        plural(o.prompts as usize, "prompt", "prompts")
                    } else {
                        plural(o.replies as usize, "reply", "replies")
                    };
                    format!("{missed} behind · catches up in a new {} session", o.agent.name())
                };
                let mut spans = vec![Span::styled(format!("{:<8}", o.agent.name()), theme::agent(o.agent).add_modifier(Modifier::BOLD))];
                // Narrow: no model column, the state follows the agent.
                if w >= 60 {
                    spans.push(Span::raw(format!("{:<18}", truncate(o.model.as_deref().unwrap_or("–"), 17))));
                }
                spans.push(Span::raw(state));
                v.push(row_line(spans, i == c.sel, w));
                // Narrow: the details start under the agent instead of under the state.
                let ind = if w >= 60 { 28 } else { 4 };
                match &o.plan {
                    Some(Ok(p)) => v.push(Line::from(vec![Span::raw(" ".repeat(ind)), Span::raw(format!("gets {p}"))])),
                    Some(Err(e)) => v.push(Line::from(vec![Span::raw(" ".repeat(ind)), Span::styled(format!("cannot catch up: {e}"), theme::err())])),
                    None => {}
                }
            }
            v.push(Line::raw(""));
            v.push(hint_line(&[("↑↓", "Choose"), ("enter", "Continue"), ("esc", "Cancel")]));
            let h = v.len() as u16 + 3;
            ("Continue in", false, v, 92, h)
        }
        Dialog::Delete(x) => {
            let mut v = vec![Line::styled(format!("Move session “{}” to the trash?", truncate(&x.title, 50)), bold())];
            if x.native {
                v.push(Line::styled(format!("Also move the {}", plural(x.files.len(), "native transcript file", "native transcript files")), theme::err()));
                v.extend(x.warning.iter().map(|l| Line::raw(l.clone())));
                v.push(Line::raw(""));
                v.push(Line::from(vec![Span::raw("Type yes to confirm: "), Span::styled(format!(" {}▏ ", x.typed), theme::selected())]));
                v.push(Line::raw(""));
                v.push(hint_line(&[("enter", "Confirm (after typing yes)"), ("tab", "frag record only"), ("esc", "Cancel")]));
            } else {
                v.push(Line::raw("Only the frag record is trashed; native transcripts stay untouched."));
                v.push(Line::raw(format!("It can be restored with r; the trash is purged after {} days.", app.ctx.cfg.trash.purge_after_days)));
                v.push(Line::raw(""));
                v.push(hint_line(&[("enter y", "Trash"), ("tab", "Also move native files"), ("esc", "Cancel")]));
            }
            ("Delete", x.native, v, 100, if x.native { 12 + x.warning.len() as u16 } else { 8 })
        }
        Dialog::Pick(p) => {
            let w = 90usize - 6;
            let mut v = Vec::new();
            match p.stage {
                PickStage::Segment => {
                    v.push(Line::styled("Which segment to move?", bold()));
                    v.push(Line::raw(""));
                    for (i, s) in p.segs.iter().enumerate() {
                        let spans = vec![
                            Span::raw(format!("{}. ", i + 1)),
                            Span::styled(s.agent.name(), theme::agent(s.agent)),
                            Span::raw(format!("  {}  ({})", s.model.as_deref().unwrap_or("?"), plural(s.turns as usize, "prompt", "prompts"))),
                        ];
                        v.push(row_line(spans, i == p.seg_sel, w));
                    }
                }
                PickStage::Target => {
                    v.push(Line::styled("Attach to which session?", bold()));
                    v.push(Line::raw(""));
                    let first = p.sel.saturating_sub(10);
                    for (i, s) in p.targets.iter().enumerate().skip(first).take(11) {
                        let mut spans = vec![Span::raw(format!("{}  ", truncate(&s.title, 44)))];
                        spans.extend(theme::agents(&s.chain));
                        spans.push(Span::raw(format!("  {}", home_rel(&app.ctx.paths, &s.cwd))));
                        v.push(row_line(spans, i == p.sel, w));
                    }
                }
            }
            v.push(Line::raw(""));
            v.push(hint_line(&[("↑↓", "Move"), ("enter", "Select"), ("esc", "Cancel")]));
            ("Attach segment", false, v, 90, 19)
        }
    };
    let _ = h;
    fit_dialog(f, area, title, danger, lines, w);
}

/// Renders a dialog that fits any terminal: long lines wrap (never cut), and when the dialog is
/// taller than the screen its blank lines go first, then the top padding, then lines from the
/// end of the body, so the last line (the keys) always shows.
fn fit_dialog(f: &mut Frame, area: Rect, title: &str, danger: bool, lines: Vec<Line<'static>>, w: u16) {
    let w = w.min(area.width);
    let iw = (w as usize).saturating_sub(6).max(1);
    let mut lines = lines;
    // The keys line stays whole at the end (wrapped onto more rows when narrow).
    let tail: Vec<Line<'static>> = lines.pop().map(|l| wrap_line(&l, iw)).unwrap_or_default();
    let mut v: Vec<Line<'static>> = lines.iter().flat_map(|l| wrap_line(l, iw)).collect();
    let mut pad = 1u16;
    let room = |pad: u16| (area.height as usize).saturating_sub(2 + pad as usize + tail.len());
    if v.len() > room(pad) {
        v.retain(|l| width(&l.spans) > 0);
    }
    if v.len() > room(pad) {
        pad = 0;
    }
    v.truncate(room(pad));
    v.extend(tail);
    let r = centered(area, w, v.len() as u16 + 2 + pad);
    f.render_widget(Clear, r);
    f.render_widget(Paragraph::new(v).block(frame(title, danger).padding(Padding::new(2, 2, pad, 0))), r);
}

/// Breaks a styled line into lines of at most `w` columns, at a space where one is near.
pub(super) fn wrap_line(l: &Line<'static>, w: usize) -> Vec<Line<'static>> {
    let w = w.max(1);
    let cells: Vec<(char, Style)> = l
        .spans
        .iter()
        .flat_map(|s| s.content.chars().map(move |c| (if c.is_control() { ' ' } else { c }, s.style)))
        .collect();
    let finish = |spans: Vec<Span<'static>>| {
        let mut line = Line::from(spans).style(l.style);
        line.alignment = l.alignment;
        line
    };
    if cells.len() <= w {
        return vec![finish(
            cells
                .into_iter()
                .fold(Vec::<Span<'static>>::new(), |mut acc, (c, st)| {
                    match acc.last_mut() {
                        Some(sp) if sp.style == st => sp.content.to_mut().push(c),
                        _ => acc.push(Span::styled(c.to_string(), st)),
                    }
                    acc
                }),
        )];
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i < cells.len() {
        let mut end = (i + w).min(cells.len());
        if end < cells.len() {
            // Break after the last space of the row, unless that leaves it under half full.
            if let Some(sp) = (i + w / 2..end).rev().find(|&j| cells[j].0 == ' ') {
                end = sp + 1;
            }
        }
        let mut spans: Vec<Span<'static>> = Vec::new();
        for &(c, st) in &cells[i..end] {
            match spans.last_mut() {
                Some(s) if s.style == st => s.content.to_mut().push(c),
                _ => spans.push(Span::styled(c.to_string(), st)),
            }
        }
        out.push(finish(spans));
        i = end;
    }
    out
}

/// `,`: tabs over the shared layer, the rows of the current one with who gets each, and a
/// look at the chosen file.
fn draw_settings(f: &mut Frame, st: &SettingsForm, app: &App, area: Rect) {
    let h = if area.height <= 10 { area.height } else { area.height.saturating_sub(2) };
    let r = centered(area, 110, h);
    f.render_widget(Clear, r);
    let pad = u16::from(r.height > 10);
    let block = frame("Settings", false).padding(Padding::new(2, 2, pad, 0));
    let inner = block.inner(r);
    f.render_widget(block, r);
    let w = inner.width as usize;
    let ih = inner.height as usize;
    if w == 0 || ih == 0 {
        return;
    }
    let tab_spans: Vec<Span<'static>> = settings::Tab::ALL
        .iter()
        .map(|&t| {
            let on = t == st.tab;
            Span::styled(
                format!(" {} ", t.title()),
                if on { theme::selected().add_modifier(Modifier::BOLD) } else { theme::dim() },
            )
        })
        .collect();
    let active_tab = settings::Tab::ALL.iter().position(|&t| t == st.tab).unwrap_or(0);
    let mut tab_start = 0;
    while tab_start < active_tab {
        let prefix = usize::from(tab_start > 0) * 2;
        let used: usize = prefix
            + tab_spans[tab_start..=active_tab].iter().map(Span::width).sum::<usize>()
            + (active_tab - tab_start);
        if used <= w {
            break;
        }
        tab_start += 1;
    }
    let mut tabs: Vec<Span<'static>> = Vec::new();
    if tab_start > 0 {
        tabs.push(Span::styled("‹ ", theme::dim()));
    }
    for (idx, sp) in tab_spans.into_iter().enumerate().skip(tab_start) {
        if idx > tab_start {
            tabs.push(Span::raw(" "));
        }
        tabs.push(sp);
    }
    let mut v: Vec<Line> = vec![Line::from(tabs)];
    let top_gap = usize::from(ih > 6);
    if top_gap > 0 {
        v.push(Line::raw(""));
    }
    let scoped = st.entries.iter().any(|e| e.scope.is_some());
    let name_w = (w / 3).clamp(12, 30).min(w.saturating_sub(4).max(1));
    let scope_w = if scoped { 23 } else { 0 };
    let detail_w = w.saturating_sub(2 + name_w + scope_w + 1);
    if scoped {
        v.push(Line::from(vec![Span::styled(format!("  {:<name_w$}{:<8}{:<8}{:<7} {}", "Name", "Claude", "Codex", "Agy", "What"), theme::dim())]));
    } else if st.tab == settings::Tab::Memory {
        let count = st.entries.len();
        let count_s = if count == 1 { "1 note".to_string() } else { format!("{count} notes") };
        let label = st.memory_filter.label();
        let header = truncate(&format!("  Filter: {label} · {count_s}"), w);
        if let Some(rest) = header.strip_prefix("  Filter: ") {
            if let Some((lbl, tail)) = rest.split_once(" · ") {
                v.push(Line::from(vec![
                    Span::styled("  Filter: ", theme::dim()),
                    Span::styled(lbl.to_string(), theme::key()),
                    Span::styled(format!(" · {tail}"), theme::dim()),
                ]));
            } else {
                v.push(Line::styled(header, theme::key()));
            }
        } else {
            v.push(Line::styled(header, theme::dim()));
        }
    }
    // The keys, the copy question and the preview take the bottom.
    let preview_h = if ih > 22 { 8 } else { 0 };
    let ask = usize::from(st.copy.is_some());
    let bot_gap = usize::from(ih > 6);
    let hints_h = usize::from(ih >= 2);
    let bottom_h = preview_h + ask + bot_gap + hints_h;
    let list_h = ih.saturating_sub(v.len() + bottom_h);
    let start = st.sel.saturating_sub(list_h.saturating_sub(1));
    if list_h > 0 {
        if st.entries.is_empty() {
            v.push(Line::styled("  nothing here yet", theme::dim()));
        } else {
            for (i, e) in st.entries.iter().enumerate().skip(start).take(list_h) {
                let mut spans = vec![Span::styled(
                    format!("{:<name_w$}", truncate(&e.name, name_w.saturating_sub(1))),
                    if i == st.sel { bold() } else { plain() },
                )];
                if scoped {
                    match e.scope {
                        Some(sc) => {
                            for (k, a) in settings::AGENTS.iter().enumerate() {
                                spans.push(Span::raw("  "));
                                spans.push(if sc[k] { Span::styled("✓", theme::agent(*a)) } else { Span::styled("·", line()) });
                                spans.push(Span::raw(if k == 2 { "    " } else { "     " }));
                            }
                        }
                        None => spans.push(Span::raw(" ".repeat(scope_w))),
                    }
                }
                let detail = match &e.note {
                    Some(n) => format!("{} · {n}", e.detail),
                    None => e.detail.clone(),
                };
                spans.push(Span::styled(truncate(&detail, detail_w), if e.note.is_some() { theme::warn() } else { theme::dim() }));
                v.push(row_line(spans, i == st.sel, w));
            }
        }
    }
    let used = v.len();
    v.extend(std::iter::repeat_n(Line::raw(""), ih.saturating_sub(used + bottom_h)));
    let sel = st.entries.get(st.sel);
    if preview_h > 0 {
        v.push(Line::styled("─".repeat(w), line()));
        let text: Vec<String> = match sel {
            Some(e) if matches!(e.kind, settings::Kind::Memory { .. }) => {
                let rel = match &e.kind {
                    settings::Kind::Memory { rel_path, .. } => rel_path.as_str(),
                    _ => unreachable!(),
                };
                if let Some(body) = settings::memory_preview(&app.ctx.store, &app.ctx.paths, &app.ctx.cfg, rel) {
                    body.lines().take(preview_h - 1).map(str::to_string).collect()
                } else if e.path.as_ref().is_some_and(|p| p.is_file()) {
                    std::fs::read_to_string(e.path.as_ref().unwrap()).unwrap_or_default().lines().take(preview_h - 1).map(str::to_string).collect()
                } else {
                    Vec::new()
                }
            }
            Some(e) if e.path.as_ref().is_some_and(|p| p.file_name().is_some_and(|n| n == "mcp.local.toml")) => {
                vec!["(secrets hidden — press enter to edit)".into()]
            }
            Some(e) if e.path.as_ref().is_some_and(|p| p.is_file()) => {
                std::fs::read_to_string(e.path.as_ref().unwrap()).unwrap_or_default().lines().take(preview_h - 1).map(str::to_string).collect()
            }
            Some(e) if matches!(e.kind, settings::Kind::Keybind { .. }) => {
                if let settings::Kind::Keybind { action, current, default } = &e.kind {
                    vec![
                        format!("Action: {} ([keys].{} in config.toml)", action.title(), action.toml_key()),
                        format!("Current: {current}   Default: {default}   (enter rebinds, x resets to default)"),
                    ]
                } else {
                    Vec::new()
                }
            }
            Some(e) if e.path.is_some() => vec!["(no file yet: enter creates it)".into()],
            Some(e) => vec![e.detail.clone(), "An agent's own server: frag reads it and never changes it. y copies it into mcp.toml, so every agent gets it.".into()],
            None => Vec::new(),
        };
        for l in text.into_iter().chain(std::iter::repeat(String::new())).take(preview_h - 1) {
            v.push(Line::styled(truncate(&l.replace('\t', "    "), w), theme::dim()));
        }
    }
    if let Some(action) = st.capturing_key {
        v.push(Line::styled(
            truncate(&format!("Press new key for {} (esc to cancel)…", action.title()), w),
            theme::warn().add_modifier(Modifier::BOLD),
        ));
    } else if let Some(e) = sel.filter(|_| st.copy.is_some()) {
        let agent = match e.kind {
            settings::Kind::NativeMcp(a, _) => a,
            _ => AgentKind::Claude,
        };
        let secrets = settings::native_mcp(&app.ctx.paths, agent, std::path::Path::new(&app.cwd)).get(&e.name).map(|s| s.secret_keys()).unwrap_or_default();
        let values = if secrets.is_empty() { String::new() } else { format!(" The values of {} go to mcp.local.toml (this machine, not in git).", secrets.join(", ")) };
        v.push(Line::styled(truncate(&format!("y again copies {} to ~/.config/frag/mcp.toml for every agent.{values}", e.name), w), theme::warn()));
    }
    if bot_gap > 0 {
        v.push(Line::raw(""));
    }
    if hints_h > 0 {
        let mut keys = if st.tab == settings::Tab::Memory {
            vec![("←→", "Tab", 3), ("↑↓", "Move", 3), ("f", "Filter", 1)]
        } else {
            vec![("←→", "Tab", 1), ("↑↓", "Move", 2)]
        };
        if st.tab == settings::Tab::Memory {
            let has_remote = !app.ctx.cfg.workspaces.remote.is_empty();
            let has_rw = app.ctx.cfg.workspaces.remote.iter().any(|w| {
                matches!(AccessRole::parse(&w.role), Some(AccessRole::Rw | AccessRole::Admin))
            });
            if let Some(settings::Kind::Memory { pinned, is_episode, archived, workspace, .. }) = sel.map(|e| &e.kind)
                && workspace == "personal"
            {
                keys.push(("p", if *pinned { "Unpin" } else { "Pin" }, 1));
                if *is_episode {
                    keys.push(("P", "Promote", 2));
                }
                keys.push(("x", if *archived { "Restore" } else { "Archive" }, 1));
                if has_rw {
                    keys.push(("S", "Publish", 1));
                }
            }
            if has_remote {
                keys.push(("R", "Sync", 2));
            }
            if sel.is_some_and(|e| e.path.is_some()) {
                keys.push(("enter", "Edit", 2));
            }
        } else if st.tab == settings::Tab::Keys {
            if st.capturing_key.is_some() {
                keys = vec![("any key", "Bind", 0), ("esc", "Cancel", 0)];
            } else {
                keys.push(("enter", "Rebind", 0));
                keys.push(("x", "Reset default", 1));
            }
        } else {
            if sel.is_some_and(|e| e.path.is_some()) {
                keys.push(("enter", "Edit", 0));
            }
            if sel.is_some_and(|e| e.scope.is_some()) {
                keys.push(("1", "Claude", 0));
                keys.push(("2", "Codex", 0));
                keys.push(("3", "Agy", 0));
            }
            if sel.is_some_and(|e| matches!(e.kind, settings::Kind::NativeMcp(..))) {
                keys.push(("y", "Copy for every agent", 0));
            }
        }
        keys.push(("esc", "Close", 0));
        v.push(Line::from(fit_hints(&keys, w)));
    }
    f.render_widget(Paragraph::new(v), inner);
}

fn draw_publish(f: &mut Frame, p: &PublishForm, area: Rect) {
    let danger = !p.scan.clean && !p.redact;
    let extra_err = u16::from(p.error.is_some());
    let desired_h = if area.height <= 10 { area.height } else { (10 + extra_err).min(area.height) };
    let r = centered(area, 78, desired_h);
    f.render_widget(Clear, r);
    let pad = u16::from(r.height > 10);
    let block = frame("Publish to team workspace", danger).padding(Padding::new(2, 2, pad, 0));
    let inner = block.inner(r);
    f.render_widget(block, r);
    let w = inner.width as usize;
    let ih = inner.height as usize;
    if w == 0 || ih == 0 {
        return;
    }
    let note_label = format!("[{}] {}", p.kind, p.title);
    let ws_val = p.selected_workspace().to_string();
    let topic_max = w.saturating_sub(16);
    let topics_val = truncate(&p.topics_input, topic_max);

    let gate_line = if p.scan.clean {
        let msg = if p.scan.stripped_count > 0 {
            format!("Gate 1: clean ({} path/origin stripped)", p.scan.stripped_count)
        } else {
            "Gate 1: clean (no secrets detected)".to_string()
        };
        Line::from(vec![
            Span::styled("✓ ", theme::ok()),
            Span::styled(truncate(&msg, w.saturating_sub(2)), theme::ok()),
        ])
    } else if p.redact {
        let detail = p.scan.findings_summary.as_deref().unwrap_or("secret detected");
        let msg = format!("Gate 1: {} secret(s) will be REDACTED ({detail})", p.scan.redacted_count);
        Line::from(vec![
            Span::styled("! ", theme::warn()),
            Span::styled(truncate(&msg, w.saturating_sub(2)), theme::warn()),
        ])
    } else {
        let detail = p.scan.findings_summary.as_deref().unwrap_or("secret detected");
        let msg = format!("Gate 1 BLOCKED: {detail} (x toggles --redact)");
        Line::from(vec![
            Span::styled("✗ ", theme::err()),
            Span::styled(truncate(&msg, w.saturating_sub(2)), theme::err()),
        ])
    };

    let mut v = vec![
        Line::from(vec![
            Span::styled("  Note      ", theme::dim()),
            Span::styled(truncate(&note_label, w.saturating_sub(12)), bold()),
        ]),
        field("Workspace", ws_val, p.field == 0, false),
        field("Topics", topics_val, p.field == 1, true),
        gate_line,
    ];
    if let Some(err) = &p.error {
        v.push(Line::styled(truncate(err, w), theme::err()));
    }
    if ih > v.len() + 1 {
        v.push(Line::raw(""));
    }
    let redact_label = if p.redact { "Redact: ON" } else { "Redact: OFF" };
    v.push(Line::from(fit_hints(
        &[
            ("tab ↑↓", "Field", 2),
            ("←→", "Workspace", 1),
            ("x", redact_label, 0),
            ("enter", "Publish", 0),
            ("esc", "Back", 0),
        ],
        w,
    )));
    f.render_widget(Paragraph::new(v), inner);
}

fn draw_usage(f: &mut Frame, u: &UsageForm, app: &App, area: Rect) {
    let h = if area.height <= 10 { area.height } else { area.height.saturating_sub(2) };
    let r = centered(area, 110, h);
    f.render_widget(Clear, r);
    let pad = u16::from(r.height > 10);
    let now = now_ms();
    let title = if u.refreshing {
        let spin = SPIN[((u.started.elapsed().as_millis() / 90) as usize) % SPIN.len()];
        format!("Usage {spin} refreshing")
    } else if u.snapshot.updated_at_ms > 0 {
        format!("Usage · {}", theme::last_active(Some(u.snapshot.updated_at_ms), now))
    } else {
        "Usage".into()
    };
    let block = frame(&title, false).padding(Padding::new(2, 2, pad, 0));
    let inner = block.inner(r);
    f.render_widget(block, r);
    let w = inner.width as usize;
    let ih = inner.height as usize;
    if w == 0 || ih == 0 {
        return;
    }

    let tabs = UsageTab::all(&app.ctx.cfg);
    let mut tab_line: Vec<Span<'static>> = Vec::new();
    for (i, &t) in tabs.iter().enumerate() {
        if i > 0 {
            tab_line.push(Span::raw(" "));
        }
        let on = t == u.tab;
        tab_line.push(Span::styled(
            format!(" {} ", t.title()),
            if on { theme::selected().add_modifier(Modifier::BOLD) } else { theme::dim() },
        ));
    }

    let mut v: Vec<Line<'static>> = vec![Line::from(tab_line)];
    if ih > 8 {
        v.push(Line::raw(""));
    }

    let body_budget = ih.saturating_sub(if ih > 8 { 4 } else { 2 });
    let mut body: Vec<Line<'static>> = Vec::new();

    match u.tab {
        UsageTab::Overview => {
            let narrow = w < 72;
            for (idx, a) in u.snapshot.agents.iter().enumerate() {
                if idx > 0 && !narrow && ih > 16 {
                    body.push(Line::styled("┄".repeat(w.min(104)), line()));
                }
                let mut head: Vec<Span<'static>> = vec![Span::styled(a.agent.name().to_string(), theme::agent(a.agent).add_modifier(Modifier::BOLD))];
                if let Some(t) = a.live.tier.as_deref().filter(|s| !s.is_empty()) {
                    head.push(Span::styled(format!(" · {t}"), theme::dim()));
                }
                if !narrow
                    && let Some(acc) = a.live.account.as_deref().filter(|s| !s.is_empty())
                {
                    head.push(Span::styled(format!(" · {acc}"), theme::dim()));
                }
                if let Some(cr) = a.live.reset_credits.filter(|&c| c > 0) {
                    head.push(Span::styled(format!(" · {cr} cr"), theme::ok()));
                }
                if !narrow {
                    let badge = if a.live.limits.is_empty() {
                        a.live.status.clone().unwrap_or_else(|| "no limits".into())
                    } else if a.live.stale {
                        format!("{} · stale", a.live.source)
                    } else {
                        format!("{} · live", a.live.source)
                    };
                    let used_w: usize = head.iter().map(Span::width).sum();
                    let pad_n = w.saturating_sub(used_w + badge.chars().count());
                    if pad_n >= 2 {
                        head.push(Span::raw(" ".repeat(pad_n)));
                        let badge_style = if a.live.limits.is_empty() || a.live.stale { theme::warn() } else { theme::ok() };
                        head.push(Span::styled(badge, badge_style));
                    }
                }
                body.push(Line::from(head));

                if a.live.limits.is_empty() {
                    let msg = a.live.status.as_deref().unwrap_or("no live limits");
                    body.push(Line::styled(format!("  {msg}"), theme::dim()));
                } else if narrow {
                    let mut row: Vec<Span<'static>> = Vec::new();
                    for (wi, win) in a.live.limits.iter().take(2).enumerate() {
                        if wi > 0 {
                            row.push(Span::raw("  "));
                        }
                        let short = short_window_label(&win.label);
                        row.push(Span::raw(format!("{short} ")));
                        row.extend(quota_bar(win.percent, 8));
                        let pct = (win.percent * 100.0).round() as u32;
                        row.push(Span::styled(format!(" {pct:>3}%"), quota_style(win.percent)));
                        let rst = crate::usage::format_reset(win.resets_at_ms, now, true);
                        if !rst.is_empty() {
                            row.push(Span::styled(format!(" {rst}"), theme::dim()));
                        }
                    }
                    body.push(Line::from(row));
                    for extra in a.live.limits.iter().skip(2) {
                        let short = short_window_label(&extra.label);
                        let mut erow = vec![Span::raw(format!("{short} "))];
                        erow.extend(quota_bar(extra.percent, 8));
                        let pct = (extra.percent * 100.0).round() as u32;
                        erow.push(Span::styled(format!(" {pct:>3}%"), quota_style(extra.percent)));
                        let rst = crate::usage::format_reset(extra.resets_at_ms, now, true);
                        if !rst.is_empty() {
                            erow.push(Span::styled(format!(" {rst}"), theme::dim()));
                        }
                        body.push(Line::from(erow));
                    }
                } else {
                    for win in &a.live.limits {
                        let mut row: Vec<Span<'static>> = vec![Span::raw(format!("{:<15}", truncate(&win.label, 14)))];
                        row.extend(quota_bar(win.percent, 20));
                        let pct = (win.percent * 100.0).round() as u32;
                        row.push(Span::styled(format!(" {:>3}%  ", pct), quota_style(win.percent)));
                        let rst = crate::usage::format_reset(win.resets_at_ms, now, false);
                        let rst_style = if win.percent >= 0.95 { theme::err() } else { theme::dim() };
                        row.push(Span::styled(rst, rst_style));
                        body.push(Line::from(row));
                    }
                }

                if !narrow {
                    let spark = crate::usage::sparkline(&a.local.recent_days);
                    let stats = format!(
                        "Today: {} tok · {} sess   7d: {} tok · {} sess   All: {} sess · {} prompts   7d: ",
                        crate::usage::fmt_tokens(a.local.today_tokens),
                        a.local.today_sessions,
                        crate::usage::fmt_tokens(a.local.week_tokens),
                        a.local.week_sessions,
                        a.local.total_sessions,
                        a.local.total_prompts,
                    );
                    body.push(Line::from(vec![
                        Span::styled(truncate(&stats, w.saturating_sub(8)), theme::dim()),
                        Span::styled(spark, accent()),
                    ]));
                }
            }
        }
        UsageTab::Agent(agent) => {
            if let Some(a) = u.snapshot.agents.iter().find(|x| x.agent == agent) {
                let mut head: Vec<Span<'static>> = vec![Span::styled(a.agent.name().to_string(), theme::agent(a.agent).add_modifier(Modifier::BOLD))];
                if let Some(t) = a.live.tier.as_deref().filter(|s| !s.is_empty()) {
                    head.push(Span::styled(format!(" · {t}"), theme::dim()));
                }
                if let Some(acc) = a.live.account.as_deref().filter(|s| !s.is_empty()) {
                    head.push(Span::styled(format!(" · {acc}"), theme::dim()));
                }
                body.push(Line::from(head));
                body.push(Line::styled(format!("Home: {}", a.home), theme::dim()));
                body.push(Line::raw(""));

                if a.live.limits.is_empty() {
                    body.push(Line::styled(a.live.status.as_deref().unwrap_or("no live limits").to_string(), theme::warn()));
                } else {
                    for win in &a.live.limits {
                        let mut row: Vec<Span<'static>> = vec![Span::raw(format!("{:<15}", truncate(&win.label, 14)))];
                        row.extend(quota_bar(win.percent, 20));
                        let pct = (win.percent * 100.0).round() as u32;
                        row.push(Span::styled(format!(" {:>3}%  ", pct), quota_style(win.percent)));
                        let rst = crate::usage::format_reset(win.resets_at_ms, now, false);
                        row.push(Span::styled(rst, if win.percent >= 0.95 { theme::err() } else { theme::dim() }));
                        body.push(Line::from(row));
                    }
                    if let Some(st) = &a.live.status {
                        body.push(Line::styled(format!("Note: {st}"), theme::warn()));
                    }
                }

                body.push(Line::raw(""));
                body.push(Line::from(vec![Span::styled("Last 7 days ", bold()), Span::styled("(frag.db)", theme::dim())]));
                let max_day = a.local.recent_days.iter().map(|d| d.tokens).max().unwrap_or(0);
                for d in a.local.recent_days.iter().rev() {
                    let short_date = d.date.get(5..).unwrap_or(&d.date);
                    let fill = if max_day > 0 { ((d.tokens as f64 / max_day as f64) * 14.0).round() as usize } else { 0 };
                    let bar = if fill == 0 {
                        Span::styled("·".repeat(14), theme::track())
                    } else {
                        Span::styled(format!("{:<14}", "█".repeat(fill)), theme::agent(a.agent))
                    };
                    body.push(Line::from(vec![
                        Span::styled(format!("{short_date}  "), theme::dim()),
                        bar,
                        Span::raw(format!("  {:>6} tok · {} sess", crate::usage::fmt_tokens(d.tokens), d.sessions)),
                    ]));
                }

                if !a.local.top_models.is_empty() {
                    body.push(Line::raw(""));
                    body.push(Line::from(vec![Span::styled("Top models ", bold()), Span::styled("(all time)", theme::dim())]));
                    let tot = a.local.top_models.iter().map(|m| m.tokens).sum::<i64>().max(1);
                    for m in &a.local.top_models {
                        let share = ((m.tokens as f64 / tot as f64) * 100.0).round() as u32;
                        body.push(Line::from(vec![
                            Span::raw(format!("{:<26}", truncate(&m.model, 25))),
                            Span::styled(format!("{:>4} sess  ", m.sessions), theme::dim()),
                            Span::raw(format!("{:>6} tok  ", crate::usage::fmt_tokens(m.tokens))),
                            Span::styled(format!("{:>3}%", share), theme::agent(a.agent)),
                        ]));
                    }
                }
            } else {
                body.push(Line::styled("agent not enabled", theme::dim()));
            }
        }
    }

    let shown = body.len().min(body_budget);
    v.extend(body.into_iter().take(shown));
    for _ in shown..body_budget {
        v.push(Line::raw(""));
    }

    if ih > 8 {
        v.push(Line::raw(""));
    }
    let hints_line = fit_hints(&[("←→", "Tab", 1), ("1-4", "Agent", 2), ("r", "Refresh", 0), ("esc", "Close", 0)], w);
    v.push(Line::from(hints_line));
    f.render_widget(Paragraph::new(v), inner);
}

fn quota_style(percent: f64) -> Style {
    if percent >= 0.95 {
        theme::err()
    } else if percent >= 0.75 {
        theme::warn()
    } else {
        theme::ok()
    }
}

fn quota_bar(percent: f64, width: usize) -> Vec<Span<'static>> {
    let filled = ((percent.clamp(0.0, 1.0) * width as f64).round() as usize).min(width);
    let empty = width.saturating_sub(filled);
    let fill_glyph = "█";
    let empty_glyph = if theme::colored() { "█" } else { "░" };
    vec![
        Span::styled(fill_glyph.repeat(filled), quota_style(percent)),
        Span::styled(empty_glyph.repeat(empty), theme::track()),
    ]
}

fn short_window_label(label: &str) -> &str {
    let l = label.to_lowercase();
    if l.contains("5h") || l.contains("session") {
        "5h"
    } else if l.contains("claude") || l.contains("gpt") {
        "CG"
    } else if l.contains("7d") || l.contains("week") {
        "7d"
    } else {
        "Lim"
    }
}

const SPIN: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const EIGHTHS: [&str; 7] = ["▏", "▎", "▍", "▌", "▋", "▊", "▉"];

fn secs(d: Duration) -> String {
    format!("{:.1} s", d.as_secs_f64())
}

/// A transfer being prepared: the steps, a thick bar, then Ready and the keys.
fn draw_progress(f: &mut Frame, p: &ProgressForm, area: Rect) {
    let w = 92u16.min(area.width);
    let iw = (w as usize).saturating_sub(6);
    let now = Instant::now();
    let spin = SPIN[(now.duration_since(p.t0).as_millis() / 83) as usize % SPIN.len()];
    // Each line with its rank: on a short screen the lowest ranks go first (blank lines, the
    // setup and the note, then warnings, the title and finished steps), so the bar, the state
    // and its keys stay in view.
    let mut v: Vec<(u8, Line)> = Vec::new();
    let agents = vec![
        Span::styled(p.from.name(), theme::agent(p.from).add_modifier(Modifier::BOLD)),
        Span::raw(" → "),
        Span::styled(p.target.name(), theme::agent(p.target).add_modifier(Modifier::BOLD)),
    ];
    v.push((3, spread(vec![Span::styled(truncate(&p.title, iw.saturating_sub(20)), bold())], agents, iw)));
    v.push((1, Line::styled(p.setup.clone(), theme::dim())));
    v.push((0, Line::raw("")));
    let detail_w = iw.saturating_sub(3 + 22 + 8);
    for s in &p.steps {
        let (icon, icon_style) = match s.state {
            StepState::Wait => ("○", theme::dim()),
            StepState::Run => (spin, accent()),
            StepState::Done => ("✓", theme::ok()),
            StepState::Stopped => ("✗", theme::warn()),
        };
        let time = match (s.state, s.started, s.took) {
            (StepState::Run, Some(t), _) => secs(now.duration_since(t)),
            (StepState::Done | StepState::Stopped, _, Some(d)) => secs(d),
            _ => String::new(),
        };
        let detail = if s.state == StepState::Stopped { "stopped".to_string() } else { s.detail.clone() };
        v.push((if s.state == StepState::Run { 6 } else { 4 }, Line::from(vec![
            Span::styled(format!("{icon:<3}"), icon_style),
            Span::styled(format!("{:<22}", truncate(&s.label, 21)), match s.state {
                StepState::Run => bold(),
                StepState::Wait => theme::dim(),
                _ => plain(),
            }),
            Span::raw(format!("{:<detail_w$}", truncate(&detail, detail_w))),
            Span::styled(format!("{time:>8}"), theme::dim()),
        ])));
    }
    for text in &p.warnings {
        v.push((2, Line::from(vec![Span::raw("   "), Span::styled(format!("⚠ {}", truncate(text, iw.saturating_sub(5))), theme::warn())])));
    }
    v.push((0, Line::raw("")));
    v.push((7, bar_line(p, iw, now)));
    v.push((0, Line::raw("")));
    let back = if p.has_back() { "Back to the transfer dialog" } else { "Back" };
    let open = format!("Open in {}", p.target.name());
    match &p.phase {
        RunPhase::Running => v.push((9, hint_line(&[("esc", "Cancel")]))),
        RunPhase::Stopping => v.push((8, Line::from(vec![Span::styled(format!("{spin} "), accent()), Span::raw("Stopping…")]))),
        RunPhase::Ready(r) => {
            let n = r.doc.messages.len();
            let size = format!("   {n} {} · ≈ {} of {} tokens", if n == 1 { "message" } else { "messages" }, k(r.tokens), k(r.budget));
            v.push((8, Line::from(vec![Span::styled("✓ Ready", theme::ok()), Span::raw(size)])));
            let note = if r.mode == "seeded" {
                format!("Nothing goes into {}'s folders: it starts empty and reads the conversation through frag.", p.target.name())
            } else {
                format!("Nothing is written yet: the {} session file is created when you open it.", p.target.name())
            };
            v.push((1, Line::styled(note, theme::dim())));
            v.push((0, Line::raw("")));
            v.push((9, hint_line(&[("enter", &open), ("esc", back)])));
        }
        RunPhase::Cancelled => {
            v.push((8, Line::styled("Cancelled. Nothing was written; a running summary was stopped.", theme::warn())));
            v.push((0, Line::raw("")));
            v.push((9, hint_line(&[("esc", back)])));
        }
        RunPhase::Failed(e) => {
            v.push((8, Line::styled(format!("✗ {}", truncate(e, iw.saturating_sub(2))), theme::err())));
            v.push((0, Line::raw("")));
            v.push((9, hint_line(&[("esc", back)])));
        }
    }
    let avail = (area.height as usize).saturating_sub(3).max(1);
    while v.len() > avail {
        let low = v.iter().map(|(r, _)| *r).min().unwrap_or(0);
        if let Some(i) = v.iter().position(|(r, _)| *r == low) {
            v.remove(i);
        }
    }
    let v: Vec<Line> = v.into_iter().map(|(_, l)| l).collect();
    let h = (v.len() as u16 + 3).min(area.height);
    let r = centered(area, w, h);
    f.render_widget(Clear, r);
    f.render_widget(Paragraph::new(v).block(frame(&format!("Transfer to {}", p.target.name()), false)), r);
}

/// The thick progress bar: full blocks on a dark track, its edge in eighths of a cell. While the
/// run goes on, a soft highlight crosses the filled part every 3.2 s; green when ready, yellow
/// when stopped.
fn bar_line(p: &ProgressForm, w: usize, now: Instant) -> Line<'static> {
    let width = w.saturating_sub(7).max(10);
    let ready = matches!(p.phase, RunPhase::Ready(_));
    let stopped = matches!(p.phase, RunPhase::Cancelled | RunPhase::Failed(_));
    let frac = if ready { 1.0 } else { p.progress().clamp(0.0, 1.0) };
    let color = if ready { theme::ok() } else if stopped { theme::warn() } else { accent() };
    let exact = frac * width as f64;
    let full = (exact.floor() as usize).min(width);
    let part = ((exact - full as f64) * 8.0) as usize;
    let x = if p.running() {
        let c = now.duration_since(p.t0).as_secs_f64() % 3.2;
        if c < 2.0 { c / 2.0 * (full as f64 + 6.0) - 3.0 } else { -99.0 }
    } else {
        -99.0
    };
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut add = |s: &str, st: Style| match spans.last_mut() {
        Some(last) if last.style == st => last.content.to_mut().push_str(s),
        _ => spans.push(Span::styled(s.to_string(), st)),
    };
    for i in 0..full {
        add("█", if (i as f64 - x).abs() < 1.5 { theme::sheen() } else { color });
    }
    if full < width {
        if part > 0 {
            add(EIGHTHS[part - 1], color.patch(theme::track_bg()));
        } else {
            add(theme::track_glyph(), theme::track());
        }
        for _ in full + 1..width {
            add(theme::track_glyph(), theme::track());
        }
    }
    let pct = if ready { theme::ok() } else if stopped { theme::warn() } else { bold() };
    spans.push(Span::raw("  "));
    spans.push(Span::styled(format!("{:>3} %", (frac * 100.0).round() as i64), pct));
    Line::from(spans)
}

fn draw_transfer(f: &mut Frame, t: &TransferForm, area: Rect) {
    let w = (100u16.min(area.width) as usize).saturating_sub(6);
    let enter = if t.resumes { "Resume" } else { "Transfer" };
    let keys_lines = vec![Line::from(fit_hints(&[("tab", "Next field", 1), ("←→", "Change", 2), ("e", "Budget", 2), ("enter", enter, 0), ("esc", "Cancel", 0)], w))];
    let kh = 1;
    let roomy = area.height >= 16;
    let (gap, pad) = (u16::from(roomy), u16::from(roomy));
    // Frame, head, 3 fields (Agent, Mode, Budget), gaps, keys.
    let fixed = 2 + pad + 1 + gap + 3 + gap + gap + kh;
    let pv_room = if roomy { 6 } else { 0 };
    let r = centered(area, 100, fixed + pv_room);
    f.render_widget(Clear, r);
    let block = frame("Continue in another agent", false).padding(Padding::new(2, 2, pad, 0));
    let inner = block.inner(r);
    f.render_widget(block, r);
    // The fields and the keys come first; the preview gets what is left, and none below 3 lines.
    let used = 1 + gap + 3 + gap + gap + kh;
    let pv = match inner.height.saturating_sub(used).min(6) {
        n if n < 3 => 0,
        n => n,
    };
    let [head, _, fields, _, preview, _, keys] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(gap),
        Constraint::Length(3),
        Constraint::Length(gap),
        Constraint::Length(pv),
        Constraint::Length(gap),
        Constraint::Length(kh),
    ])
    .areas(inner);
    let narrow = w < 70;

    let now_in = vec![Span::raw("now in "), Span::styled(t.last_agent.name(), theme::agent(t.last_agent).add_modifier(Modifier::BOLD))];
    let title = vec![Span::styled(truncate(&t.title, w.saturating_sub(20)), bold())];
    f.render_widget(Paragraph::new(spread(title, now_in, w)), head);

    let target = t.target.name();
    let note = match t.mode.cur() {
        _ if t.resumes => format!("up to date · resumes its {target} session; mode and budget unused"),
        "seeded" => format!("empty {target} session; the agent reads the conversation via frag"),
        _ => format!("new {target} session with the conversation as its history"),
    };
    let mut mode = field("Mode", t.mode.cur().to_string(), t.field == 1, false);
    if !narrow {
        mode.spans.push(Span::raw(format!("   {note}")));
    }
    let (cap, mut tail) = match (t.editing.as_ref(), t.cap) {
        (Some(b), _) => (Span::styled(format!(" {b}▏ "), theme::selected()), Vec::new()),
        (None, Some(c)) => (Span::raw(format!(" {c} tokens ")), vec![Span::raw("override · ")]),
        (None, None) => (Span::raw(format!(" {} tokens ", k(t.cap_default as i64))), vec![Span::raw("from config · ")]),
    };
    tail.extend(if t.editing.is_some() { hints(&[("enter", "Apply"), ("esc", "Cancel")]) } else { hints(&[("e", "change")]) });
    let mut budget = vec![Span::raw(format!("  {:<10}", "Budget")), cap, Span::raw("  ")];
    if !narrow || t.editing.is_some() {
        budget.extend(tail);
    }
    let lines = vec![field("Agent", target.to_string(), t.field == 0, false), mode, Line::from(budget)];
    f.render_widget(Paragraph::new(lines), fields);

    if pv > 0 {
        let block = pane(&format!("What {target} gets"), false);
        let pi = block.inner(preview);
        f.render_widget(block, preview);
        let pair = |label: &str, value: String| Line::from(vec![Span::raw(format!("{label:<10}")), Span::styled(value, bold())]);
        let lines = match &t.preview {
            Ok(p) => vec![
                pair(
                    "Size",
                    format!(
                        "{} · dialog {} · tool markers {} · tool I/O {} tokens",
                        plural(p.turns, "prompt", "prompts"),
                        k(p.dialog_tokens),
                        k(p.marker_tokens),
                        k(p.io_tokens)
                    ),
                ),
                pair("Window", format!("{} · budget {}", theme::window(p.window), k(p.budget))),
                pair("Plan", p.plan.clone()),
                pair("Summary", p.summary.clone()),
            ],
            Err(e) => vec![Line::styled(format!("preview failed: {}", truncate(e, w)), theme::err())],
        };
        f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), pi);
    }
    f.render_widget(Paragraph::new(keys_lines), keys);
}
